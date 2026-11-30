//! REQ: DNS-003 (ADR-215) — DoH requests have a deadline and idle connections close, like the
//! DoT listener's ("Slow and silent clients" in docs/running.md), end to end against a real
//! listener with a test CA. A raw HTTP/2 client (frames written by hand) plays a client that
//! never makes room for its answers, one that never finishes its POST, and one that stays idle
//! while it answers every PING; and also clients that must not notice: a slow reader that keeps
//! taking its answer, and a connection reused after a pause.
//!
//! These unit tests run with the smaller limits `doh.rs` sets under `cfg(test)`: a request
//! waits at most 1 s on its client, a connection with no request closes after 3 s, a connection
//! the listener ends has 1 s for its other requests, and the watch looks every 50 ms. So a
//! stalled request ends its connection after about 2.1 s, an idle one after about 3.1 s;
//! [`BOUND`] leaves room for a loaded machine.

use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// Within this, a stalled request or an idle connection must have ended its connection.
const BOUND: Duration = Duration::from_secs(6);

fn fixture(name: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

fn query(id: u16) -> Vec<u8> {
    let mut m = id.to_be_bytes().to_vec();
    m.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    m
}

/// `len` bytes that start with the query's header (an answer the handler makes up).
fn answer_of(req: &[u8], len: usize) -> Vec<u8> {
    let mut r = vec![0u8; len.max(12)];
    r[..2].copy_from_slice(&req[..2]);
    r[2] = 0x81;
    r[3] = 0x80;
    r
}

fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            s.push(char::from(
                A[usize::try_from((n >> (18 - 6 * i)) & 63).unwrap()],
            ));
        }
    }
    s
}

/// A listener whose handler answers every query with `len` bytes (after the handler's future,
/// so any size works); one connection per client address, so a held connection keeps the next
/// one out. Returns the handler too: its count of owners says when a connection's state is gone.
#[allow(clippy::type_complexity)]
fn server(
    len: usize,
) -> (
    DohServer,
    Arc<impl Fn(&[u8], &RequestMeta, &mut [u8]) -> Response + Send + Sync + 'static>,
) {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = DohConfig::new("127.0.0.1:0".parse().unwrap(), store);
    cfg.max_connections_per_address = 1;
    let handler = Arc::new(move |req: &[u8], _: &RequestMeta, _: &mut [u8]| {
        let a = answer_of(req, len);
        Response::Deferred(Box::pin(async move { Some(a) }))
    });
    let server = DohServer::bind(cfg, Arc::clone(&handler)).unwrap();
    (server, handler)
}

async fn connect(
    addr: SocketAddr,
    alpn: &[u8],
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    let tcp = TcpStream::connect(addr).await?;
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from("dns.test").unwrap(), tcp)
        .await
}

type Client = hyper::client::conn::http2::SendRequest<http_body_util::Full<Bytes>>;

async fn client(addr: SocketAddr) -> Client {
    let tls = connect(addr, b"h2").await.unwrap();
    let (send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(conn);
    send
}

async fn get(c: &mut Client, id: u16) -> (u16, usize) {
    let req = hyper::Request::get(format!(
        "https://dns.test/dns-query?dns={}",
        b64url(&query(id))
    ))
    .body(http_body_util::Full::new(Bytes::new()))
    .unwrap();
    let r = c.send_request(req).await.unwrap();
    let st = r.status().as_u16();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (st, body.len())
}

/// While a connection from 127.0.0.1 is held, the address's one place is taken: another
/// connection is closed before its TLS handshake.
async fn place_taken(addr: SocketAddr) -> bool {
    connect(addr, b"h2").await.is_err()
}

/// The held connection is gone for good: its state was dropped (the handler is back to its
/// owners before the connection: the test and the listener), and the address's place is free
/// again, so a new connection is answered.
async fn released<T>(addr: SocketAddr, handler: &Arc<T>, owners: usize) {
    let t = Instant::now();
    while Arc::strong_count(handler) != owners {
        assert!(t.elapsed() < BOUND, "the connection's state is still held");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut c = loop {
        if let Ok(tls) = connect(addr, b"h2").await {
            let (send, conn) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                    .await
                    .unwrap();
            tokio::spawn(conn);
            break send;
        }
        assert!(t.elapsed() < BOUND, "the address's place is still taken");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(get(&mut c, 99).await.0, 200, "a new connection is answered");
}

// ---- A raw HTTP/2 client: frames written and read by hand (RFC 9113 §4, §6). ----

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const SETTINGS: u8 = 0x4;
const PING: u8 = 0x6;
const GOAWAY: u8 = 0x7;
const WINDOW_UPDATE: u8 = 0x8;
const ACK: u8 = 0x1;
const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const NO_ERROR: u32 = 0;

#[derive(Debug)]
struct H2Frame {
    kind: u8,
    flags: u8,
    stream: u32,
    payload: Vec<u8>,
}

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap();
    let mut f = len.to_be_bytes()[1..].to_vec();
    f.extend_from_slice(&[kind, flags]);
    f.extend_from_slice(&stream.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

type Raw = tokio_rustls::client::TlsStream<TcpStream>;

async fn read_frame(s: &mut Raw) -> Option<H2Frame> {
    let mut h = [0u8; 9];
    s.read_exact(&mut h).await.ok()?;
    let mut payload = vec![0; usize::try_from(u32::from_be_bytes([0, h[0], h[1], h[2]])).ok()?];
    s.read_exact(&mut payload).await.ok()?;
    Some(H2Frame {
        kind: h[3],
        flags: h[4],
        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7FFF_FFFF,
        payload,
    })
}

/// An HPACK string literal (no Huffman), its length on a 7-bit prefix.
fn literal(b: &mut Vec<u8>, s: &str) {
    let mut n = s.len();
    if n < 127 {
        b.push(u8::try_from(n).unwrap());
    } else {
        b.push(127);
        n -= 127;
        while n >= 128 {
            b.push(u8::try_from(n % 128).unwrap() | 0x80);
            n /= 128;
        }
        b.push(u8::try_from(n).unwrap());
    }
    b.extend_from_slice(s.as_bytes());
}

/// A request's header block: `:method`, `:scheme https` and `:path` (a POST also
/// `content-type: application/dns-message`), static-table names, values never indexed.
fn request(post: bool, path: &str) -> Vec<u8> {
    let mut b = vec![if post { 0x83 } else { 0x82 }, 0x87, 0x04];
    literal(&mut b, path);
    if post {
        b.extend_from_slice(&[0x0F, 0x10]);
        literal(&mut b, "application/dns-message");
    }
    b
}

/// A GET for `query(id)` on `stream`, whole (`END_STREAM`).
fn get_frame(stream: u32, id: u16) -> Vec<u8> {
    let path = format!("/dns-query?dns={}", b64url(&query(id)));
    frame(
        HEADERS,
        END_HEADERS | END_STREAM,
        stream,
        &request(false, &path),
    )
}

/// A raw connection past both prefaces, once the listener has opened its connection window
/// (1 MiB, ADR-212); `window` is the client's initial stream window (0: the listener may send
/// no answer until the client makes room).
async fn raw(addr: SocketAddr, window: u32) -> Raw {
    let mut s = connect(addr, b"h2").await.unwrap();
    let mut hello = PREFACE.to_vec();
    let mut setting = 0x4u16.to_be_bytes().to_vec();
    setting.extend_from_slice(&window.to_be_bytes());
    hello.extend(frame(SETTINGS, 0, 0, &setting));
    s.write_all(&hello).await.unwrap();
    let f = timeout(BOUND, read_frame(&mut s)).await.unwrap().unwrap();
    assert_eq!((f.kind, f.flags & ACK), (SETTINGS, 0), "{f:?}");
    s.write_all(&frame(SETTINGS, ACK, 0, &[])).await.unwrap();
    timeout(BOUND, async {
        loop {
            let f = read_frame(&mut s).await.unwrap();
            if f.kind == WINDOW_UPDATE && f.stream == 0 {
                break;
            }
        }
    })
    .await
    .expect("the listener opens its connection window");
    s
}

/// Reads until the listener closes the connection, answering every PING as a live client does;
/// the error codes of the GOAWAYs it sent, and how long that took. Panics past [`BOUND`].
async fn closed_answering_pings(s: &mut Raw) -> (Vec<u32>, Duration) {
    let t = Instant::now();
    let goaways = timeout(BOUND, async {
        let mut goaways = Vec::new();
        while let Some(f) = read_frame(s).await {
            if f.kind == PING && f.flags & ACK == 0 {
                let pong = frame(PING, ACK, 0, &f.payload);
                if s.write_all(&pong).await.is_err() {
                    break;
                }
            } else if f.kind == GOAWAY {
                goaways.push(u32::from_be_bytes(f.payload[4..8].try_into().unwrap()));
            }
        }
        goaways
    })
    .await
    .expect("the listener closes the connection within the bound");
    eprintln!("closed after {:?}; GOAWAY codes {goaways:?}", t.elapsed());
    (goaways, t.elapsed())
}

/// Scenario s08a: 20 GETs on a connection whose client never makes room for an answer (stream
/// window 0) but answers every PING. The listener ends the connection (GOAWAY `NO_ERROR`, then
/// a close once its grace is over), and everything the connection held is released.
#[tokio::test]
async fn dns_003_a_connection_whose_client_never_makes_room_for_its_answers_is_closed() {
    let (server, handler) = server(100);
    let addr = server.local_addr();
    let owners = Arc::strong_count(&handler);
    let mut s = raw(addr, 0).await;
    let mut gets = Vec::new();
    for i in 0..20u16 {
        gets.extend(get_frame(1 + 2 * u32::from(i), i));
    }
    s.write_all(&gets).await.unwrap();
    assert!(
        place_taken(addr).await,
        "the held connection has the address's place"
    );
    let (goaways, took) = closed_answering_pings(&mut s).await;
    assert!(goaways.contains(&NO_ERROR), "{goaways:?} after {took:?}");
    released(addr, &handler, owners).await;
    let stats = server.stats_handle();
    assert_eq!(stats.stalled_closed.load(Relaxed), 1); // ADR-215 counter
    server.shutdown().await;
}

/// Scenario s08b: the same with 60,000-byte answers, 4 streams.
#[tokio::test]
async fn dns_003_large_answers_the_client_never_makes_room_for_close_the_connection() {
    let (server, handler) = server(60_000);
    let addr = server.local_addr();
    let owners = Arc::strong_count(&handler);
    let mut s = raw(addr, 0).await;
    let mut gets = Vec::new();
    for i in 0..4u16 {
        gets.extend(get_frame(1 + 2 * u32::from(i), i));
    }
    s.write_all(&gets).await.unwrap();
    let (goaways, took) = closed_answering_pings(&mut s).await;
    assert!(goaways.contains(&NO_ERROR), "{goaways:?} after {took:?}");
    released(addr, &handler, owners).await;
    server.shutdown().await;
}

/// Scenario s14: 4 POSTs of 65,000 body bytes each (within the windows the listener gives)
/// that never end. The listener ends the connection and releases it.
#[tokio::test]
async fn dns_003_posts_whose_body_never_ends_close_the_connection() {
    let (server, handler) = server(100);
    let addr = server.local_addr();
    let owners = Arc::strong_count(&handler);
    let mut s = raw(addr, 65_535).await;
    let body = vec![0u8; 65_000];
    for i in 0..4u32 {
        let stream = 1 + 2 * i;
        let mut out = frame(HEADERS, END_HEADERS, stream, &request(true, "/dns-query"));
        for part in body.chunks(16_000) {
            out.extend(frame(DATA, 0, stream, part));
        }
        s.write_all(&out).await.unwrap();
    }
    assert!(
        place_taken(addr).await,
        "the held connection has the address's place"
    );
    let (goaways, took) = closed_answering_pings(&mut s).await;
    assert!(goaways.contains(&NO_ERROR), "{goaways:?} after {took:?}");
    released(addr, &handler, owners).await;
    server.shutdown().await;
}

/// The HTTP/1.1 path of the same listener: a POST whose body never ends closes its connection
/// too.
#[tokio::test]
async fn dns_003_an_http1_post_whose_body_never_ends_closes_the_connection() {
    let (server, handler) = server(100);
    let addr = server.local_addr();
    let owners = Arc::strong_count(&handler);
    let mut s = connect(addr, b"http/1.1").await.unwrap();
    let mut req = b"POST /dns-query HTTP/1.1\r\nhost: dns.test\r\ncontent-type: application/dns-message\r\ncontent-length: 65000\r\n\r\n".to_vec();
    req.extend_from_slice(&[0u8; 1_000]);
    s.write_all(&req).await.unwrap();
    let t = Instant::now();
    let read = timeout(BOUND, async {
        let mut buf = [0u8; 1024];
        while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
    })
    .await;
    assert!(read.is_ok(), "still open after {:?}", t.elapsed());
    eprintln!("HTTP/1.1 connection closed after {:?}", t.elapsed());
    released(addr, &handler, owners).await;
    server.shutdown().await;
}

/// A connection with no request on it is closed even though its client answers every PING, and
/// not before the idle limit (3 s here): one GET is answered first.
#[tokio::test]
async fn dns_003_an_idle_connection_that_answers_pings_is_closed() {
    let (server, handler) = server(100);
    let addr = server.local_addr();
    let owners = Arc::strong_count(&handler);
    let mut s = raw(addr, 65_535).await;
    s.write_all(&get_frame(1, 7)).await.unwrap();
    timeout(BOUND, async {
        loop {
            let f = read_frame(&mut s).await.unwrap();
            if f.kind == DATA && f.stream == 1 && f.flags & END_STREAM != 0 {
                break;
            }
        }
    })
    .await
    .expect("the GET is answered");
    let (goaways, took) = closed_answering_pings(&mut s).await;
    assert!(goaways.contains(&NO_ERROR), "{goaways:?} after {took:?}");
    assert!(took >= Duration::from_secs(2), "closed too soon: {took:?}");
    released(addr, &handler, owners).await;
    let stats = server.stats_handle();
    assert_eq!(stats.idle_closed.load(Relaxed), 1); // ADR-215 counter
    server.shutdown().await;
}

/// A slow reader that keeps taking its 60,000-byte answer (room for 4,096 bytes every 150 ms,
/// about 2.2 s in all, more than twice the request deadline here) gets all of it, and the
/// connection stays.
#[tokio::test]
async fn dns_003_a_slow_reader_that_keeps_taking_its_answer_gets_all_of_it() {
    let (server, _handler) = server(60_000);
    let mut s = raw(server.local_addr(), 4096).await;
    s.write_all(&get_frame(1, 3)).await.unwrap();
    let t = Instant::now();
    let (got, goaways) = timeout(BOUND, async {
        let (mut got, mut since, mut goaways) = (0usize, 0usize, Vec::new());
        loop {
            let f = read_frame(&mut s).await.expect("the connection stays open");
            match f.kind {
                DATA if f.stream == 1 => {
                    got += f.payload.len();
                    since += f.payload.len();
                    if f.flags & END_STREAM != 0 {
                        return (got, goaways);
                    }
                    if since >= 4096 {
                        since -= 4096;
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let more = 4096u32.to_be_bytes();
                        let mut out = frame(WINDOW_UPDATE, 0, 1, &more);
                        out.extend(frame(WINDOW_UPDATE, 0, 0, &more));
                        s.write_all(&out).await.unwrap();
                    }
                }
                PING if f.flags & ACK == 0 => {
                    s.write_all(&frame(PING, ACK, 0, &f.payload)).await.unwrap();
                }
                GOAWAY => goaways.push(f.payload),
                _ => {}
            }
        }
    })
    .await
    .expect("the whole answer arrives");
    assert_eq!(got, 60_000);
    eprintln!("60,000 bytes taken in {:?}", t.elapsed());
    assert!(goaways.is_empty(), "{goaways:?}");
    assert!(
        t.elapsed() > Duration::from_millis(1500),
        "{:?}",
        t.elapsed()
    );
    server.shutdown().await;
}

/// A connection kept between requests, as a browser keeps one, is used again after a pause
/// shorter than the idle limit (1.5 s of 3 s here).
#[tokio::test]
async fn dns_003_a_connection_kept_between_requests_is_used_again() {
    let (server, _handler) = server(100);
    let stats = server.stats_handle();
    let mut c = client(server.local_addr()).await;
    assert_eq!(get(&mut c, 1).await.0, 200);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(get(&mut c, 2).await.0, 200);
    assert_eq!(stats.accepted.load(Relaxed), 1, "the same connection");
    server.shutdown().await;
}
