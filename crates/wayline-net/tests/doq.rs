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
    ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls).unwrap(),
    )));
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
