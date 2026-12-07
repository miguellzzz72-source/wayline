//! DNS-002 (DoT), DNS-003 (DoH), DNS-020 (PROXY protocol v2), and FLT-006 client IDs, end to
//! end against real listeners with a test CA.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use wayline_net::proxy::NoAddress;
use wayline_net::{
    CertStore, DohConfig, DohServer, RequestMeta, Response, TcpConfig, TcpServer, Transport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

/// What the handler saw for each query.
type Seen = Arc<Mutex<Vec<(SocketAddr, Option<String>, Transport)>>>;

/// Answers every query for `www.example.com A` with 1.2.3.4, TTL 300, recording the meta.
fn handler(seen: Seen) -> impl Fn(&[u8], &RequestMeta, &mut [u8]) -> Response + Send + Sync {
    move |req: &[u8], meta: &RequestMeta, out: &mut [u8]| {
        seen.lock().unwrap().push((
            meta.peer,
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

fn query(id: u16) -> Vec<u8> {
    let mut m = vec![(id >> 8) as u8, id as u8, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    m
}

fn tls_client(alpn: &[u8]) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

async fn connect_tls(
    addr: SocketAddr,
    sni: &str,
    alpn: &[u8],
    preamble: &[u8],
) -> tokio_rustls::client::TlsStream<TcpStream> {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(preamble).await.unwrap();
    tls_client(alpn)
        .connect(ServerName::try_from(sni.to_owned()).unwrap(), tcp)
        .await
        .unwrap()
}

async fn dot_exchange<S: AsyncReadExt + AsyncWriteExt + Unpin>(s: &mut S, id: u16) -> Vec<u8> {
    let q = query(id);
    let mut f = (q.len() as u16).to_be_bytes().to_vec();
    f.extend_from_slice(&q);
    s.write_all(&f).await.unwrap();
    s.flush().await.unwrap();
    let mut len = [0u8; 2];
    s.read_exact(&mut len).await.unwrap();
    let mut buf = vec![0; usize::from(u16::from_be_bytes(len))];
    s.read_exact(&mut buf).await.unwrap();
    buf
}

#[tokio::test]
async fn dns_002_dot_answers_with_sni_client_id_and_reloads_cert() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("tls.crt"), dir.path().join("tls.key"));
    std::fs::copy(fixture("a.crt"), &cert).unwrap();
    std::fs::copy(fixture("a.key"), &key).unwrap();
    let store = CertStore::load(&cert, &key).unwrap();
    let seen = Seen::default();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.transport = Transport::Dot;
    cfg.tls = Some(Arc::clone(&store));
    let server = TcpServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();

    let mut s = connect_tls(server.local_addr(), "kids-tablet.dns.test", b"dot", b"").await;
    assert_eq!(s.get_ref().1.alpn_protocol(), Some(&b"dot"[..]));
    let first_cert = s.get_ref().1.peer_certificates().unwrap()[0].clone();
    for id in [7, 8] {
        let r = dot_exchange(&mut s, id).await;
        assert_eq!(u16::from_be_bytes([r[0], r[1]]), id);
    }
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1.as_deref(), Some("kids-tablet"));
        assert_eq!(seen[0].2, Transport::Dot);
    }

    // Renewal: new handshakes get the new certificate; no client ID for the bare name.
    std::fs::copy(fixture("b.crt"), &cert).unwrap();
    std::fs::copy(fixture("b.key"), &key).unwrap();
    assert!(store.reload_if_changed().unwrap());
    let mut s2 = connect_tls(server.local_addr(), "dns.test", b"dot", b"").await;
    assert_ne!(s2.get_ref().1.peer_certificates().unwrap()[0], first_cert);
    dot_exchange(&mut s2, 9).await;
    assert_eq!(seen.lock().unwrap()[2].1, None);
    server.shutdown().await;
}

#[tokio::test]
async fn dns_020_proxy_header_sets_the_client_address() {
    let seen = Seen::default();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.proxy_protocol = true;
    let server = TcpServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    let client: SocketAddr = "192.168.1.77:40000".parse().unwrap();

    let mut s = TcpStream::connect(server.local_addr()).await.unwrap();
    s.write_all(&wayline_net::proxy::encode(client, server.local_addr()))
        .await
        .unwrap();
    dot_exchange(&mut s, 1).await;
    assert_eq!(seen.lock().unwrap()[0].0, client);

    // Without the header the connection is closed and nothing is answered.
    let mut bare = TcpStream::connect(server.local_addr()).await.unwrap();
    let q = query(2);
    let mut f = (q.len() as u16).to_be_bytes().to_vec();
    f.extend_from_slice(&q);
    bare.write_all(&f).await.unwrap();
    let mut buf = [0u8; 1];
    let n = bare.read(&mut buf).await.unwrap_or(0);
    assert_eq!(n, 0);
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(
        server
            .stats()
            .proxy_rejected
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    server.shutdown().await;
}

/// The three headers that name no client address: `LOCAL`, and `PROXY` with `AF_UNSPEC` and with
/// `AF_UNIX` (two 108-byte paths).
fn no_address_headers() -> Vec<(Vec<u8>, NoAddress)> {
    let with = |cmd: u8, fam: u8, block: &[u8]| {
        let mut v = wayline_net::proxy::SIGNATURE.to_vec();
        v.extend_from_slice(&[cmd, fam]);
        v.extend_from_slice(&(block.len() as u16).to_be_bytes());
        v.extend_from_slice(block);
        v
    };
    vec![
        (with(0x20, 0x00, &[]), NoAddress::Local),
        (with(0x21, 0x00, &[]), NoAddress::Unspec),
        (with(0x21, 0x31, &[b'p'; 216]), NoAddress::Unix),
    ]
}

/// REQ: DNS-020 (ADR-039) — on a `tcp` (and so `dot`) listener with `proxy_protocol`, a header
/// without a client address is answered exactly as before, as the socket's peer, and counted by
/// kind; a header with an address is not counted.
#[tokio::test]
async fn dns_020_headers_without_an_address_are_counted_and_answered_as_before() {
    use std::sync::atomic::Ordering::Relaxed;
    let seen = Seen::default();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.proxy_protocol = true;
    let server = TcpServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    for (i, (header, kind)) in no_address_headers().into_iter().enumerate() {
        let id = i as u16 + 1;
        let mut s = TcpStream::connect(server.local_addr()).await.unwrap();
        let me = s.local_addr().unwrap();
        s.write_all(&header).await.unwrap();
        let r = dot_exchange(&mut s, id).await;
        assert_eq!(u16::from_be_bytes([r[0], r[1]]), id, "{kind:?}: answered");
        assert_eq!(
            seen.lock().unwrap()[i].0,
            me,
            "{kind:?}: as the socket's peer"
        );
    }
    let client: SocketAddr = "192.168.1.77:40000".parse().unwrap();
    let mut s = TcpStream::connect(server.local_addr()).await.unwrap();
    s.write_all(&wayline_net::proxy::encode(client, server.local_addr()))
        .await
        .unwrap();
    dot_exchange(&mut s, 9).await;
    assert_eq!(seen.lock().unwrap()[3].0, client);
    let stats = server.stats();
    for kind in NoAddress::ALL {
        assert_eq!(
            stats.proxy_no_address.counter(kind).load(Relaxed),
            1,
            "{kind:?}"
        );
    }
    assert_eq!(stats.proxy_rejected.load(Relaxed), 0, "nothing refused");
    server.shutdown().await;
}

/// REQ: DNS-020 (ADR-039) — the same on a `doh` listener: answered as the socket's peer, counted
/// by kind, a header with an address not counted.
#[tokio::test]
async fn dns_020_doh_headers_without_an_address_are_counted_and_answered_as_before() {
    use std::sync::atomic::Ordering::Relaxed;
    let (server, seen) = doh_server(true);
    let addr = server.socket_addr().unwrap();
    let stats = server.stats_handle();
    let get = |id: u16| {
        hyper::Request::get(format!(
            "https://dns.test/dns-query?dns={}",
            b64url(&query(id))
        ))
        .body(Full::new(Bytes::new()))
        .unwrap()
    };
    for (i, (header, kind)) in no_address_headers().into_iter().enumerate() {
        let mut c = h2(addr, "dns.test", &header).await;
        let (st, _, _) = send(&mut c, get(i as u16)).await;
        assert_eq!(st, 200, "{kind:?}: answered");
        assert_eq!(
            seen.lock().unwrap()[i].0.ip(),
            "127.0.0.1".parse::<std::net::IpAddr>().unwrap(),
            "{kind:?}: as the socket's peer"
        );
    }
    let client: SocketAddr = "[2001:db8::42]:5555".parse().unwrap();
    let mut c = h2(addr, "dns.test", &wayline_net::proxy::encode(client, addr)).await;
    assert_eq!(send(&mut c, get(9)).await.0, 200);
    assert_eq!(seen.lock().unwrap()[3].0, client);
    for kind in NoAddress::ALL {
        assert_eq!(
            stats.proxy_no_address.counter(kind).load(Relaxed),
            1,
            "{kind:?}"
        );
    }
    assert_eq!(stats.proxy_rejected.load(Relaxed), 0, "nothing refused");
    server.shutdown().await;
}

fn doh_server(proxy: bool) -> (DohServer, Seen) {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let seen = Seen::default();
    let mut cfg = DohConfig::new("127.0.0.1:0".parse().unwrap(), store);
    cfg.proxy_protocol = proxy;
    let server = DohServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    (server, seen)
}

async fn h2(
    addr: SocketAddr,
    sni: &str,
    preamble: &[u8],
) -> hyper::client::conn::http2::SendRequest<Full<Bytes>> {
    let tls = connect_tls(addr, sni, b"h2", preamble).await;
    let (send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(conn);
    send
}

fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            s.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    s
}

async fn send(
    c: &mut hyper::client::conn::http2::SendRequest<Full<Bytes>>,
    req: hyper::Request<Full<Bytes>>,
) -> (hyper::StatusCode, hyper::HeaderMap, Vec<u8>) {
    let r = c.send_request(req).await.unwrap();
    let (parts, body) = r.into_parts();
    let body = body.collect().await.unwrap().to_bytes().to_vec();
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn dns_003_doh_get_post_client_ids_and_errors() {
    let (server, seen) = doh_server(false);
    let addr = server.socket_addr().unwrap();
    let mut c = h2(addr, "phone.dns.test", b"").await;
    let url = |p: &str| format!("https://dns.test{p}");

    // GET ?dns= (base64url, no padding).
    let req = hyper::Request::get(url(&format!("/dns-query?dns={}", b64url(&query(0)))))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let (st, h, body) = send(&mut c, req).await;
    assert_eq!(st, 200);
    assert_eq!(h["content-type"], "application/dns-message");
    assert_eq!(h["cache-control"], "max-age=300");
    assert_eq!(&body[body.len() - 4..], &[1, 2, 3, 4]);

    // POST, with a client ID in the path (wins over the SNI one).
    let req = hyper::Request::post(url("/dns-query/Kids-Laptop"))
        .header("content-type", "application/dns-message")
        .body(Full::new(Bytes::from(query(5))))
        .unwrap();
    let (st, _, body) = send(&mut c, req).await;
    assert_eq!(st, 200);
    assert_eq!(&body[..2], &[0, 5]);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].1.as_deref(), Some("phone"), "from SNI");
        assert_eq!(seen[1].1.as_deref(), Some("kids-laptop"), "from the path");
        assert_eq!(seen[1].2, Transport::Doh);
    }

    // Errors: wrong path, bad client ID, wrong media type, bad method, bad base64, short message.
    for (req, want) in [
        (
            hyper::Request::get(url("/other"))
                .body(Full::default())
                .unwrap(),
            404,
        ),
        (
            hyper::Request::get(url("/dns-query/bad_id!"))
                .body(Full::default())
                .unwrap(),
            404,
        ),
        (
            hyper::Request::post(url("/dns-query"))
                .header("content-type", "text/plain")
                .body(Full::new(Bytes::from(query(1))))
                .unwrap(),
            415,
        ),
        (
            hyper::Request::put(url("/dns-query"))
                .body(Full::default())
                .unwrap(),
            405,
        ),
        (
            hyper::Request::get(url("/dns-query?dns=!!!"))
                .body(Full::default())
                .unwrap(),
            400,
        ),
        (
            hyper::Request::get(url("/dns-query?dns=AAAA"))
                .body(Full::default())
                .unwrap(),
            400,
        ),
    ] {
        assert_eq!(send(&mut c, req).await.0, want);
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "errors never reach the resolver"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn dns_003_doh_http1_and_proxy_protocol() {
    let (server, seen) = doh_server(true);
    let addr = server.socket_addr().unwrap();
    let client: SocketAddr = "[2001:db8::42]:5555".parse().unwrap();
    let preamble = wayline_net::proxy::encode(client, addr);

    // HTTP/1.1 (ALPN http/1.1) through a PROXY header.
    let tls = connect_tls(addr, "dns.test", b"http/1.1", &preamble).await;
    let (mut send1, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(conn);
    let req = hyper::Request::post("/dns-query")
        .header("host", "dns.test")
        .header("content-type", "application/dns-message")
        .body(Full::new(Bytes::from(query(3))))
        .unwrap();
    let r = send1.send_request(req).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(seen.lock().unwrap()[0].0, client);
    server.shutdown().await;
}

/// REQ: DNS-004 (T7.8) — with an HTTP/3 listener on the same name, HTTP/2 answers say so
/// (`Alt-Svc`), so clients that speak HTTP/3 switch.
#[tokio::test]
async fn dns_004_doh_advertises_http3() {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = DohConfig::new("127.0.0.1:0".parse().unwrap(), store);
    cfg.alt_svc = Some("h3=\":443\"; ma=86400".into());
    let server = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
    let mut c = h2(server.socket_addr().unwrap(), "dns.test", b"").await;
    let req = hyper::Request::get(format!(
        "https://dns.test/dns-query?dns={}",
        b64url(&query(0))
    ))
    .body(Full::new(Bytes::new()))
    .unwrap();
    let (st, h, _) = send(&mut c, req).await;
    assert_eq!(st, 200);
    assert_eq!(h["alt-svc"], "h3=\":443\"; ma=86400");
    server.shutdown().await;
}

/// REQ: DNS-003 (ADR-215) — with the listener's real limits, an HTTP/2 connection kept between
/// requests, as a browser keeps one, is used again after a 5 s pause: the idle limit (30 s) is
/// well above it, and the request deadline (10 s) doesn't count a pause with no request.
#[tokio::test]
async fn dns_003_doh_connection_used_again_after_a_pause() {
    let (server, seen) = doh_server(false);
    let stats = server.stats_handle();
    let mut c = h2(server.socket_addr().unwrap(), "dns.test", b"").await;
    let get = |id: u16| {
        hyper::Request::get(format!(
            "https://dns.test/dns-query?dns={}",
            b64url(&query(id))
        ))
        .body(Full::new(Bytes::new()))
        .unwrap()
    };
    assert_eq!(send(&mut c, get(1)).await.0, 200);
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert_eq!(send(&mut c, get(2)).await.0, 200);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(
        stats.accepted.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the same connection"
    );
    server.shutdown().await;
}

// ---- Key exchange: the hybrid post-quantum group, with a classic fallback (ADR-247). ----
//
// These clients take the crypto provider the build selects (`ClientConfig::builder`), not a
// named one, so they say what a client built the usual way gets from the listeners.

use rustls::{HandshakeKind, NamedGroup};

/// A client for the test CA; with `classic_only` its provider offers X25519 and nothing else, as a
/// peer without ML-KEM does.
fn pq_client_config(alpn: &[u8], classic_only: bool) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let usual = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let mut cfg = if classic_only {
        let mut provider = (**usual.crypto_provider()).clone();
        provider
            .kx_groups
            .retain(|g| g.name() == NamedGroup::X25519);
        assert_eq!(provider.kx_groups.len(), 1);
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth()
    } else {
        usual
    };
    cfg.alpn_protocols = vec![alpn.to_vec()];
    Arc::new(cfg)
}

/// The two cases: a usual client, and one with classic X25519 only, with the group each gets.
const KX_CASES: [(bool, NamedGroup); 2] = [
    (false, NamedGroup::X25519MLKEM768),
    (true, NamedGroup::X25519),
];

fn group_of(c: &rustls::ClientConnection) -> Option<NamedGroup> {
    c.negotiated_key_exchange_group()
        .map(rustls::crypto::SupportedKxGroup::name)
}

/// A client for the test CA whose provider offers one key-exchange group and nothing else.
fn only_group_client_config(alpn: &[u8], group: NamedGroup) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let usual = rustls::ClientConfig::builder()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let mut provider = (**usual.crypto_provider()).clone();
    provider.kx_groups.retain(|g| g.name() == group);
    assert_eq!(provider.kx_groups.len(), 1, "{group:?}");
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    Arc::new(cfg)
}

/// REQ: DNS-002 (ADR-247) — a DoT listener negotiates X25519MLKEM768 with a client that offers it
/// and classic X25519 with one that doesn't; both are answered, and neither handshake takes a
/// `HelloRetryRequest` round trip (the client reports a plain full handshake).
#[tokio::test]
async fn dns_002_dot_negotiates_the_hybrid_key_exchange_with_a_classic_fallback() {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.transport = Transport::Dot;
    cfg.tls = Some(store);
    let server = TcpServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
    for (classic_only, want) in KX_CASES {
        let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
        let name = ServerName::try_from("kids-tablet.dns.test".to_owned()).unwrap();
        let mut s = tokio_rustls::TlsConnector::from(pq_client_config(b"dot", classic_only))
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(
            group_of(s.get_ref().1),
            Some(want),
            "classic_only={classic_only}"
        );
        assert_eq!(
            s.get_ref().1.handshake_kind(),
            Some(HandshakeKind::Full),
            "classic_only={classic_only}: the group is agreed with no HelloRetryRequest"
        );
        let r = dot_exchange(&mut s, 21).await;
        assert_eq!(u16::from_be_bytes([r[0], r[1]]), 21);
    }
    server.shutdown().await;
}

/// REQ: DNS-002 (ADR-247) — a client whose only key-exchange group is P-256 (an older or embedded
/// stack) completes the DoT handshake with that group and no `HelloRetryRequest`: the listener takes
/// the key share the client sent, and the query is answered.
#[tokio::test]
async fn dns_002_dot_p256_only_client_completes_without_retry() {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.transport = Transport::Dot;
    cfg.tls = Some(store);
    let server = TcpServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
    let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
    let name = ServerName::try_from("kids-tablet.dns.test".to_owned()).unwrap();
    let mut s =
        tokio_rustls::TlsConnector::from(only_group_client_config(b"dot", NamedGroup::secp256r1))
            .connect(name, tcp)
            .await
            .unwrap();
    assert_eq!(group_of(s.get_ref().1), Some(NamedGroup::secp256r1));
    assert_eq!(
        s.get_ref().1.handshake_kind(),
        Some(HandshakeKind::Full),
        "the P-256 share the client sent is taken, with no HelloRetryRequest"
    );
    let r = dot_exchange(&mut s, 23).await;
    assert_eq!(u16::from_be_bytes([r[0], r[1]]), 23);
    server.shutdown().await;
}

/// REQ: DNS-003 (ADR-247) — the same for DoH over HTTP/2.
#[tokio::test]
async fn dns_003_doh_negotiates_the_hybrid_key_exchange_with_a_classic_fallback() {
    let (server, _seen) = doh_server(false);
    let addr = server.socket_addr().unwrap();
    for (classic_only, want) in KX_CASES {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("dns.test".to_owned()).unwrap();
        let tls = tokio_rustls::TlsConnector::from(pq_client_config(b"h2", classic_only))
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(
            group_of(tls.get_ref().1),
            Some(want),
            "classic_only={classic_only}"
        );
        assert_eq!(
            tls.get_ref().1.handshake_kind(),
            Some(HandshakeKind::Full),
            "classic_only={classic_only}: the group is agreed with no HelloRetryRequest"
        );
        let (mut c, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(conn);
        let req = hyper::Request::get(format!(
            "https://dns.test/dns-query?dns={}",
            b64url(&query(22))
        ))
        .body(Full::new(Bytes::new()))
        .unwrap();
        assert_eq!(
            send(&mut c, req).await.0,
            200,
            "classic_only={classic_only}"
        );
    }
    server.shutdown().await;
}

/// Runs a QUIC handshake between two in-memory ends.
fn quic_handshake(c: &mut rustls::quic::ClientConnection, s: &mut rustls::quic::ServerConnection) {
    for _ in 0..16 {
        let mut flight = Vec::new();
        c.write_hs(&mut flight);
        if !flight.is_empty() {
            s.read_hs_in_space(&flight, rustls::quic::Space::Initial)
                .unwrap();
        }
        let mut flight = Vec::new();
        s.write_hs(&mut flight);
        if !flight.is_empty() {
            c.read_hs_in_space(&flight, rustls::quic::Space::Initial)
                .unwrap();
        }
        if !c.is_handshaking() && !s.is_handshaking() {
            return;
        }
    }
    panic!("the handshake didn't finish");
}

/// REQ: DNS-004 (ADR-247) — DoQ and DoH over HTTP/3 take the TLS of the same server config. Over
/// QUIC's TLS handshake it negotiates X25519MLKEM768, and classic X25519 for a client without it.
#[test]
fn dns_004_quic_listeners_negotiate_the_hybrid_key_exchange_with_a_classic_fallback() {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    for alpn in [&b"doq"[..], b"h3"] {
        for (classic_only, want) in KX_CASES {
            let server = store.server_config(&[alpn]).unwrap();
            let name = ServerName::try_from("kids.dns.test".to_owned()).unwrap();
            let mut c = rustls::quic::ClientConnection::new(
                pq_client_config(alpn, classic_only),
                rustls::quic::Version::V1,
                name,
                vec![1, 2, 3],
            )
            .unwrap();
            let mut s =
                rustls::quic::ServerConnection::new(server, rustls::quic::Version::V1, vec![4, 5])
                    .unwrap();
            quic_handshake(&mut c, &mut s);
            assert_eq!(
                c.negotiated_key_exchange_group()
                    .map(rustls::crypto::SupportedKxGroup::name),
                Some(want),
                "{} classic_only={classic_only}",
                String::from_utf8_lossy(alpn)
            );
            // Both ends report a plain full handshake: no HelloRetryRequest round trip.
            assert_eq!(
                c.handshake_kind(),
                Some(HandshakeKind::Full),
                "client, {} classic_only={classic_only}",
                String::from_utf8_lossy(alpn)
            );
            assert_eq!(
                s.handshake_kind(),
                Some(HandshakeKind::Full),
                "listener, {} classic_only={classic_only}",
                String::from_utf8_lossy(alpn)
            );
            assert_eq!(s.alpn_protocol(), Some(alpn));
        }
    }
}

/// Runs a TLS handshake between two in-memory ends.
fn tls_handshake(c: &mut rustls::ClientConnection, s: &mut rustls::ServerConnection) {
    for _ in 0..16 {
        let mut flight = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut flight).unwrap();
        }
        let mut rd = flight.as_slice();
        while !rd.is_empty() {
            s.read_tls(&mut rd).unwrap();
            s.process_new_packets().unwrap();
        }
        let mut flight = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut flight).unwrap();
        }
        let mut rd = flight.as_slice();
        while !rd.is_empty() {
            c.read_tls(&mut rd).unwrap();
            c.process_new_packets().unwrap();
        }
        if !c.is_handshaking() && !s.is_handshaking() {
            return;
        }
    }
    panic!("the handshake didn't finish");
}

/// REQ: DNS-002, DNS-003 (ADR-247) — a certificate and key an operator already runs keep working
/// whichever format the key file is in: RSA as PKCS#1 or PKCS#8, EC as SEC1 or PKCS#8 (P-256 and
/// P-384), and Ed25519. The listener loads each, and a handshake signed with it verifies.
#[test]
fn dns_002_listener_loads_every_supported_key_format_and_handshakes() {
    for name in [
        "rsa-pkcs1",
        "rsa-pkcs8",
        "ec256-sec1",
        "ec384-pkcs8",
        "ed25519-pkcs8",
    ] {
        let cert = fixture(&format!("formats/{name}.crt"));
        let store = CertStore::load(&cert, fixture(&format!("formats/{name}.key")))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(&cert).unwrap())
            .unwrap();
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server = store.server_config(&[b"dot"]).unwrap();
        let mut c = rustls::ClientConnection::new(
            Arc::new(client),
            ServerName::try_from("kids.dns.test".to_owned()).unwrap(),
        )
        .unwrap();
        let mut s = rustls::ServerConnection::new(server).unwrap();
        tls_handshake(&mut c, &mut s);
        assert!(!c.is_handshaking(), "{name}");
    }
}

// ---- The switch that turns the hybrid key exchange off (`[node] post_quantum_key_exchange`). ----
//
// The listeners are made from a store loaded with `CertStore::load_with(.., false)`, which is what
// the process default does for the stores the binary loads (the process default is never set in
// this test binary: no test here flips a global another test reads).

/// A client for the test CA that offers the hybrid group first and then X25519 and P-256, the order
/// browsers use: its key shares are the hybrid one and X25519.
fn browser_order_client_config(alpn: &[u8]) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let mut provider = (*wayline_net::tls::crypto_provider(true)).clone();
    provider.kx_groups.sort_by_key(|g| match g.name() {
        NamedGroup::X25519MLKEM768 => 0,
        NamedGroup::X25519 => 1,
        NamedGroup::secp256r1 => 2,
        _ => 3,
    });
    let order: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        order,
        [
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1
        ]
    );
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![alpn.to_vec()];
    Arc::new(cfg)
}

/// The group a client of this program (the library's own order: hybrid, P-384, X25519, P-256) or a
/// browser-order client gets from a listener with the switch off. A listener takes the first group
/// of the client's list that it supports; the library's list puts P-384 before X25519, and the
/// client sent a key share for the hybrid group and X25519 only, so that client is asked for P-384
/// in a `HelloRetryRequest` (one more round trip, the handshake completes). A browser-order client
/// gets X25519 from the share it sent, in a plain full handshake.
fn clients_of_the_switched_off_listener(
    alpn: &[u8],
) -> [(
    &'static str,
    Arc<rustls::ClientConfig>,
    NamedGroup,
    HandshakeKind,
); 2] {
    [
        (
            "browser order",
            browser_order_client_config(alpn),
            NamedGroup::X25519,
            HandshakeKind::Full,
        ),
        (
            "library order",
            pq_client_config(alpn, false),
            NamedGroup::secp384r1,
            HandshakeKind::FullWithHelloRetryRequest,
        ),
    ]
}

/// REQ: DNS-002 (ADR-247) — a DoT listener with the hybrid key exchange switched off agrees a classic
/// group with a client that offers the hybrid one, completes the handshake and answers. A client
/// whose list has X25519 before P-384 gets it in a plain full handshake; one in the library's
/// order takes one `HelloRetryRequest` round trip, as it would from any server that has no hybrid
/// group.
#[tokio::test]
async fn dns_002_dot_listener_without_post_quantum_negotiates_a_classic_group() {
    let store = CertStore::load_with(fixture("a.crt"), fixture("a.key"), false).unwrap();
    let mut cfg = TcpConfig::new("127.0.0.1:0".parse().unwrap());
    cfg.transport = Transport::Dot;
    cfg.tls = Some(store);
    let server = TcpServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
    for (what, client, want, kind) in clients_of_the_switched_off_listener(b"dot") {
        assert_eq!(
            client.crypto_provider().kx_groups.first().map(|g| g.name()),
            Some(NamedGroup::X25519MLKEM768),
            "{what}: the client offers the hybrid group first"
        );
        let tcp = TcpStream::connect(server.local_addr()).await.unwrap();
        let name = ServerName::try_from("kids-tablet.dns.test".to_owned()).unwrap();
        let mut s = tokio_rustls::TlsConnector::from(client)
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(group_of(s.get_ref().1), Some(want), "{what}");
        assert_eq!(s.get_ref().1.handshake_kind(), Some(kind), "{what}");
        let r = dot_exchange(&mut s, 31).await;
        assert_eq!(u16::from_be_bytes([r[0], r[1]]), 31, "{what}");
    }
    server.shutdown().await;
}

/// REQ: DNS-003 (ADR-247) — the same for the DoH listener over HTTP/2.
#[tokio::test]
async fn dns_003_doh_listener_without_post_quantum_negotiates_a_classic_group() {
    let store = CertStore::load_with(fixture("a.crt"), fixture("a.key"), false).unwrap();
    let cfg = DohConfig::new("127.0.0.1:0".parse().unwrap(), store);
    let server = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
    let addr = server.socket_addr().unwrap();
    for (what, client, want, kind) in clients_of_the_switched_off_listener(b"h2") {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = ServerName::try_from("dns.test".to_owned()).unwrap();
        let tls = tokio_rustls::TlsConnector::from(client)
            .connect(name, tcp)
            .await
            .unwrap();
        assert_eq!(group_of(tls.get_ref().1), Some(want), "{what}");
        assert_eq!(tls.get_ref().1.handshake_kind(), Some(kind), "{what}");
        let (mut c, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .unwrap();
        tokio::spawn(conn);
        let req = hyper::Request::get(format!(
            "https://dns.test/dns-query?dns={}",
            b64url(&query(32))
        ))
        .body(Full::new(Bytes::new()))
        .unwrap();
        assert_eq!(send(&mut c, req).await.0, 200, "{what}");
    }
    server.shutdown().await;
}

/// REQ: DNS-002 (ADR-247) — a `ClientHello` built with the switch off is smaller by about the size of
/// the ML-KEM share (1,184 bytes of key and 32 of X25519, less the P-384 share the classic
/// group list sends first): at least 1,000 bytes.
#[test]
fn dns_002_a_client_hello_without_post_quantum_is_smaller_by_the_ml_kem_share() {
    fn first_flight(post_quantum: bool) -> usize {
        let cfg = rustls::ClientConfig::builder_with_provider(wayline_net::tls::crypto_provider(
            post_quantum,
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
        let mut c = rustls::ClientConnection::new(
            Arc::new(cfg),
            ServerName::try_from("dns.test".to_owned()).unwrap(),
        )
        .unwrap();
        let mut flight = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut flight).unwrap();
        }
        flight.len()
    }
    let (on, off) = (first_flight(true), first_flight(false));
    assert!(
        on >= off + 1000,
        "the hybrid hello is {on} bytes, the classic-only one {off}"
    );
    assert!(on > 1200, "the hybrid hello carries the ML-KEM share: {on}");
}
