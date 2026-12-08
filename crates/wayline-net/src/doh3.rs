//! DNS over HTTPS over HTTP/3 (REQ: DNS-004, RFC 8484 over RFC 9114; T7.8).
//!
//! The same requests as the HTTP/2 listener (`GET ?dns=`, `POST application/dns-message`, the
//! path and `<path>/<client-id>`), answered by the same code ([`crate::doh`]), over QUIC with
//! ALPN `h3`. The certificate comes from the shared [`CertStore`]; a wildcard certificate's
//! first SNI label is the client ID. An HTTP/2 listener on the same name advertises this one
//! with `Alt-Svc`.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::{Buf, Bytes};
use hyper::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE, HeaderValue};
use hyper::{Method, StatusCode};
use quinn::crypto::rustls::QuicServerConfig;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tracing::debug;

use crate::doh::{
    ANSWER_PART, DNS_MESSAGE, DohStats, H2_MAX_HEADER_LIST_SIZE, MAX_MSG, get_message,
    is_dns_message, resolve, route,
};
use crate::handler::{ClientId, QueryHandler, RequestMeta, Transport};
use crate::quic_limits::{self, Handshake};
use crate::tls::CertStore;

/// HTTP/3 `H3_NO_ERROR`, the code of a connection the listener closes without a fault.
const NO_ERROR: quinn::VarInt = quinn::VarInt::from_u32(0x100);
/// HTTP/3 `H3_EXCESSIVE_LOAD`, the code of a connection the listener has no place for: clients are
/// asked not to send again at once.
const EXCESSIVE_LOAD: quinn::VarInt = quinn::VarInt::from_u32(0x107);
/// The flow-control window of one request stream: room for the largest POST (`MAX_MSG`) and a
/// header block of the size the listener allows (`H2_MAX_HEADER_LIST_SIZE`) with their framing, so
/// a request streams without waiting. It is not a bound on a header block: h3 reads a HEADERS
/// frame to its end before it checks the list's size, and quinn hands credit back as h3 reads, so
/// what bounds a header block is `request_deadline`.
const REQUEST_STREAM_WINDOW: u32 = 128 * 1024;

/// Listener settings.
#[derive(Debug, Clone)]
pub struct Doh3Config {
    pub addr: SocketAddr,
    /// REQ: DNS-001 (ADR-236) — optional Linux network interface name (`SO_BINDTODEVICE`).
    pub interface: Option<String>,
    pub tls: Arc<CertStore>,
    /// URL path (default `/dns-query`); `<path>/<client-id>` also matches.
    pub path: String,
    pub idle_timeout: Duration,
    /// Max concurrent connections; beyond it, new ones are refused.
    pub max_connections: usize,
    /// Max concurrent connections from one client address (an IPv6 /64), once its handshake
    /// proved the address; 0 = no limit (review 01 q2).
    pub max_connections_per_address: usize,
    /// Connections that have not finished their handshake, at most this many at once; beyond it
    /// a new one is refused. They hold no place of `max_connections`.
    pub max_pending_handshakes: usize,
    /// A handshake that is not done after this long is given up.
    pub handshake_timeout: Duration,
    /// The time a request has for its headers, for the rest of its body, and for each part of
    /// its answer to be taken by the client: the `doh` listener's deadline (ADR-215).
    pub request_deadline: Duration,
}

impl Doh3Config {
    pub fn new(addr: SocketAddr, tls: Arc<CertStore>) -> Self {
        Self {
            addr,
            interface: None,
            tls,
            path: "/dns-query".to_owned(),
            idle_timeout: Duration::from_secs(30),
            max_connections: 1024,
            max_connections_per_address: crate::peer_limit::DEFAULT_PER_ADDRESS,
            max_pending_handshakes: crate::quic_limits::MAX_PENDING_HANDSHAKES,
            handshake_timeout: crate::quic_limits::HANDSHAKE_TIMEOUT,
            request_deadline: crate::tcp::IDLE_TIMEOUT,
        }
    }
}

/// A running HTTP/3 DoH listener.
#[derive(Debug)]
pub struct Doh3Server {
    endpoint: quinn::Endpoint,
    local: SocketAddr,
    stats: Arc<DohStats>,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

type H3Stream = h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

impl Doh3Server {
    /// Binds `cfg.addr` (UDP) and starts accepting. Must run inside a tokio runtime.
    pub fn bind<H: QueryHandler>(cfg: &Doh3Config, handler: Arc<H>) -> io::Result<Self> {
        let tls = cfg.tls.server_config(&[b"h3"])?;
        let crypto = QuicServerConfig::try_from(tls)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_idle_timeout(quinn::IdleTimeout::try_from(cfg.idle_timeout).ok())
            .stream_receive_window(quinn::VarInt::from_u32(REQUEST_STREAM_WINDOW));
        server.transport_config(Arc::new(transport));
        let endpoint =
            crate::ifaces::bind_quic_endpoint(server, cfg.addr, cfg.interface.as_deref())?;
        let local = endpoint.local_addr()?;
        let stats = Arc::new(DohStats::default());
        let (stop, rx) = watch::channel(false);
        let task = tokio::spawn(accept_loop(
            endpoint.clone(),
            Arc::new(cfg.clone()),
            handler,
            Arc::clone(&stats),
            rx,
        ));
        Ok(Self {
            endpoint,
            local,
            stats,
            stop,
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// The same counters as the HTTP/2 listener (summed into `wayline_doh_*`).
    pub fn stats_handle(&self) -> Arc<DohStats> {
        Arc::clone(&self.stats)
    }

    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        self.endpoint.set_server_config(None);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
        self.endpoint.close(NO_ERROR, b"shutting down");
        self.task.abort();
    }
}

async fn accept_loop<H: QueryHandler>(
    endpoint: quinn::Endpoint,
    cfg: Arc<Doh3Config>,
    handler: Arc<H>,
    stats: Arc<DohStats>,
    mut stop: watch::Receiver<bool>,
) {
    // REQ: DNS-004 (ADR-259) — the same three bounds as the DoQ listener (see `quic_limits`):
    // pending handshakes have places of their own, and an established connection takes one of the
    // `max_connections` places when its handshake is done.
    let slots = Arc::new(tokio::sync::Semaphore::new(cfg.max_connections.max(1)));
    let pending_capacity = cfg.max_pending_handshakes.max(1);
    let pending = Arc::new(tokio::sync::Semaphore::new(pending_capacity));
    let per_address = crate::peer_limit::PeerLimit::new(cfg.max_connections_per_address);
    loop {
        let incoming = tokio::select! {
            _ = stop.changed() => return,
            i = endpoint.accept() => i,
        };
        let Some(incoming) = incoming else { return };
        // REQ: DNS-004 — the same cap as the HTTP/2 listener: with every place taken, a connection
        // is refused before its handshake costs anything.
        if slots.available_permits() == 0 {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            incoming.refuse();
            continue;
        }
        // REQ: DNS-004 (ADR-259) — with the pending places at least half in use, an address not
        // yet validated is sent a Retry (stateless: no place, no handshake work) and takes a
        // pending place only when it comes back with the token.
        let Some(incoming) =
            quic_limits::admit(incoming, pending_capacity, pending.available_permits())
        else {
            stats.retries.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let Ok(pending_place) = Arc::clone(&pending).try_acquire_owned() else {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            incoming.refuse();
            continue;
        };
        let (cfg, handler, stats) = (Arc::clone(&cfg), Arc::clone(&handler), Arc::clone(&stats));
        let (slots, per_address) = (Arc::clone(&slots), Arc::clone(&per_address));
        tokio::spawn(async move {
            let peer = incoming.remote_address();
            let conn = match quic_limits::complete(incoming, cfg.handshake_timeout).await {
                Handshake::Done(c) => c,
                Handshake::Failed(e) => {
                    stats.tls_failed.fetch_add(1, Ordering::Relaxed);
                    debug!(%peer, error = %e, "doh3 handshake failed");
                    return;
                }
                Handshake::TimedOut => {
                    stats.tls_failed.fetch_add(1, Ordering::Relaxed);
                    debug!(%peer, "doh3 handshake given up");
                    return;
                }
            };
            drop(pending_place);
            let Ok(permit) = slots.try_acquire_owned() else {
                stats.rejected.fetch_add(1, Ordering::Relaxed);
                conn.close(EXCESSIVE_LOAD, b"too many connections");
                return;
            };
            // The handshake proved the address (it is the client's now).
            let Some(_place) = per_address.acquire(conn.remote_address().ip()) else {
                stats.rejected_per_address.fetch_add(1, Ordering::Relaxed);
                conn.close(EXCESSIVE_LOAD, b"too many connections");
                return;
            };
            stats.accepted.fetch_add(1, Ordering::Relaxed);
            let sni_id = conn
                .handshake_data()
                .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                .and_then(|d| d.server_name.clone())
                .and_then(|sni| cfg.tls.client_id(&sni));
            let handle = conn.clone();
            // The HTTP/3 set-up (the control streams) has the handshake's time limit too.
            let built = tokio::time::timeout(
                cfg.handshake_timeout,
                h3::server::builder()
                    .max_field_section_size(u64::from(H2_MAX_HEADER_LIST_SIZE))
                    .build::<_, Bytes>(h3_quinn::Connection::new(conn)),
            )
            .await;
            let Ok(Ok(mut h3)) = built else {
                handle.close(NO_ERROR, b"no HTTP/3 set-up");
                return;
            };
            serve_requests(&mut h3, &handle, &cfg, peer, sni_id, &handler, &stats).await;
            drop(permit);
        });
    }
}

/// Takes the requests of one connection, each in its own task. The tasks end with the connection
/// (the set aborts them when it is dropped), and a connection with no request open for
/// `idle_timeout` is closed.
async fn serve_requests<H: QueryHandler>(
    h3: &mut h3::server::Connection<h3_quinn::Connection, Bytes>,
    conn: &quinn::Connection,
    cfg: &Arc<Doh3Config>,
    peer: SocketAddr,
    sni_id: Option<ClientId>,
    handler: &Arc<H>,
    stats: &Arc<DohStats>,
) {
    let limit = cfg.idle_timeout;
    let mut requests = JoinSet::new();
    loop {
        let accept = h3.accept();
        tokio::pin!(accept);
        let idle = tokio::time::sleep(limit);
        tokio::pin!(idle);
        let resolver = loop {
            tokio::select! {
                r = &mut accept => match r {
                    Ok(Some(resolver)) => break resolver,
                    _ => return,
                },
                // REQ: DNS-004 (ADR-259) — quinn's own idle timer restarts on every packet, a
                // PING included, so a connection with nothing open is closed here.
                () = &mut idle => {
                    while requests.try_join_next().is_some() {}
                    if requests.is_empty() {
                        stats.idle_closed.fetch_add(1, Ordering::Relaxed);
                        conn.close(NO_ERROR, b"idle");
                        return;
                    }
                    idle.as_mut().reset(tokio::time::Instant::now() + limit);
                }
                Some(_) = requests.join_next(), if !requests.is_empty() => {
                    idle.as_mut().reset(tokio::time::Instant::now() + limit);
                }
            }
        };
        // Finished request tasks are taken out of the set before another one is added, so it holds
        // the requests that are open and no more.
        while requests.try_join_next().is_some() {}
        let (cfg, handler, stats) = (Arc::clone(cfg), Arc::clone(handler), Arc::clone(stats));
        requests.spawn(async move {
            // REQ: DNS-004 (ADR-259) — the request's headers have the request deadline.
            let Ok(Ok((req, stream))) =
                tokio::time::timeout(cfg.request_deadline, resolver.resolve_request()).await
            else {
                return;
            };
            serve(req, stream, &cfg, peer, sni_id, handler.as_ref(), &stats).await;
        });
    }
}

async fn serve<H: QueryHandler + ?Sized>(
    req: hyper::Request<()>,
    mut stream: H3Stream,
    cfg: &Doh3Config,
    peer: SocketAddr,
    sni_id: Option<ClientId>,
    handler: &H,
    stats: &DohStats,
) {
    stats.requests.fetch_add(1, Ordering::Relaxed);
    let result = answer(&req, &mut stream, cfg, peer, sni_id, handler).await;
    let (resp, answered) = match result {
        Ok((body, max_age)) => {
            stats.replies.fetch_add(1, Ordering::Relaxed);
            let mut r = hyper::Response::new(());
            let h = r.headers_mut();
            h.insert(CONTENT_TYPE, HeaderValue::from_static(DNS_MESSAGE));
            if let Ok(v) = HeaderValue::from_str(&format!("max-age={max_age}")) {
                h.insert(CACHE_CONTROL, v);
            }
            ((r, Some(body)), true)
        }
        Err(code) => {
            if code.is_client_error() {
                stats.bad_requests.fetch_add(1, Ordering::Relaxed);
            }
            let mut r = hyper::Response::new(());
            *r.status_mut() = code;
            if code == StatusCode::METHOD_NOT_ALLOWED {
                r.headers_mut()
                    .insert(ALLOW, HeaderValue::from_static("GET, POST"));
            }
            ((r, None), false)
        }
    };
    if send_answer(&mut stream, resp.0, resp.1, cfg.request_deadline)
        .await
        .is_err()
    {
        // The client doesn't take its answer, or the stream is gone: reset both directions, which
        // frees the stream (dropping it would only finish it).
        stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
        stream.stop_sending(h3::error::Code::H3_REQUEST_CANCELLED);
    } else if !answered {
        // An error status: the rest of the request, if any, is not read.
        stream.stop_sending(h3::error::Code::H3_NO_ERROR);
    }
}

/// REQ: DNS-004 (ADR-259) — sends a response with the `doh` listener's answer deadline: each step
/// (the headers, each part of the body of at most `ANSWER_PART` bytes, the end) has `deadline` to
/// be taken, so a slow client that keeps taking its answer is not cut off.
async fn send_answer(
    stream: &mut H3Stream,
    resp: hyper::Response<()>,
    body: Option<Vec<u8>>,
    deadline: Duration,
) -> Result<(), ()> {
    tokio::time::timeout(deadline, stream.send_response(resp))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if let Some(body) = body {
        let mut left = Bytes::from(body);
        while !left.is_empty() {
            let part = left.split_to(left.len().min(ANSWER_PART));
            tokio::time::timeout(deadline, stream.send_data(part))
                .await
                .map_err(|_| ())?
                .map_err(|_| ())?;
        }
    }
    tokio::time::timeout(deadline, stream.finish())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

/// The whole body of a request, or the status to answer: an error on the stream is an error, not
/// the end of the body.
async fn read_body(stream: &mut H3Stream) -> Result<Vec<u8>, StatusCode> {
    let mut body = Vec::new();
    loop {
        match stream.recv_data().await {
            Ok(Some(mut chunk)) => {
                if body.len() + chunk.remaining() > MAX_MSG {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                while chunk.has_remaining() {
                    let part = chunk.chunk();
                    body.extend_from_slice(part);
                    let n = part.len();
                    chunk.advance(n);
                }
            }
            Ok(None) => return Ok(body),
            Err(_) => return Err(StatusCode::BAD_REQUEST),
        }
    }
}

/// The DNS answer for a request, or the status to send.
async fn answer<H: QueryHandler + ?Sized>(
    req: &hyper::Request<()>,
    stream: &mut H3Stream,
    cfg: &Doh3Config,
    peer: SocketAddr,
    sni_id: Option<ClientId>,
    handler: &H,
) -> Result<(Vec<u8>, u32), StatusCode> {
    let path_id = route(&cfg.path, req.uri().path())?;
    let msg = match *req.method() {
        Method::GET => get_message(req.uri().query())?,
        Method::POST => {
            let ct = req
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok());
            if !is_dns_message(ct) {
                return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }
            // REQ: DNS-004 (ADR-259) — the whole body within the request deadline, else 408, as
            // on the `doh` listener (ADR-215).
            match tokio::time::timeout(cfg.request_deadline, read_body(stream)).await {
                Ok(body) => body?,
                Err(_) => return Err(StatusCode::REQUEST_TIMEOUT),
            }
        }
        _ => return Err(StatusCode::METHOD_NOT_ALLOWED),
    };
    let meta = RequestMeta {
        peer,
        local: None,
        transport: Transport::Doh,
        client_id: path_id.or(sni_id),
    };
    resolve(handler, &msg, &meta).await
}
