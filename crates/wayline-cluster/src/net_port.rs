//! REQ: CLU-001, CLU-004 — the cluster port's connections (`spec/12` §3). After its TLS handshake
//! a connection is one of two kinds, for the rest of its life (TLS has no way to present a
//! certificate later):
//! - a **member** connection: its client certificate is a cluster certificate that names a node
//!   that wasn't removed from the cluster. It keeps the HTTP/2 limits the port always had.
//! - a connection **without a member certificate**: a node joining, or asking for the CA (neither
//!   has a certificate yet), a removed node, or anything else. It gets HTTP/2 limits sized for a
//!   join, a few seconds, and two requests: a join or a CA request takes one request and well
//!   under a second.
//!
//! Every deadline is on Tokio's monotonic clock, and none of this touches DNS answering.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper::server::conn::http2::Builder;
use hyper::{Request, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::ServerConfig;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, warn};

use super::{
    CONNECT_TIMEOUT, Cluster, FETCH_PARALLEL, H2_MAX_LOCAL_ERROR_RESET_STREAMS,
    H2_MAX_PENDING_ACCEPT_RESET_STREAMS, HEARTBEAT, OncePerMinute, handle, lines_ms, peer_node_id,
    reply,
};

/// The production time limits, in seconds ([`Limits::scaled`] keeps their ratios).
const CLIENT_HELLO_S: u32 = 5;
const TLS_HANDSHAKE_S: u32 = 10;
const FIRST_REQUEST_S: u32 = 5;
const LIFETIME_S: u32 = 10;
const GRACE_S: u32 = 2;
/// Requests a connection without a member certificate may make: a joining node makes one.
const UNAUTHENTICATED_REQUESTS: u32 = 2;

const _: () = assert!(CLIENT_HELLO_S <= TLS_HANDSHAKE_S);
const _: () = assert!(TLS_HANDSHAKE_S as u64 == CONNECT_TIMEOUT.as_secs());
const _: () = assert!(FIRST_REQUEST_S <= LIFETIME_S && GRACE_S < LIFETIME_S);
const _: () = assert!(UNAUTHENTICATED_REQUESTS >= 1);

/// REQ: CLU-001 — the cluster port's limits. Production uses [`Limits::default`]; tests make them
/// shorter with [`Limits::scaled`], which keeps their ratios. They are constants, not keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// A new connection's whole TLS `ClientHello` must have come in within this long of its
    /// accept (5 s).
    pub client_hello: Duration,
    /// A new connection's TLS handshake must be done within this long of its accept (10 s, the
    /// time a node dialing the port gives it too).
    pub tls_handshake: Duration,
    /// A connection without a member certificate must send its first request within this long
    /// of the end of its TLS handshake (5 s).
    pub first_request: Duration,
    /// A connection without a member certificate ends this long after the end of its TLS
    /// handshake, whatever it is doing, a request body still coming in included (10 s).
    pub unauthenticated_lifetime: Duration,
    /// When such a connection ends, a request that has its whole body, and whose answer is
    /// being made, gets this long to finish (2 s); then the connection is closed.
    pub grace: Duration,
    /// Requests such a connection may make (2): when the last comes in, the connection is sent
    /// GOAWAY, and any further request gets `429` without being handled.
    pub unauthenticated_requests: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self::scaled(Duration::from_secs(1))
    }
}

impl Limits {
    /// The production limits with each of their seconds `second` long: with 100 ms, a connection
    /// without a member certificate lives 1 s. Every ratio stays, and so does the request budget.
    pub fn scaled(second: Duration) -> Self {
        Self {
            client_hello: second.saturating_mul(CLIENT_HELLO_S),
            tls_handshake: second.saturating_mul(TLS_HANDSHAKE_S),
            first_request: second.saturating_mul(FIRST_REQUEST_S),
            unauthenticated_lifetime: second.saturating_mul(LIFETIME_S),
            grace: second.saturating_mul(GRACE_S),
            unauthenticated_requests: UNAUTHENTICATED_REQUESTS,
        }
    }
}

// REQ: CLU-001 (ADR-212) — a member connection's HTTP/2 limits: the values the cluster port had
// before its connections had kinds (hyper 1.13's defaults), written out so an update can't move
// them. Both kinds share the two reset limits ([`H2_MAX_PENDING_ACCEPT_RESET_STREAMS`],
// [`H2_MAX_LOCAL_ERROR_RESET_STREAMS`]), the frame size and the keep-alive.
/// Streams a member may have open at once on one connection: a cluster stream uses one, and a
/// blob fetch up to [`FETCH_PARALLEL`] on a connection of its own.
const H2_MEMBER_MAX_STREAMS: u32 = 200;
/// Largest header list a member's request may carry.
const H2_MEMBER_MAX_HEADER_LIST: u32 = 16 * 1024;
/// Request body a member may send on one stream before the listener reads it.
const H2_MEMBER_STREAM_WINDOW: u32 = 1024 * 1024;
/// Request body a member may send on the whole connection before the listener reads it.
const H2_MEMBER_CONNECTION_WINDOW: u32 = 1024 * 1024;
/// Answer bytes held for one stream of a member that reads slowly.
const H2_MEMBER_SEND_BUF: usize = 400 * 1024;

// REQ: CLU-001 — the HTTP/2 limits of a connection without a member certificate: what a join or
// a CA request needs.
/// Streams open at once: a joining node sends one request per connection.
const H2_UNAUTHENTICATED_MAX_STREAMS: u32 = 2;
/// Largest header list: such a request carries four pseudo-headers (about 100 bytes).
const H2_UNAUTHENTICATED_MAX_HEADER_LIST: u32 = 4 * 1024;
/// Request body on one stream before the listener reads it: a whole join (at most 64 KiB).
const H2_UNAUTHENTICATED_STREAM_WINDOW: u32 = 64 * 1024;
/// Request body on the whole connection before the listener reads it: its two streams'.
const H2_UNAUTHENTICATED_CONNECTION_WINDOW: u32 = 128 * 1024;
/// Answer bytes held for one stream: a join's answer is under 8 KiB, the CA's about 2 KiB.
const H2_UNAUTHENTICATED_SEND_BUF: usize = 64 * 1024;

/// Largest frame either kind accepts: the protocol's minimum.
const H2_MAX_FRAME: u32 = 16 * 1024;
/// A peer that doesn't answer a keep-alive PING within this long is closed (hyper's default,
/// pinned). The PING goes out after [`HEARTBEAT`] × 2 without a frame.
const H2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(20);

const _: () = assert!(H2_MEMBER_MAX_STREAMS as usize >= 2 * FETCH_PARALLEL);
const _: () = assert!(
    H2_UNAUTHENTICATED_CONNECTION_WINDOW
        >= H2_UNAUTHENTICATED_MAX_STREAMS * H2_UNAUTHENTICATED_STREAM_WINDOW
);

/// The HTTP/2 settings both kinds share.
fn h2_common() -> Builder<TokioExecutor> {
    let mut b = Builder::new(TokioExecutor::new());
    b.timer(TokioTimer::new())
        .keep_alive_interval(Some(HEARTBEAT * 2))
        .keep_alive_timeout(H2_KEEP_ALIVE_TIMEOUT)
        .adaptive_window(false)
        .max_frame_size(H2_MAX_FRAME)
        .max_pending_accept_reset_streams(H2_MAX_PENDING_ACCEPT_RESET_STREAMS)
        .max_local_error_reset_streams(H2_MAX_LOCAL_ERROR_RESET_STREAMS);
    b
}

/// REQ: CLU-001 (ADR-212) — a member connection's HTTP/2: the values it always had.
fn member_h2() -> Builder<TokioExecutor> {
    let mut b = h2_common();
    b.max_concurrent_streams(H2_MEMBER_MAX_STREAMS)
        .max_header_list_size(H2_MEMBER_MAX_HEADER_LIST)
        .initial_stream_window_size(H2_MEMBER_STREAM_WINDOW)
        .initial_connection_window_size(H2_MEMBER_CONNECTION_WINDOW)
        .max_send_buf_size(H2_MEMBER_SEND_BUF);
    b
}

/// REQ: CLU-001 — the HTTP/2 of a connection without a member certificate.
fn unauthenticated_h2() -> Builder<TokioExecutor> {
    let mut b = h2_common();
    b.max_concurrent_streams(H2_UNAUTHENTICATED_MAX_STREAMS)
        .max_header_list_size(H2_UNAUTHENTICATED_MAX_HEADER_LIST)
        .initial_stream_window_size(H2_UNAUTHENTICATED_STREAM_WINDOW)
        .initial_connection_window_size(H2_UNAUTHENTICATED_CONNECTION_WINDOW)
        .max_send_buf_size(H2_UNAUTHENTICATED_SEND_BUF);
    b
}

/// REQ: CLU-001, OBS-005 — why the cluster port ended a connection, as
/// `wayline_cluster_port_ended_total` labels it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortEnd {
    /// Its TLS handshake didn't finish in time: no whole `ClientHello` within 5 s of its accept,
    /// or no finished handshake within 10 s.
    Handshake,
    /// A connection without a member certificate reached a time limit: no request within 5 s of
    /// its TLS handshake, or 10 s since it.
    UnauthenticatedLifetime,
    /// A connection without a member certificate made its two requests.
    RequestBudget,
    /// A connection without a member certificate was closed to make room for a newer one.
    UnauthenticatedLimit,
}

impl PortEnd {
    /// Every reason, in the order [`Cluster::port_ended`] gives them.
    pub const ALL: [Self; 4] = [
        Self::Handshake,
        Self::UnauthenticatedLifetime,
        Self::RequestBudget,
        Self::UnauthenticatedLimit,
    ];

    /// The `reason` label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Handshake => "handshake",
            Self::UnauthenticatedLifetime => "unauthenticated_lifetime",
            Self::RequestBudget => "request_budget",
            Self::UnauthenticatedLimit => "unauthenticated_limit",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Handshake => 0,
            Self::UnauthenticatedLifetime => 1,
            Self::RequestBudget => 2,
            Self::UnauthenticatedLimit => 3,
        }
    }
}

/// REQ: CLU-001, OBS-005 — what a connection on the cluster port is now, as
/// `wayline_cluster_port_connections` labels it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortKind {
    /// Its TLS handshake isn't done yet.
    Handshake,
    /// Without a member certificate.
    Unauthenticated,
    /// A member's.
    Member,
}

impl PortKind {
    /// Every kind, in the order [`Cluster::port_connections`] gives them.
    pub const ALL: [Self; 3] = [Self::Handshake, Self::Unauthenticated, Self::Member];

    /// The `kind` label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Handshake => "handshake",
            Self::Unauthenticated => "unauthenticated",
            Self::Member => "member",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Handshake => 0,
            Self::Unauthenticated => 1,
            Self::Member => 2,
        }
    }
}

/// REQ: CLU-001, OBS-005 — the cluster port's connections: open now by kind, ended by reason, and
/// each reason's log line (written for the first, then at most once a minute, with the number
/// since the last). Atomics only.
#[derive(Debug, Default)]
pub(super) struct PortStats {
    ended: [AtomicU64; 4],
    /// Ended since the reason's last line.
    unlogged: [AtomicU64; 4],
    lines: [OncePerMinute; 4],
    open: [AtomicU64; 3],
}

impl PortStats {
    /// Counts a connection ended for `why` at `now_ms` (the lines' clock). `Some(n)` when the
    /// reason's line is due: `n` connections ended for it since the last line, this one included.
    fn record(&self, why: PortEnd, now_ms: u64) -> Option<u64> {
        let i = why.index();
        self.ended[i].fetch_add(1, Ordering::Relaxed);
        self.unlogged[i].fetch_add(1, Ordering::Relaxed);
        self.lines[i]
            .due(now_ms)
            .then(|| self.unlogged[i].swap(0, Ordering::Relaxed))
    }

    /// Counts a connection of `kind` as open while the guard lives.
    fn open(&self, kind: PortKind) -> Open<'_> {
        self.open[kind.index()].fetch_add(1, Ordering::Relaxed);
        Open { stats: self, kind }
    }
}

/// A connection counted in `wayline_cluster_port_connections` while this lives.
#[derive(Debug)]
struct Open<'a> {
    stats: &'a PortStats,
    kind: PortKind,
}

impl Drop for Open<'_> {
    fn drop(&mut self) {
        self.stats.open[self.kind.index()].fetch_sub(1, Ordering::Relaxed);
    }
}

impl Cluster {
    /// REQ: CLU-001, OBS-005 — the connections open on the cluster port now, by kind (`(label,
    /// count)`, every kind), for `wayline_cluster_port_connections`.
    pub fn port_connections(&self) -> [(&'static str, u64); 3] {
        PortKind::ALL.map(|k| (k.label(), self.port.open[k.index()].load(Ordering::Relaxed)))
    }

    /// REQ: CLU-001, OBS-005 — the connections the cluster port ended since this node started, by
    /// reason (`(label, count)`, every reason), for `wayline_cluster_port_ended_total`.
    pub fn port_ended(&self) -> [(&'static str, u64); 4] {
        PortEnd::ALL.map(|r| {
            (
                r.label(),
                self.port.ended[r.index()].load(Ordering::Relaxed),
            )
        })
    }

    /// Counts a connection the port ended for `why` and logs it: the first, then at most one line
    /// a minute for each reason, with how many since the last.
    fn port_end(&self, why: PortEnd, limits: &Limits) {
        let Some(n) = self.port.record(why, lines_ms()) else {
            return;
        };
        let reason = why.label();
        let (hello, tls, first, life, budget) = (
            limits.client_hello.as_secs_f32(),
            limits.tls_handshake.as_secs_f32(),
            limits.first_request.as_secs_f32(),
            limits.unauthenticated_lifetime.as_secs_f32(),
            limits.unauthenticated_requests,
        );
        match why {
            PortEnd::Handshake => warn!(
                reason,
                ended = n,
                "cluster port: closed {n} connection(s) whose TLS handshake didn't finish in time ({hello} s to the ClientHello, {tls} s in all), since the last such line (counted in wayline_cluster_port_ended_total; logged at most once a minute)"
            ),
            PortEnd::UnauthenticatedLifetime => warn!(
                reason,
                ended = n,
                "cluster port: ended {n} connection(s) without a member certificate at their time limit ({first} s to the first request, {life} s in all), since the last such line (counted in wayline_cluster_port_ended_total; logged at most once a minute)"
            ),
            PortEnd::RequestBudget => warn!(
                reason,
                ended = n,
                "cluster port: ended {n} connection(s) without a member certificate after their {budget} requests, since the last such line (counted in wayline_cluster_port_ended_total; logged at most once a minute)"
            ),
            PortEnd::UnauthenticatedLimit => warn!(
                reason,
                ended = n,
                "cluster port: closed {n} connection(s) without a member certificate to make room for newer ones, since the last such line (counted in wayline_cluster_port_ended_total; logged at most once a minute)"
            ),
        }
    }
}

/// What a connection without a member certificate and its requests share.
#[derive(Debug, Default)]
struct Requests {
    /// Requests that came in, over the budget or not.
    came: AtomicU32,
    /// Requests that have their whole body and whose answer is still being made.
    working: AtomicU32,
    /// Notified when the budget's last request comes in.
    used_up: Notify,
}

/// A request's body is still coming in.
const READING: u8 = 0;
/// A request has its whole body (it counts in [`Requests::working`]).
const WORKING: u8 = 1;
/// A request's handler returned.
const DONE: u8 = 2;

/// One request's progress, shared by its body and its handler: [`READING`], [`WORKING`],
/// [`DONE`].
#[derive(Debug)]
struct RequestMark {
    conn: Arc<Requests>,
    state: AtomicU8,
}

impl RequestMark {
    fn new(conn: &Arc<Requests>) -> Arc<Self> {
        Arc::new(Self {
            conn: Arc::clone(conn),
            state: AtomicU8::new(READING),
        })
    }

    /// The request's whole body has come in. Counted first and taken back if the handler had
    /// already returned, so a race with [`Handling`] never takes the count below zero.
    fn whole_body(&self) {
        self.conn.working.fetch_add(1, Ordering::AcqRel);
        if self
            .state
            .compare_exchange(READING, WORKING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.conn.working.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Held while a request's handler runs: inside the handler, since hyper runs each request in a
/// task of its own that can outlive the connection. Its end takes the request out of
/// [`Requests::working`].
#[derive(Debug)]
struct Handling(Arc<RequestMark>);

impl Drop for Handling {
    fn drop(&mut self) {
        if self.0.state.swap(DONE, Ordering::AcqRel) == WORKING {
            self.0.conn.working.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// REQ: CLU-001 — a request body on a connection without a member certificate: tells the
/// connection when the whole body has come in.
#[derive(Debug)]
struct TrackedBody {
    inner: Incoming,
    mark: Arc<RequestMark>,
}

impl TrackedBody {
    fn new(inner: Incoming, mark: Arc<RequestMark>) -> Self {
        if inner.is_end_stream() {
            mark.whole_body();
        }
        Self { inner, mark }
    }
}

impl Body for TrackedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        let whole = match &polled {
            Poll::Ready(None) => true,
            Poll::Ready(Some(Ok(_))) => self.inner.is_end_stream(),
            _ => false,
        };
        if whole {
            self.mark.whole_body();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// A connection after its TLS handshake, as hyper reads it.
type Io = TokioIo<tokio_rustls::server::TlsStream<TcpStream>>;

/// REQ: CLU-001, CLU-004 — one connection on the cluster port, from its accept: its TLS handshake
/// within the limits, then its kind, then its HTTP/2.
pub(super) async fn connection(
    cluster: &Arc<Cluster>,
    sock: TcpStream,
    remote: SocketAddr,
    tls: Arc<ServerConfig>,
    limits: &Limits,
) {
    let accepted = Instant::now();
    let handshake = cluster.port.open(PortKind::Handshake);
    // REQ: CLU-001 — the `ClientHello` first, on its own deadline, then the rest of the handshake
    // with the same TLS settings as before.
    let hello = tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), sock);
    let start = match tokio::time::timeout_at(accepted + limits.client_hello, hello).await {
        Ok(Ok(start)) => start,
        Ok(Err(e)) => {
            debug!(%remote, "cluster TLS handshake failed: {e}");
            return;
        }
        Err(_) => {
            cluster.port_end(PortEnd::Handshake, limits);
            return;
        }
    };
    let rest = start.into_stream(tls);
    let stream = match tokio::time::timeout_at(accepted + limits.tls_handshake, rest).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            debug!(%remote, "cluster TLS handshake failed: {e}");
            return;
        }
        Err(_) => {
            cluster.port_end(PortEnd::Handshake, limits);
            return;
        }
    };
    let tls_end = Instant::now();
    drop(handshake);
    let peer = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(peer_node_id);
    // REQ: CLU-001 (ADR-155) — a member: a verified cluster certificate (one that doesn't verify
    // fails the handshake) naming a node that wasn't removed. A removed node's connection is one
    // without a member certificate; it is still told why its stream is refused.
    let member = peer.as_deref().is_some_and(|id| !cluster.is_removed(id));
    let io = TokioIo::new(stream);
    if member {
        let _open = cluster.port.open(PortKind::Member);
        let c = Arc::clone(cluster);
        let svc = hyper::service::service_fn(move |req| {
            let (cluster, peer) = (Arc::clone(&c), peer.clone());
            async move { Ok::<_, Infallible>(handle(cluster, peer, req).await) }
        });
        let _ = member_h2().serve_connection(io, svc).await;
    } else {
        let _open = cluster.port.open(PortKind::Unauthenticated);
        if let Some(why) = unauthenticated(cluster, io, peer, limits, tls_end).await {
            cluster.port_end(why, limits);
        }
    }
}

/// REQ: CLU-001 — serves a connection without a member certificate whose TLS handshake ended at
/// `tls_end`, within its limits: its first request within [`Limits::first_request`], GOAWAY when
/// its last allowed request comes in, and its end at [`Limits::unauthenticated_lifetime`]
/// (GOAWAY; a request that has its whole body gets [`Limits::grace`]; then the connection is
/// closed, whether the client went away or not). Why the port ended it, if it did.
async fn unauthenticated(
    cluster: &Arc<Cluster>,
    io: Io,
    peer: Option<String>,
    limits: &Limits,
    tls_end: Instant,
) -> Option<PortEnd> {
    let reqs = Arc::new(Requests::default());
    let (c, r, budget) = (
        Arc::clone(cluster),
        Arc::clone(&reqs),
        limits.unauthenticated_requests,
    );
    let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
        // hyper calls this as it takes the request up, in the connection's task.
        let n = r.came.fetch_add(1, Ordering::AcqRel).saturating_add(1);
        if n == budget {
            r.used_up.notify_one();
        }
        let mark = (n <= budget).then(|| RequestMark::new(&r));
        let (cluster, peer) = (Arc::clone(&c), peer.clone());
        async move {
            let Some(mark) = mark else {
                return Ok::<_, Infallible>(reply(
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("this connection made its {budget} requests; open a new one"),
                ));
            };
            let handling = Handling(Arc::clone(&mark));
            let answer = handle(cluster, peer, req.map(|b| TrackedBody::new(b, mark))).await;
            drop(handling);
            Ok(answer)
        }
    });
    let conn = unauthenticated_h2().serve_connection(io, svc);
    let mut conn = std::pin::pin!(conn);
    let first_request = tokio::time::sleep_until(tls_end + limits.first_request);
    let mut first_request = std::pin::pin!(first_request);
    let lifetime = tokio::time::sleep_until(tls_end + limits.unauthenticated_lifetime);
    let mut lifetime = std::pin::pin!(lifetime);
    let (mut ended, mut waiting_first) = (None, true);
    loop {
        tokio::select! {
            _ = conn.as_mut() => return ended,
            () = reqs.used_up.notified(), if ended.is_none() => {
                conn.as_mut().graceful_shutdown();
                ended = Some(PortEnd::RequestBudget);
            }
            () = &mut first_request, if waiting_first => {
                waiting_first = false;
                if reqs.came.load(Ordering::Acquire) == 0 {
                    return Some(PortEnd::UnauthenticatedLifetime);
                }
            }
            () = &mut lifetime => break,
        }
    }
    conn.as_mut().graceful_shutdown();
    if reqs.working.load(Ordering::Acquire) > 0 {
        let _ = tokio::time::timeout(limits.grace, conn.as_mut()).await;
    } else {
        // One more turn, so the GOAWAY goes out before the connection is closed.
        std::future::poll_fn(|cx| {
            let _ = conn.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
    }
    Some(ended.unwrap_or(PortEnd::UnauthenticatedLifetime))
}

#[cfg(test)]
#[path = "net_port_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "net_port_unit_tests.rs"]
mod unit_tests;
