//! DNS-004 (T7.7) — DNS over QUIC (RFC 9250) end to end against a real listener with the test
//! CA: answers, concurrent streams, client IDs from SNI, and protocol errors.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use quinn::crypto::rustls::QuicClientConfig;
use rustls::{HandshakeKind, NamedGroup};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use wayline_net::{CertStore, DoqConfig, DoqServer, RequestMeta, Response, Transport};

mod support;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata")
        .join(name)
}

type Seen = Arc<Mutex<Vec<(Option<String>, Transport)>>>;

/// Answers `www.example.com A` with 1.2.3.4, recording the client ID and transport.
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

fn framed_query(id: u16) -> Vec<u8> {
    let mut m = vec![(id >> 8) as u8, id as u8, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    let mut f = (m.len() as u16).to_be_bytes().to_vec();
    f.extend_from_slice(&m);
    f
}

fn client() -> quinn::Endpoint {
    client_with(|_| {})
}

/// A client whose QUIC transport settings `tweak` changes.
fn client_with(tweak: impl FnOnce(&mut quinn::TransportConfig)) -> quinn::Endpoint {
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
    tls.alpn_protocols = vec![b"doq".to_vec()];
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut cc = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let mut transport = quinn::TransportConfig::default();
    tweak(&mut transport);
    cc.transport_config(Arc::new(transport));
    ep.set_default_client_config(cc);
    ep
}

async fn ask(conn: &quinn::Connection, id: u16) -> Result<Vec<u8>, String> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
    send.write_all(&framed_query(id))
        .await
        .map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    let data = recv.read_to_end(70_000).await.map_err(|e| e.to_string())?;
    let n = usize::from(u16::from_be_bytes([data[0], data[1]]));
    assert_eq!(n, data.len() - 2, "length prefix");
    Ok(data[2..].to_vec())
}

fn server() -> (DoqServer, Seen, SocketAddr) {
    let seen: Seen = Arc::default();
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let s = DoqServer::bind(
        &DoqConfig::new("127.0.0.1:0".parse().unwrap(), store),
        Arc::new(handler(Arc::clone(&seen))),
    )
    .unwrap();
    let addr = s.local_addr();
    (s, seen, addr)
}

/// REQ: DNS-004 — connections beyond `max_connections` are refused, not accepted without
/// bound.
#[tokio::test]
async fn dns_004_doq_connection_cap() {
    let seen: Seen = Arc::default();
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = DoqConfig::new("127.0.0.1:0".parse().unwrap(), store);
    cfg.max_connections = 1;
    let s = DoqServer::bind(&cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    let addr = s.local_addr();
    let ep = client();
    let first = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    assert!(ask(&first, 0).await.is_ok());
    let second = ep.connect(addr, "kids.dns.test").unwrap().await;
    assert!(second.is_err(), "the second connection should be refused");
    assert_eq!(
        s.stats_handle()
            .rejected
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    drop(first);
    s.shutdown().await;
}

/// REQ: DNS-004 — a stream that is opened and trickled but never finished is cut off after the
/// idle timeout, even though the traffic keeps the QUIC connection itself alive.
#[tokio::test]
async fn dns_004_doq_unfinished_stream_is_closed() {
    let seen: Seen = Arc::default();
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = DoqConfig::new("127.0.0.1:0".parse().unwrap(), store);
    cfg.idle_timeout = std::time::Duration::from_millis(600);
    let s = DoqServer::bind(&cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    let ep = client();
    let conn = ep
        .connect(s.local_addr(), "kids.dns.test")
        .unwrap()
        .await
        .unwrap();
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    for _ in 0..12 {
        // A byte every 100 ms: connection traffic, but never a whole query.
        if send.write_all(&[0]).await.is_err() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(
        s.stats_handle()
            .protocol_errors
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "the unfinished stream should have been cut off"
    );
    s.shutdown().await;
}

/// REQ: DNS-004 — answers on their own streams, concurrently, with the SNI client ID.
#[tokio::test]
async fn dns_004_doq_answers_streams_and_client_ids() {
    let (s, seen, addr) = server();
    let ep = client();
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    let answers = futures_join(&conn).await;
    for a in &answers {
        assert_eq!(&a[..2], &[0, 0], "the answer keeps ID 0");
        assert_eq!(&a[a.len() - 4..], &[1, 2, 3, 4]);
    }
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 8);
    assert!(
        seen.iter()
            .all(|(id, t)| id.as_deref() == Some("kids") && *t == Transport::Doq)
    );
    assert_eq!(
        s.stats_handle()
            .queries
            .load(std::sync::atomic::Ordering::Relaxed),
        8
    );
    s.shutdown().await;
}

/// Eight queries at once on one connection.
async fn futures_join(conn: &quinn::Connection) -> Vec<Vec<u8>> {
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let c = conn.clone();
            tokio::spawn(async move { ask(&c, 0).await.unwrap() })
        })
        .collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

/// REQ: DNS-004 — RFC 9250 §4.2.1: a message ID other than 0 is a protocol error that closes
/// the connection (`DOQ_PROTOCOL_ERROR`).
#[tokio::test]
async fn dns_004_doq_nonzero_id_closes_the_connection() {
    let (s, _seen, addr) = server();
    let ep = client();
    let conn = ep.connect(addr, "dns.test").unwrap().await.unwrap();
    assert!(ask(&conn, 7).await.is_err());
    let reason = conn.closed().await;
    assert!(
        matches!(&reason, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == quinn::VarInt::from_u32(2)),
        "{reason:?}"
    );
    assert_eq!(
        s.stats_handle()
            .protocol_errors
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    s.shutdown().await;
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
    tls.alpn_protocols = vec![b"doq".to_vec()];
    Arc::new(tls)
}

fn classic_only_client() -> quinn::Endpoint {
    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(classic_only_tls()).unwrap(),
    )));
    ep
}

/// REQ: DNS-004 (ADR-247) — the listener prefers the hybrid post-quantum key exchange, and a
/// client that only has classic X25519 still connects and is answered. quinn doesn't report the
/// key-exchange group or the handshake kind, so the same client TLS config also runs against the
/// listener's own server TLS config in memory: X25519, in a plain full handshake on both ends (no
/// `HelloRetryRequest`). What quinn does report is the protocol the connection agreed: `doq`.
#[tokio::test]
async fn dns_004_doq_answers_a_client_with_classic_x25519_only() {
    let (s, _seen, addr) = server();
    let conn = classic_only_client()
        .connect(addr, "kids.dns.test")
        .unwrap()
        .await
        .unwrap();
    let r = ask(&conn, 0).await.unwrap();
    assert_eq!(&r[r.len() - 4..], &[1, 2, 3, 4]);
    let agreed = conn
        .handshake_data()
        .unwrap()
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .unwrap();
    assert_eq!(agreed.protocol.as_deref(), Some(&b"doq"[..]));
    drop(conn);
    s.shutdown().await;

    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    assert_eq!(
        support::quic_negotiation(classic_only_tls(), store.server_config(&[b"doq"]).unwrap()),
        support::Negotiated {
            group: Some(NamedGroup::X25519),
            client_kind: Some(HandshakeKind::Full),
            server_kind: Some(HandshakeKind::Full),
        }
    );
}

/// A client TLS config that offers the hybrid group first, in the order a browser uses (hybrid,
/// X25519, P-256, P-384: the order of this program's own providers) or, with `library_order`, in the
/// library's own default order for a client that is not ours (hybrid, P-384, X25519, P-256).
fn hybrid_tls(alpn: &[u8], library_order: bool) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(fixture("ca.crt")).unwrap())
        .unwrap();
    let provider = if library_order {
        rustls::crypto::aws_lc_rs::default_provider()
    } else {
        (*wayline_net::tls::crypto_provider(true)).clone()
    };
    let order: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        order,
        if library_order {
            [
                NamedGroup::X25519MLKEM768,
                NamedGroup::secp384r1,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
            ]
        } else {
            [
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519,
                NamedGroup::secp256r1,
                NamedGroup::secp384r1,
            ]
        }
    );
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];
    Arc::new(tls)
}

/// REQ: DNS-004 (ADR-247) — a DoQ listener with the hybrid key exchange switched off still answers
/// a quinn client that offers it, and, for the two protocols that take their TLS from the store
/// (DoQ and DoH over HTTP/3), the listener's own server TLS config agrees a classic group with a
/// client that offers the hybrid one: X25519 in a plain full handshake for a client with X25519
/// before P-384 (a browser, and this program's own clients), P-384 after one `HelloRetryRequest`
/// for a client that is not ours and lists P-384 first (the library's default order). quinn
/// reports neither, so the TLS configs also run in memory against each other.
#[tokio::test]
async fn dns_004_doq_listener_without_post_quantum_negotiates_a_classic_group() {
    let seen: Seen = Arc::default();
    let store = CertStore::load_with(fixture("a.crt"), fixture("a.key"), false).unwrap();
    let s = DoqServer::bind(
        &DoqConfig::new("127.0.0.1:0".parse().unwrap(), Arc::clone(&store)),
        Arc::new(handler(Arc::clone(&seen))),
    )
    .unwrap();
    let conn = client()
        .connect(s.local_addr(), "kids.dns.test")
        .unwrap()
        .await
        .unwrap();
    let r = ask(&conn, 0).await.unwrap();
    assert_eq!(&r[r.len() - 4..], &[1, 2, 3, 4]);
    drop(conn);
    s.shutdown().await;

    for alpn in [&b"doq"[..], b"h3"] {
        let server = || store.server_config(&[alpn]).unwrap();
        let what = String::from_utf8_lossy(alpn);
        assert_eq!(
            support::quic_negotiation(hybrid_tls(alpn, false), server()),
            support::Negotiated {
                group: Some(NamedGroup::X25519),
                client_kind: Some(HandshakeKind::Full),
                server_kind: Some(HandshakeKind::Full),
            },
            "{what}, browser order"
        );
        let library = support::quic_negotiation(hybrid_tls(alpn, true), server());
        assert_eq!(library.group, Some(NamedGroup::secp384r1), "{what}");
        assert_eq!(
            library.client_kind,
            Some(HandshakeKind::FullWithHelloRetryRequest),
            "{what}: the P-384 share the listener asks for"
        );
    }
}

// ---- ADR-259: pending handshakes, idle connections, write deadline ----

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

fn server_with(tweak: impl FnOnce(&mut DoqConfig)) -> (DoqServer, SocketAddr) {
    let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
    let mut cfg = DoqConfig::new("127.0.0.1:0".parse().unwrap(), store);
    tweak(&mut cfg);
    let s = DoqServer::bind(&cfg, Arc::new(handler(Arc::default()))).unwrap();
    let addr = s.local_addr();
    (s, addr)
}

/// A connection through `relay` whose handshake never finishes; the task keeps it open.
fn stalled(relay: SocketAddr) -> tokio::task::JoinHandle<()> {
    let ep = client();
    tokio::spawn(async move {
        let _ = ep.connect(relay, "kids.dns.test").unwrap().await;
    })
}

/// Waits (up to 5 s) for `done` to hold.
async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..100 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("gave up waiting for {what}");
}

/// REQ: DNS-004 (ADR-259) — a connection that has not finished its handshake holds no place of
/// `max_connections`: with one place, a client can still connect and ask while another one's
/// handshake is stuck.
#[tokio::test]
async fn dns_004_doq_an_unfinished_handshake_holds_no_connection_place() {
    let (s, addr) = server_with(|c| c.max_connections = 1);
    let relay = support::stalling_relay(addr).await;
    let stuck = stalled(relay);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let ep = client();
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    assert!(ask(&conn, 0).await.is_ok());
    assert_eq!(s.stats_handle().rejected.load(Relaxed), 0);
    stuck.abort();
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — unfinished handshakes are bounded on their own: past
/// `max_pending_handshakes` a new connection is refused, and an established one is not affected.
#[tokio::test]
async fn dns_004_doq_unfinished_handshakes_are_bounded_on_their_own() {
    let (s, addr) = server_with(|c| c.max_pending_handshakes = 2);
    let relay = support::stalling_relay(addr).await;
    let stats = s.stats_handle();
    let ep = client();
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    assert!(ask(&conn, 0).await.is_ok());
    let mut stuck = Vec::new();
    for _ in 0..3 {
        stuck.push(stalled(relay));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    until("the third handshake to be refused", || {
        stats.rejected.load(Relaxed) == 1
    })
    .await;
    // With 2 places, the pool is busy from the first one in use: the second and third connection
    // were each asked for a Retry first (the relay passes it on and the token comes back).
    assert_eq!(stats.retries.load(Relaxed), 2);
    assert!(
        ask(&conn, 0).await.is_ok(),
        "the established connection still answers"
    );
    for t in stuck {
        t.abort();
    }
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — a handshake that doesn't finish is given up after
/// `handshake_timeout` and its pending place is free again.
#[tokio::test]
async fn dns_004_doq_a_handshake_is_given_up_and_frees_its_place() {
    let (s, addr) = server_with(|c| {
        c.max_pending_handshakes = 1;
        c.handshake_timeout = Duration::from_millis(300);
    });
    let relay = support::stalling_relay(addr).await;
    let stats = s.stats_handle();
    let first = stalled(relay);
    until("the first handshake to be given up", || {
        stats.handshake_timeouts.load(Relaxed) == 1
    })
    .await;
    let second = stalled(relay);
    until("the second handshake to be given up", || {
        stats.handshake_timeouts.load(Relaxed) == 2
    })
    .await;
    assert_eq!(
        stats.rejected.load(Relaxed),
        0,
        "the place was free again, so the second was taken up, not refused"
    );
    first.abort();
    second.abort();
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — an established connection with no stream open is closed after the
/// idle timeout even though its client keeps sending PINGs, and gives its place back.
#[tokio::test]
async fn dns_004_doq_a_ping_only_connection_is_closed_when_idle() {
    let (s, addr) = server_with(|c| {
        c.idle_timeout = Duration::from_millis(600);
        c.max_connections = 1;
    });
    let ep = client_with(|t| {
        t.keep_alive_interval(Some(Duration::from_millis(100)));
    });
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    assert!(ask(&conn, 0).await.is_ok());
    let reason = tokio::time::timeout(Duration::from_secs(4), conn.closed())
        .await
        .expect("the idle connection should be closed by the listener");
    assert!(
        matches!(&reason, quinn::ConnectionError::ApplicationClosed(c) if c.error_code == quinn::VarInt::from_u32(0)),
        "{reason:?}"
    );
    assert_eq!(s.stats_handle().idle_closed.load(Relaxed), 1);
    // The place is free: with `max_connections = 1` another client is taken up.
    let ep2 = client();
    let conn2 = ep2.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    assert!(ask(&conn2, 0).await.is_ok());
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — a connection that keeps asking is not idle. (The idle timeout is 3 s
/// and the gaps 500 ms, so a stall of over 2 s of a loaded machine is needed to close it.)
#[tokio::test]
async fn dns_004_doq_a_connection_that_keeps_asking_stays_open() {
    let (s, addr) = server_with(|c| c.idle_timeout = Duration::from_secs(3));
    let ep = client();
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    for i in 0..6 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(ask(&conn, 0).await.is_ok(), "query {i}");
    }
    assert_eq!(s.stats_handle().idle_closed.load(Relaxed), 0);
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — an answer the client doesn't take (it gave the server no room to
/// send) has the stream's write deadline: the stream is reset, it doesn't hold its task.
#[tokio::test]
async fn dns_004_doq_an_answer_the_client_does_not_take_is_given_up() {
    let (s, addr) = server_with(|c| c.idle_timeout = Duration::from_millis(600));
    let ep = client_with(|t| {
        t.keep_alive_interval(Some(Duration::from_millis(100)));
        t.stream_receive_window(0u8.into());
    });
    let conn = ep.connect(addr, "kids.dns.test").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&framed_query(0)).await.unwrap();
    send.finish().unwrap();
    let r = tokio::time::timeout(Duration::from_secs(4), recv.read_to_end(1000))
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

// ---- ADR-259: address validation (QUIC Retry) when the pending places are busy ----

/// REQ: DNS-004 (ADR-259) — with at least half of the pending places in use, a connection from an
/// address that is not validated is answered with a Retry; the client (quinn answers it by itself)
/// comes back with the token, takes a pending place, and is served.
#[tokio::test]
async fn dns_004_doq_a_busy_listener_asks_a_new_address_for_a_retry() {
    let (s, addr) = server_with(|c| c.max_pending_handshakes = 4);
    let stats = s.stats_handle();
    let relay = support::stalling_relay(addr).await;
    // 4 places, busy from 2 in use: these two are below the line when they arrive.
    let mut stuck = Vec::new();
    for _ in 0..2 {
        stuck.push(stalled(relay));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert_eq!(stats.retries.load(Relaxed), 0);
    let conn = client()
        .connect(addr, "kids.dns.test")
        .unwrap()
        .await
        .unwrap();
    assert!(ask(&conn, 0).await.is_ok());
    assert_eq!(
        stats.retries.load(Relaxed),
        1,
        "one Retry, then it was served"
    );
    assert_eq!(stats.rejected.load(Relaxed), 0);
    for t in stuck {
        t.abort();
    }
    s.shutdown().await;
}

/// REQ: DNS-004 (ADR-259) — below half, a new connection takes a pending place at once: no Retry,
/// no extra round trip.
#[tokio::test]
async fn dns_004_doq_a_listener_that_is_not_busy_does_not_ask_for_a_retry() {
    let (s, addr) = server_with(|c| c.max_pending_handshakes = 4);
    let stats = s.stats_handle();
    let relay = support::stalling_relay(addr).await;
    let stuck = stalled(relay);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let conn = client()
        .connect(addr, "kids.dns.test")
        .unwrap()
        .await
        .unwrap();
    assert!(ask(&conn, 0).await.is_ok());
    assert_eq!(stats.retries.load(Relaxed), 0);
    stuck.abort();
    s.shutdown().await;
}
