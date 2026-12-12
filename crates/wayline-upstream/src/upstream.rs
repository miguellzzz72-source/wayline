//! One upstream server: how to talk to it, and how healthy it is.
//!
//! REQ: UPS-001 (UDP, TCP, DoT, DoH/h2), UPS-006 (health per upstream), UPS-008 (pooled,
//! pipelined connections), UPS-009 (bootstrap for hostnames), `spec/04` §7 (loop detection).

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::net::{TcpStream, UdpSocket};
use wayline_proto::{
    EdnsOut, FlagBit, HEADER_LEN, NameBuf, build_query, header, opt, rcode, read_name, summarize,
};

use crate::bootstrap::Bootstrap;
use crate::conn::{BoxIo, ConnStats, Connector, Pool, counted};
use crate::doh::Doh;
use crate::doh3::Doh3;
use crate::doq::Doq;
use crate::endpoint::{Endpoint, Host, Protocol};
use crate::health::{Finished, Health, OpenCause, Opened, Outcome};
use crate::tls::{TlsOptions, client_config, server_name};

/// The question being forwarded, detached from the client's packet so it can move into
/// async tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Question {
    pub name: NameBuf,
    pub qtype: u16,
    pub qclass: u16,
    /// Ask upstream for DNSSEC records (client DO=1).
    pub dnssec_ok: bool,
    /// Client set CD (checking disabled).
    pub checking_disabled: bool,
    /// REQ: DNS-015 (T9.9) — the client's subnet, packed by [`client_subnet`] (0 = none), for
    /// upstreams with `ecs = "client"`.
    pub client_subnet: u64,
}

impl Question {
    pub fn from_query(q: &wayline_proto::Query<'_>) -> Self {
        Self {
            name: q.qname,
            qtype: q.qtype,
            qclass: q.qclass,
            dnssec_ok: q.edns.is_some_and(|e| e.dnssec_ok),
            checking_disabled: q.header.flags.cd(),
            client_subnet: 0,
        }
    }
}

/// REQ: DNS-015 (T9.9) — RFC 7871 §11.1's privacy defaults for a client's own subnet.
const ECS_V4_PREFIX: u8 = 24;
const ECS_V6_PREFIX: u8 = 56;

/// REQ: DNS-015 (T9.9) — a client's subnet (/24 or /56) packed into a `u64` for the cache key:
/// family in the top 2 bits, then the address bits. 0 for an address that isn't public
/// (private, loopback, link-local, CGNAT, ULA…): announcing it would tell a CDN nothing and
/// leak the network's layout.
pub fn client_subnet(ip: std::net::IpAddr) -> u64 {
    let ip = match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 @ std::net::IpAddr::V4(_) => v4,
    };
    match ip {
        std::net::IpAddr::V4(a) => {
            let o = a.octets();
            let cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
            if a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || cgnat
                || o[0] == 0
            {
                return 0;
            }
            (1u64 << 62) | u64::from(u32::from(a) >> (32 - ECS_V4_PREFIX))
        }
        std::net::IpAddr::V6(a) => {
            let s = a.segments();
            let ula = (s[0] & 0xfe00) == 0xfc00;
            let link_local = (s[0] & 0xffc0) == 0xfe80;
            if a.is_loopback() || a.is_unspecified() || a.is_multicast() || ula || link_local {
                return 0;
            }
            let bits = u64::try_from(u128::from(a) >> (128 - ECS_V6_PREFIX)).unwrap_or(0);
            (2u64 << 62) | bits
        }
    }
}

/// REQ: DNS-015 (T9.9) — the ECS option for a packed [`client_subnet`], if any.
pub(crate) fn ecs_for_client(packed: u64) -> Option<Vec<u8>> {
    let bits = packed & ((1u64 << 62) - 1);
    match packed >> 62 {
        1 => {
            let a = u32::try_from(bits << (32 - ECS_V4_PREFIX)).ok()?;
            Some(ecs_option(
                std::net::Ipv4Addr::from(a).into(),
                ECS_V4_PREFIX,
            ))
        }
        2 => {
            let a = u128::from(bits) << (128 - ECS_V6_PREFIX);
            Some(ecs_option(
                std::net::Ipv6Addr::from(a).into(),
                ECS_V6_PREFIX,
            ))
        }
        _ => None,
    }
}

/// Why an attempt failed.
#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    #[error("timed out")]
    Timeout,
    #[error("network error: {0}")]
    Io(#[from] io::Error),
    #[error("malformed or mismatched response")]
    BadResponse,
    #[error("could not resolve the upstream's hostname")]
    Unresolved,
    /// REQ: UPS-006, DNS-012 (ADR-265) — a recursive lookup that failed after at least one
    /// server had replied (a lame delegation, the zone's own servers not replying, a loop, the
    /// lookup's deadline). To the group a failure like any other; to the member's health an
    /// answer, as a forwarder's SERVFAIL is ([`Outcome::ServFail`]), not the upstream being down.
    #[error("the lookup failed after servers replied")]
    Lame,
}

/// Our advertised EDNS payload toward upstreams (DNS Flag Day 2020).
const UPSTREAM_EDNS_PAYLOAD: u16 = 1232;

static NODE_TAG: OnceLock<[u8; 8]> = OnceLock::new();

/// REQ: OBS-007 (T9.19) — one exchange with an upstream, as an observer sees it (dnstap's
/// `FORWARDER_QUERY` and `FORWARDER_RESPONSE`).
#[derive(Debug)]
pub struct Exchange<'a> {
    pub protocol: Protocol,
    /// The upstream's address, when it has one (not for plugins).
    pub addr: Option<SocketAddr>,
    /// The query exactly as sent.
    pub query: &'a [u8],
    /// The response, if one came.
    pub response: Option<&'a [u8]>,
    pub sent: std::time::SystemTime,
}

/// What observes exchanges.
pub type ExchangeObserver = Box<dyn Fn(&Exchange<'_>) + Send + Sync>;

static OBSERVER: OnceLock<ExchangeObserver> = OnceLock::new();

/// REQ: OBS-007 (T9.19) — sets the exchange observer (once, at startup). Without one, an
/// exchange pays a single `OnceLock` load.
pub fn set_exchange_observer(f: ExchangeObserver) {
    let _ = OBSERVER.set(f);
}

/// Sets this node's loop-detection tag (once, at startup). Outbound queries carry it in EDNS
/// option 65429; a client query arriving with our own tag means we are forwarding to ourselves.
pub fn set_node_tag(tag: u64) {
    let _ = NODE_TAG.set(tag.to_be_bytes());
}

/// True if `q` carries this node's loop tag (`spec/04` §7).
pub fn is_own_loop_tag(q: &wayline_proto::Query<'_>) -> bool {
    match (NODE_TAG.get(), q.edns.and_then(|e| e.loop_tag())) {
        (Some(ours), Some(theirs)) => ours.as_slice() == theirs,
        _ => false,
    }
}

/// Builds the outbound query: fresh ID, RD=1, AD=1, our own OPT (client EDNS options such as
/// ECS, cookies, and MAC are never forwarded) with the loop tag, CD copied from the client.
pub fn encode_query(q: &Question, id: u16, out: &mut [u8]) -> Option<usize> {
    encode_query_with(q, id, out, &[], true)
}

/// [`encode_query`] with `extra` EDNS options (already encoded) after the loop tag; `tag`
/// false leaves the loop tag out (a self-probe, T11.3; an upstream with `loop_tag = false` and
/// its own bootstrap servers, ADR-192).
pub(crate) fn encode_query_with(
    q: &Question,
    id: u16,
    out: &mut [u8],
    extra: &[u8],
    tag: bool,
) -> Option<usize> {
    let edns = EdnsOut {
        udp_payload: UPSTREAM_EDNS_PAYLOAD,
        dnssec_ok: q.dnssec_ok,
        ede: None,
    };
    let mut len = build_query(out, id, &q.name, q.qtype, q.qclass, true, Some(edns)).ok()?;
    // REQ: DNS-011 (ADR-222) — every query asks for the AD bit (RFC 6840 §5.7): a validating
    // upstream sets it only when the query has DO or AD (§5.8), and the cache hands it on only
    // to clients that set one of them.
    let mut f = header::flags(out).with(FlagBit::Ad, true);
    if q.checking_disabled {
        f = f.with(FlagBit::Cd, true);
    }
    header::set_flags(out, f);
    // The OPT record is last with RDLENGTH 0 in its final two bytes: append the options.
    let rdlen_at = len - 2;
    let mut rdlen = 0u16;
    if let Some(tag) = NODE_TAG.get().filter(|_| tag) {
        let dst = out.get_mut(len..len + 12)?;
        dst[..2].copy_from_slice(&opt::WAYLINE_LOOP.to_be_bytes());
        dst[2..4].copy_from_slice(&8u16.to_be_bytes());
        dst[4..].copy_from_slice(tag);
        len += 12;
        rdlen += 12;
    }
    if !extra.is_empty() {
        out.get_mut(len..len + extra.len())?.copy_from_slice(extra);
        len += extra.len();
        rdlen += u16::try_from(extra.len()).ok()?;
    }
    out[rdlen_at..rdlen_at + 2].copy_from_slice(&rdlen.to_be_bytes());
    Some(len)
}

/// REQ: DNS-015 (T7.23) — the EDNS Client Subnet option (RFC 7871 §6) announcing `subnet`
/// instead of the client: family, source prefix, scope 0, and the address cut to the prefix.
pub(crate) fn ecs_option(addr: std::net::IpAddr, prefix: u8) -> Vec<u8> {
    let (family, bytes, max): (u16, Vec<u8>, u8) = match addr {
        std::net::IpAddr::V4(a) => (1, a.octets().to_vec(), 32),
        std::net::IpAddr::V6(a) => (2, a.octets().to_vec(), 128),
    };
    let prefix = prefix.min(max);
    let n = usize::from(prefix.div_ceil(8));
    let mut a = bytes[..n].to_vec();
    if prefix % 8 != 0
        && let Some(last) = a.last_mut()
    {
        *last &= 0xff << (8 - prefix % 8);
    }
    let mut o = Vec::with_capacity(8 + n);
    o.extend_from_slice(&opt::ECS.to_be_bytes());
    o.extend_from_slice(&u16::try_from(4 + n).unwrap_or(0).to_be_bytes());
    o.extend_from_slice(&family.to_be_bytes());
    o.push(prefix);
    o.push(0);
    o.extend(a);
    o
}

/// Accepts a response only if it answers exactly our query: same ID, QR=1, QUERY opcode,
/// one question equal to ours (case-insensitively). Defends against spoofed or stray packets.
pub fn matches_query(resp: &[u8], query: &[u8], id: u16) -> bool {
    let (Some(rh), Some(qh)) = (
        wayline_proto::Header::parse(resp),
        wayline_proto::Header::parse(query),
    ) else {
        return false;
    };
    if rh.id != id || !rh.flags.qr() || rh.flags.opcode() != 0 || rh.qdcount != 1 || qh.qdcount != 1
    {
        return false;
    }
    let mut a = NameBuf::default();
    let mut b = NameBuf::default();
    let (Ok(ra), Ok(qb)) = (
        read_name(resp, HEADER_LEN, &mut a),
        read_name(query, HEADER_LEN, &mut b),
    ) else {
        return false;
    };
    a == b && resp.get(ra..ra + 4).is_some() && resp.get(ra..ra + 4) == query.get(qb..qb + 4)
}

/// Per-upstream settings (from `[[upstream]]`).
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // independent settings, each from its own config key
pub struct UpstreamOptions {
    pub timeout: Duration,
    pub weight: u32,
    pub pool_size: usize,
    pub idle_timeout: Duration,
    pub tls_server_name: Option<String>,
    pub tls_insecure_skip_verify: bool,
    pub headers: Vec<(String, String)>,
    /// Resolver for hostname URLs.
    pub bootstrap: Option<Arc<Bootstrap>>,
    /// REQ: DNS-012 — `recursive://` settings.
    pub recursive: wayline_recursor::Settings,
    /// REQ: UPS-010 — connect through this proxy (TCP-based protocols).
    pub proxy: Option<Arc<crate::proxy::Proxy>>,
    /// REQ: DNS-015 (T7.23) — an ECS option sent instead of the client's subnet.
    pub ecs: Option<Vec<u8>>,
    /// REQ: DNS-015 (T9.9) — `ecs = "client"`: send each client's own subnet.
    pub ecs_client: bool,
    /// REQ: UPS-003 (T7.24) — a DNSCrypt stamp's provider key and name.
    pub dnscrypt: Option<([u8; 32], String)>,
    /// REQ: UPS-003 (T9.9) — the anonymized DNSCrypt relay to go through.
    pub dnscrypt_relay: Option<SocketAddr>,
    /// REQ: UPS-011 — this upstream's CA, client certificate, and pins.
    pub tls: crate::tls::UpstreamTls,
    /// REQ: UPS-011 — `exec://`: the program's arguments, and the directory for its socket.
    pub plugin_args: Vec<String>,
    pub plugin_dir: Option<std::path::PathBuf>,
    /// REQ: UPS-011 (T9.9) — DoH over GET (`?dns=`) instead of POST.
    pub doh_get: bool,
    /// REQ: OBS-020 (T11.3) — Wayline asking its own listener (a synthetic probe): the
    /// query carries no loop tag (the listener would drop it as a forwarding loop, `spec/04`
    /// §7) and isn't copied to the exchange observer (dnstap's forwarder messages).
    pub self_probe: bool,
    /// REQ: UPS-009 (ADR-192) — `[[upstream]] loop_tag`: queries carry the loop-detection option
    /// (on by default; never for a self-probe). `false` leaves it out, for a resolver that drops
    /// queries carrying an EDNS option it doesn't know.
    pub loop_tag: bool,
}

impl Default for UpstreamOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(400),
            weight: 1,
            pool_size: 4,
            idle_timeout: Duration::from_secs(30),
            tls_server_name: None,
            tls_insecure_skip_verify: false,
            headers: Vec::new(),
            bootstrap: None,
            recursive: wayline_recursor::Settings::default(),
            proxy: None,
            ecs: None,
            ecs_client: false,
            dnscrypt: None,
            dnscrypt_relay: None,
            plugin_args: Vec::new(),
            plugin_dir: None,
            tls: crate::tls::UpstreamTls::default(),
            doh_get: false,
            self_probe: false,
            loop_tag: true,
        }
    }
}

/// Where to connect: a fixed address, or a hostname resolved through bootstrap.
#[derive(Debug)]
struct Target {
    host: Host,
    port: u16,
    bootstrap: Option<Arc<Bootstrap>>,
}

impl Target {
    async fn addr(&self) -> Result<SocketAddr, ExchangeError> {
        match &self.host {
            Host::Ip(ip) => Ok(SocketAddr::new(*ip, self.port)),
            Host::Name(name) => {
                let bs = self.bootstrap.as_ref().ok_or(ExchangeError::Unresolved)?;
                let ips = bs.resolve(name).await?;
                ips.first()
                    .map(|ip| SocketAddr::new(*ip, self.port))
                    .ok_or(ExchangeError::Unresolved)
            }
        }
    }
}

enum Transport {
    /// UDP, with a TCP pool for truncated answers, and (T9.9) through a SOCKS5 relay when
    /// the upstream has a proxy.
    Udp {
        tcp: Pool,
        relay: Option<RelayPool>,
    },
    Tcp(Pool),
    Tls(Pool),
    Https(Doh),
    /// REQ: UPS-002 (T7.7) — DNS over QUIC.
    Quic(Box<Doq>),
    /// REQ: UPS-002 (T7.8) — DoH over HTTP/3.
    H3(Box<Doh3>),
    /// REQ: UPS-012 (T7.15) — our own iterative resolver.
    Recursive(Box<wayline_recursor::Recursor>),
    /// REQ: UPS-003 (T7.24) — DNSCrypt v2.
    DnsCrypt(Box<crate::dnscrypt::DnsCrypt>),
    /// REQ: UPS-011 (T7.16) — a plugin on a Unix socket; for `exec://`, with the process
    /// that serves it.
    Plugin(
        Pool,
        #[allow(dead_code)] // held for its Drop, which stops the process
        Option<crate::plugin::Supervisor>,
    ),
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Udp { .. } => "Udp",
            Self::Tcp(_) => "Tcp",
            Self::Tls(_) => "Tls",
            Self::Https(_) => "Https",
            Self::Quic(_) => "Quic",
            Self::H3(_) => "H3",
            Self::Recursive(_) => "Recursive",
            Self::Plugin(..) => "Plugin",
            Self::DnsCrypt(_) => "DnsCrypt",
        })
    }
}

/// A configured upstream.
#[derive(Debug)]
pub struct Upstream {
    /// Small stable ID for telemetry (index in config order, starting at 1).
    pub id: u16,
    pub name: String,
    pub endpoint: Endpoint,
    /// Per-attempt timeout ceiling.
    pub timeout: Duration,
    pub weight: u32,
    pub health: Health,
    target: Arc<Target>,
    transport: Transport,
    /// REQ: DNS-015 — the ECS option added to every query (substitute mode).
    ecs: Option<Vec<u8>>,
    /// REQ: DNS-015 (T9.9) — send the client's subnet (`ecs = "client"`).
    pub ecs_client: bool,
    /// REQ: OBS-020 — see [`UpstreamOptions::self_probe`].
    self_probe: bool,
    /// REQ: UPS-009 (ADR-192), OBS-020 — whether queries carry the loop tag: decided once, when
    /// the upstream is built ([`UpstreamOptions::loop_tag`], never for a self-probe).
    loop_tag: bool,
    /// REQ: UPS-008 — connections opened and closed (TCP, DoT, DoH, UDP's TCP fallback, and
    /// (ADR-213) DoQ).
    conns: Arc<ConnStats>,
}

/// A TCP stream to the target: directly, or through the proxy (REQ: UPS-010), which gets a
/// hostname as is, so it resolves it.
async fn open_tcp(target: &Target, proxy: Option<&crate::proxy::Proxy>) -> io::Result<TcpStream> {
    let s = if let Some(p) = proxy {
        let dest = match &target.host {
            Host::Ip(ip) => crate::proxy::Dest::Addr(SocketAddr::new(*ip, target.port)),
            Host::Name(n) => crate::proxy::Dest::Name(n.clone(), target.port),
        };
        p.connect(&dest).await?
    } else {
        let addr = target.addr().await.map_err(io::Error::other)?;
        TcpStream::connect(addr).await?
    };
    s.set_nodelay(true)?;
    Ok(s)
}

fn tcp_connector(target: Arc<Target>, proxy: Option<Arc<crate::proxy::Proxy>>) -> Connector {
    Arc::new(move || {
        let (target, proxy) = (Arc::clone(&target), proxy.clone());
        Box::pin(async move { Ok(Box::new(open_tcp(&target, proxy.as_deref()).await?) as BoxIo) })
    })
}

#[cfg(unix)]
fn unix_connector(path: std::path::PathBuf) -> Connector {
    Arc::new(move || {
        let path = path.clone();
        Box::pin(
            async move { Ok(Box::new(tokio::net::UnixStream::connect(&path).await?) as BoxIo) },
        )
    })
}

/// Windows has no Unix sockets in this build: a plugin that names one fails when it connects,
/// not when the configuration is read (the same place a missing socket fails on Unix).
#[cfg(not(unix))]
fn unix_connector(path: std::path::PathBuf) -> Connector {
    Arc::new(move || {
        let path = path.clone();
        Box::pin(async move {
            Err::<BoxIo, io::Error>(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "Unix socket `{}` is not supported on this platform",
                    path.display()
                ),
            ))
        })
    })
}

fn tls_connector(
    target: Arc<Target>,
    cfg: Arc<rustls::ClientConfig>,
    name: ServerName<'static>,
    proxy: Option<Arc<crate::proxy::Proxy>>,
    stats: Arc<ConnStats>,
) -> Connector {
    let tls = tokio_rustls::TlsConnector::from(cfg);
    Arc::new(move || {
        let (target, tls, name, proxy, stats) = (
            Arc::clone(&target),
            tls.clone(),
            name.clone(),
            proxy.clone(),
            Arc::clone(&stats),
        );
        Box::pin(async move {
            let s = open_tcp(&target, proxy.as_deref()).await?;
            let s = tls.connect(name, s).await?;
            // A resumed session saves a round trip; rustls keeps the tickets per ClientConfig.
            stats.tls(matches!(
                s.get_ref().1.handshake_kind(),
                Some(rustls::HandshakeKind::Resumed)
            ));
            Ok(Box::new(s) as BoxIo)
        })
    })
}

impl Upstream {
    /// An upstream with default options apart from timeout and weight (tests, embedding).
    pub fn new(
        id: u16,
        name: impl Into<String>,
        endpoint: Endpoint,
        timeout: Duration,
        weight: u32,
    ) -> Result<Self, String> {
        let opts = UpstreamOptions {
            timeout,
            weight,
            ..UpstreamOptions::default()
        };
        Self::build(id, name, endpoint, &opts, &TlsOptions::default())
    }

    /// Builds any upstream. Fails on invalid TLS names, headers, or missing bootstrap.
    #[allow(clippy::too_many_lines)] // one arm per protocol
    pub fn build(
        id: u16,
        name: impl Into<String>,
        endpoint: Endpoint,
        opts: &UpstreamOptions,
        tls: &TlsOptions,
    ) -> Result<Self, String> {
        let name = name.into();
        // REQ: UPS-010 — TCP-based protocols, and (T9.9) UDP through a SOCKS5 proxy's UDP
        // ASSOCIATE relay.
        let socks5 = matches!(
            opts.proxy.as_deref(),
            Some(crate::proxy::Proxy::Socks5 { .. })
        );
        if opts.proxy.is_some()
            && !matches!(
                endpoint.protocol,
                Protocol::Tcp | Protocol::Tls | Protocol::Https
            )
            && !(endpoint.protocol == Protocol::Udp && socks5)
        {
            return Err(format!(
                "upstream `{name}`: a proxy works with tcp://, tls://, and https:// upstreams, or udp:// through a socks5:// proxy (use tcp:// with an HTTP proxy)"
            ));
        }
        if matches!(endpoint.host, Host::Name(_))
            && opts.bootstrap.is_none()
            && opts.proxy.is_none()
            && !matches!(
                endpoint.protocol,
                Protocol::Recursive | Protocol::Unix | Protocol::Exec
            )
        {
            return Err(format!(
                "upstream `{name}`: hostname URL needs bootstrap servers"
            ));
        }
        let target = Arc::new(Target {
            host: endpoint.host.clone(),
            port: endpoint.port,
            bootstrap: opts.bootstrap.clone(),
        });
        // TLS name to verify: tls_server_name, else the URL host (DNS name or IP literal).
        let tls_name = match (&opts.tls_server_name, &endpoint.host) {
            (Some(n), _) => n.clone(),
            (None, Host::Name(h)) => h.clone(),
            (None, Host::Ip(ip)) => ip.to_string(),
        };
        let conns = Arc::new(ConnStats::default());
        let pool = |c: Connector| {
            Pool::new(
                counted(c, Arc::clone(&conns)),
                opts.pool_size,
                opts.idle_timeout,
                Arc::clone(&conns),
            )
        };
        let transport = match endpoint.protocol {
            Protocol::Udp => Transport::Udp {
                // REQ: UPS-010 (T9.9) — with a SOCKS5 proxy, UDP goes through its relay and a
                // truncated answer's TCP retry through the proxy too.
                tcp: pool(tcp_connector(Arc::clone(&target), opts.proxy.clone())),
                relay: opts.proxy.clone().map(RelayPool::new),
            },
            Protocol::Tcp => {
                Transport::Tcp(pool(tcp_connector(Arc::clone(&target), opts.proxy.clone())))
            }
            Protocol::Tls => {
                let cfg = client_config(tls, &opts.tls, &[], opts.tls_insecure_skip_verify)
                    .map_err(|e| e.to_string())?;
                Transport::Tls(pool(tls_connector(
                    Arc::clone(&target),
                    cfg,
                    server_name(&tls_name)?,
                    opts.proxy.clone(),
                    Arc::clone(&conns),
                )))
            }
            Protocol::Https => {
                let cfg = client_config(tls, &opts.tls, &[b"h2"], opts.tls_insecure_skip_verify)
                    .map_err(|e| e.to_string())?;
                let host = match (&opts.tls_server_name, &endpoint.host) {
                    (None, Host::Ip(std::net::IpAddr::V6(ip))) => format!("[{ip}]"),
                    _ => tls_name.clone(),
                };
                let authority = if endpoint.port == 443 {
                    host
                } else {
                    format!("{host}:{}", endpoint.port)
                };
                let conn = counted(
                    tls_connector(
                        Arc::clone(&target),
                        cfg,
                        server_name(&tls_name)?,
                        opts.proxy.clone(),
                        Arc::clone(&conns),
                    ),
                    Arc::clone(&conns),
                );
                Transport::Https(Doh::new(
                    conn,
                    &authority,
                    &endpoint.path,
                    &opts.headers,
                    opts.doh_get,
                )?)
            }
            Protocol::H3 => {
                let cfg = client_config(tls, &opts.tls, &[b"h3"], opts.tls_insecure_skip_verify)
                    .map_err(|e| e.to_string())?;
                let host = match (&opts.tls_server_name, &endpoint.host) {
                    (None, Host::Ip(std::net::IpAddr::V6(ip))) => format!("[{ip}]"),
                    _ => tls_name.clone(),
                };
                let authority = if endpoint.port == 443 {
                    host
                } else {
                    format!("{host}:{}", endpoint.port)
                };
                let t = Arc::clone(&target);
                let resolve: crate::doq::Resolve = Arc::new(move || {
                    let t = Arc::clone(&t);
                    Box::pin(async move { t.addr().await })
                });
                Transport::H3(Box::new(Doh3::new(
                    resolve,
                    cfg,
                    &server_name(&tls_name)?,
                    &authority,
                    &endpoint.path,
                    &opts.headers,
                    opts.idle_timeout,
                )?))
            }
            Protocol::Recursive => Transport::Recursive(Box::new(wayline_recursor::Recursor::new(
                opts.recursive.clone(),
            ))),
            Protocol::DnsCrypt => {
                let (pk, name) = opts
                    .dnscrypt
                    .clone()
                    .ok_or_else(|| format!("upstream `{name}`: DNSCrypt needs a stamp"))?;
                let addr = match endpoint.host {
                    Host::Ip(ip) => SocketAddr::new(ip, endpoint.port),
                    Host::Name(_) => {
                        return Err(format!(
                            "upstream `{name}`: DNSCrypt stamps carry an address"
                        ));
                    }
                };
                Transport::DnsCrypt(Box::new(crate::dnscrypt::DnsCrypt::new(
                    addr,
                    pk,
                    &name,
                    opts.dnscrypt_relay,
                )?))
            }
            Protocol::Unix => {
                Transport::Plugin(pool(unix_connector(endpoint.path.clone().into())), None)
            }
            Protocol::Exec => {
                let dir = opts
                    .plugin_dir
                    .clone()
                    .unwrap_or_else(|| std::env::temp_dir().join("wayline-plugins"));
                let safe: String = name
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let socket = dir.join(format!("{safe}.sock"));
                let sup = crate::plugin::supervise(
                    &name,
                    endpoint.path.clone().into(),
                    opts.plugin_args.clone(),
                    socket.clone(),
                );
                Transport::Plugin(pool(unix_connector(socket)), Some(sup))
            }
            Protocol::Quic => {
                let cfg = client_config(tls, &opts.tls, &[b"doq"], opts.tls_insecure_skip_verify)
                    .map_err(|e| e.to_string())?;
                let t = Arc::clone(&target);
                let resolve: crate::doq::Resolve = Arc::new(move || {
                    let t = Arc::clone(&t);
                    Box::pin(async move { t.addr().await })
                });
                Transport::Quic(Box::new(Doq::new(
                    resolve,
                    cfg,
                    &server_name(&tls_name)?,
                    opts.idle_timeout,
                    Arc::clone(&conns),
                )?))
            }
        };
        Ok(Self {
            id,
            name,
            endpoint,
            timeout: opts.timeout,
            weight: opts.weight.max(1),
            health: Health::default(),
            target,
            transport,
            ecs: opts.ecs.clone(),
            ecs_client: opts.ecs_client,
            self_probe: opts.self_probe,
            loop_tag: opts.loop_tag && !opts.self_probe,
            conns,
        })
    }

    /// REQ: UPS-008 — this upstream's connection counters.
    pub fn connections(&self) -> &ConnStats {
        &self.conns
    }

    /// The bootstrap servers that look up this upstream's host name (the router's tests).
    #[cfg(test)]
    pub(crate) fn bootstrap(&self) -> Option<&Arc<Bootstrap>> {
        self.target.bootstrap.as_ref()
    }

    /// REQ: UPS-006 — one active health check. A stub upstream (DNS-022) is up by
    /// [`Self::stub_liveness`]; any other asks [`Self::health_question`] as a client would.
    ///
    /// REQ: UPS-006 (ADR-198) — an open breaker whose backoff has run out takes its half-open
    /// probe here, so the check's outcome closes it (or opens it again, with the backoff
    /// doubled). Only a query's attempt order used to admit the probe, so an upstream that
    /// nobody's query reached, such as a node with no clients, stayed benched after it had
    /// recovered, however many checks it answered. Before the backoff has run out, and while
    /// a query's probe is out, the check's outcome counts as it always has.
    ///
    /// REQ: UPS-006 (ADR-232) — a check that took the probe settles it alone: the outcomes of
    /// queries that end meanwhile (a last resort's attempt, a slow name's) count in the
    /// statistics and settle nothing.
    pub async fn health_check(&self) {
        // The check runs whatever the admission is: what counts is the transition
        // `begin_check` makes, to half-open with this check as the probe once the backoff has
        // run out.
        let t0 = Instant::now();
        let probe = self.health.begin_check(t0);
        if let Some(up) = self.stub_liveness().await {
            let (outcome, latency) = if up {
                (Outcome::Ok, t0.elapsed())
            } else {
                (Outcome::Timeout, t0.elapsed().max(self.attempt_timeout()))
            };
            let opened = self.health.record_attempt(Finished {
                outcome,
                started: t0,
                ended: Instant::now(),
                latency,
                probe,
            });
            self.note_opening(opened, Instant::now());
            return;
        }
        let _ = self
            .attempt(
                &self.health_question(),
                self.attempt_timeout(),
                probe,
                false,
            )
            .await;
    }

    /// REQ: OBS-011 (ADR-232) — one line when this upstream's breaker opens: which upstream,
    /// why, and for how long it stays open. A breaker that is already open, and one a failed
    /// probe opens again, add none: a line is an opening from closed.
    fn note_opening(&self, opened: Option<Opened>, now: Instant) {
        if let Some(o) = opened {
            tracing::info!(
                upstream = %self.name,
                cause = o.cause.label(),
                backoff_secs = o.backoff.as_secs(),
                "upstream benched: its circuit breaker opened"
            );
            // REQ: UPS-002, UPS-006, UPS-008 (ADR-235) — when consecutive unexplained failures
            // bench a DoQ upstream whose connection has shown no sign of life, close it now so
            // the half-open probe opens a fresh connection instead of reusing the silent one.
            if o.cause == OpenCause::Consecutive
                && let Transport::Quic(doq) = &self.transport
            {
                doq.on_breaker_open(now);
            }
        }
    }

    /// Test helper: overrides DoQ silence eviction timings so rate-limit tests stay fast.
    #[doc(hidden)]
    pub fn set_doq_evict_timings(&self, silence_span: Duration, base_interval: Duration) {
        if let Transport::Quic(doq) = &self.transport {
            doq.set_evict_timings(silence_span, base_interval);
        }
    }

    /// REQ: UPS-006, DNS-022 — a stub upstream's liveness: one of its servers answers the zone's
    /// SOA (a refusal counts, since authoritative servers may refuse even the apex they delegate
    /// from; a SERVFAIL doesn't). The one rule behind the active check and the draft-upstream
    /// check. `None` for an upstream that isn't a stub.
    pub async fn stub_liveness(&self) -> Option<bool> {
        match &self.transport {
            Transport::Recursive(r) => r.probe_stub().await,
            _ => None,
        }
    }

    /// REQ: UPS-006, DNS-022 — what a health check asks: a stub zone's SOA (its servers are
    /// authoritative only and refuse anything else), else the root's NS records.
    pub fn health_question(&self) -> Question {
        let stub = match &self.transport {
            Transport::Recursive(r) => r.stub_zone().copied(),
            _ => None,
        };
        Question {
            name: stub.unwrap_or_default(),
            qtype: if stub.is_some() {
                wayline_proto::rtype::SOA
            } else {
                wayline_proto::rtype::NS
            },
            qclass: wayline_proto::class::IN,
            dnssec_ok: false,
            checking_disabled: false,
            client_subnet: 0,
        }
    }

    /// Per-attempt timeout: min(configured, 3 × EWMA + 50 ms, 1 s) per `spec/04` §4.
    pub fn attempt_timeout(&self) -> Duration {
        // REQ: DNS-012 — a cold recursion walks several servers: give it the time it needs
        // (the query's overall budget still bounds it).
        if matches!(self.transport, Transport::Recursive(_)) {
            return self.timeout.max(Duration::from_secs(3));
        }
        let adaptive = self
            .health
            .ewma()
            .map_or(self.timeout, |e| e * 3 + Duration::from_millis(50));
        self.timeout.min(adaptive).min(Duration::from_secs(1))
    }

    /// REQ: UPS-006 (ADR-165) — the timeout of an attempt; `patient` for an attempt with no
    /// member to hand over to: the last healthy member a query tries, and with `parallel` each
    /// healthy member it starts at once. The adaptive bound in [`Self::attempt_timeout`] exists
    /// to give up on one member and try another; with none to hand over to, it would only turn
    /// a slow answer (a name the upstream had to resolve itself, often several hundred
    /// milliseconds to over a second) into SERVFAIL, or throw away the answer of a member that
    /// races another. So that attempt may use the query's whole budget, like a recursive
    /// upstream's; the caller bounds it by what's left. `timeout_ms` (400 ms by default) still
    /// bounds the attempts that have a member to hand over to.
    pub fn timeout_for(&self, patient: bool) -> Duration {
        if patient {
            self.attempt_timeout().max(crate::DEFAULT_BUDGET)
        } else {
            self.attempt_timeout()
        }
    }

    /// How long to wait before hedging to the next upstream (ADR-013): about 3 × EWMA,
    /// bounded to [20 ms, attempt timeout]; 100 ms until there is data. The attempt timeout
    /// wins: with a `timeout_ms` under 20 ms, the hedge delay is the attempt timeout.
    pub fn hedge_delay(&self) -> Duration {
        let d = self.health.ewma().map_or(Duration::from_millis(100), |e| {
            e * 3 + Duration::from_millis(10)
        });
        // REQ: UPS-006 — the floor first, then the attempt timeout, which wins if it's lower.
        d.max(Duration::from_millis(20)).min(self.attempt_timeout())
    }

    /// Open pooled connections (TCP/DoT), for tests and metrics.
    pub fn pooled_connections(&self) -> usize {
        match &self.transport {
            Transport::Udp { tcp, .. } => tcp.len(),
            Transport::Tcp(p) | Transport::Tls(p) | Transport::Plugin(p, _) => p.len(),
            Transport::Https(_)
            | Transport::Quic(_)
            | Transport::H3(_)
            | Transport::Recursive(_)
            | Transport::DnsCrypt(_) => 0,
        }
    }

    /// Sends `q` and returns a validated response. Records the outcome in `health`: NOERROR
    /// and NXDOMAIN are successes; any other code and transport errors are failures (a code
    /// from the upstream is an answer to the breaker: [`Outcome::is_answer`]).
    pub async fn exchange(
        &self,
        q: &Question,
        timeout: Duration,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.attempt(q, timeout, false, false).await
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — [`Self::exchange`] for a question asked ahead of the one
    /// that needs it (`speculative`): its failures are counted but don't count against the member
    /// ([`Health::record_speculative_attempt`]).
    pub(crate) async fn exchange_as(
        &self,
        q: &Question,
        timeout: Duration,
        speculative: bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        self.attempt(q, timeout, false, speculative).await
    }

    /// [`Self::exchange`], for an active check that took the half-open probe (`probe`) or any
    /// other attempt: when it started goes to the health record with its outcome, so that
    /// attempts that ran together are counted once (ADR-232). `speculative`: see
    /// [`Self::exchange_as`].
    async fn attempt(
        &self,
        q: &Question,
        timeout: Duration,
        probe: bool,
        speculative: bool,
    ) -> Result<Vec<u8>, ExchangeError> {
        let start = Instant::now();
        let mut doq_conn_id = 0u64;
        let result = self.exchange_inner(q, timeout, &mut doq_conn_id).await;
        // REQ: UPS-006, OBS-011 — what went wrong, not only that something did.
        let outcome = match &result {
            Ok(resp) => match summarize(resp).map_or(rcode::SERVFAIL, |s| s.rcode) {
                rcode::NOERROR | rcode::NXDOMAIN => Outcome::Ok,
                rcode::SERVFAIL => Outcome::ServFail,
                rcode::REFUSED => Outcome::Refused,
                _ => Outcome::OtherRcode,
            },
            Err(ExchangeError::Timeout) => Outcome::Timeout,
            Err(ExchangeError::Io(_)) => Outcome::Network,
            Err(ExchangeError::BadResponse) => Outcome::BadResponse,
            Err(ExchangeError::Unresolved) => Outcome::Unresolved,
            // REQ: UPS-006, DNS-012 (ADR-265) — an answer to the health tracker (no failure in a
            // row, the latency it took), still an error to the rolling window and to the group.
            Err(ExchangeError::Lame) => Outcome::ServFail,
        };
        // A failure that is no answer counts as the whole timeout (a dead upstream sorts behind
        // slow ones); an error code from the upstream (SERVFAIL, REFUSED, FORMERR, ...) came back in
        // the time it took (review 03-04, ADR-266).
        let latency = if outcome == Outcome::Ok || outcome.is_answer() {
            start.elapsed()
        } else {
            start.elapsed().max(timeout)
        };
        // REQ: UPS-006, DNS-011 (ADR-230, ADR-232) — one record of what the attempt came to, with
        // when it ran; a question asked ahead tells it to the health tracker as such.
        let finished = Finished {
            outcome,
            started: start,
            ended: Instant::now(),
            latency,
            probe,
        };
        let opened = if speculative {
            self.health.record_speculative_attempt(finished)
        } else {
            self.health.record_attempt(finished)
        };
        // REQ: UPS-002, UPS-006, UPS-008 (ADR-235) — only non-speculative timeouts on an
        // acquired DoQ connection feed transport-silence eviction; success pays no lock or stat.
        if outcome == Outcome::Timeout
            && !speculative
            && doq_conn_id != 0
            && let Transport::Quic(doq) = &self.transport
        {
            doq.on_timeout(
                doq_conn_id,
                start,
                finished.ended,
                self.health.consecutive_failures(),
            );
        }
        self.note_opening(opened, finished.ended);
        result
    }

    /// One exchange within `timeout`. Over UDP, a truncated answer's TCP retry gets the
    /// configured timeout of its own: the adaptive one is calibrated on small UDP answers, and
    /// large ones (DNSKEY sets with signatures, long TXT) would never fit in it.
    async fn exchange_inner(
        &self,
        q: &Question,
        timeout: Duration,
        doq_conn_id: &mut u64,
    ) -> Result<Vec<u8>, ExchangeError> {
        // DoH uses ID 0 (RFC 8484 §4.1, cache-friendly) and DoQ must (RFC 9250 §4.2.1); the
        // stream identifies the response.
        let id: u16 = if matches!(
            self.transport,
            Transport::Https(_) | Transport::Quic(_) | Transport::H3(_)
        ) {
            0
        } else {
            rand::random()
        };
        let mut buf = [0u8; 512];
        // REQ: DNS-015 (T9.9) — the client's subnet, when this upstream passes it on.
        let client = if self.ecs_client {
            ecs_for_client(q.client_subnet)
        } else {
            None
        };
        let ecs = client
            .as_deref()
            .or(self.ecs.as_deref())
            .unwrap_or_default();
        // REQ: UPS-009 (ADR-192), OBS-020 — the loop tag, unless this upstream goes without it.
        let len = encode_query_with(q, id, &mut buf, ecs, self.loop_tag)
            .ok_or(ExchangeError::BadResponse)?;
        let query = &buf[..len];
        // REQ: OBS-007 (T9.19) — dnstap's forwarder messages, when observed (not for our own
        // resolver, whose queries go to many servers).
        let observer = OBSERVER
            .get()
            .filter(|_| !self.self_probe && !matches!(self.transport, Transport::Recursive(_)));
        let sent = observer.map(|_| std::time::SystemTime::now());
        let result = self.send(query, id, timeout, doq_conn_id).await;
        if let (Some(obs), Some(sent)) = (observer, sent) {
            let addr = match &self.transport {
                Transport::Plugin(..) => None,
                _ => self.target.addr().await.ok(),
            };
            obs(&Exchange {
                protocol: self.endpoint.protocol,
                addr,
                query,
                response: result.as_ref().ok().map(Vec::as_slice),
                sent,
            });
        }
        let resp = result?;
        if matches_query(&resp, query, id) && summarize(&resp).is_ok() {
            Ok(resp)
        } else {
            Err(ExchangeError::BadResponse)
        }
    }

    /// Sends `query` over this upstream's transport and returns what came back.
    async fn send(
        &self,
        query: &[u8],
        id: u16,
        timeout: Duration,
        doq_conn_id: &mut u64,
    ) -> Result<Vec<u8>, ExchangeError> {
        let resp = match &self.transport {
            Transport::Udp { tcp, relay } => {
                let udp = async {
                    let addr = self.target.addr().await?;
                    match relay {
                        Some(r) => r.exchange(addr, query, id).await,
                        None => udp_exchange(addr, query, id).await,
                    }
                };
                let resp = timed(tokio::time::timeout(timeout, udp).await)?;
                if header::flags(&resp).tc() {
                    // Truncated: retry over TCP (RFC 7766 §1), with time of its own.
                    let t = self.timeout.max(timeout);
                    timed(tokio::time::timeout(t, tcp.exchange(query.to_vec(), id)).await)?
                } else {
                    resp
                }
            }
            Transport::Tcp(pool) | Transport::Tls(pool) | Transport::Plugin(pool, _) => {
                timed(tokio::time::timeout(timeout, pool.exchange(query.to_vec(), id)).await)?
            }
            Transport::Https(doh) => {
                timed(tokio::time::timeout(timeout, doh.exchange(query)).await)?
            }
            Transport::Quic(doq) => timed(
                tokio::time::timeout(timeout, doq.exchange(query, timeout, doq_conn_id)).await,
            )?,
            Transport::H3(h3) => timed(tokio::time::timeout(timeout, h3.exchange(query)).await)?,
            // REQ: UPS-003 (T39.4) — like the other transports, the whole exchange ends at a
            // deadline, as a timeout. As over UDP, the adaptive timeout bounds the first
            // round only; the certificate fetch (a set too large for UDP goes over TCP) and
            // a truncated answer's TCP retry get the configured timeout (or the query's,
            // when longer): the phases' bounds, added, are the bound of the whole.
            Transport::DnsCrypt(d) => {
                let budget = self.timeout.max(timeout);
                let whole = budget.saturating_mul(2).saturating_add(timeout);
                timed(tokio::time::timeout(whole, d.exchange(query, timeout, budget)).await)?
            }
            // REQ: UPS-006, DNS-012 (ADR-265) — the lookup has the deadline of this attempt, as
            // its own (no timer of ours around it): a slow one ends as what it was, saying
            // whether anything replied, which a timeout of ours can't. A lookup that begins at a
            // cached zone cut keeps a tenth of the time, at most 250 ms, to ask the cut's parent
            // if nothing has replied by then (the recursor's doing). A lookup in which nothing
            // replied is the upstream being down (a timeout, as before; any other error, a bad
            // response, as before); one in which something did is `Lame`, an answer to the
            // health tracker. Only the failure path looks at the error.
            Transport::Recursive(r) => match r.answer_within(query, timeout).await {
                Ok(resp) => resp,
                Err(e) => {
                    tracing::debug!(error = %e, replied = e.replied(), "recursion failed");
                    return Err(match e {
                        wayline_recursor::Error::Deadline { replied: false } => {
                            ExchangeError::Timeout
                        }
                        e if e.replied() => ExchangeError::Lame,
                        _ => ExchangeError::BadResponse,
                    });
                }
            },
        };
        Ok(resp)
    }
}

/// A timed-out exchange is a timeout.
fn timed(
    r: Result<Result<Vec<u8>, ExchangeError>, tokio::time::error::Elapsed>,
) -> Result<Vec<u8>, ExchangeError> {
    r.unwrap_or(Err(ExchangeError::Timeout))
}

/// REQ: UPS-010 (T9.9) — SOCKS5 UDP associations kept for reuse (a few, each used by one
/// query at a time); one that fails is dropped and a new one made next time.
pub(crate) struct RelayPool {
    proxy: Arc<crate::proxy::Proxy>,
    idle: parking_lot::Mutex<Vec<crate::proxy::UdpRelay>>,
}

impl std::fmt::Debug for RelayPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayPool")
            .field("proxy", &self.proxy)
            .finish_non_exhaustive()
    }
}

impl RelayPool {
    fn new(proxy: Arc<crate::proxy::Proxy>) -> Self {
        Self {
            proxy,
            idle: parking_lot::Mutex::new(Vec::new()),
        }
    }

    async fn exchange(
        &self,
        dest: SocketAddr,
        query: &[u8],
        id: u16,
    ) -> Result<Vec<u8>, ExchangeError> {
        let held = self.idle.lock().pop();
        let relay = match held {
            Some(r) => r,
            None => self.proxy.udp_associate().await?,
        };
        let resp = relay.exchange(dest, query, id).await?;
        let mut idle = self.idle.lock();
        if idle.len() < 4 {
            idle.push(relay);
        }
        Ok(resp)
    }
}

async fn udp_exchange(addr: SocketAddr, query: &[u8], id: u16) -> Result<Vec<u8>, ExchangeError> {
    let bind: SocketAddr = if addr.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    // A fresh socket per query gives a random source port (RFC 5452).
    let sock = UdpSocket::bind(bind).await?;
    sock.connect(addr).await?;
    sock.send(query).await?;
    let mut buf = vec![0u8; 4096];
    loop {
        let n = sock.recv(&mut buf).await?;
        if matches_query(&buf[..n], query, id) && summarize(&buf[..n]).is_ok() {
            buf.truncate(n);
            return Ok(buf);
        }
        // Mismatched or malformed: ignore and keep waiting (possible spoofing attempt).
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: DNS-015 (T7.23) — the substitute ECS option (RFC 7871 §6): family, prefix, scope
    /// 0, the address cut to the prefix; appended to the query's OPT with the right length.
    #[test]
    fn dns_015_ecs_client_subnet() {
        let p = client_subnet("203.0.113.77".parse().unwrap());
        assert_ne!(p, 0);
        assert_eq!(p, client_subnet("203.0.113.1".parse().unwrap()), "same /24");
        assert_ne!(p, client_subnet("203.0.114.1".parse().unwrap()));
        assert_eq!(
            p,
            client_subnet("::ffff:203.0.113.9".parse().unwrap()),
            "v4-mapped"
        );
        assert_eq!(
            ecs_for_client(p).unwrap(),
            ecs_option("203.0.113.0".parse().unwrap(), 24)
        );
        let v6 = client_subnet("2001:db8:abcd:ef01::1".parse().unwrap());
        assert_eq!(
            v6,
            client_subnet("2001:db8:abcd:efff::2".parse().unwrap()),
            "same /56"
        );
        assert_eq!(
            ecs_for_client(v6).unwrap(),
            ecs_option("2001:db8:abcd:ef00::".parse().unwrap(), 56)
        );
        for private in [
            "10.1.2.3",
            "192.168.3.2",
            "172.16.0.1",
            "127.0.0.1",
            "100.64.1.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
        ] {
            assert_eq!(client_subnet(private.parse().unwrap()), 0, "{private}");
        }
        assert!(ecs_for_client(0).is_none());
    }

    #[test]
    fn dns_015_ecs_substitute() {
        let o = ecs_option("203.0.113.77".parse().unwrap(), 24);
        assert_eq!(o, vec![0, 8, 0, 7, 0, 1, 24, 0, 203, 0, 113]);
        let o = ecs_option("2001:db8:abcd:ef01::1".parse().unwrap(), 50);
        assert_eq!(&o[4..8], &[0, 2, 50, 0]);
        assert_eq!(
            &o[8..],
            &[0x20, 0x01, 0x0d, 0xb8, 0xab, 0xcd, 0xc0],
            "the last byte keeps 2 bits"
        );
        let q = Question {
            name: wayline_proto::NameBuf::from_presentation("example.com").unwrap(),
            qtype: wayline_proto::rtype::A,
            qclass: 1,
            dnssec_ok: false,
            checking_disabled: false,
            client_subnet: 0,
        };
        let mut buf = [0u8; 512];
        let ecs = ecs_option("203.0.113.0".parse().unwrap(), 24);
        let len = encode_query_with(&q, 7, &mut buf, &ecs, true).unwrap();
        let parsed = wayline_proto::parse_query(&buf[..len]).unwrap();
        let edns = parsed.edns.unwrap();
        assert_eq!(edns.client_subnet(), Some(&ecs[4..]));
        // Without an option, no ECS (strip).
        let len = encode_query(&q, 7, &mut buf).unwrap();
        let parsed = wayline_proto::parse_query(&buf[..len]).unwrap();
        assert!(parsed.edns.unwrap().client_subnet().is_none());
    }

    /// REQ: UPS-006 (ADR-013) — the hedge delay stays within [20 ms, attempt timeout] for every
    /// `timeout_ms` the config accepts; under 20 ms the attempt timeout is the bound that holds.
    #[test]
    fn ups_006_hedge_delay_stays_within_the_attempt_timeout() {
        const MS: Duration = Duration::from_millis(1);
        for ms in [1, 10, 19, 20, 21] {
            // TEST-NET-1 (RFC 5737): nothing is sent to it.
            let ep = Endpoint::parse("udp://192.0.2.1:53").unwrap();
            let up = Upstream::new(1, "short", ep, ms * MS, 1).unwrap();
            // No latency measured yet: 100 ms, bounded by the attempt timeout (`timeout_ms`).
            assert_eq!(up.attempt_timeout(), ms * MS);
            assert_eq!(up.hedge_delay(), ms * MS, "timeout_ms = {ms}, no data");
            // Measured at 1 ms: 3 × 1 + 10 = 13 ms, raised to 20 ms, then bounded by the
            // attempt timeout.
            up.health.record(true, MS, Instant::now());
            assert_eq!(
                up.hedge_delay(),
                (20 * MS).min(ms * MS),
                "timeout_ms = {ms}, measured"
            );
        }
    }

    /// REQ: OBS-020 (T11.3) — a self-probe carries no loop tag, so this node's own listener
    /// answers it instead of dropping it as a forwarding loop; ordinary queries carry it.
    #[test]
    fn obs_020_self_probes_carry_no_loop_tag() {
        set_node_tag(0x5EED);
        let q = Question {
            name: wayline_proto::NameBuf::from_presentation("probe.wayline.invalid").unwrap(),
            qtype: wayline_proto::rtype::A,
            qclass: 1,
            dnssec_ok: false,
            checking_disabled: false,
            client_subnet: 0,
        };
        let mut buf = [0u8; 512];
        let len = encode_query_with(&q, 7, &mut buf, &[], true).unwrap();
        assert!(is_own_loop_tag(
            &wayline_proto::parse_query(&buf[..len]).unwrap()
        ));
        let len = encode_query_with(&q, 7, &mut buf, &[], false).unwrap();
        assert!(!is_own_loop_tag(
            &wayline_proto::parse_query(&buf[..len]).unwrap()
        ));
    }

    /// REQ: DNS-011 (ADR-222; RFC 6840 §5.7) — every query forwarded asks for the AD bit, with and
    /// without DO and CD, the loop tag, or an ECS option: the header has RD and AD, CD as asked,
    /// and nothing else; the OPT record's DO bit is as asked.
    #[test]
    fn dns_011_forwarded_queries_ask_for_ad() {
        let ecs = ecs_option("203.0.113.0".parse().unwrap(), 24);
        let mut got = Vec::new();
        let mut want = Vec::new();
        for (dnssec_ok, checking_disabled) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let q = Question {
                name: wayline_proto::NameBuf::from_presentation("ad.example").unwrap(),
                qtype: wayline_proto::rtype::A,
                qclass: 1,
                dnssec_ok,
                checking_disabled,
                client_subnet: 0,
            };
            let mut buf = [0u8; 512];
            let mut sent = Vec::new();
            let len = encode_query(&q, 7, &mut buf).unwrap();
            sent.push(buf[..len].to_vec());
            for (extra, tag) in [(&[][..], true), (&[][..], false), (ecs.as_slice(), true)] {
                let len = encode_query_with(&q, 7, &mut buf, extra, tag).unwrap();
                sent.push(buf[..len].to_vec());
            }
            for query in sent {
                let parsed = wayline_proto::parse_query(&query).unwrap();
                got.push((
                    dnssec_ok,
                    checking_disabled,
                    header::flags(&query).0,
                    parsed.header.flags.ad(),
                    parsed.edns.is_some_and(|e| e.dnssec_ok),
                ));
                // RD (0x0100) and AD (0x0020), and CD (0x0010) when the client set it.
                let flags = 0x0120 | if checking_disabled { 0x0010 } else { 0 };
                want.push((dnssec_ok, checking_disabled, flags, true, dnssec_ok));
            }
        }
        assert_eq!(
            got, want,
            "for each query: DO and CD asked, the header's flags, AD, and the OPT record's DO"
        );
    }

    async fn spawn_test_doq_relay(
        srv_addr: SocketAddr,
        down: Arc<std::sync::atomic::AtomicBool>,
    ) -> SocketAddr {
        use std::sync::atomic::Ordering;

        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let back = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(srv_addr).await.unwrap();
        let relay_addr = front.local_addr().unwrap();
        let peer = Arc::new(std::sync::Mutex::new(None::<SocketAddr>));
        {
            let (tx, rx, client, drop_flag) = (
                Arc::clone(&front),
                Arc::clone(&back),
                Arc::clone(&peer),
                Arc::clone(&down),
            );
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                while let Ok((len, from)) = tx.recv_from(&mut buf).await {
                    *client.lock().unwrap() = Some(from);
                    if !drop_flag.load(Ordering::SeqCst) {
                        let _ = rx.send(&buf[..len]).await;
                    }
                }
            });
        }
        {
            let (tx, rx, client, drop_flag) = (front, back, peer, down);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                while let Ok(len) = rx.recv(&mut buf).await {
                    let to = *client.lock().unwrap();
                    if let Some(to) = to
                        && !drop_flag.load(Ordering::SeqCst)
                    {
                        let _ = tx.send_to(&buf[..len], to).await;
                    }
                }
            });
        }
        relay_addr
    }

    /// REQ: UPS-002, UPS-006 (ADR-235) — speculative attempts (DNSSEC prefetch questions) do not
    /// trigger DoQ transport-silence eviction even when the transport goes silent (negative N6).
    #[tokio::test]
    async fn ups_002_doq_speculative_timeouts_do_not_evict() {
        use std::net::Ipv4Addr;
        use std::sync::atomic::{AtomicBool, Ordering};

        use quinn::crypto::rustls::QuicServerConfig;
        use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        use wayline_proto::{ResponseBuilder, parse_query};

        let cert = rcgen::generate_simple_self_signed(vec!["dns.test".into()]).unwrap();
        let der = cert.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![der.clone()], key)
        .unwrap();
        tls.alpn_protocols = vec![b"doq".to_vec()];
        let cfg =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        let ep = quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let srv_addr = ep.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                        tokio::spawn(async move {
                            let Ok(data) = recv.read_to_end(70_000).await else {
                                return;
                            };
                            let req = parse_query(&data[2..]).unwrap();
                            let mut out = [0u8; 512];
                            let mut bld =
                                ResponseBuilder::new(&req, &mut out, rcode::NOERROR).unwrap();
                            bld.answer_a(300, Ipv4Addr::new(192, 0, 2, 1)).unwrap();
                            let len = bld.finish(None).unwrap();
                            let mut framed = u16::try_from(len).unwrap().to_be_bytes().to_vec();
                            framed.extend_from_slice(&out[..len]);
                            let _ = send.write_all(&framed).await;
                            let _ = send.finish();
                        });
                    }
                });
            }
        });

        let down = Arc::new(AtomicBool::new(false));
        let relay_addr = spawn_test_doq_relay(srv_addr, Arc::clone(&down)).await;
        let endpoint = Endpoint::parse(&format!("quic://{relay_addr}")).unwrap();
        let opts = UpstreamOptions {
            timeout: Duration::from_secs(2),
            tls_server_name: Some("dns.test".into()),
            ..UpstreamOptions::default()
        };
        let tls_opts = TlsOptions {
            extra_roots: vec![der],
        };
        let up = Upstream::build(1, "doq-spec", endpoint, &opts, &tls_opts).unwrap();
        up.set_doq_evict_timings(Duration::from_millis(100), Duration::from_millis(200));

        let q = Question {
            name: NameBuf::from_presentation("example.com").unwrap(),
            qtype: wayline_proto::rtype::A,
            qclass: 1,
            dnssec_ok: false,
            checking_disabled: false,
            client_subnet: 0,
        };
        assert!(up.exchange(&q, Duration::from_secs(2)).await.is_ok());

        down.store(true, Ordering::SeqCst);
        for _ in 0..4 {
            let res = up.exchange_as(&q, Duration::from_millis(150), true).await;
            assert!(matches!(res, Err(ExchangeError::Timeout)), "{res:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let snap = up.connections().snapshot();
        assert_eq!(
            snap.opened, 1,
            "speculative timeouts must not evict: {snap:?}"
        );
        assert_eq!(snap.live, 1, "connection stays live: {snap:?}");
        let unanswered_idx = crate::conn::Close::ALL
            .iter()
            .position(|c| *c == crate::conn::Close::Unanswered)
            .unwrap();
        assert_eq!(snap.closed[unanswered_idx], 0, "{snap:?}");
    }
}
