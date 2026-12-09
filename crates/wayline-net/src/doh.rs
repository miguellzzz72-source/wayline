//! DNS over HTTPS (REQ: DNS-003, RFC 8484; `spec/03` §1).
//!
//! HTTP/2 (ALPN `h2`) and HTTP/1.1 over TLS, plus plain HTTP/1.1 (`plain_http`) on loopback or a
//! Unix domain socket for a TLS-terminating reverse proxy on the same host (ADR-194).
//! `GET <path>?dns=<base64url>` and `POST <path>` with `Content-Type: application/dns-message`, on
//! the configured path and on `<path>/<client-id>` (FLT-006; the path's ID wins over one from SNI).
//! Answers carry `Cache-Control: max-age` = the smallest TTL in the answer (RFC 8484 §5.1). PROXY
//! protocol v2 (DNS-020) is read before the TLS handshake (or before HTTP on a plain listener) when
//! configured. Behind proxies the operator lists (`trusted_proxies`, `x_forwarded_for`; ADR-194)
//! only they may connect, and nothing is answered without the client's address (`crate::forwarded`).
//! On a plain listener with `proxy_protocol`, each connection serves one request. As on the DoT
//! listener, a POST has a deadline for its body (else 408), and an answer that waits past the
//! deadline for room for its next part, or a connection with no open request for the idle limit,
//! ends its connection (ADR-215; [`Watch`]).

use std::convert::Infallible;
use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::header::{ALLOW, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::warn;

use crate::forwarded::{Network, NoClient};
use crate::handler::{ClientId, QueryHandler, RequestMeta, Response, Transport};
use crate::log_line::OncePerMinute;
use crate::proxy::{NoAddress, Source};
use crate::tls::CertStore;

pub(crate) const DNS_MESSAGE: &str = "application/dns-message";
/// Largest DNS message.
pub(crate) const MAX_MSG: usize = u16::MAX as usize;

// REQ: DNS-003 (ADR-212) — the listener's HTTP/2 limits, set explicitly so a hyper or h2 update
// can't move them. Each is the value the listener had before it set them (hyper 1.12's and h2
// 0.4.20's defaults), so no client sees a change. ADR-212, `docs/running.md` and the site's
// encrypted-DNS guide quote these values: change them together.

/// Streams one connection may have open at once: a proxy sends up to this many of its clients'
/// queries at a time on one connection.
pub const H2_MAX_CONCURRENT_STREAMS: u32 = 200;
/// Streams the client opened and reset that may wait at once to be taken up (the count drops as
/// the listener takes them up); one more and the connection is closed (GOAWAY
/// `ENHANCE_YOUR_CALM`).
pub const H2_MAX_PENDING_ACCEPT_RESET_STREAMS: usize = 20;
/// Requests the listener may refuse or reset in one connection's life (malformed ones, and ones
/// over the stream limit; a 431 isn't one); one more and the connection is closed (GOAWAY
/// `ENHANCE_YOUR_CALM`).
pub const H2_MAX_LOCAL_ERROR_RESET_STREAMS: usize = 1024;
/// Largest header list a request may carry, a GET's `?dns=` included (a query is a few hundred
/// bytes).
pub const H2_MAX_HEADER_LIST_SIZE: u32 = 16 * 1024;
/// Largest frame the listener accepts: the protocol's minimum; a POST of up to 64 KiB
/// (`MAX_MSG`) comes in several.
pub const H2_MAX_FRAME_SIZE: u32 = 16 * 1024;
/// Request body a client may send on one stream before the listener has read it.
pub const H2_STREAM_WINDOW: u32 = 1024 * 1024;
/// Request body a client may send on the whole connection before the listener has read it.
pub const H2_CONNECTION_WINDOW: u32 = 1024 * 1024;
/// Answer bytes held for one stream whose client reads slowly.
pub const H2_MAX_SEND_BUF_SIZE: usize = 400 * 1024;
/// The HTTP/2 keep-alive: a PING after this long without a frame (a client that doesn't answer
/// it is closed 20 s later, hyper's default).
const H2_KEEP_ALIVE: Duration = Duration::from_secs(30);

/// REQ: DNS-003 (ADR-215) — the listener's time limits: the contract of the `tcp` and `dot`
/// listeners ("Slow and silent clients" in docs/running.md), for HTTP/2 and HTTP/1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    /// A POST has this long for its whole body (else 408, for that request only), and an answer
    /// this long for room to hand its next part to the connection.
    deadline: Duration,
    /// A connection with no open request is ended after this long, even if it answers every PING.
    idle: Duration,
    /// A connection the listener ends (GOAWAY) has this long for its other requests.
    grace: Duration,
    /// How often a connection's watch looks: the limits above hold to within this.
    tick: Duration,
}

/// The listener's limits. The deadline is the time a TCP or DoT client has to send a query or
/// take an answer. The idle limit is the QUIC idle timeout of the `doq` and `doh3` listeners and
/// the keep-alive interval (so an idle connection needs no PING): browsers keep one DoH
/// connection between page loads. The grace is one deadline.
const REAL: Limits = Limits {
    deadline: crate::tcp::IDLE_TIMEOUT,
    idle: H2_KEEP_ALIVE,
    grace: crate::tcp::IDLE_TIMEOUT,
    tick: Duration::from_secs(1),
};
/// The unit tests' limits, scaled down so they run in seconds.
#[cfg(test)]
const SCALED: Limits = Limits {
    deadline: Duration::from_secs(1),
    idle: Duration::from_secs(3),
    grace: Duration::from_secs(1),
    tick: Duration::from_millis(50),
};
#[cfg(not(test))]
const LIMITS: Limits = REAL;
#[cfg(test)]
const LIMITS: Limits = SCALED;
/// Largest part of an answer handed to hyper at a time (one frame of the default size): the
/// wait for room starts again with each part, so a slow reader that keeps reading isn't cut.
pub(crate) const ANSWER_PART: usize = 16 * 1024;
/// `d` in watch ticks.
#[allow(clippy::cast_possible_truncation)] // a few hundred at most
const fn ticks(d: Duration) -> u64 {
    (d.as_millis() / LIMITS.tick.as_millis()) as u64
}
const DEADLINE_TICKS: u64 = ticks(LIMITS.deadline);
const IDLE_TICKS: u64 = ticks(LIMITS.idle);
/// Counters of the answers waiting for room, one per tick they started waiting in: the ticks of
/// one deadline, the tick whose answers are checked, and the current one.
const SLOT_COUNT: u64 = DEADLINE_TICKS + 2;
#[allow(clippy::cast_possible_truncation)] // a few dozen
const SLOTS: usize = SLOT_COUNT as usize;

/// REQ: DNS-003 (ADR-194) — where a DoH listener binds: a TCP address, or (plain HTTP only, on
/// Unix) a Unix domain socket with its file mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DohBind {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix {
        path: PathBuf,
        /// Octal file mode set after bind and before listen (default `0o660`).
        mode: u32,
    },
}

impl fmt::Display for DohBind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(a) => fmt::Display::fmt(a, f),
            #[cfg(unix)]
            Self::Unix { path, .. } => write!(f, "unix:{}", path.display()),
        }
    }
}

/// REQ: DNS-003 (ADR-194) — where a running DoH listener is bound (after OS port assignment for
/// port 0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DohBound {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

impl DohBound {
    pub const fn socket_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Tcp(a) => Some(*a),
            #[cfg(unix)]
            Self::Unix(_) => None,
        }
    }

    #[cfg(unix)]
    pub fn unix_path(&self) -> Option<&Path> {
        match self {
            Self::Unix(p) => Some(p.as_path()),
            Self::Tcp(_) => None,
        }
    }
}

impl fmt::Display for DohBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tcp(a) => fmt::Display::fmt(a, f),
            #[cfg(unix)]
            Self::Unix(p) => write!(f, "unix:{}", p.display()),
        }
    }
}

/// Default file mode for a plain-HTTP DoH Unix socket (`0660`).
pub const DEFAULT_UNIX_MODE: u32 = 0o660;

/// DoH listener settings.
#[derive(Clone, Debug)]
pub struct DohConfig {
    pub bind: DohBind,
    /// REQ: DNS-001 (ADR-236) — optional Linux network interface name (`SO_BINDTODEVICE`, TCP only).
    pub interface: Option<String>,
    /// URL path (default `/dns-query`); `<path>/<client-id>` also matches.
    pub path: String,
    /// Certificate store (`None` = plain HTTP/1.1 only, ADR-194).
    pub tls: Option<Arc<CertStore>>,
    /// Every connection starts with a PROXY protocol v2 header (DNS-020).
    pub proxy_protocol: bool,
    /// Time allowed for the PROXY header and the TLS handshake, and idle keep-alive.
    pub handshake_timeout: Duration,
    pub max_connections: usize,
    /// Max concurrent connections from one client address (an IPv6 /64), after the PROXY
    /// header if there is one; 0 = no limit (review 01 q2).
    pub max_connections_per_address: usize,
    /// REQ: DNS-004 (T7.8) — `Alt-Svc` to send (`h3=":443"`) when an HTTP/3 DoH listener serves the
    /// same name.
    pub alt_svc: Option<String>,
    /// REQ: DNS-003, DNS-020 (ADR-194) — `trusted_proxies`: the only peers this listener accepts
    /// (any other connection is closed at accept, before a byte is read), and the hops skipped in
    /// `X-Forwarded-For`.
    pub trusted_proxies: Vec<Network>,
    /// REQ: DNS-003 (ADR-194) — the client is the rightmost `X-Forwarded-For` entry that isn't in
    /// `trusted_proxies`. No `Alt-Svc`, and no client IDs from SNI (the SNI is the proxy's).
    pub x_forwarded_for: bool,
}

impl DohConfig {
    pub fn new(addr: SocketAddr, tls: Arc<CertStore>) -> Self {
        Self {
            bind: DohBind::Tcp(addr),
            interface: None,
            path: "/dns-query".to_owned(),
            tls: Some(tls),
            proxy_protocol: false,
            handshake_timeout: Duration::from_secs(10),
            max_connections: 1024,
            max_connections_per_address: crate::peer_limit::DEFAULT_PER_ADDRESS,
            alt_svc: None,
            trusted_proxies: Vec::new(),
            x_forwarded_for: false,
        }
    }

    /// REQ: DNS-003 (ADR-194) — plain HTTP/1.1 on a loopback TCP address, for a TLS-terminating
    /// proxy on the same host. Caller must set `proxy_protocol = true` or `x_forwarded_for = true`
    /// (with `trusted_proxies`).
    pub fn plain_tcp(addr: SocketAddr) -> Self {
        Self {
            bind: DohBind::Tcp(addr),
            interface: None,
            path: "/dns-query".to_owned(),
            tls: None,
            proxy_protocol: false,
            handshake_timeout: Duration::from_secs(10),
            max_connections: 1024,
            max_connections_per_address: crate::peer_limit::DEFAULT_PER_ADDRESS,
            alt_svc: None,
            trusted_proxies: Vec::new(),
            x_forwarded_for: false,
        }
    }

    /// REQ: DNS-003 (ADR-194) — plain HTTP/1.1 on a Unix domain socket, for a TLS-terminating
    /// proxy on the same host. `mode` is set after bind and before listen. Caller must set
    /// `proxy_protocol = true` or `x_forwarded_for = true`.
    #[cfg(unix)]
    pub fn plain_unix(path: PathBuf, mode: u32) -> Self {
        Self {
            bind: DohBind::Unix { path, mode },
            interface: None,
            path: "/dns-query".to_owned(),
            tls: None,
            proxy_protocol: false,
            handshake_timeout: Duration::from_secs(10),
            max_connections: 1024,
            max_connections_per_address: crate::peer_limit::DEFAULT_PER_ADDRESS,
            alt_svc: None,
            trusted_proxies: Vec::new(),
            x_forwarded_for: false,
        }
    }

    /// True when serving plain HTTP/1.1 without TLS (ADR-194).
    pub const fn is_plain(&self) -> bool {
        self.tls.is_none()
    }

    /// REQ: DNS-003, DNS-020 (ADR-194) — true when TCP connections are gated by `trusted_proxies`
    /// at accept.
    pub fn behind_listed_proxies(&self) -> bool {
        self.x_forwarded_for || !self.trusted_proxies.is_empty()
    }

    /// REQ: DNS-003, DNS-020 (ADR-194) — true when no request may fall back to the socket peer:
    /// every plain listener and every listener with `trusted_proxies` or `x_forwarded_for`.
    pub fn strict_client_address(&self) -> bool {
        self.is_plain() || self.behind_listed_proxies()
    }
}

/// Listener counters.
#[derive(Debug, Default)]
pub struct DohStats {
    pub accepted: AtomicU64,
    /// Connections refused because `max_connections` was reached.
    pub rejected: AtomicU64,
    /// Connections refused because their client address already held the per-address maximum.
    pub rejected_per_address: AtomicU64,
    pub requests: AtomicU64,
    pub replies: AtomicU64,
    /// Requests refused with a 4xx status (bad path, method, media type, or message; a POST
    /// whose body took longer than the deadline, 408).
    pub bad_requests: AtomicU64,
    pub tls_failed: AtomicU64,
    pub proxy_rejected: AtomicU64,
    /// Connections whose PROXY header named no client address, by kind (DNS-020), and that kept
    /// the socket's address. A listener behind listed proxies refuses those instead and counts
    /// them in `no_client_address` only (ADR-194).
    pub proxy_no_address: crate::proxy::NoAddressStats,
    /// REQ: DNS-003 (ADR-194) — connections closed at accept: the peer isn't in
    /// `trusted_proxies`.
    pub unlisted_peer: AtomicU64,
    /// REQ: DNS-003, DNS-020 (ADR-194) — behind listed proxies: connections whose PROXY header,
    /// and requests whose `X-Forwarded-For`, name no usable client address. They are refused.
    pub no_client_address: AtomicU64,
    /// REQ: DNS-003 (ADR-215) — connections ended because an answer waited past the deadline
    /// for room for its next part.
    pub stalled_closed: AtomicU64,
    /// REQ: DNS-003 (ADR-215) — connections ended after the idle limit with no request on them.
    pub idle_closed: AtomicU64,
    /// REQ: DNS-004 (ADR-259) — `doh3` only: connections from an address not yet validated that
    /// were answered with a QUIC Retry (while at least half of the pending places were in use).
    pub retries: AtomicU64,
    unlisted_peer_line: OncePerMinute,
    no_client_address_line: OncePerMinute,
}

/// A running DoH listener.
#[derive(Debug)]
pub struct DohServer {
    bound: DohBound,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
    stats: Arc<DohStats>,
}

/// REQ: DNS-003 (ADR-194) — unlinks the Unix socket path on close if it still refers to the
/// same inode this listener bound (never deletes another process's file).
#[cfg(unix)]
struct UnixSocketGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::symlink_metadata(&self.path)
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// REQ: DNS-003 (ADR-194) — binds a Unix domain socket at `path`, sets its mode before `listen`
/// (no umask race window), and never removes a regular file, symlink, directory, or live socket.
#[cfg(unix)]
fn bind_unix(path: &Path, mode: u32) -> io::Result<(tokio::net::UnixListener, UnixSocketGuard)> {
    use socket2::{Domain, SockAddr, Socket, Type};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: unix socket path must be absolute", path.display()),
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{}: path exists and is not a socket", path.display()),
                ));
            }
            // Probe non-blocking so a live listener with a full accept queue cannot block startup
            // or reload on a Tokio worker thread.
            let probe = Socket::new(Domain::UNIX, Type::STREAM, None)?;
            probe.set_nonblocking(true)?;
            let probe_addr = SockAddr::unix(path)?;
            match probe.connect(&probe_addr) {
                Ok(()) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("{}: socket is already in use", path.display()),
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(path)?;
                }
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(libc::EINPROGRESS) =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("{}: socket is already in use", path.display()),
                    ));
                }
                Err(e) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "{}: existing socket could not be checked ({e})",
                            path.display()
                        ),
                    ));
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let sock = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    sock.set_nonblocking(true)?;
    let addr = SockAddr::unix(path)?;
    sock.bind(&addr)?;
    let meta = std::fs::symlink_metadata(path)?;
    let guard = UnixSocketGuard {
        path: path.to_path_buf(),
        dev: meta.dev(),
        ino: meta.ino(),
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))?;
    sock.listen(1024)?;
    let std_listener: std::os::unix::net::UnixListener = sock.into();
    let listener = tokio::net::UnixListener::from_std(std_listener)?;
    Ok((listener, guard))
}

fn validate_doh_config(cfg: &DohConfig) -> io::Result<()> {
    if cfg.is_plain() {
        if cfg.proxy_protocol == cfg.x_forwarded_for {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "plain HTTP DoH requires exactly one of proxy_protocol or x_forwarded_for",
            ));
        }
        if let DohBind::Tcp(addr) = cfg.bind {
            if !addr.ip().to_canonical().is_loopback() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "plain HTTP DoH must bind loopback or a Unix socket",
                ));
            }
            if cfg.x_forwarded_for && cfg.trusted_proxies.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "plain HTTP DoH with x_forwarded_for on TCP requires trusted_proxies",
                ));
            }
        }
        #[cfg(unix)]
        if matches!(cfg.bind, DohBind::Unix { .. })
            && !cfg.x_forwarded_for
            && !cfg.trusted_proxies.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "trusted_proxies on a Unix socket is only valid with x_forwarded_for",
            ));
        }
    }
    #[cfg(unix)]
    if matches!(cfg.bind, DohBind::Unix { .. }) && cfg.interface.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "interface is not valid for a Unix socket DoH listener",
        ));
    }
    Ok(())
}

impl DohServer {
    /// Binds and starts accepting. Must be called from within a Tokio runtime.
    pub fn bind<H: QueryHandler>(mut cfg: DohConfig, handler: Arc<H>) -> io::Result<Self> {
        // REQ: DNS-003 (ADR-194) — clients reach the proxy, not this node: an advertised HTTP/3
        // port would point at the proxy's host.
        if cfg.x_forwarded_for || cfg.is_plain() {
            cfg.alt_svc = None;
        }
        validate_doh_config(&cfg)?;
        let (stop, stop_rx) = watch::channel(false);
        let stats = Arc::new(DohStats::default());
        match (&cfg.bind, cfg.tls.as_ref()) {
            (DohBind::Tcp(addr), Some(store)) => {
                let tls = store.server_config(&[b"h2", b"http/1.1"])?;
                let listener = crate::tcp::listen(*addr, cfg.interface.as_deref())?;
                let local_addr = listener.local_addr()?;
                let task = tokio::spawn(accept_tcp_loop(
                    listener,
                    Some(tokio_rustls::TlsAcceptor::from(tls)),
                    Arc::new(cfg),
                    handler,
                    stop_rx,
                    Arc::clone(&stats),
                ));
                Ok(Self {
                    bound: DohBound::Tcp(local_addr),
                    stop,
                    task,
                    stats,
                })
            }
            (DohBind::Tcp(addr), None) => {
                let listener = crate::tcp::listen(*addr, cfg.interface.as_deref())?;
                let local_addr = listener.local_addr()?;
                let task = tokio::spawn(accept_tcp_loop(
                    listener,
                    None,
                    Arc::new(cfg),
                    handler,
                    stop_rx,
                    Arc::clone(&stats),
                ));
                Ok(Self {
                    bound: DohBound::Tcp(local_addr),
                    stop,
                    task,
                    stats,
                })
            }
            #[cfg(unix)]
            (DohBind::Unix { path, mode }, None) => {
                let (listener, guard) = bind_unix(path, *mode)?;
                let bound = DohBound::Unix(path.clone());
                let task = tokio::spawn(accept_unix_loop(
                    listener,
                    guard,
                    Arc::new(cfg),
                    handler,
                    stop_rx,
                    Arc::clone(&stats),
                ));
                Ok(Self {
                    bound,
                    stop,
                    task,
                    stats,
                })
            }
            #[cfg(unix)]
            (DohBind::Unix { .. }, Some(_)) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a unix socket DoH listener cannot use TLS",
            )),
        }
    }

    /// Where this listener is bound (TCP address or Unix socket path).
    pub fn bound(&self) -> &DohBound {
        &self.bound
    }

    /// The TCP socket address, or `None` for a Unix socket listener.
    pub const fn socket_addr(&self) -> Option<SocketAddr> {
        self.bound.socket_addr()
    }

    pub fn stats_handle(&self) -> Arc<DohStats> {
        Arc::clone(&self.stats)
    }

    /// Stops accepting; open connections finish their requests (graceful HTTP shutdown).
    /// For a Unix socket listener, the socket file is removed once accepting stops.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
    }
}

async fn accept_tcp_loop<H: QueryHandler>(
    listener: TcpListener,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    cfg: Arc<DohConfig>,
    handler: Arc<H>,
    mut stop: watch::Receiver<bool>,
    stats: Arc<DohStats>,
) {
    let slots = Arc::new(Semaphore::new(cfg.max_connections));
    let per_address = crate::peer_limit::PeerLimit::new(cfg.max_connections_per_address);
    let mut conns = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = stop.changed() => break,
            r = listener.accept() => r,
        };
        let Ok((stream, peer)) = accepted else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        // REQ: DNS-003 (ADR-194) — behind listed proxies only they connect: any other peer is
        // closed before a byte is read, and takes no slot.
        if cfg.behind_listed_proxies() && !crate::forwarded::listed(&cfg.trusted_proxies, peer.ip())
        {
            stats.unlisted_peer.fetch_add(1, Ordering::Relaxed);
            if stats.unlisted_peer_line.due(crate::log_line::now_ms()) {
                // REQ: DNS-003 (ADR-194) — the reason as the counter labels it.
                warn!(
                    listener = %cfg.bind,
                    %peer,
                    reason = "unlisted_peer",
                    "doh: closed a connection from an address this listener's trusted_proxies doesn't list (counted in wayline_doh_forwarded_refused_total; logged at most once a minute)"
                );
            }
            drop(stream);
            continue;
        }
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        stats.accepted.fetch_add(1, Ordering::Relaxed);
        let _ = stream.set_nodelay(true);
        let (acceptor, cfg, handler, stop, stats) = (
            acceptor.clone(),
            Arc::clone(&cfg),
            Arc::clone(&handler),
            stop.clone(),
            Arc::clone(&stats),
        );
        let per_address = Arc::clone(&per_address);
        conns.spawn(async move {
            serve_tcp_conn(
                stream,
                peer,
                acceptor,
                cfg,
                handler,
                (stop, stats),
                &per_address,
            )
            .await;
            drop(permit);
        });
        while conns.try_join_next().is_some() {}
    }
    while conns.join_next().await.is_some() {}
}

#[cfg(unix)]
async fn accept_unix_loop<H: QueryHandler>(
    listener: tokio::net::UnixListener,
    guard: UnixSocketGuard,
    cfg: Arc<DohConfig>,
    handler: Arc<H>,
    mut stop: watch::Receiver<bool>,
    stats: Arc<DohStats>,
) {
    let slots = Arc::new(Semaphore::new(cfg.max_connections));
    let per_address = crate::peer_limit::PeerLimit::new(cfg.max_connections_per_address);
    let mut conns = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = stop.changed() => break,
            r = listener.accept() => r,
        };
        let Ok((stream, _)) = accepted else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        stats.accepted.fetch_add(1, Ordering::Relaxed);
        let (cfg, handler, stop, stats) = (
            Arc::clone(&cfg),
            Arc::clone(&handler),
            stop.clone(),
            Arc::clone(&stats),
        );
        let per_address = Arc::clone(&per_address);
        conns.spawn(async move {
            serve_unix_conn(stream, cfg, handler, (stop, stats), &per_address).await;
            drop(permit);
        });
        while conns.try_join_next().is_some() {}
    }
    // Close the listening socket and remove its path before draining open connections so a
    // reload or shutdown frees the path immediately.
    drop(listener);
    drop(guard);
    while conns.join_next().await.is_some() {}
}

async fn serve_tcp_conn<H: QueryHandler>(
    mut stream: TcpStream,
    mut peer: SocketAddr,
    acceptor: Option<tokio_rustls::TlsAcceptor>,
    cfg: Arc<DohConfig>,
    handler: Arc<H>,
    (stop, stats): (watch::Receiver<bool>, Arc<DohStats>),
    per_address: &Arc<crate::peer_limit::PeerLimit>,
) {
    if cfg.proxy_protocol {
        let Ok(Ok(source)) = timeout(
            cfg.handshake_timeout,
            crate::proxy::read_source(&mut stream),
        )
        .await
        else {
            stats.proxy_rejected.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match source {
            // REQ: DNS-020 (ADR-194) — behind listed proxies or on a plain listener, the header
            // must name a client: never an unspecified or a loopback address (source port 0 and
            // an empty destination are fine).
            Source::Client(src)
                if !cfg.strict_client_address() || crate::forwarded::is_client(src.ip()) =>
            {
                peer = src;
            }
            // REQ: DNS-020 (ADR-039) — LOCAL, AF_UNSPEC and AF_UNIX keep the socket's address,
            // as before; they are only counted (and logged for loopback). Not on plain or
            // listed-proxy listeners (ADR-194).
            Source::NoAddress(kind) if !cfg.strict_client_address() => {
                if let DohBind::Tcp(addr) = cfg.bind {
                    stats.proxy_no_address.note(kind, peer, addr);
                }
            }
            // REQ: DNS-020 (ADR-194) — strict mode: refused, and counted as a refusal only;
            // `proxy_no_address` counts the connections that keep the socket's address.
            refused => {
                no_client_address(&cfg, &stats, refused_header(refused));
                return;
            }
        }
    }
    // REQ: DNS-003 (review 01 q2) — one client address can't hold every slot; the address is
    // the client's, after the PROXY header (or the proxy's with `x_forwarded_for`).
    let Some(_place) = per_address.acquire(peer.ip()) else {
        stats.rejected_per_address.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if let Some(acceptor) = acceptor {
        let Ok(Ok(tls)) = timeout(cfg.handshake_timeout, acceptor.accept(stream)).await else {
            stats.tls_failed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let (sni_id, h2) = {
            let conn = tls.get_ref().1;
            (
                // REQ: DNS-003 (ADR-194) — behind a proxy that names its clients in
                // `X-Forwarded-For`, the SNI is the proxy's: client IDs come from the path only.
                if cfg.x_forwarded_for {
                    None
                } else {
                    conn.server_name()
                        .and_then(|s| cfg.tls.as_deref().and_then(|t| t.client_id(s)))
                },
                conn.alpn_protocol() == Some(b"h2"),
            )
        };
        let ctx = Arc::new(Ctx {
            handler,
            cfg,
            peer,
            sni_id,
            stats,
            h2,
            closing: Notify::new(),
            watch: Arc::new(Watch::default()),
        });
        serve_http(TokioIo::new(tls), ctx, stop).await;
    } else {
        // REQ: DNS-003 (ADR-194) — plain HTTP/1.1 only; no TLS, no SNI client IDs, no h2c.
        let ctx = Arc::new(Ctx {
            handler,
            cfg,
            peer,
            sni_id: None,
            stats,
            h2: false,
            closing: Notify::new(),
            watch: Arc::new(Watch::default()),
        });
        serve_http(TokioIo::new(stream), ctx, stop).await;
    }
}

#[cfg(unix)]
async fn serve_unix_conn<H: QueryHandler>(
    mut stream: tokio::net::UnixStream,
    cfg: Arc<DohConfig>,
    handler: Arc<H>,
    (stop, stats): (watch::Receiver<bool>, Arc<DohStats>),
    per_address: &Arc<crate::peer_limit::PeerLimit>,
) {
    // Placeholder peer for `x_forwarded_for` over Unix (never reaches the pipeline: `answer_inner`
    // always resolves the client from `X-Forwarded-For` or refuses with 403).
    let mut peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    let _place = if cfg.proxy_protocol {
        let Ok(Ok(source)) = timeout(
            cfg.handshake_timeout,
            crate::proxy::read_source(&mut stream),
        )
        .await
        else {
            stats.proxy_rejected.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match source {
            Source::Client(src) if crate::forwarded::is_client(src.ip()) => {
                peer = src;
            }
            refused => {
                no_client_address(&cfg, &stats, refused_header(refused));
                return;
            }
        }
        let Some(place) = per_address.acquire(peer.ip()) else {
            stats.rejected_per_address.fetch_add(1, Ordering::Relaxed);
            return;
        };
        Some(place)
    } else {
        // Unix socket with `x_forwarded_for`: there is no TCP peer address; `max_connections`
        // bounds total proxy connections.
        None
    };
    // REQ: DNS-003 (ADR-194) — plain HTTP/1.1 only; no TLS, no SNI client IDs, no h2c.
    let ctx = Arc::new(Ctx {
        handler,
        cfg,
        peer,
        sni_id: None,
        stats,
        h2: false,
        closing: Notify::new(),
        watch: Arc::new(Watch::default()),
    });
    serve_http(TokioIo::new(stream), ctx, stop).await;
}

/// Serves one connection's requests, over HTTP/2 or HTTP/1.1, until the client closes it, the
/// listener stops, or the connection's watch ends it.
async fn serve_http<H, I>(io: TokioIo<I>, ctx: Arc<Ctx<H>>, mut stop: watch::Receiver<bool>)
where
    H: QueryHandler,
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let held = Arc::clone(&ctx);
    let cfg = Arc::clone(&ctx.cfg);
    let svc = hyper::service::service_fn(move |req| {
        let ctx = Arc::clone(&ctx);
        async move { Ok::<_, Infallible>(ctx.answer(req).await) }
    });
    // REQ: DNS-003 (ADR-215) — the connection's watch: it ends the connection once an answer has
    // waited past the deadline for room for its next part, or no request has been open on it for
    // the idle limit.
    let ended = held.watch.ended();
    tokio::pin!(ended);
    if held.h2 {
        // REQ: DNS-003 (ADR-212) — every HTTP/2 limit is the listener's own, not a library
        // default.
        let conn = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .timer(hyper_util::rt::TokioTimer::new())
            .keep_alive_interval(Some(H2_KEEP_ALIVE))
            .max_concurrent_streams(H2_MAX_CONCURRENT_STREAMS)
            .max_pending_accept_reset_streams(H2_MAX_PENDING_ACCEPT_RESET_STREAMS)
            .max_local_error_reset_streams(H2_MAX_LOCAL_ERROR_RESET_STREAMS)
            .max_header_list_size(H2_MAX_HEADER_LIST_SIZE)
            .max_frame_size(H2_MAX_FRAME_SIZE)
            .initial_stream_window_size(H2_STREAM_WINDOW)
            .initial_connection_window_size(H2_CONNECTION_WINDOW)
            .max_send_buf_size(H2_MAX_SEND_BUF_SIZE)
            .serve_connection(io, svc);
        tokio::pin!(conn);
        tokio::select! {
            _ = conn.as_mut() => {}
            _ = stop.changed() => {
                conn.as_mut().graceful_shutdown();
                let _ = timeout(LIMITS.grace, conn.as_mut()).await;
            }
            why = ended.as_mut() => {
                held.stats.ended(why);
                // GOAWAY; the other requests get the grace, then the connection is dropped.
                conn.as_mut().graceful_shutdown();
                let _ = timeout(LIMITS.grace, conn.as_mut()).await;
            }
        }
    } else {
        // REQ: DNS-020 (ADR-194) — a plain listener with PROXY v2 serves one request per
        // connection so a proxy's connection pooling can never mix clients.
        let one_request = cfg.is_plain() && cfg.proxy_protocol;
        let conn = hyper::server::conn::http1::Builder::new()
            .keep_alive(!one_request)
            .header_read_timeout(cfg.handshake_timeout)
            .timer(hyper_util::rt::TokioTimer::new())
            .serve_connection(io, svc);
        tokio::pin!(conn);
        tokio::select! {
            _ = conn.as_mut() => {}
            _ = stop.changed() => {
                conn.as_mut().graceful_shutdown();
                let _ = timeout(LIMITS.grace, conn.as_mut()).await;
            }
            why = ended.as_mut() => {
                held.stats.ended(why);
                conn.as_mut().graceful_shutdown();
                let _ = timeout(LIMITS.grace, conn.as_mut()).await;
            }
            // REQ: DNS-003 (ADR-194) — a refused request ends an HTTP/1.1 connection, so nothing
            // more of a stream the proxy and this listener might frame differently is read.
            () = held.closing.notified(), if cfg.x_forwarded_for => {
                conn.as_mut().graceful_shutdown();
                let _ = timeout(LIMITS.grace, conn.as_mut()).await;
            }
        }
    }
}

/// REQ: DNS-003, DNS-020 (ADR-194) — what was refused for want of a client address, for the log
/// line: its kind (a label) and fixed text that names it, never a header's bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Refused {
    kind: &'static str,
    what: &'static str,
}

/// REQ: DNS-020 (ADR-194) — a PROXY header that a listener behind listed proxies refuses.
fn refused_header(source: Source) -> Refused {
    let (kind, what) = match source {
        Source::NoAddress(NoAddress::Local) => {
            ("proxy_local", "a PROXY header with the LOCAL command")
        }
        Source::NoAddress(NoAddress::Unspec) => (
            "proxy_unspec",
            "a PROXY header with the AF_UNSPEC address family",
        ),
        Source::NoAddress(NoAddress::Unix) => (
            "proxy_unix",
            "a PROXY header with the AF_UNIX address family",
        ),
        Source::Client(_) => (
            "proxy_not_a_client",
            "a PROXY header that names an unspecified or loopback source",
        ),
    };
    Refused { kind, what }
}

/// REQ: DNS-003 (ADR-194) — a request whose `X-Forwarded-For` names no usable client, by why.
fn refused_forwarded(why: NoClient) -> Refused {
    let (kind, what) = match why {
        NoClient::Missing => ("xff_missing", "a request without X-Forwarded-For"),
        NoClient::Unusable => (
            "xff_unusable",
            "a request whose X-Forwarded-For entry that counts isn't a bare IP address (it has a port, brackets, a zone, a word, is empty, or isn't text): make the proxy write bare addresses",
        ),
        NoClient::OnlyProxies => (
            "xff_only_proxies",
            "a request whose X-Forwarded-For names only listed proxies",
        ),
        NoClient::TooManyEntries => (
            "xff_too_many_entries",
            "a request whose X-Forwarded-For has more than 16 entries to walk",
        ),
        NoClient::NotAClient => (
            "xff_not_a_client",
            "a request whose X-Forwarded-For client is an unspecified or loopback address",
        ),
    };
    Refused { kind, what }
}

/// REQ: DNS-003, DNS-020 (ADR-194) — counts a connection or request refused for want of a
/// client address, with at most one log line a minute, which names the reason as the counter
/// labels it and the kind of what was refused. The text is fixed: never a header's value, which
/// its sender wrote.
fn no_client_address(cfg: &DohConfig, stats: &DohStats, refused: Refused) {
    stats.no_client_address.fetch_add(1, Ordering::Relaxed);
    if stats.no_client_address_line.due(crate::log_line::now_ms()) {
        warn!(
            listener = %cfg.bind,
            reason = "no_client_address",
            kind = refused.kind,
            "doh: refused {}; a plain_http, trusted_proxies or x_forwarded_for listener never answers without the client's address (counted in wayline_doh_forwarded_refused_total; logged at most once a minute)",
            refused.what
        );
    }
}

/// Per-connection request context.
struct Ctx<H> {
    handler: Arc<H>,
    cfg: Arc<DohConfig>,
    peer: SocketAddr,
    sni_id: Option<ClientId>,
    stats: Arc<DohStats>,
    /// The connection speaks HTTP/2 (ALPN `h2`).
    h2: bool,
    /// REQ: DNS-003 (ADR-194) — set by a refused request on an `x_forwarded_for` listener over
    /// HTTP/1.1: the connection is shut down after the answer, so nothing more of its stream is
    /// read. HTTP/2 frames each request on its own, and its connection stays.
    closing: Notify,
    /// REQ: DNS-003 (ADR-215) — the connection's requests, as its watch sees them.
    watch: Arc<Watch>,
}

/// An answer as built, before it is handed to hyper (as an [`Answer`]).
type Reply = hyper::Response<Bytes>;
type HttpResponse = hyper::Response<Answer>;

fn status(code: StatusCode) -> Reply {
    let mut r = hyper::Response::new(Bytes::new());
    *r.status_mut() = code;
    r
}

impl<H: QueryHandler> Ctx<H> {
    async fn answer(&self, req: Request<Incoming>) -> HttpResponse {
        // REQ: DNS-003 (ADR-215) — the request is open until hyper has taken all of its answer.
        let open = self.watch.open();
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let r = self.answer_inner(req).await;
        if r.status().is_client_error() {
            self.stats.bad_requests.fetch_add(1, Ordering::Relaxed);
        } else if r.status() == StatusCode::OK {
            self.stats.replies.fetch_add(1, Ordering::Relaxed);
        }
        let (parts, body) = r.into_parts();
        hyper::Response::from_parts(parts, Answer::new(body, open))
    }

    async fn answer_inner(&self, req: Request<Incoming>) -> Reply {
        let peer = if self.cfg.x_forwarded_for {
            let Some(peer) = self.forwarded_client(&req) else {
                return self.ending(StatusCode::FORBIDDEN);
            };
            peer
        } else {
            self.peer
        };
        let path_id = match route(&self.cfg.path, req.uri().path()) {
            Ok(id) => id,
            Err(code) => return status(code),
        };
        let msg = match *req.method() {
            Method::GET => match get_message(req.uri().query()) {
                Ok(m) => m,
                Err(code) => return status(code),
            },
            Method::POST => {
                let ct = req
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok());
                if !is_dns_message(ct) {
                    return status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
                }
                // REQ: DNS-003 (ADR-215) — the whole body within the deadline, or 408 for this
                // request only: hyper then resets just its stream, and the connection goes on.
                let body = Limited::new(req.into_body(), MAX_MSG).collect();
                match timeout(LIMITS.deadline, body).await {
                    Ok(Ok(b)) => b.to_bytes().to_vec(),
                    Ok(Err(_)) => return status(StatusCode::PAYLOAD_TOO_LARGE),
                    Err(_) => return status(StatusCode::REQUEST_TIMEOUT),
                }
            }
            _ => {
                let mut r = status(StatusCode::METHOD_NOT_ALLOWED);
                r.headers_mut()
                    .insert(ALLOW, HeaderValue::from_static("GET, POST"));
                return r;
            }
        };
        let meta = RequestMeta {
            peer,
            local: None,
            transport: Transport::Doh,
            client_id: path_id.or(self.sni_id),
        };
        let (answer, max_age) = match resolve(self.handler.as_ref(), &msg, &meta).await {
            Ok(a) => a,
            Err(code) => return status(code),
        };
        let mut r = hyper::Response::new(Bytes::from(answer));
        let h = r.headers_mut();
        h.insert(CONTENT_TYPE, HeaderValue::from_static(DNS_MESSAGE));
        if let Ok(v) = HeaderValue::from_str(&format!("max-age={max_age}")) {
            h.insert(CACHE_CONTROL, v);
        }
        // REQ: DNS-004 (T7.8) — clients may switch to HTTP/3 on the same name.
        if let Some(alt) = self
            .cfg
            .alt_svc
            .as_deref()
            .and_then(|a| HeaderValue::from_str(a).ok())
        {
            h.insert(hyper::header::ALT_SVC, alt);
        }
        r
    }

    /// REQ: DNS-003 (ADR-194) — the client a listed proxy names in `X-Forwarded-For` (as the
    /// peer, with port 0), or `None` (counted and logged) when there is none: the caller answers
    /// 403 without asking the pipeline, and on HTTP/1.1 the connection ends after it. (A
    /// request that states its length both ways never reaches here with both: hyper frames it
    /// by `Transfer-Encoding`, drops `Content-Length`, and closes the connection after the
    /// answer, RFC 9112 §6.3, so nothing behind it on the connection is read.)
    fn forwarded_client(&self, req: &Request<Incoming>) -> Option<SocketAddr> {
        let lines = req
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .map(HeaderValue::as_bytes);
        match crate::forwarded::client(lines, &self.cfg.trusted_proxies) {
            Ok(ip) => Some(SocketAddr::new(ip, 0)),
            Err(why) => {
                no_client_address(&self.cfg, &self.stats, refused_forwarded(why));
                None
            }
        }
    }

    /// A refusal. On HTTP/1.1 the connection closes after it (`Connection: close`, then a
    /// shutdown once the answer is sent), so nothing more of the stream is read. On HTTP/2 each
    /// request is framed on its own, and the connection, which carries the proxy's other
    /// clients, stays.
    fn ending(&self, code: StatusCode) -> Reply {
        let mut r = status(code);
        if !self.h2 {
            self.closing.notify_one();
            r.headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        r
    }
}

/// REQ: DNS-003 (ADR-215) — why a connection's watch ended it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ended {
    /// An answer waited past the deadline for room for its next part.
    Stalled,
    /// No request was open on the connection for the idle limit.
    Idle,
}

impl DohStats {
    /// REQ: DNS-003 (ADR-215) — counts a connection its watch ended, by why.
    fn ended(&self, why: Ended) {
        let counter = match why {
            Ended::Stalled => &self.stalled_closed,
            Ended::Idle => &self.idle_closed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// REQ: DNS-003 (ADR-215) — one connection's requests, as its watch sees them: counters that a
/// request updates as it opens, as its answer waits for room, and as it closes, with no lock,
/// allocation or timer. The watch itself is the connection's one timer ([`Watch::ended`]).
#[derive(Debug)]
struct Watch {
    /// The watch's ticks so far.
    tick: AtomicU64,
    /// Requests open: from their headers until hyper has taken all of their answer.
    open: AtomicUsize,
    /// The tick in which a request last opened or closed.
    last_seen: AtomicU64,
    /// Answers waiting for room for their next part, by the tick they started waiting in,
    /// modulo `SLOTS`.
    waiting: [AtomicUsize; SLOTS],
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            tick: AtomicU64::new(0),
            open: AtomicUsize::new(0),
            last_seen: AtomicU64::new(0),
            waiting: [const { AtomicUsize::new(0) }; SLOTS],
        }
    }
}

impl Watch {
    fn now(&self) -> u64 {
        self.tick.load(Ordering::Relaxed)
    }

    /// The counter of the answers that started waiting in `tick`.
    fn slot(tick: u64) -> usize {
        usize::try_from(tick % SLOT_COUNT).unwrap_or(0)
    }

    /// A request opens; it is open until the returned guard is dropped.
    fn open(self: &Arc<Self>) -> Open {
        self.open.fetch_add(1, Ordering::Relaxed);
        self.last_seen.store(self.now(), Ordering::Relaxed);
        Open(Arc::clone(self))
    }

    /// An answer starts waiting for room; the counter it is in, for [`Watch::done`].
    fn wait(&self) -> usize {
        let slot = Self::slot(self.now());
        self.waiting[slot].fetch_add(1, Ordering::Relaxed);
        slot
    }

    fn done(&self, slot: usize) {
        self.waiting[slot].fetch_sub(1, Ordering::Relaxed);
    }

    /// Looks every tick until an answer has waited the deadline for room for its next part, or
    /// the connection has had no open request for the idle limit (`LIMITS`).
    async fn ended(&self) -> Ended {
        let every = LIMITS.tick;
        let mut every = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            let tick = self.tick.fetch_add(1, Ordering::Relaxed) + 1;
            // Answers in this counter started waiting `DEADLINE_TICKS + 1` ticks ago, so they
            // have waited at least the deadline. Older ones were looked at on earlier ticks, and
            // this counter is the next to be used again.
            if self.waiting[Self::slot(tick + 1)].load(Ordering::Relaxed) > 0 {
                return Ended::Stalled;
            }
            if self.open.load(Ordering::Relaxed) == 0
                && tick.saturating_sub(self.last_seen.load(Ordering::Relaxed)) >= IDLE_TICKS
            {
                return Ended::Idle;
            }
        }
    }
}

/// REQ: DNS-003 (ADR-215) — a request the listener holds, until dropped: with its answer, once
/// hyper has taken all of it, or with the request.
#[derive(Debug)]
struct Open(Arc<Watch>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
        self.0.last_seen.store(self.0.now(), Ordering::Relaxed);
    }
}

/// REQ: DNS-003 (ADR-215) — an answer as hyper sends it, in parts of at most `ANSWER_PART`.
/// While hyper holds it, its request is open. While hyper holds a part it has no room to hand to
/// the connection, the answer waits; hyper asks for each next part once the client has made room
/// for the one before, and that starts the wait again.
#[derive(Debug)]
struct Answer {
    rest: Bytes,
    open: Open,
    /// The counter the request waits in, while the answer isn't all taken.
    waiting: Option<usize>,
}

impl Answer {
    fn new(rest: Bytes, open: Open) -> Self {
        let waiting = (!rest.is_empty()).then(|| open.0.wait());
        Self {
            rest,
            open,
            waiting,
        }
    }
}

impl Body for Answer {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let me = self.get_mut();
        if me.rest.is_empty() {
            return Poll::Ready(None);
        }
        let part = if me.rest.len() > ANSWER_PART {
            me.rest.split_to(ANSWER_PART)
        } else {
            std::mem::take(&mut me.rest)
        };
        // The client made room for the part before: its wait starts again now.
        if let Some(slot) = me.waiting {
            let now = Watch::slot(me.open.0.now());
            if now != slot {
                me.open.0.waiting[now].fetch_add(1, Ordering::Relaxed);
                me.open.0.done(slot);
                me.waiting = Some(now);
            }
        }
        Poll::Ready(Some(Ok(Frame::data(part))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(u64::try_from(self.rest.len()).unwrap_or(u64::MAX))
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if let Some(slot) = self.waiting.take() {
            self.open.0.done(slot);
        }
    }
}

/// REQ: DNS-003, DNS-004 — a DoH request, whatever its HTTP version: `<base>` or
/// `<base>/<client-id>`; anything else is a 404.
pub(crate) fn route(base: &str, path: &str) -> Result<Option<ClientId>, StatusCode> {
    match path.strip_prefix(base) {
        Some("" | "/") => Ok(None),
        Some(rest) => rest
            .strip_prefix('/')
            .and_then(ClientId::new)
            .map(Some)
            .ok_or(StatusCode::NOT_FOUND),
        None => Err(StatusCode::NOT_FOUND),
    }
}

/// The message of a GET (`?dns=` in base64url).
pub(crate) fn get_message(query: Option<&str>) -> Result<Vec<u8>, StatusCode> {
    query
        .and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix("dns=")))
        .and_then(base64url_decode)
        .ok_or(StatusCode::BAD_REQUEST)
}

/// Whether a POST's content type is `application/dns-message`.
pub(crate) fn is_dns_message(content_type: Option<&str>) -> bool {
    content_type.map(|c| c.split(';').next().unwrap_or("").trim()) == Some(DNS_MESSAGE)
}

/// Answers `msg`: the answer and its `max-age` (the smallest TTL), or the status to send.
pub(crate) async fn resolve<H: QueryHandler + ?Sized>(
    handler: &H,
    msg: &[u8],
    meta: &RequestMeta,
) -> Result<(Vec<u8>, u32), StatusCode> {
    if msg.len() < 12 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let outcome = crate::tcp::with_scratch(|out| match handler.handle(msg, meta, out) {
        Response::Ready(len) => Pending::Now(Some(out[..len].to_vec())),
        Response::Deferred(f) => Pending::Later(f),
        Response::Drop | Response::Close => Pending::Now(None),
    });
    let answer = match outcome {
        Pending::Now(a) => a,
        Pending::Later(f) => f.await,
    };
    // Nothing to send (e.g. a rate-limited client): HTTP must still say something.
    let answer = answer.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let max_age = wayline_proto::summarize(&answer)
        .ok()
        .and_then(|s| match (s.min_ttl, s.negative_ttl) {
            (Some(a), Some(n)) => Some(a.min(n)),
            (a, n) => a.or(n),
        })
        .unwrap_or(0);
    Ok((answer, max_age))
}

enum Pending {
    Now(Option<Vec<u8>>),
    Later(crate::handler::Deferred),
}

/// RFC 4648 §5 base64url without padding (padding tolerated); `None` on bad input.
pub fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    if s.len() > (MAX_MSG * 4).div_ceil(3) {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        }))
    };
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.as_bytes().chunks(4) {
        let mut acc = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            acc |= val(*c)? << (18 - 6 * i);
        }
        let bytes = acc.to_be_bytes();
        match chunk.len() {
            4 => out.extend_from_slice(&bytes[1..4]),
            3 => out.extend_from_slice(&bytes[1..3]),
            2 => out.push(bytes[1]),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
#[path = "doh_deadline_tests.rs"]
mod deadline_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_003_base64url() {
        // RFC 8484 §4.1.1's example query for www.example.com A.
        let q = "AAABAAABAAAAAAAAA3d3dwdleGFtcGxlA2NvbQAAAQAB";
        let m = base64url_decode(q).unwrap();
        assert_eq!(&m[..4], &[0, 0, 1, 0]);
        assert_eq!(m.len(), 33);
        assert_eq!(base64url_decode("_-8").unwrap(), [0xFF, 0xEF]);
        assert_eq!(base64url_decode("AQ==").unwrap(), [1]);
        assert!(base64url_decode("A").is_none());
        assert!(
            base64url_decode("AA+/").is_none(),
            "standard alphabet is not base64url"
        );
    }

    /// REQ: DNS-020 (ADR-194) — a header that a listener behind listed proxies refuses is named
    /// by its kind in the log line: a label and fixed text, never the header's bytes.
    #[test]
    fn dns_020_a_refused_header_is_named_by_kind() {
        let loopback: SocketAddr = "127.0.0.1:0".parse().unwrap();
        for (source, word, kind) in [
            (Source::NoAddress(NoAddress::Local), "LOCAL", "proxy_local"),
            (
                Source::NoAddress(NoAddress::Unspec),
                "AF_UNSPEC",
                "proxy_unspec",
            ),
            (Source::NoAddress(NoAddress::Unix), "AF_UNIX", "proxy_unix"),
            (
                Source::Client(loopback),
                "unspecified or loopback source",
                "proxy_not_a_client",
            ),
        ] {
            let r = refused_header(source);
            assert!(r.what.contains(word), "{source:?}: {r:?}");
            assert!(r.what.starts_with("a PROXY header"), "{r:?}");
            assert_eq!(r.kind, kind, "{source:?}");
        }
    }

    /// REQ: DNS-003 (ADR-194) — each reason an `X-Forwarded-For` names no usable client has a
    /// label and a text of its own, so the log line says which one it was. The labels are the
    /// ones `docs/running.md` lists.
    #[test]
    fn dns_003_a_forwarded_refusal_is_named_by_kind() {
        for (why, kind) in [
            (NoClient::Missing, "xff_missing"),
            (NoClient::Unusable, "xff_unusable"),
            (NoClient::OnlyProxies, "xff_only_proxies"),
            (NoClient::TooManyEntries, "xff_too_many_entries"),
            (NoClient::NotAClient, "xff_not_a_client"),
        ] {
            assert_eq!(refused_forwarded(why).kind, kind, "{why:?}");
        }
        let all = [
            NoClient::Missing,
            NoClient::Unusable,
            NoClient::OnlyProxies,
            NoClient::TooManyEntries,
            NoClient::NotAClient,
        ]
        .map(refused_forwarded);
        for (i, r) in all.iter().enumerate() {
            assert!(r.kind.starts_with("xff_"), "{r:?}");
            assert!(r.what.contains("X-Forwarded-For"), "{r:?}");
            for other in &all[i + 1..] {
                assert_ne!(r.kind, other.kind);
                assert_ne!(r.what, other.what);
            }
        }
        assert!(
            refused_forwarded(NoClient::Unusable)
                .what
                .contains("make the proxy write bare addresses")
        );
        assert!(
            refused_forwarded(NoClient::TooManyEntries)
                .what
                .contains(&crate::forwarded::MAX_ENTRIES.to_string()),
            "the text's limit is the walk's"
        );
    }

    /// REQ: DNS-020, DNS-003 (ADR-039, ADR-194) — a DoH listener's four log lines (an unlisted
    /// peer, a refusal for want of a client address, and a kept no-address header at info and at
    /// debug) go through the one limiter, each on a minute of its own: none holds another back.
    #[test]
    fn dns_020_each_listener_line_has_its_own_minute() {
        let s = DohStats::default();
        let names = [
            "unlisted peer",
            "no client address",
            "kept, info",
            "kept, debug",
        ];
        let due = |line: usize, t: u64| match line {
            0 => s.unlisted_peer_line.due(t),
            1 => s.no_client_address_line.due(t),
            2 => s.proxy_no_address.line_due(NoAddress::Unspec, t),
            _ => s.proxy_no_address.line_due(NoAddress::Local, t),
        };
        for (line, what) in names.iter().enumerate() {
            assert!(
                due(line, 1_000),
                "{what}: the first line, whatever the others did"
            );
        }
        for (line, what) in names.iter().enumerate() {
            assert!(
                !due(line, 60_999),
                "{what}: a millisecond short of a minute"
            );
            assert!(
                due(line, 61_000),
                "{what}: a minute later, on its own minute"
            );
        }
        assert!(
            !s.proxy_no_address.line_due(NoAddress::Unix, 61_001),
            "AF_UNIX shares the info line's minute with AF_UNSPEC"
        );
    }
}
