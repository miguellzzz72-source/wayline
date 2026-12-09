//! DNS-004 (T7.8) — DoH over HTTP/3 end to end against a real listener with the test CA:
//! GET and POST, client IDs from the path and SNI, errors, and `Alt-Svc` on the HTTP/2 side.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::{HandshakeKind, NamedGroup};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use wayline_net::{CertStore, Doh3Config, Doh3Server, RequestMeta, Response, Transport};

mod support;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

type Seen = Arc<Mutex<Vec<(Option<String>, Transport)>>>;

fn handler(seen: Seen) -> impl Fn(&[u8], &RequestMeta, &mut [u8]) -> Response + Send + Sync {
    move |req: &[u8], meta: &RequestMeta, out: &mut [u8]| {
        seen.lock().unwrap().push((
            meta.client_id.map(|c| c.as_str().to_owned()),
            meta.transport,
        ));
        let q = &req[12..];
        let mut r = vec![req[0], req[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        r.extend_from_slice(q);
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 1, 2, 3, 4]);
        out[..r.len()].copy_from_slice(&r);
        Response::Ready(r.len())
    }
}

fn query() -> Vec<u8> {
    let mut m = vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    m
}

fn b64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            s.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    s
}

type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

async fn connect(addr: std::net::SocketAddr, sni: &str) -> Sender {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls).unwrap(),
    )));
    let conn = ep.connect(addr, sni).unwrap().await.unwrap();
    let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    send
}

/// `(status, body)` for one request.
async fn request(
    send: &mut Sender,
    method: &str,
    path: &str,
    ct: Option<&str>,
    body: Option<Vec<u8>>,
) -> (u16, Vec<u8>) {
    let mut req = hyper::Request::builder()
        .method(method)
        .uri(format!("https://dns.test{path}"));
    if let Some(c) = ct {
        req = req.header("content-type", c);
    }
    let mut s = send.send_request(req.body(()).unwrap()).await.unwrap();
    if let Some(b) = body {
        s.send_data(Bytes::from(b)).await.unwrap();
    }
    s.finish().await.unwrap();
    let resp = s.recv_response().await.unwrap();
    let mut out = Vec::new();
    while let Some(mut chunk) = s.recv_data().await.unwrap() {
        while chunk.has_remaining() {
            let part = chunk.chunk().to_vec();
            chunk.advance(part.len());
            out.extend_from_slice(&part);
        }
    }
    (resp.status().as_u16(), out)
}

/// REQ: DNS-004 — GET and POST over HTTP/3, client IDs from the path (winning) and SNI, and
/// the same error statuses as HTTP/2.
#[tokio::test]
async fn dns_004_doh3_get_post_client_ids_and_errors() {
    let seen: Seen = Arc::default();
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let server = Doh3Server::bind(
        &Doh3Config::new("127.0.0.1:0".parse().unwrap(), store),
        Arc::new(handler(Arc::clone(&seen))),
    )
    .unwrap();
    let mut send = connect(server.local_addr(), "tablet.dns.test").await;

    let get = format!("/dns-query?dns={}", b64url(&query()));
    let (st, body) = request(&mut send, "GET", &get, None, None).await;
    assert_eq!(st, 200);
    assert_eq!(&body[body.len() - 4..], &[1, 2, 3, 4]);
    let (st, _) = request(
        &mut send,
        "POST",
        "/dns-query/kids",
        Some("application/dns-message"),
        Some(query()),
    )
    .await;
    assert_eq!(st, 200);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen[0],
            (Some("tablet".into()), Transport::Doh),
            "SNI client ID"
        );
        assert_eq!(seen[1].0.as_deref(), Some("kids"), "the path's ID wins");
    }
    assert_eq!(
        request(&mut send, "GET", "/elsewhere", None, None).await.0,
        404
    );
    assert_eq!(
        request(&mut send, "GET", "/dns-query?dns=!!", None, None)
            .await
            .0,
        400
    );
    assert_eq!(
        request(
            &mut send,
            "POST",
            "/dns-query",
            Some("text/plain"),
            Some(query())
        )
        .await
        .0,
        415
    );
    assert_eq!(
        request(&mut send, "PUT", "/dns-query", None, None).await.0,
        405
    );
    let stats = server.stats_handle();
    assert_eq!(stats.replies.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(
        stats
            .bad_requests
            .load(std::sync::atomic::Ordering::Relaxed),
        4
    );
    server.shutdown().await;
}

/// The TLS config of a client whose crypto provider offers classic X25519 for the key exchange and
/// nothing else, as a peer without ML-KEM does.
fn classic_only_tls() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let usual = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let mut provider = (**usual.crypto_provider()).clone();
    provider
        .kx_groups
        .retain(|g| g.name() == rustls::NamedGroup::X25519);
    assert_eq!(provider.kx_groups.len(), 1);
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    Arc::new(tls)
}

/// REQ: DNS-004 (ADR-247) — a client whose crypto provider offers classic X25519 for the key
/// exchange and nothing else (a peer without ML-KEM) still connects over HTTP/3 and is answered.
/// quinn doesn't report the key-exchange group or the handshake kind, so the same client TLS
/// config also runs against the listener's own server TLS config in memory: X25519, in a plain
/// full handshake on both ends (no `HelloRetryRequest`). What quinn does report is the protocol the
/// connection agreed: `h3`.
#[tokio::test]
async fn dns_004_doh3_answers_a_client_with_classic_x25519_only() {
    let seen: Seen = Arc::default();
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let server = Doh3Server::bind(
        &Doh3Config::new("127.0.0.1:0".parse().unwrap(), Arc::clone(&store)),
        Arc::new(handler(Arc::clone(&seen))),
    )
    .unwrap();
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(classic_only_tls()).unwrap(),
    )));
    let conn = ep
        .connect(server.local_addr(), "tablet.dns.test")
        .unwrap()
        .await
        .unwrap();
    let agreed = conn
        .handshake_data()
        .unwrap()
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .unwrap();
    assert_eq!(agreed.protocol.as_deref(), Some(&b"h3"[..]));
    let (mut driver, mut send) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
    });
    let get = format!("/dns-query?dns={}", b64url(&query()));
    let (st, body) = request(&mut send, "GET", &get, None, None).await;
    assert_eq!(st, 200);
    assert_eq!(&body[body.len() - 4..], &[1, 2, 3, 4]);
    server.shutdown().await;

    assert_eq!(
        support::quic_negotiation(classic_only_tls(), store.server_config(&[b"h3"]).unwrap()),
        support::Negotiated {
            group: Some(NamedGroup::X25519),
            client_kind: Some(HandshakeKind::Full),
            server_kind: Some(HandshakeKind::Full),
        }
    );
}

// ---- ADR-259: pending handshakes, idle connections, request deadlines, header size ----

use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use wayline_net::DohStats;

fn server_with(
    tweak: impl FnOnce(&mut Doh3Config),
    handler: impl Fn(&[u8], &RequestMeta, &mut [u8]) -> Response + Send + Sync + 'static,
) -> (Doh3Server, SocketAddr, Arc<DohStats>) {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = Doh3Config::new("127.0.0.1:0".parse().unwrap(), store);
    tweak(&mut cfg);
    let s = Doh3Server::bind(&cfg, Arc::new(handler)).unwrap();
    let (addr, stats) = (s.local_addr(), s.stats_handle());
    (s, addr, stats)
}

/// A QUIC endpoint speaking `h3`, with its transport settings changed by `tweak`.
fn endpoint_with(tweak: impl FnOnce(&mut quinn::TransportConfig)) -> quinn::Endpoint {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut cc = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let mut transport = quinn::TransportConfig::default();
    tweak(&mut transport);
    cc.transport_config(Arc::new(transport));
    ep.set_default_client_config(cc);
    ep
}

/// A raw HTTP/3 connection: the QUIC connection and its control stream (an empty SETTINGS), kept
/// so it stays open.
async fn raw(
    addr: SocketAddr,
    tweak: impl FnOnce(&mut quinn::TransportConfig),
) -> (quinn::Endpoint, quinn::Connection, quinn::SendStream) {
    let ep = endpoint_with(tweak);
    let conn = ep.connect(addr, "dns.test").unwrap().await.unwrap();
    let mut control = conn.open_uni().await.unwrap();
    control.write_all(&[0x00, 0x04, 0x00]).await.unwrap();
    (ep, conn, control)
}

/// An integer with an `n`-bit prefix (RFC 7541 §5.1, as QPACK uses it), the first byte's other bits
/// being `first`.
fn prefixed(first: u8, n: u8, mut v: usize) -> Vec<u8> {
    let max = (1usize << n) - 1;
    if v < max {
        return vec![first | u8::try_from(v).unwrap()];
    }
    let mut out = vec![first | u8::try_from(max).unwrap()];
    v -= max;
    while v >= 128 {
        out.push(u8::try_from(v % 128).unwrap() | 0x80);
        v /= 128;
    }
    out.push(u8::try_from(v).unwrap());
    out
}

fn quic_varint(v: usize) -> Vec<u8> {
    if v < 64 {
        vec![u8::try_from(v).unwrap()]
    } else if v < 16_384 {
        (0x4000u16 | u16::try_from(v).unwrap())
            .to_be_bytes()
            .to_vec()
    } else {
        (0x8000_0000u32 | u32::try_from(v).unwrap())
            .to_be_bytes()
            .to_vec()
    }
}

/// The HEADERS frame of `GET path`, with one more header of `filler` bytes when `filler > 0`.
fn raw_get(path: &str, filler: usize) -> Vec<u8> {
    let mut b = vec![0, 0, 0xD1, 0xD7]; // required insert count 0, base 0; GET; https
    b.extend(prefixed(0x50, 4, 0)); // :authority
    b.extend(prefixed(0, 7, 8));
    b.extend_from_slice(b"dns.test");
    b.extend(prefixed(0x50, 4, 1)); // :path
    b.extend(prefixed(0, 7, path.len()));
    b.extend_from_slice(path.as_bytes());
    if filler > 0 {
        b.extend(prefixed(0x20, 3, 1)); // a literal name, 1 byte
        b.push(b'x');
        b.extend(prefixed(0, 7, filler));
        b.extend(std::iter::repeat_n(b'a', filler));
    }
    let mut f = vec![0x01];
    f.extend(quic_varint(b.len()));
    f.extend(b);
    f
}

fn get_path() -> String {
    format!("/dns-query?dns={}", b64url(&query()))
}

/// REQ: DNS-004 (ADR-259) — request headers are bounded like the `doh` listener's: past 16 KiB the
/// request is answered 431 and never reaches the resolver.
#[tokio::test]
async fn dns_004_doh3_request_headers_are_bounded() {
    let seen: Seen = Arc::default();
    let (s, addr, stats) = server_with(|_| {}, handler(Arc::clone(&seen)));
    let (_ep, conn, _control) = raw(addr, |_| {}).await;
    // A request of the same shape with small headers is answered (the frame builder is right).
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&raw_get(&get_path(), 0)).await.unwrap();
    send.finish().unwrap();
    let ok = tokio::time::timeout(Duration::from_secs(3), recv.read_to_end(100_000))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(ok.len(), 0);
    assert_eq!(seen.lock().unwrap().len(), 1);
    // The same with 40,000 bytes of one more header is not.
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&raw_get(&get_path(), 40_000)).await.unwrap();
    send.finish().unwrap();
    let r = tokio::time::timeout(Duration::from_secs(3), recv.read_to_end(100_000))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.first(), Some(&0x01), "a HEADERS frame (the 431)");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "it never reached the resolver"
    );
    assert_eq!(stats.requests.load(Relaxed), 1);
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — the header list is counted as on the `doh` listener (each field's name
/// and value plus 32 bytes, as RFC 9114 §4.2.2 and h3 count): a list of exactly 16 KiB reaches the
/// resolver and one byte more is answered 431 without reaching it.
#[tokio::test]
async fn dns_004_doh3_the_header_list_limit_is_16_kib_exactly() {
    let seen: Seen = Arc::default();
    let (s, addr, _stats) = server_with(|_| {}, handler(Arc::clone(&seen)));
    let (_ep, conn, _control) = raw(addr, |_| {}).await;
    let path = get_path();
    // :method GET (7 + 3), :scheme https (7 + 5), :authority dns.test (10 + 8), :path (5 + its
    // length) and the one more header `x` (1 + its value), each with 32 bytes of overhead.
    let others = (7 + 3 + 32) + (7 + 5 + 32) + (10 + 8 + 32) + (5 + path.len() + 32) + (1 + 32);
    let at = 16 * 1024 - others;
    for (filler, reaches) in [(at, true), (at + 1, false)] {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(&raw_get(&path, filler)).await.unwrap();
        send.finish().unwrap();
        let r = tokio::time::timeout(Duration::from_secs(3), recv.read_to_end(100_000))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.first(), Some(&0x01), "a HEADERS frame first");
        // The first field of the response's header block (after its two prefix bytes) is the
        // static-table entry `:status 200` (0xD9) for an answer; a 431 is a literal.
        assert_eq!(
            r.get(4) == Some(&0xD9),
            reaches,
            "filler {filler}: 200 only for a list within the limit (response {:02x?})",
            &r[..r.len().min(24)]
        );
        assert_eq!(seen.lock().unwrap().len(), usize::from(reaches));
        seen.lock().unwrap().clear();
    }
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — the stream window of a request is large enough for the largest POST
/// (a 64 KiB message): it is answered 200.
#[tokio::test]
async fn dns_004_doh3_a_post_of_the_largest_message_is_answered() {
    let lens = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&lens);
    let (s, addr, _stats) = server_with(
        |_| {},
        move |req: &[u8], _: &RequestMeta, out: &mut [u8]| {
            seen.lock().unwrap().push(req.len());
            out[..12].copy_from_slice(&[req[0], req[1], 0x81, 0x80, 0, 0, 0, 0, 0, 0, 0, 0]);
            Response::Ready(12)
        },
    );
    let mut send = connect(addr, "dns.test").await;
    let mut body = vec![0u8; 65_535];
    body[2] = 1; // a query's flags
    let (st, answer) = tokio::time::timeout(
        Duration::from_secs(5),
        request(
            &mut send,
            "POST",
            "/dns-query",
            Some("application/dns-message"),
            Some(body),
        ),
    )
    .await
    .expect("the answer within 5 s");
    assert_eq!(st, 200);
    assert_eq!(answer.len(), 12);
    assert_eq!(*lens.lock().unwrap(), vec![65_535]);
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — a request whose headers never finish is given up after the deadline.
#[tokio::test]
async fn dns_004_doh3_a_request_whose_headers_never_finish_is_given_up() {
    let (s, addr, _stats) = server_with(
        |c| c.request_deadline = Duration::from_millis(500),
        handler(Arc::default()),
    );
    let (_ep, conn, _control) = raw(addr, |_| {}).await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    // A HEADERS frame that says 32 bytes follow, and 3 do.
    send.write_all(&[0x01, 0x20, 0, 0, 0xD1]).await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(3), recv.read_to_end(1000)).await;
    assert!(r.is_ok(), "the server should end the stream");
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — a POST whose body doesn't come in time is answered 408, as on `doh`.
#[tokio::test]
async fn dns_004_doh3_a_post_body_that_does_not_come_is_answered_408() {
    let (s, addr, stats) = server_with(
        |c| c.request_deadline = Duration::from_millis(500),
        handler(Arc::default()),
    );
    let mut send = connect(addr, "dns.test").await;
    let req = hyper::Request::builder()
        .method("POST")
        .uri("https://dns.test/dns-query")
        .header("content-type", "application/dns-message")
        .body(())
        .unwrap();
    let mut st = send.send_request(req).await.unwrap();
    st.send_data(Bytes::from(vec![0u8; 5])).await.unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(3), st.recv_response())
        .await
        .expect("an answer within the deadline")
        .unwrap();
    assert_eq!(resp.status().as_u16(), 408);
    assert_eq!(stats.bad_requests.load(Relaxed), 1);
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — a request stream that is reset in the middle of its body is an error,
/// not the end of the body: the cut message is not resolved (the request is answered 400, counted
/// with the bad requests, and its stream is stopped).
#[tokio::test]
async fn dns_004_doh3_a_request_reset_midway_is_not_resolved() {
    let seen: Seen = Arc::default();
    let (s, addr, stats) = server_with(|_| {}, handler(Arc::clone(&seen)));
    let mut send = connect(addr, "dns.test").await;
    let req = hyper::Request::builder()
        .method("POST")
        .uri("https://dns.test/dns-query")
        .header("content-type", "application/dns-message")
        .body(())
        .unwrap();
    let mut st = send.send_request(req).await.unwrap();
    st.send_data(Bytes::from(query()[..20].to_vec()))
        .await
        .unwrap();
    // Let the headers and the part of the body arrive before the reset (a reset drops what has
    // not been delivered).
    tokio::time::sleep(Duration::from_millis(200)).await;
    st.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
    until("the cut request to be answered as a bad request", || {
        stats.bad_requests.load(Relaxed) == 1
    })
    .await;
    assert!(
        seen.lock().unwrap().is_empty(),
        "the cut message reached the resolver"
    );
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — an answer the client doesn't take is given up after the deadline, and
/// its stream is reset.
#[tokio::test]
async fn dns_004_doh3_an_answer_the_client_does_not_take_is_given_up() {
    // An answer of 5,000 bytes: more than the client has room for.
    let big = |req: &[u8], _: &RequestMeta, out: &mut [u8]| {
        let mut r = vec![req[0], req[1], 0x81, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
        r.resize(5000, 0);
        out[..r.len()].copy_from_slice(&r);
        Response::Ready(r.len())
    };
    let (s, addr, _stats) = server_with(|c| c.request_deadline = Duration::from_millis(500), big);
    let (_ep, conn, _control) = raw(addr, |t| {
        t.stream_receive_window(1500u32.into());
    })
    .await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&raw_get(&get_path(), 0)).await.unwrap();
    send.finish().unwrap();
    // The client reads nothing (reading would give the server room) until the deadline is past.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(100_000))
        .await
        .expect("the server should give the answer up and end the stream");
    assert!(
        matches!(
            r,
            Err(quinn::ReadToEndError::Read(quinn::ReadError::Reset(_)))
        ),
        "{r:?}"
    );
    s.shutdown().await;
}

/// A connection through `relay` whose handshake never finishes; the task keeps it open.
fn stalled(relay: SocketAddr) -> tokio::task::JoinHandle<()> {
    let ep = endpoint_with(|_| {});
    tokio::spawn(async move {
        let _ = ep.connect(relay, "dns.test").unwrap().await;
    })
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("gave up waiting for {what}");
}

/// REQ: DNS-004 (ADR-259) — an unfinished handshake holds no place of `max_connections`: with one
/// place, a client can still connect and ask while another one's handshake is stuck.
#[tokio::test]
async fn dns_004_doh3_an_unfinished_handshake_holds_no_connection_place() {
    let (s, addr, stats) = server_with(|c| c.max_connections = 1, handler(Arc::default()));
    let relay = support::stalling_relay(addr).await;
    let stuck = stalled(relay);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut send = connect(addr, "dns.test").await;
    let (st, _) = request(&mut send, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200);
    assert_eq!(stats.rejected.load(Relaxed), 0);
    stuck.abort();
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — unfinished handshakes are bounded on their own (one more is refused),
/// an established connection is not affected, and a handshake that isn't done after
/// `handshake_timeout` is given up and gives its place back.
#[tokio::test]
async fn dns_004_doh3_unfinished_handshakes_are_bounded_and_given_up() {
    let (s, addr, stats) = server_with(
        |c| {
            c.max_connections = 2;
            c.max_pending_handshakes = 1;
            c.handshake_timeout = Duration::from_millis(2000);
        },
        handler(Arc::default()),
    );
    let relay = support::stalling_relay(addr).await;
    let mut send = connect(addr, "dns.test").await;
    let first = stalled(relay);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The one pending place is taken: a second handshake is refused (after its Retry).
    let second = stalled(relay);
    until("the second handshake to be refused", || {
        stats.rejected.load(Relaxed) == 1
    })
    .await;
    // With one place, the pool is busy from the first one in use: the second connection was asked
    // for a Retry first (the relay passes it on and the token comes back).
    assert_eq!(stats.retries.load(Relaxed), 1);
    let (st, _) = request(&mut send, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200, "the established connection still answers");
    until("the first handshake to be given up", || {
        stats.tls_failed.load(Relaxed) == 1
    })
    .await;
    // Its place is free again: another connection is taken up.
    let mut send2 = connect(addr, "dns.test").await;
    let (st, _) = request(&mut send2, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200);
    first.abort();
    second.abort();
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — an established connection with no request open is closed after the idle
/// timeout even though its client keeps sending PINGs, and gives its place back.
#[tokio::test]
async fn dns_004_doh3_a_ping_only_connection_is_closed_when_idle() {
    let (s, addr, stats) = server_with(
        |c| {
            c.idle_timeout = Duration::from_millis(600);
            c.max_connections = 1;
        },
        handler(Arc::default()),
    );
    let (_ep, conn, _control) = raw(addr, |t| {
        t.keep_alive_interval(Some(Duration::from_millis(100)));
    })
    .await;
    let reason = tokio::time::timeout(Duration::from_secs(4), conn.closed())
        .await
        .expect("the idle connection should be closed by the listener");
    assert!(
        matches!(&reason, quinn::ConnectionError::ApplicationClosed(_)),
        "{reason:?}"
    );
    assert_eq!(stats.idle_closed.load(Relaxed), 1);
    let mut send = connect(addr, "dns.test").await;
    let (st, _) = request(&mut send, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200, "the place is free again");
    s.shutdown().await;
}

// ---- ADR-259: address validation (QUIC Retry) when the pending places are busy ----

/// REQ: DNS-004 (ADR-259) — with at least half of the pending places in use, a connection from an
/// address that is not validated is answered with a Retry; the client comes back with the token and
/// is served. Below half there is no Retry.
#[tokio::test]
async fn dns_004_doh3_a_busy_listener_asks_a_new_address_for_a_retry() {
    let (s, addr, stats) = server_with(|c| c.max_pending_handshakes = 4, handler(Arc::default()));
    let relay = support::stalling_relay(addr).await;
    // One unfinished handshake of 4 places: not busy, so a client is served with no Retry.
    let first = stalled(relay);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut send = connect(addr, "dns.test").await;
    let (st, _) = request(&mut send, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200);
    assert_eq!(stats.retries.load(Relaxed), 0, "not busy: no Retry");
    // A second one: 2 of 4 in use, busy.
    let second = stalled(relay);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(stats.retries.load(Relaxed), 0, "it took a place on arrival");
    let mut send2 = connect(addr, "dns.test").await;
    let (st, _) = request(&mut send2, "GET", &get_path(), None, None).await;
    assert_eq!(st, 200);
    assert_eq!(
        stats.retries.load(Relaxed),
        1,
        "busy: one Retry, then served"
    );
    assert_eq!(stats.rejected.load(Relaxed), 0);
    first.abort();
    second.abort();
    s.shutdown().await;
}
