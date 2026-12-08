use std::time::Duration;

use tokio::sync::watch;

use super::*;
use crate::node::{Identity, JoinRequest};
use crate::pki;

async fn free_port() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

/// Two free ports at once: both are bound before either is let go, so they differ.
async fn two_free_ports() -> (SocketAddr, SocketAddr) {
    let (a, b) = (
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
        TcpListener::bind("127.0.0.1:0").await.unwrap(),
    );
    (a.local_addr().unwrap(), b.local_addr().unwrap())
}

/// The node ID the cluster listener at `url` presents to `c` (`None`: no TLS answer from a node
/// of this cluster there).
async fn node_at(c: &Cluster, url: &str) -> Option<String> {
    let tls = tls_connect(url, client_config(&c.identity.reload()).ok()?)
        .await
        .ok()?;
    tls.get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .and_then(peer_node_id)
}

/// How long a test waits for what the nodes do on their own (a link, a move, a flag) before it
/// fails: a wall-clock bound, far more than that takes on a quiet machine, so a busy one slows a
/// test down instead of failing it. A wait that is met does not wait for it.
const WAIT_BUDGET: Duration = Duration::from_secs(30);

async fn wait_for(mut f: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    loop {
        if f() {
            return;
        }
        if started.elapsed() > WAIT_BUDGET {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not met within {WAIT_BUDGET:?}");
}

/// [`wait_for`] for a test with several waits: the panic says which one timed out.
async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    loop {
        if f() {
            return;
        }
        if started.elapsed() > WAIT_BUDGET {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("not met within {WAIT_BUDGET:?}: {what}");
}

/// [`wait_until`] for what takes up to a heartbeat (and some slack): a stream's writer finds out
/// that nobody reads it only when it next sends.
async fn wait_a_heartbeat(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..(3 * HEARTBEAT.as_millis() / 25) {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("not met in time: {what}");
}

// REQ: CLU-009 — resolver pods join with the shared bootstrap secret: they trust the CA only
// after the primary proves it knows the secret, join as ephemeral members, and leave the
// registry once they're gone for the TTL.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_bootstrap_secret_joins_ephemeral_members_that_expire() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let primary = Identity::init(pdir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let primary = Cluster::new(primary, "0.1.0");
    primary.set_bootstrap_secret("s3cret-shared-by-helm".into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The wrong secret: the primary's proof doesn't match, so its CA isn't trusted.
    let e = bootstrap_token(&url, "guess").await.unwrap_err();
    assert!(e.contains("didn't prove"), "{e}");
    let token = bootstrap_token(&url, "s3cret-shared-by-helm")
        .await
        .unwrap();
    assert_eq!(
        token.ca_fp,
        pki::hex(&pki::fingerprint(&primary.identity.ca_pem).unwrap())
    );

    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: true,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let pod =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "k8s", false, vec![]).unwrap();
    let rec = primary
        .identity
        .registry()
        .into_iter()
        .find(|n| n.node_id == pod.meta.node_id)
        .unwrap();
    assert!(rec.ephemeral && !rec.eligible && !rec.voter(), "{rec:?}");

    // A second pod joins but never connects (it died at once).
    let key2 = pki::new_node_key().unwrap();
    let mut req2 = req.clone();
    req2.csr_pem = key2.csr_pem.clone();
    let ghost = join(&token, &req2).await.unwrap().node_id;
    // The connected pod stays; the one never heard from goes once the TTL passes.
    let pod = Cluster::new(pod, "0.1.0");
    let (pod_stop_tx, pod_stop) = watch::channel(false);
    tokio::spawn(dial(Arc::clone(&pod), pod_stop));
    let p = Arc::clone(&primary);
    wait_for(|| p.members().iter().any(|m| m.connected)).await;
    assert_eq!(primary.gc_ephemeral(Duration::ZERO), vec![ghost.clone()]);
    let ids: Vec<String> = primary
        .identity
        .registry()
        .into_iter()
        .map(|n| n.node_id)
        .collect();
    assert!(ids.contains(&pod.identity.meta.node_id) && !ids.contains(&ghost));
    // Within the TTL, nothing goes.
    assert_eq!(primary.gc_ephemeral(Duration::from_secs(600)).len(), 0);
    let _ = pod_stop_tx.send(true);
    let _ = stop_tx.send(true);
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one scenario: join, stream, RPCs, renewal
async fn clu_001_join_then_mutual_stream_registers_both_peers() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");

    let primary = Identity::init(pdir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let token = primary
        .create_token_for(
            600,
            Some(vec![url.clone()]),
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let primary = Cluster::new(primary, "0.1.0");
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The replica joins: the token pins the CA; the secret earns a certificate.
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "pi".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let replica =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "pi", true, vec![]).unwrap();
    assert_eq!(replica.meta.cluster_id, token.cluster_id);
    assert!(!replica.holds_ca());

    // Tokens are reusable until they expire (a Kubernetes Secret holds one for every pod,
    // spec/12 §2); a wrong secret is refused.
    let mut bad = req.clone();
    bad.secret = "tt_wrong".into();
    assert!(
        join(&token, &bad)
            .await
            .unwrap_err()
            .contains("unknown or expired")
    );

    // The replica dials out; each side learns the other.
    let replica = Cluster::new(replica, "0.1.0");
    tokio::spawn(dial(Arc::clone(&replica), stop.clone()));
    let (p, r) = (Arc::clone(&primary), Arc::clone(&replica));
    wait_for(|| p.members().len() == 1 && r.members().len() == 1).await;
    let seen_by_primary = &primary.members()[0];
    assert_eq!(seen_by_primary.node_id, replica.identity.meta.node_id);
    assert_eq!(seen_by_primary.site, "pi");
    assert_eq!(seen_by_primary.via, "inbound");
    let seen_by_replica = &replica.members()[0];
    assert_eq!(seen_by_replica.node_id, primary.identity.meta.node_id);
    assert!(seen_by_replica.primary);
    assert!(seen_by_replica.up(now_ms()));

    // CLU-002 — federated reads ride the same stream, both ways.
    let echo: RpcHandler = Arc::new(|_peer, kind, body| {
        Box::pin(async move {
            if kind == "fail" {
                return Err("asked to fail".to_owned());
            }
            let mut b = body;
            b.extend_from_slice(b"!");
            Ok(b)
        })
    });
    // The primary also signs certificate renewals (T5.4c, below).
    let (p, e) = (Arc::clone(&primary), Arc::clone(&echo));
    primary.set_rpc_handler(Arc::new(move |peer, kind, body| {
        if kind == crate::renew::KIND {
            let p = Arc::clone(&p);
            return Box::pin(async move { crate::renew::answer(&p, &peer, &body) });
        }
        e(peer, kind, body)
    }));
    replica.set_rpc_handler(echo);
    let pid = primary.identity.meta.node_id.clone();
    let rid = replica.identity.meta.node_id.clone();
    let p = Arc::clone(&primary);
    wait_for(|| p.reachable_peers().contains(&rid)).await;
    let t = Duration::from_secs(2);
    assert_eq!(
        replica.call(&pid, "echo", b"hi".to_vec(), t).await.unwrap(),
        b"hi!"
    );
    assert_eq!(
        primary.call(&rid, "echo", b"yo".to_vec(), t).await.unwrap(),
        b"yo!"
    );
    assert_eq!(
        primary.call(&rid, "fail", vec![], t).await.unwrap_err(),
        "asked to fail"
    );
    assert!(
        primary
            .call("nobody", "echo", vec![], t)
            .await
            .unwrap_err()
            .contains("no stream")
    );
    let all = primary.call_all("echo", b"x", t).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1.as_deref().unwrap(), b"x!");

    // REQ: CLU-001 (T5.4c) — certificate renewal. The primary answers `cert.renew` for the
    // asking peer only; the replica keeps its key and node ID and gets a fresh certificate.
    // The replica is eligible and holds the cluster key; set it aside so it must ask.
    let rdir = replica.identity.dir.clone();
    let key = rdir.join("ca.key");
    let had_key = key.exists();
    if had_key {
        std::fs::rename(&key, rdir.join("ca.key.aside")).unwrap();
    }
    let before = replica.identity.reload().cert_pem;
    std::thread::sleep(Duration::from_millis(1100)); // a later notBefore
    crate::renew::renew_now(&replica).await.unwrap();
    if had_key {
        std::fs::rename(rdir.join("ca.key.aside"), &key).unwrap();
    }
    let after = replica.identity.reload();
    assert!(
        primary.events().iter().any(|e| e.kind == "cert_issued"),
        "the primary signed it"
    );
    assert_ne!(after.cert_pem, before, "a new certificate");
    assert_eq!(after.meta.node_id, rid, "same node ID");
    crate::pki::verify_issued(&after.cert_pem, &after.ca_pem).unwrap();
    assert_eq!(replica.cert_generation(), 1);
    assert!(!crate::renew::due(&after.cert_pem));
    // Someone else's CSR is refused: the certificate names come from the asking peer.
    let csr = crate::pki::csr_for(&after.key_pem).unwrap();
    assert!(crate::renew::answer(&primary, "0123456789abcdef", csr.as_bytes()).is_err());
    // The primary (it holds the key) renews itself.
    crate::renew::renew_now(&primary).await.unwrap();
    // A forged certificate (another CA) fails verification.
    let other = crate::pki::new_ca("other").unwrap();
    assert!(crate::pki::verify_issued(&other.cert_pem, &after.ca_pem).is_err());
    let _ = stop_tx.send(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_token_for_another_ca_is_refused_before_the_secret_is_sent() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let real = Identity::init(a.path(), "real", vec![url.clone()], "k8s").unwrap();
    let other = Identity::init(b.path(), "other", vec![url.clone()], "k8s").unwrap();
    // A token from `other` pointed at `real`'s address: the CA pin fails in the handshake.
    let token = other.create_token(600, Some(vec![url.clone()])).unwrap();
    let (_stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Cluster::new(real, "0.1.0"), addr, stop));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem,
        advertise: vec![],
        site: "x".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let err = join(&token, &req).await.unwrap_err();
    assert!(err.contains("doesn't match the join token"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn clu_001_streams_need_a_cluster_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let id = Identity::init(dir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let token = id.create_token(600, Some(vec![url.clone()])).unwrap();
    let (_stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Cluster::new(id, "0.1.0"), addr, stop));
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Connect with the join-time TLS (CA pinned, no client certificate) and ask for a stream.
    let mut fp = [0u8; 32];
    for (i, b) in fp.iter_mut().enumerate() {
        *b = u8::from_str_radix(&token.ca_fp[i * 2..i * 2 + 2], 16).unwrap();
    }
    let p = provider();
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&p))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCa { fp, provider: p }))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tls_connect(&url, Arc::new(cfg)).await.unwrap();
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(conn);
    let r = send
        .send_request(
            Request::post(format!("https://{CLUSTER_NAME}/cluster/v1/stream"))
                .body(Full::new(Bytes::new()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

/// An HTTP/2 frame a raw client read (RFC 9113 §4): its type, flags, stream and payload.
#[derive(Debug)]
pub(super) struct H2Frame {
    pub(super) kind: u8,
    pub(super) flags: u8,
    pub(super) stream: u32,
    pub(super) payload: Vec<u8>,
}

pub(super) const H2_DATA: u8 = 0x0;
pub(super) const H2_HEADERS: u8 = 0x1;
pub(super) const H2_RST_STREAM: u8 = 0x3;
pub(super) const H2_SETTINGS: u8 = 0x4;
pub(super) const H2_PING: u8 = 0x6;
pub(super) const H2_GOAWAY: u8 = 0x7;
pub(super) const H2_WINDOW_UPDATE: u8 = 0x8;
pub(super) const H2_ACK: u8 = 0x1;
/// `END_STREAM`, on HEADERS and DATA.
pub(super) const H2_END_STREAM: u8 = 0x1;
/// `END_HEADERS`.
pub(super) const H2_END_HEADERS: u8 = 0x4;
/// `END_HEADERS | END_STREAM`.
pub(super) const H2_WHOLE_REQUEST: u8 = 0x5;
const H2_ENHANCE_YOUR_CALM: u32 = 0xb;

pub(super) fn h2_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap();
    let mut f = len.to_be_bytes()[1..].to_vec();
    f.extend_from_slice(&[kind, flags]);
    f.extend_from_slice(&stream.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

/// The next frame, or `None` once the connection is closed.
pub(super) async fn h2_read(s: &mut tokio_rustls::client::TlsStream<TcpStream>) -> Option<H2Frame> {
    use tokio::io::AsyncReadExt;
    let mut h = [0u8; 9];
    s.read_exact(&mut h).await.ok()?;
    let mut payload = vec![0; usize::try_from(u32::from_be_bytes([0, h[0], h[1], h[2]])).ok()?];
    s.read_exact(&mut payload).await.ok()?;
    Some(H2Frame {
        kind: h[3],
        flags: h[4],
        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff,
        payload,
    })
}

/// The join-time TLS (the CA `token` pins, no client certificate): a connection without a member
/// certificate.
pub(super) fn join_tls(token: &Token) -> Arc<ClientConfig> {
    let mut fp = [0u8; 32];
    for (i, b) in fp.iter_mut().enumerate() {
        *b = u8::from_str_radix(&token.ca_fp[i * 2..i * 2 + 2], 16).unwrap();
    }
    let p = provider();
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&p))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCa { fp, provider: p }))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Arc::new(cfg)
}

/// A TLS connection to the cluster listener at `url` with `cfg`, retried until the listener is up.
pub(super) async fn tls_to(
    url: &str,
    cfg: &Arc<ClientConfig>,
) -> tokio_rustls::client::TlsStream<TcpStream> {
    for _ in 0..200 {
        if let Ok(t) = tls_connect(url, Arc::clone(cfg)).await {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the cluster listener isn't up");
}

/// A raw HTTP/2 connection to the cluster listener at `url` with `cfg` (TLS with or without a
/// client certificate), past both prefaces, and the payload of the listener's SETTINGS.
pub(super) async fn h2_raw_with(
    url: &str,
    cfg: &Arc<ClientConfig>,
) -> (tokio_rustls::client::TlsStream<TcpStream>, Vec<u8>) {
    use tokio::io::AsyncWriteExt;
    let mut s = tls_to(url, cfg).await;
    let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    hello.extend(h2_frame(H2_SETTINGS, 0, 0, &[]));
    s.write_all(&hello).await.unwrap();
    let f = tokio::time::timeout(CONNECT_TIMEOUT, h2_read(&mut s))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((f.kind, f.flags & H2_ACK), (H2_SETTINGS, 0), "{f:?}");
    s.write_all(&h2_frame(H2_SETTINGS, H2_ACK, 0, &[]))
        .await
        .unwrap();
    (s, f.payload)
}

/// Sends `frames` and a PING in one write: the frames read before the PING's answer, or `None`
/// if the connection closed first (it reads in order, so it had read all of `frames`).
async fn h2_then_ping(
    s: &mut tokio_rustls::client::TlsStream<TcpStream>,
    mut frames: Vec<u8>,
) -> Option<Vec<H2Frame>> {
    use tokio::io::AsyncWriteExt;
    frames.extend(h2_frame(H2_PING, 0, 0, b"wayline"));
    s.write_all(&frames).await.unwrap();
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut seen = Vec::new();
        loop {
            let f = h2_read(s).await?;
            if f.kind == H2_PING && f.flags & H2_ACK != 0 {
                return Some(seen);
            }
            seen.push(f);
        }
    })
    .await
    .expect("the listener answers the PING or closes the connection")
}

/// Sends `frames` in one write; every frame read until the listener closes the connection.
async fn h2_until_closed(
    s: &mut tokio_rustls::client::TlsStream<TcpStream>,
    frames: &[u8],
) -> Vec<H2Frame> {
    use tokio::io::AsyncWriteExt;
    s.write_all(frames).await.unwrap();
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut seen = Vec::new();
        while let Some(f) = h2_read(s).await {
            seen.push(f);
        }
        seen
    })
    .await
    .expect("the listener closes the connection")
}

pub(super) fn h2_goaways(frames: &[H2Frame]) -> Vec<u32> {
    frames
        .iter()
        .filter(|f| f.kind == H2_GOAWAY)
        .map(|f| u32::from_be_bytes(f.payload[4..8].try_into().unwrap()))
        .collect()
}

/// `n` requests on the client's streams from `first` on: `GET /` (three HPACK static-table
/// entries) each reset as soon as sent, or, `malformed`, a request without `:method`, which the
/// listener resets itself.
fn h2_requests(first: u32, n: usize, malformed: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut id = first;
    for _ in 0..n {
        if malformed {
            out.extend(h2_frame(H2_HEADERS, H2_WHOLE_REQUEST, id, &[0x87, 0x84]));
        } else {
            out.extend(h2_frame(
                H2_HEADERS,
                H2_WHOLE_REQUEST,
                id,
                &[0x82, 0x87, 0x84],
            ));
            out.extend(h2_frame(H2_RST_STREAM, 0, id, &8u32.to_be_bytes()));
        }
        id += 2;
    }
    out
}

/// REQ: CLU-001 (ADR-212) — the cluster listener's reset bounds are its own, on a member's
/// connection (one without a member certificate makes at most two requests: see
/// `clu_001_rapid_resets_without_a_member_certificate_reach_the_handler_at_most_twice`): a
/// connection may open and reset `H2_MAX_PENDING_ACCEPT_RESET_STREAMS` streams before the
/// listener takes them up, and the listener resets up to `H2_MAX_LOCAL_ERROR_RESET_STREAMS`
/// malformed requests on one connection; one more of either closes that connection with a GOAWAY
/// (`ENHANCE_YOUR_CALM`), and the listener's other connections go on.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_h2_resets_past_the_bound_close_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let id = Identity::init(dir.path(), "home", vec![url.clone()], "k8s").unwrap();
    // The node's own certificate: a member's.
    let member = client_config(&id).unwrap();
    let (_stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Cluster::new(id, "0.1.0"), addr, stop));

    let bound = H2_MAX_PENDING_ACCEPT_RESET_STREAMS;
    let (mut at, _) = h2_raw_with(&url, &member).await;
    let seen = h2_then_ping(&mut at, h2_requests(1, bound, false))
        .await
        .expect("open at the bound");
    assert!(h2_goaways(&seen).is_empty(), "{seen:?}");
    let (mut past, _) = h2_raw_with(&url, &member).await;
    let seen = h2_until_closed(&mut past, &h2_requests(1, bound + 1, false)).await;
    assert_eq!(h2_goaways(&seen), [H2_ENHANCE_YOUR_CALM], "{seen:?}");

    let bound = H2_MAX_LOCAL_ERROR_RESET_STREAMS;
    let (mut s, _) = h2_raw_with(&url, &member).await;
    let seen = h2_then_ping(&mut s, h2_requests(1, bound, true))
        .await
        .expect("open at the bound");
    assert!(h2_goaways(&seen).is_empty(), "{seen:?}");
    let next = 1 + 2 * u32::try_from(bound).unwrap();
    let seen = h2_until_closed(&mut s, &h2_requests(next, 1, true)).await;
    assert_eq!(h2_goaways(&seen), [H2_ENHANCE_YOUR_CALM], "{seen:?}");

    assert!(
        h2_then_ping(&mut at, Vec::new()).await.is_some(),
        "the first connection is still up"
    );
}

#[test]
fn clu_001_cluster_urls_default_to_port_8443() {
    assert_eq!(authority("https://10.0.0.1").unwrap(), "10.0.0.1:8443");
    assert_eq!(authority("https://pi.lan:9443/x").unwrap(), "pi.lan:9443");
    assert_eq!(authority("[fd00::1]").unwrap(), "[fd00::1]:8443");
    assert!(authority("https://").is_err());
}

/// A TCP proxy that delays every byte by `one_way` in each direction (latency without a
/// bandwidth cap): a simulated WAN for the CLU-003 propagation test.
async fn delay_proxy(to: SocketAddr, one_way: Duration) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(server) = TcpStream::connect(to).await else {
                    return;
                };
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                for (mut r, mut w) in [
                    (
                        Box::new(cr) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
                        Box::new(sw) as Box<dyn tokio::io::AsyncWrite + Unpin + Send>,
                    ),
                    (Box::new(sr), Box::new(cw)),
                ] {
                    let (tx, mut rx) =
                        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 * 1024];
                        loop {
                            match r.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    if tx
                                        .send((
                                            tokio::time::Instant::now() + one_way,
                                            buf[..n].to_vec(),
                                        ))
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                        }
                    });
                    tokio::spawn(async move {
                        while let Some((at, data)) = rx.recv().await {
                            tokio::time::sleep_until(at).await;
                            if w.write_all(&data).await.is_err() {
                                return;
                            }
                        }
                        let _ = w.shutdown().await;
                    });
                }
            });
        }
    });
    addr
}

fn random_blob(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            u8::try_from(i % 251)
                .unwrap_or(0)
                .wrapping_mul(31)
                .wrapping_add(seed)
        })
        .collect()
}

/// Publishes `config` + `shards` as manifest `seq`, signed with the CA key in `dir`.
fn publish(primary: &Cluster, dir: &std::path::Path, seq: u64, config: &[u8], shards: &[Vec<u8>]) {
    use crate::sync::{FilterRef, blob_ref};
    let ca_key = std::fs::read_to_string(crate::node::dir_of(dir).join("ca.key")).unwrap();
    let mut blobs = HashMap::new();
    let config_ref = blob_ref("config.json", config);
    blobs.insert(
        config_ref.hash.clone(),
        BlobSource::Bytes(Bytes::from(config.to_vec())),
    );
    let mut refs = Vec::new();
    for (i, s) in shards.iter().enumerate() {
        let r = blob_ref(&format!("subtree-{i}.fst"), s);
        blobs.insert(r.hash.clone(), BlobSource::Bytes(Bytes::from(s.clone())));
        refs.push(r);
    }
    let m = ClusterManifest {
        cluster_id: primary.identity.meta.cluster_id.clone(),
        epoch: 1,
        seq,
        created_ms: now_ms(),
        primary: primary.identity.meta.node_id.clone(),
        config: config_ref,
        filter: Some(FilterRef {
            version: seq,
            blobs: refs,
        }),
        ..ClusterManifest::default()
    };
    primary.publish(Signed::sign(&m, &ca_key).unwrap(), blobs);
}

// REQ: CLU-003 (T5.2 AC) — a list change ships only the changed blobs, and propagation is
// ≤ 5 s p95 across a simulated WAN (50 ms RTT).
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one scenario, start to finish
async fn clu_003_replicas_fetch_only_changed_blobs_and_converge_fast_over_a_wan() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let wan = delay_proxy(addr, Duration::from_millis(25)).await;
    let url = format!("https://{wan}");
    let primary_id = Identity::init(pdir.path(), "home", vec![url.clone()], "home-pi").unwrap();
    let token = primary_id
        .create_token_for(
            600,
            None,
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let primary = Cluster::new(primary_id, "0.1.0");
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let replica_id =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "k8s", true, vec![]).unwrap();
    let replica = Cluster::new(replica_id, "0.1.0");
    let store = BlobStore::open(rdir.path()).unwrap();

    // What the replica applied: (seq, config bytes, fetched blobs, when).
    let applied = Arc::new(Mutex::new(
        Vec::<(u64, Vec<u8>, usize, tokio::time::Instant)>::new(),
    ));
    {
        let (applied, store2) = (Arc::clone(&applied), store.clone());
        tokio::spawn(follow(
            Arc::clone(&replica),
            store.clone(),
            (0, 0),
            move |m| {
                let (applied, store) = (Arc::clone(&applied), store2.clone());
                async move {
                    let config = store.read(&m.config)?;
                    applied
                        .lock()
                        .unwrap()
                        .push((m.seq, config, 0, tokio::time::Instant::now()));
                    Ok(())
                }
            },
            stop.clone(),
        ));
    }
    tokio::spawn(dial(Arc::clone(&replica), stop.clone()));

    // Manifest 1: config + 8 shards of 512 KiB, all fetched.
    let mut shards: Vec<Vec<u8>> = (0..8).map(|i| random_blob(512 * 1024, i)).collect();
    publish(&primary, pdir.path(), 1, b"{\"v\":1}", &shards);
    for _ in 0..200 {
        if applied.lock().unwrap().iter().any(|x| x.0 == 1) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        applied.lock().unwrap().iter().any(|x| x.0 == 1),
        "not applied: {:?}; connected {:?}; members {}",
        replica.sync_status(),
        replica.connected_primary(),
        replica.members().len()
    );
    assert_eq!(replica.sync_status().fetched, 9);

    // Manifest 2: one shard changes; only it is fetched.
    shards[3] = random_blob(512 * 1024, 99);
    publish(&primary, pdir.path(), 2, b"{\"v\":1}", &shards);
    let a = Arc::clone(&applied);
    wait_for(|| a.lock().unwrap().iter().any(|x| x.0 == 2)).await;
    assert_eq!(
        replica.sync_status().fetched,
        1,
        "a list change ships only the changed blob"
    );
    // The primary's heartbeats learn what the replica applied.
    let p = Arc::clone(&primary);
    wait_for(|| p.members().first().is_some_and(|m| m.applied_seq == 2)).await;

    // 20 config changes over the 50 ms RTT link: p95 propagation ≤ 5 s.
    let mut times = Vec::new();
    for seq in 3..23u64 {
        let config = format!("{{\"v\":{seq}}}");
        let t0 = tokio::time::Instant::now();
        publish(&primary, pdir.path(), seq, config.as_bytes(), &shards);
        let a = Arc::clone(&applied);
        let mut done = None;
        for _ in 0..400 {
            if let Some(x) = a.lock().unwrap().iter().find(|x| x.0 == seq) {
                done = Some(x.3);
                assert_eq!(x.1, config.as_bytes());
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        times.push(
            done.expect("change never arrived")
                .saturating_duration_since(t0),
        );
    }
    times.sort();
    let p95 = times[(times.len() * 95).div_ceil(100) - 1];
    eprintln!(
        "propagation over 50 ms RTT: p50 {:?}, p95 {p95:?}",
        times[times.len() / 2]
    );
    assert!(p95 <= Duration::from_secs(5), "p95 {p95:?}");
    assert!(replica.sync_status().error.is_none());
    // CLU-008 — the round-trip time comes from heartbeat echoes (the proxy adds 50 ms), and the
    // timeline has the connection and the applies.
    let p = Arc::clone(&primary);
    wait_for(|| p.members().first().and_then(|m| m.rtt_ms).is_some()).await;
    let rtt = primary.members()[0].rtt_ms.unwrap();
    // At least the proxy's 50 ms. A first echo can queue behind a blob transfer on the same
    // stream, so the upper bound is loose.
    assert!((50..10_000).contains(&rtt), "rtt {rtt} ms");
    assert!(primary.members()[0].connected);
    let kinds: Vec<&str> = replica.events().iter().map(|e| e.kind).collect();
    assert!(
        kinds.contains(&"connected") && kinds.contains(&"applied"),
        "{kinds:?}"
    );
    assert!(primary.events().iter().any(|e| e.kind == "joined"));
    assert_eq!(replica.newest_seq(), 22);
    assert!(replica.behind_since().is_none());
    let _ = stop_tx.send(true);
}

// REQ: CLU-003 — a manifest that isn't signed by the cluster CA is ignored.
#[tokio::test(flavor = "multi_thread")]
async fn clu_003_unsigned_manifests_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(dir.path(), "home", vec!["https://127.0.0.1:1".into()], "x").unwrap();
    let node = Cluster::new(id, "0.1.0");
    let other = pki::new_ca("evil").unwrap();
    let m = ClusterManifest {
        cluster_id: node.identity.meta.cluster_id.clone(),
        epoch: 1,
        seq: 1,
        created_ms: 0,
        primary: "x".into(),
        config: crate::sync::blob_ref("config.json", b"{}"),
        filter: None,
        ..ClusterManifest::default()
    };
    let applied = Arc::new(Mutex::new(0));
    let (stop_tx, stop) = watch::channel(false);
    let a = Arc::clone(&applied);
    tokio::spawn(follow(
        Arc::clone(&node),
        BlobStore::open(dir.path()).unwrap(),
        (0, 0),
        move |_| {
            let a = Arc::clone(&a);
            async move {
                *a.lock().unwrap() += 1;
                Ok(())
            }
        },
        stop,
    ));
    node.incoming
        .send_replace(Some(Arc::new(Signed::sign(&m, &other.key_pem).unwrap())));
    let n = Arc::clone(&node);
    wait_for(|| n.sync_status().error.is_some()).await;
    assert_eq!(*applied.lock().unwrap(), 0);
    let _ = stop_tx.send(true);
}

// REQ: CLU-005 (ADR-051) — a primary that's fenced (stepped down to a newer epoch) can't
// publish any more, least of all in the new primary's epoch; before that, it publishes as usual.
#[test]
fn clu_005_a_fenced_primary_never_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (role, epoch) = c.role();
    assert_eq!(role, Role::Primary);
    let signed = || crate::sync::Signed {
        json: b"{}".to_vec(),
        sig: Vec::new(),
    };
    assert!(c.publish_as(epoch, signed(), HashMap::new()));
    assert!(c.published().is_some());
    // A newer primary appears: this node steps down.
    c.set_role(Role::Replica, epoch + 1).unwrap();
    assert!(
        !c.publish_as(epoch, signed(), HashMap::new()),
        "old epoch: fenced"
    );
    assert!(
        !c.publish_as(epoch + 1, signed(), HashMap::new()),
        "the new epoch isn't this node's to publish in"
    );
}

// REQ: CLU-013 (ADR-116) — two heads: a canary version reaches only its peers (every send
// path asks `head_for`), everyone else and an unknown peer get the stable one; a new stable
// publish ends the canary head; a fenced node can't start one.
#[test]
fn clu_013_the_canary_head_reaches_only_its_peers() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (_, epoch) = c.role();
    let signed = |v: &str| crate::sync::Signed {
        json: v.as_bytes().to_vec(),
        sig: Vec::new(),
    };
    assert!(c.publish_as(epoch, signed("stable"), HashMap::new()));
    assert!(c.canary().is_none());
    let peers: std::collections::BTreeSet<String> = ["pod-a".to_owned()].into();
    let mut blobs = HashMap::new();
    blobs.insert("h".repeat(64), BlobSource::Bytes(Bytes::from_static(b"x")));
    assert!(c.publish_canary_as(epoch, signed("canary"), peers, blobs));
    let json = |s: Option<Arc<Signed>>| String::from_utf8(s.unwrap().json.clone()).unwrap();
    assert_eq!(json(c.head_for(Some("pod-a"))), "canary");
    assert_eq!(json(c.head_for(Some("pi"))), "stable", "a non-canary peer");
    assert_eq!(json(c.head_for(None)), "stable", "an unknown peer");
    assert_eq!(json(c.published()), "stable");
    assert!(
        c.served.lock().unwrap().contains_key(&"h".repeat(64)),
        "canary blobs served"
    );
    // Promotion (or a pin) publishes a new stable head: the canary head ends.
    assert!(c.publish_as(epoch, signed("next"), HashMap::new()));
    assert!(c.canary().is_none());
    assert_eq!(json(c.head_for(Some("pod-a"))), "next");
    c.set_role(Role::Replica, epoch + 1).unwrap();
    assert!(!c.publish_canary_as(
        epoch,
        signed("late"),
        ["pod-a".into()].into(),
        HashMap::new()
    ));
}

// REQ: CLU-009 — a resolver pod shutting down leaves at once (no "down" member until it
// expires); a member that isn't ephemeral can't be removed that way. A pod that dies without
// leaving still expires as before (see the test above).
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_a_pod_that_shuts_down_leaves_at_once() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let primary = Identity::init(pdir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let primary = Cluster::new(primary, "0.1.0");
    primary.set_bootstrap_secret("s3cret-shared-by-helm".into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let token = bootstrap_token(&url, "s3cret-shared-by-helm")
        .await
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: true,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let pod =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "k8s", false, vec![]).unwrap();
    let pod = Cluster::new(pod, "0.1.0");
    let id = pod.identity.meta.node_id.clone();
    let (pod_stop_tx, pod_stop) = watch::channel(false);
    tokio::spawn(dial(Arc::clone(&pod), pod_stop));
    let (p, q) = (Arc::clone(&primary), Arc::clone(&pod));
    wait_for(|| p.members().iter().any(|m| m.connected)).await;
    wait_for(|| q.reachable_primary().is_some()).await;

    pod.leave(Duration::from_secs(2)).await.unwrap();
    assert!(
        !primary.members().iter().any(|m| m.node_id == id),
        "gone from the members"
    );
    assert!(
        !primary.identity.registry().iter().any(|n| n.node_id == id),
        "gone from the registry"
    );
    assert!(
        primary
            .events()
            .iter()
            .any(|e| e.kind == "left" && e.node == id)
    );

    // The primary itself (not ephemeral) can't be removed that way.
    let me = primary.identity.meta.node_id.clone();
    assert!(primary.remove_ephemeral(&me).is_err());

    let _ = pod_stop_tx.send(true);
    let _ = stop_tx.send(true);
}

// REQ: CLU-002, CLU-009 — a pod that left isn't a reachable peer any more. Otherwise every
// federated read asked it, timed out, and the dashboard said "<node id> didn't answer".
#[tokio::test(flavor = "multi_thread")]
async fn clu_002_a_pod_that_left_is_not_asked_by_federated_reads() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let primary = Identity::init(pdir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let primary = Cluster::new(primary, "0.1.0");
    primary.set_bootstrap_secret("s3cret-shared-by-helm".into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let token = bootstrap_token(&url, "s3cret-shared-by-helm")
        .await
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: true,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let pod =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "k8s", false, vec![]).unwrap();
    let pod = Cluster::new(pod, "0.1.0");
    let id = pod.identity.meta.node_id.clone();
    let (pod_stop_tx, pod_stop) = watch::channel(false);
    tokio::spawn(dial(Arc::clone(&pod), pod_stop));
    let (p, q) = (Arc::clone(&primary), Arc::clone(&pod));
    wait_for(|| p.reachable_peers().contains(&id)).await;
    wait_for(|| q.reachable_primary().is_some()).await;

    pod.leave(Duration::from_secs(2)).await.unwrap();
    assert!(
        !primary.reachable_peers().contains(&id),
        "a pod that left is still listed as a reachable peer"
    );
    let _ = pod_stop_tx.send(true);
    let _ = stop_tx.send(true);
}

// REQ: CLU-001, CLU-009 (ADR-051, ADR-058) — a member decides nothing about its own standing:
// a join with the shared bootstrap secret is an ephemeral member whatever it asks for, and a
// Hello can't make a known member eligible, so the cluster key is never shared on a peer's
// say-so. A join token may still bring an eligible node, which then gets the key.
#[test]
fn clu_009_a_bootstrap_join_or_a_hello_cannot_claim_eligibility() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let primary = Cluster::new(id, "0.1.0");
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: true,
        ephemeral: false,
        secret: "s3cret".into(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp = primary.identity.accept_join(&req, Some("s3cret")).unwrap();
    let record = |id: &str| {
        primary
            .identity
            .registry()
            .into_iter()
            .find(|n| n.node_id == id)
            .unwrap()
    };
    let rec = record(&resp.node_id);
    assert!(
        rec.ephemeral && !rec.eligible && !rec.witness && !rec.voter(),
        "a bootstrap join is ephemeral: {rec:?}"
    );
    // Its Hello claims eligibility: the registry keeps what the join decided, and no key
    // share is due.
    let mut peer = Some(resp.node_id.clone());
    let hello = Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: primary.identity.meta.cluster_id.clone(),
            node_id: resp.node_id.clone(),
            version: "0.1.0".into(),
            site: "k8s".into(),
            eligible: true,
            advertise: vec![],
            epoch: 1,
            applied_seq: 0,
            primary: false,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    };
    primary
        .on_frame(&mut peer, hello, "inbound", &EchoSlot::default())
        .unwrap();
    assert!(
        !record(&resp.node_id).eligible,
        "a Hello can't raise eligibility"
    );
    assert!(primary.key_share_for(&resp.node_id).is_none());
    // An eligible token may bring an eligible node, and then the key share is due.
    let token = primary
        .identity
        .create_token_for(
            60,
            None,
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let key2 = pki::new_node_key().unwrap();
    let req2 = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret,
        csr_pem: key2.csr_pem,
        advertise: vec![],
        site: "pi".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp2 = primary.identity.accept_join(&req2, Some("s3cret")).unwrap();
    assert!(record(&resp2.node_id).eligible && !record(&resp2.node_id).ephemeral);
    assert!(primary.key_share_for(&resp2.node_id).is_some());
}

// REQ: CLU-005 (ADR-051) — a newer epoch in a Hello or heartbeat fences the primary only when
// it comes from a voter: an ephemeral member's frames (unsigned, from a resolver pod that
// could be compromised) never demote it.
#[test]
fn clu_005_only_voters_can_fence_the_primary() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let primary = Cluster::new(id, "0.1.0");
    let join = |eligible: bool, ephemeral: bool, site: &str| {
        let key = pki::new_node_key().unwrap();
        let grants = crate::node::TokenGrants {
            eligible,
            witness: false,
        };
        let token = primary.identity.create_token_for(60, None, grants).unwrap();
        primary
            .identity
            .accept_join(
                &JoinRequest {
                    witness: false,
                    ephemeral,
                    secret: token.secret,
                    csr_pem: key.csr_pem,
                    advertise: vec![],
                    site: site.into(),
                    eligible,
                    version: "0.1.0".into(),
                },
                None,
            )
            .unwrap()
            .node_id
    };
    let pod = join(false, true, "k8s");
    let pi = join(true, false, "pi");
    let hello = |node_id: &str, epoch: u64, eligible: bool| Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: primary.identity.meta.cluster_id.clone(),
            node_id: node_id.to_owned(),
            version: "0.1.0".into(),
            site: "x".into(),
            eligible,
            advertise: vec![],
            epoch,
            applied_seq: 0,
            primary: true,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    };
    let heartbeat = |epoch: u64| Frame {
        body: Some(Body::Heartbeat(Heartbeat {
            ts_ms: 1,
            epoch,
            ..Heartbeat::default()
        })),
    };
    assert_eq!(primary.role(), (Role::Primary, 1));
    let echo = EchoSlot::default();
    // The pod claims to be the primary of epoch 99: ignored.
    let mut peer = Some(pod.clone());
    primary
        .on_frame(&mut peer, hello(&pod, 99, false), "inbound", &echo)
        .unwrap();
    primary
        .on_frame(&mut peer, heartbeat(100), "inbound", &echo)
        .unwrap();
    assert_eq!(
        primary.role(),
        (Role::Primary, 1),
        "a pod can't fence the primary"
    );
    // Claiming eligibility in the same Hello doesn't make it a voter first (review 05-01).
    primary
        .on_frame(&mut peer, hello(&pod, 101, true), "inbound", &echo)
        .unwrap();
    assert_eq!(
        primary.role(),
        (Role::Primary, 1),
        "nor by claiming to be eligible"
    );
    assert!(primary.is_primary());
    // REQ: CLU-005 — an old primary's key (it came back before it learned the newer epoch)
    // is refused without ending the stream: the frame is ignored, nothing is stored.
    let mut peer = Some(pi.clone());
    primary
        .on_frame(&mut peer, hello(&pi, 0, true), "inbound", &echo)
        .unwrap();
    let key = Frame {
        body: Some(Body::KeyShare(crate::wire::KeyShare {
            ca_key_pem: "not a key".into(),
            next_ca_key_pem: String::new(),
        })),
    };
    assert_eq!(primary.on_frame(&mut peer, key, "inbound", &echo), Ok(()));
    // An eligible node announcing epoch 2 (it was promoted): fenced.
    primary
        .on_frame(&mut peer, hello(&pi, 2, false), "inbound", &echo)
        .unwrap();
    assert_eq!(primary.role(), (Role::Replica, 2));
}

// REQ: CLU-001 (review 05-07) — join tokens are listed by ID (never the secret) and can be
// revoked before they expire; a revoked token no longer joins.
#[test]
fn clu_001_join_tokens_can_be_listed_and_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let a = id.create_token(600, None).unwrap();
    let b = id.create_token(60, None).unwrap();
    let id_of = |t: &crate::token::Token| {
        crate::node::token_id(&crate::token::Token::secret_hash(&t.secret)).to_owned()
    };
    let listed: Vec<String> = id.tokens().into_iter().map(|(t, _, _)| t).collect();
    assert_eq!(
        listed,
        vec![id_of(&b), id_of(&a)],
        "soonest to expire first"
    );
    assert!(listed.iter().all(|t| !a.secret.contains(t.as_str())));
    assert!(id.revoke_token("abc").is_err(), "too short to be safe");
    assert_eq!(id.revoke_token(&id_of(&a)).unwrap(), 1);
    assert_eq!(id.revoke_token(&id_of(&a)).unwrap(), 0, "already gone");
    assert_eq!(id.tokens().len(), 1);
    let join = |secret: String| JoinRequest {
        witness: false,
        ephemeral: false,
        secret,
        csr_pem: pki::new_node_key().unwrap().csr_pem,
        advertise: vec![],
        site: "pi".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    assert!(
        id.accept_join(&join(a.secret.clone()), None).is_err(),
        "revoked"
    );
    assert!(id.accept_join(&join(b.secret.clone()), None).is_ok());
}

// REQ: CLU-001 (review 05 q1, ADR-051) — a join token says what it may bring: a plain one
// brings a plain member, never an eligible node (which would get the cluster key) or a witness.
#[test]
fn clu_001_a_plain_join_token_brings_a_plain_member() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let primary = Cluster::new(id, "0.1.0");
    let plain = primary.identity.create_token(60, None).unwrap();
    let asks_eligible = |secret: String| JoinRequest {
        witness: false,
        ephemeral: false,
        secret,
        csr_pem: pki::new_node_key().unwrap().csr_pem,
        advertise: vec![],
        site: "pi".into(),
        eligible: true,
        version: "0.1.0".into(),
    };
    let e = primary
        .identity
        .accept_join(&asks_eligible(plain.secret.clone()), Some("s3cret"))
        .unwrap_err();
    assert!(e.contains("--eligible"), "{e}");
    let mut as_witness = asks_eligible(plain.secret);
    as_witness.witness = true;
    assert!(
        primary
            .identity
            .accept_join(&as_witness, None)
            .unwrap_err()
            .contains("--witness")
    );
    let mut plain_member = asks_eligible(primary.identity.create_token(60, None).unwrap().secret);
    plain_member.eligible = false;
    assert!(primary.identity.accept_join(&plain_member, None).is_ok());
}

// REQ: CLU-013 — a node running a canary version counts as at the stable version it would
// replace, so the nodes waiting out the bake aren't behind; without a canary version it's at
// its applied version.
#[test]
fn clu_013_lag_counts_stable_versions_only() {
    assert_eq!(stable_seq(8, 7), 7, "a canary of 7 running 8");
    assert_eq!(stable_seq(8, 0), 8);
    // Plain replicas at 7, a canary and the primary at 8 (of 7): nobody is behind.
    let newest = [stable_seq(7, 0), stable_seq(8, 7), stable_seq(8, 7)]
        .into_iter()
        .max()
        .unwrap();
    assert_eq!(newest, 7);
    // A replica still at 6 is.
    assert!(stable_seq(6, 0) < newest);
}

// REQ: CLU-005, CLU-009 (T10.7, ADR-143) — a member the registry doesn't know (a resolver pod
// that left, or expired, and reconnected with its still-valid certificate) is trusted with
// nothing: its Hello's claim of eligibility doesn't stick, it gets no key share, its higher
// epoch doesn't fence the primary, and its vote requests are refused.
#[test]
fn clu_005_an_unknown_member_is_trusted_with_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let primary = Cluster::new(id, "0.1.0");
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: true,
        secret: "s3cret".into(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let resp = primary.identity.accept_join(&req, Some("s3cret")).unwrap();
    let pod = resp.node_id.clone();
    // It leaves: the registry forgets it, but its certificate still opens a stream.
    primary.remove_ephemeral(&pod).unwrap();
    assert!(!primary.identity.registry().iter().any(|n| n.node_id == pod));
    let before = primary.role();

    let mut peer = Some(pod.clone());
    let hello = Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: primary.identity.meta.cluster_id.clone(),
            node_id: pod.clone(),
            version: "0.1.0".into(),
            site: "k8s".into(),
            eligible: true,
            advertise: vec![],
            epoch: before.1 + 50,
            applied_seq: 0,
            primary: false,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    };
    primary
        .on_frame(&mut peer, hello, "inbound", &EchoSlot::default())
        .unwrap();
    let rec = primary
        .identity
        .registry()
        .into_iter()
        .find(|n| n.node_id == pod)
        .unwrap();
    assert!(
        rec.ephemeral && !rec.eligible && !rec.witness,
        "back as a plain ephemeral member: {rec:?}"
    );
    assert!(primary.key_share_for(&pod).is_none(), "no cluster key");
    assert!(!primary.may_announce_epoch(&pod));
    assert!(!primary.may_announce_epoch("never-seen"));
    assert_eq!(
        primary.role(),
        before,
        "its epoch doesn't fence the primary"
    );

    let ask = crate::election::Ask {
        epoch: before.1 + 50,
        candidate: pod.clone(),
        round: 1,
        pre: false,
        applied: Default::default(),
    };
    let err =
        crate::failover::answer(&primary, &pod, &serde_json::to_vec(&ask).unwrap()).unwrap_err();
    assert!(err.contains("eligible"), "{err}");
    assert_eq!(primary.identity.ballot().epoch, 0, "the ballot didn't move");
}

// REQ: CLU-002 (T10.7) — an RPC answer counts only on the stream of the peer that was asked:
// another member can't answer, or fail, a call made to someone else.
#[test]
fn clu_002_an_answer_counts_only_from_the_peer_asked() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (done, mut answer) = tokio::sync::oneshot::channel();
    c.pending
        .lock()
        .unwrap()
        .insert(7, ("node-a".to_owned(), done));
    let reply = |text: &str| Frame {
        body: Some(Body::RpcResponse(RpcResponse {
            id: 7,
            body: text.as_bytes().to_vec(),
            error: String::new(),
        })),
    };
    let mut other = Some("node-b".to_owned());
    c.on_frame(&mut other, reply("forged"), "inbound", &EchoSlot::default())
        .unwrap();
    assert!(answer.try_recv().is_err(), "not from node-b");
    let mut before_hello = None;
    c.on_frame(
        &mut before_hello,
        reply("forged"),
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    assert!(answer.try_recv().is_err(), "not before a Hello");
    let mut asked = Some("node-a".to_owned());
    c.on_frame(&mut asked, reply("real"), "inbound", &EchoSlot::default())
        .unwrap();
    assert_eq!(answer.try_recv().unwrap().unwrap(), b"real");
}

// REQ: CLU-003 (T10.7, ADR-143) — the users and tokens (password hashes, TOTP secrets) aren't
// served to a resolver pod: it fetches everything else in the manifest, and is refused that.
#[tokio::test(flavor = "multi_thread")]
async fn clu_003_users_and_tokens_are_not_served_to_pods() {
    use crate::sync::blob_ref;
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let addr = free_port().await;
    let url = format!("https://{addr}");
    let primary = Identity::init(pdir.path(), "home", vec![url.clone()], "k8s").unwrap();
    let primary = Cluster::new(primary, "0.1.0");
    primary.set_bootstrap_secret("s3cret-shared-by-helm".into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let token = bootstrap_token(&url, "s3cret-shared-by-helm")
        .await
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: true,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let pod =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "k8s", false, vec![]).unwrap();
    let pod = Cluster::new(pod, "0.1.0");
    let (pod_stop_tx, pod_stop) = watch::channel(false);
    tokio::spawn(dial(Arc::clone(&pod), pod_stop));
    let q = Arc::clone(&pod);
    wait_for(|| q.reachable_primary().is_some()).await;

    let ca_key = std::fs::read_to_string(crate::node::dir_of(pdir.path()).join("ca.key")).unwrap();
    let (config, users) = (b"{}".to_vec(), br#"{"users":[]}"#.to_vec());
    let (config_ref, users_ref) = (
        blob_ref("config.json", &config),
        blob_ref("identities.json", &users),
    );
    let mut blobs = HashMap::new();
    blobs.insert(
        config_ref.hash.clone(),
        BlobSource::Bytes(Bytes::from(config)),
    );
    blobs.insert(
        users_ref.hash.clone(),
        BlobSource::Bytes(Bytes::from(users)),
    );
    let m = ClusterManifest {
        cluster_id: primary.identity.meta.cluster_id.clone(),
        epoch: 1,
        seq: 1,
        created_ms: now_ms(),
        primary: primary.identity.meta.node_id.clone(),
        config: config_ref.clone(),
        identities: Some(users_ref.clone()),
        ..ClusterManifest::default()
    };
    primary.publish(Signed::sign(&m, &ca_key).unwrap(), blobs);
    assert_eq!(
        m.blobs_for(true),
        vec![&config_ref],
        "a pod doesn't ask for them"
    );
    assert_eq!(m.blobs_for(false).len(), 2);

    let store = BlobStore::open(rdir.path()).unwrap();
    assert_eq!(pod.fetch(&[config_ref], &store).await.unwrap(), 1);
    let err = pod.fetch(&[users_ref], &store).await.unwrap_err();
    assert!(err.contains("403"), "{err}");
    let _ = pod_stop_tx.send(true);
    let _ = stop_tx.send(true);
}

// REQ: CLU-001 (ADR-051; GitHub issue #4) — a replica that couldn't reach the primary and
// settled on a peer goes back to the primary once it answers. The primary advertises a URL
// that nothing answers on (like an in-cluster Service name seen from outside Kubernetes), and
// a peer replica is another candidate. The stream to that peer used to be kept for good, and
// the primary's URLs were never tried again.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_replica_on_a_peer_goes_back_to_the_primary() {
    replica_with_a_dead_primary_url(Start::After).await;
}

// REQ: CLU-001 (GitHub issue #43) — the same, when the primary has opened its own stream to the
// replica before it answers on its URL (the primary dials eligible nodes too). That stream
// made the replica look attached to the primary, so it stayed on the peer and fetched every
// blob from it: 404 on each new blocklist.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_replica_on_a_peer_goes_back_while_the_primary_dials_it() {
    replica_with_a_dead_primary_url(Start::AfterDialingIn).await;
}

// The same cluster with the primary up from the start: the dead URL is skipped and the
// replica reaches the primary at once. It keeps the test above honest: when that one fails,
// it's the return to the primary that doesn't happen, not the set-up.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_replica_skips_a_dead_primary_url() {
    replica_with_a_dead_primary_url(Start::First).await;
}

/// When the primary of [`replica_with_a_dead_primary_url`] comes up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// Before the replica starts.
    First,
    /// After the replica has settled on the peer.
    After,
    /// After the replica has settled on the peer, and only once the primary has opened its
    /// own stream to the replica.
    AfterDialingIn,
}

/// One replica, one peer replica, and a primary whose first advertised URL is dead; `start`
/// says when the primary comes up.
#[allow(clippy::too_many_lines)] // one scenario: join, settle on the peer, go back
async fn replica_with_a_dead_primary_url(start: Start) {
    let primary_first = start == Start::First;
    let (pdir, adir, bdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (p_addr, b_addr, dead) = (free_port().await, free_port().await, free_port().await);
    let (p_url, b_url) = (format!("https://{p_addr}"), format!("https://{b_addr}"));
    // Where the replica serves, for the primary's own stream to it.
    let r_addr = free_port().await;
    let primary = Identity::init(
        pdir.path(),
        "home",
        vec![format!("https://{dead}"), p_url.clone()],
        "k8s",
    )
    .unwrap();
    let token = primary
        .create_token_for(
            600,
            Some(vec![p_url.clone()]),
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let join_node = |dir: &std::path::Path, site: &str, eligible: bool, advertise: Vec<String>| {
        let key = pki::new_node_key().unwrap();
        let req = JoinRequest {
            witness: false,
            ephemeral: false,
            secret: token.secret.clone(),
            csr_pem: key.csr_pem.clone(),
            advertise: advertise.clone(),
            site: site.into(),
            eligible,
            version: "0.1.0".into(),
        };
        let resp = primary.accept_join(&req, None).unwrap();
        Identity::save_joined(dir, &key.key_pem, &resp, site, eligible, advertise).unwrap()
    };
    let peer = join_node(bdir.path(), "pi", true, vec![b_url.clone()]);
    let replica = join_node(adir.path(), "lxc", false, vec![]);
    // What replication gives a replica: the registry, with the peer in it.
    replica.save_registry(&primary.registry()).unwrap();
    let (primary_id, peer_id) = (primary.meta.node_id.clone(), peer.meta.node_id.clone());

    let (peer, replica) = (Cluster::new(peer, "0.1.0"), Cluster::new(replica, "0.1.0"));
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&peer), b_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&replica), r_addr, stop.clone()));
    let mut primary = Some(primary);
    let mut start_primary = || {
        let c = Cluster::new(primary.take().unwrap(), "0.1.0");
        if start == Start::AfterDialingIn {
            // The primary's stream to the replica comes up first; its URL answers later.
            let cfg = client_config(&c.identity.reload()).unwrap();
            let (c2, r_url) = (Arc::clone(&c), format!("https://{r_addr}"));
            tokio::spawn(async move {
                let _ = stream_once(c2, &r_url, cfg, true, Arc::new(Notify::new())).await;
            });
        }
        c
    };
    let serve_primary = |c: &Arc<Cluster>| {
        tokio::spawn(serve(Arc::clone(c), p_addr, stop.clone()));
    };
    let _primary = primary_first.then(|| {
        let c = start_primary();
        serve_primary(&c);
        c
    });
    // The replica dials once the nodes that are up listen: a first try that finds one not
    // listening yet sends it into its retry backoff (a random share of a second that doubles),
    // and how long that takes is no part of what is tried here.
    let up: Vec<SocketAddr> = if primary_first {
        vec![b_addr, r_addr, p_addr]
    } else {
        vec![b_addr, r_addr]
    };
    wait_until("the nodes that are up listen", || {
        up.iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    tokio::spawn(dial(Arc::clone(&replica), stop.clone()));
    let connected_to = |id: String| {
        let r = Arc::clone(&replica);
        move || r.members().iter().any(|m| m.node_id == id && m.connected)
    };
    if primary_first {
        wait_until("the replica reaches the primary", connected_to(primary_id)).await;
    } else {
        // Nothing but the peer answers: the replica settles on it.
        wait_until("the replica attaches to the peer", connected_to(peer_id)).await;
        // The primary comes up. The replica must find its way back, not stay on the peer.
        let c = start_primary();
        if start == Start::AfterDialingIn {
            let r = Arc::clone(&replica);
            let id = primary_id.clone();
            wait_until("the primary's stream to the replica is up", move || {
                r.members()
                    .iter()
                    .any(|m| m.node_id == id && m.primary && m.connected)
            })
            .await;
            assert_eq!(replica.connected_primary(), Some(b_url.clone()));
            // Its own stream is still to the peer, which serves no blobs: fetches go to the
            // primary's URLs, never the peer's.
            assert!(!replica.main_link_to_primary());
            let urls = replica.fetch_urls();
            assert!(!urls.contains(&b_url), "{urls:?}");
            assert!(urls.contains(&p_url), "{urls:?}");
        }
        serve_primary(&c);
        let (r, p) = (Arc::clone(&replica), p_url.clone());
        // Wait for both halves of what is asserted next: the stream's URL is the primary's, and the
        // member table, which is updated separately, flags that stream's server as the primary.
        // Waiting on the URL alone let the assertion run before the flag was set (GitHub issue #69).
        wait_until(
            "the replica's own stream goes back to the primary, and the member table flags it",
            move || r.connected_primary().as_ref() == Some(&p) && r.main_link_to_primary(),
        )
        .await;
        assert!(replica.main_link_to_primary());
        let _primary = c;
    }
    assert_eq!(replica.connected_primary(), Some(p_url));
    let _ = stop_tx.send(true);
}

// REQ: CLU-001 (ADR-051; GitHub issue #4) — the URLs a replica looks at for the primary leave out
// the nodes it knows are not primary. A joining URL can belong to an old primary that is a
// replica now: moving to it would only leave the replica to move again.
#[test]
fn clu_001_primary_urls_leave_out_nodes_known_not_to_be_primary() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (old, new) = (
        "https://127.0.0.1:1".to_owned(),
        "https://127.0.0.1:2".to_owned(),
    );
    let primary = Identity::init(pdir.path(), "home", vec![old.clone()], "k8s").unwrap();
    let token = primary
        .create_token_for(
            60,
            None,
            crate::node::TokenGrants {
                eligible: false,
                witness: false,
            },
        )
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "pi".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let resp = primary.accept_join(&req, None).unwrap();
    let replica =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "pi", false, vec![]).unwrap();
    assert_eq!(replica.meta.primary_urls, [old.as_str()]);
    let replica = Cluster::new(replica, "0.1.0");
    let hello = |node: &str, url: &str, primary: bool, epoch: u64| Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: replica.identity.meta.cluster_id.clone(),
            node_id: node.into(),
            version: "0.1.0".into(),
            site: "k8s".into(),
            eligible: true,
            advertise: vec![url.into()],
            epoch,
            applied_seq: 0,
            primary,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    };
    // Nothing is known yet: the URL it joined with.
    assert_eq!(replica.primary_urls(), [old.as_str()]);
    // The old primary says it isn't one any more: its URL is left out.
    let mut peer = None;
    replica
        .on_frame(
            &mut peer,
            hello("old", &old, false, 2),
            "outbound",
            &EchoSlot::default(),
        )
        .unwrap();
    assert!(
        replica.primary_urls().is_empty(),
        "{:?}",
        replica.primary_urls()
    );
    // The new primary says so: its URL is the one to look at.
    let mut peer = None;
    replica
        .on_frame(
            &mut peer,
            hello("new", &new, true, 3),
            "outbound",
            &EchoSlot::default(),
        )
        .unwrap();
    assert_eq!(replica.primary_urls(), [new]);
}

/// REQ: CLU-005 (ADR-154, GitHub issue #3) — a node that isn't Git-managed leaves the election
/// to one that is, only under the `GitOps` authority and only while an eligible Git-managed node
/// is up.
#[test]
fn clu_005_only_a_node_that_isnt_git_managed_defers_to_one_that_is() {
    // (is Git-managed, is up, is an eligible voter)
    let git_up = [(true, true, true)];
    assert!(defers_to_git("gitops", "", git_up));
    assert!(defers_to_git("gitops", "api", git_up));
    // A Git-managed node never defers to another.
    assert!(!defers_to_git("gitops", "gitops", git_up));
    // Outside the GitOps authority nothing changes.
    assert!(!defers_to_git("", "", git_up));
    assert!(!defers_to_git("api", "", git_up));
    // No Git-managed node that could win: down, a witness or not eligible, or not Git-managed.
    assert!(!defers_to_git("gitops", "", [(true, false, true)]));
    assert!(!defers_to_git("gitops", "", [(true, true, false)]));
    assert!(!defers_to_git("gitops", "", [(false, true, true)]));
    assert!(!defers_to_git("gitops", "", []));
    // One usable node among others is enough.
    assert!(defers_to_git(
        "gitops",
        "",
        [(false, true, true), (true, false, true), (true, true, true)]
    ));
}

/// REQ: CLU-005 (ADR-154) — the deference is bounded: a primary being up (the handover window)
/// always defers, but with no primary up it ends after [`DEFER_MAX_MS`], so an emergency primary
/// is still elected when the Git-managed node is up but can't win; and it starts over after.
#[test]
fn clu_005_deference_with_no_primary_is_bounded_in_time() {
    let since = AtomicU64::new(0);
    let t0 = 1_000_000;
    // Not wanting to defer: no, and nothing is remembered.
    assert!(!bounded_deference(false, false, &since, t0));
    assert_eq!(since.load(Ordering::Acquire), 0);
    // A primary is up: it defers for as long as that holds, and nothing is timed.
    assert!(bounded_deference(true, true, &since, t0));
    assert!(bounded_deference(
        true,
        true,
        &since,
        t0 + 10 * DEFER_MAX_MS
    ));
    assert_eq!(since.load(Ordering::Acquire), 0);
    // No primary: it defers for the bound, then stands.
    assert!(bounded_deference(true, false, &since, t0));
    assert!(bounded_deference(
        true,
        false,
        &since,
        t0 + DEFER_MAX_MS - 1
    ));
    assert!(!bounded_deference(true, false, &since, t0 + DEFER_MAX_MS));
    assert!(!bounded_deference(
        true,
        false,
        &since,
        t0 + 5 * DEFER_MAX_MS
    ));
    // A primary appears and goes away again: the clock starts over.
    assert!(bounded_deference(true, true, &since, t0 + 6 * DEFER_MAX_MS));
    assert!(bounded_deference(
        true,
        false,
        &since,
        t0 + 7 * DEFER_MAX_MS
    ));
    assert!(bounded_deference(
        true,
        false,
        &since,
        t0 + 7 * DEFER_MAX_MS + DEFER_MAX_MS - 1
    ));
    // The Git-managed node going down ends the wish: it stands at once, and the clock is reset.
    assert!(!bounded_deference(
        false,
        false,
        &since,
        t0 + 7 * DEFER_MAX_MS + 1
    ));
    assert_eq!(since.load(Ordering::Acquire), 0);
}

// REQ: CLU-005 (ADR-154, GitHub issue #3) — the wiring behind the hold-back: under the GitOps
// authority a node that isn't Git-managed defers to an eligible voter that is (and is up), not
// to a pod that claims it, and a Git-managed node never defers.
#[test]
fn clu_005_a_node_defers_to_an_eligible_git_managed_voter_that_is_up() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let join = |eligible: bool, ephemeral: bool, site: &str| {
        let key = pki::new_node_key().unwrap();
        let grants = crate::node::TokenGrants {
            eligible,
            witness: false,
        };
        let token = c.identity.create_token_for(60, None, grants).unwrap();
        c.identity
            .accept_join(
                &JoinRequest {
                    witness: false,
                    ephemeral,
                    secret: token.secret,
                    csr_pem: key.csr_pem,
                    advertise: vec![],
                    site: site.into(),
                    eligible,
                    version: "0.1.0".into(),
                },
                None,
            )
            .unwrap()
            .node_id
    };
    let (pod, git) = (join(false, true, "k8s"), join(true, false, "k8s"));
    let hello = |node_id: &str, source: &str| Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: c.identity.meta.cluster_id.clone(),
            node_id: node_id.to_owned(),
            version: "0.1.0".into(),
            site: "k8s".into(),
            eligible: false,
            advertise: vec![],
            epoch: 0,
            applied_seq: 0,
            primary: false,
            config_source: source.into(),
            source_commit: String::new(),
        })),
    };
    let echo = EchoSlot::default();
    for (n, source) in [(&pod, "gitops"), (&git, "gitops")] {
        let mut peer = Some(n.clone());
        c.on_frame(&mut peer, hello(n, source), "inbound", &echo)
            .unwrap();
    }
    let defers = || c.defers_to_git_node(&c.identity.reload(), false);
    // Configuration from the API: no Git-managed primary can exist, nothing is held back.
    assert!(!defers());
    c.identity.save_authority("gitops").unwrap();
    assert!(defers(), "an eligible Git-managed voter is up");
    // A Git-managed node leaves the election to no one.
    c.set_config_source("gitops");
    assert!(!defers());
}

// REQ: CLU-005 (ADR-154, GitHub issue #3) — a replica's view of "a primary is up" is the lease it
// granted, not a member's Hello flag (stale when a node is elected on a stream that was open):
// while the lease runs it defers however long that lasts, and its clock for "no primary up" starts
// only when the lease has run out.
#[test]
fn clu_005_deference_follows_the_lease_not_a_members_hello_flag() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    // A Git-managed eligible node is up (its Hello says so); the primary role isn't on any
    // member's flag, as for an emergency primary that was elected on an open stream.
    let key = pki::new_node_key().unwrap();
    let token = c
        .identity
        .create_token_for(
            60,
            None,
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let git = c
        .identity
        .accept_join(
            &JoinRequest {
                witness: false,
                ephemeral: false,
                secret: token.secret,
                csr_pem: key.csr_pem,
                advertise: vec![],
                site: "k8s".into(),
                eligible: true,
                version: "0.1.0".into(),
            },
            None,
        )
        .unwrap()
        .node_id;
    let mut peer = Some(git.clone());
    c.on_frame(
        &mut peer,
        Frame {
            body: Some(Body::Hello(Hello {
                protocol: PROTOCOL,
                cluster_id: c.identity.meta.cluster_id.clone(),
                node_id: git,
                version: "0.1.0".into(),
                site: "k8s".into(),
                eligible: false,
                advertise: vec![],
                epoch: 0,
                applied_seq: 0,
                primary: false,
                config_source: "gitops".into(),
                source_commit: String::new(),
            })),
        },
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    c.identity.save_authority("gitops").unwrap();
    c.set_role(Role::Replica, 3).unwrap();
    let id = c.identity.reload();
    // With a lease running it defers, for as long as that lasts (the clock never starts).
    c.defer_since_ms.store(1, Ordering::Release);
    assert!(c.defers_to_git_node(&id, true));
    assert_eq!(c.defer_since_ms.load(Ordering::Acquire), 0, "reset");
    // With none it defers for the bound, then stands.
    assert!(c.defers_to_git_node(&id, false));
    c.defer_since_ms
        .store(now_ms() - DEFER_MAX_MS - 1_000, Ordering::Release);
    assert!(!c.defers_to_git_node(&id, false), "the bound is over");
    // A lease again (a new primary) starts it over.
    assert!(c.defers_to_git_node(&id, true));
}

// REQ: CLU-005 (ADR-154) — a handover a Git-managed node asked for runs once, ends with the
// step-down, and leaves a maintenance handover alone (its window ends it).
#[test]
fn clu_005_a_git_node_handover_ends_with_the_step_down() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    assert!(!c.stepping_down());
    assert!(c.start_handover("git-node"));
    assert!(c.stepping_down());
    assert!(!c.start_handover("another"), "one handover at a time");
    c.end_handover();
    assert!(!c.stepping_down());
    // In maintenance with a handover, the step-down doesn't end it: the window does.
    let now = now_ms();
    c.set_maintenance(
        Some(MaintenanceWindow {
            until_ms: now + 600_000,
            since_ms: now,
            reason: "test".into(),
            by: "test".into(),
        }),
        true,
    );
    assert!(c.stepping_down());
    c.end_handover();
    assert!(c.stepping_down());
    c.set_maintenance(None, false);
    assert!(!c.stepping_down());
}

// REQ: CLU-001 (ADR-155, GitHub issue #5) — removing a node: the primary drops it from the
// registry (it stops voting) and adds it to the removed list, a node that is up needs `force`,
// the primary can't be removed, a dry run changes nothing, and a removed node's stream is
// refused even though its certificate is still valid.
#[test]
#[allow(clippy::too_many_lines)] // one story: the refusals, the dry run, the removal, the refusal after
fn clu_001_removing_a_node_drops_it_and_refuses_it() {
    use crate::removal::RemoveError;
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let join = |eligible: bool, ephemeral: bool, site: &str| {
        let key = pki::new_node_key().unwrap();
        let grants = crate::node::TokenGrants {
            eligible,
            witness: false,
        };
        let token = c.identity.create_token_for(60, None, grants).unwrap();
        c.identity
            .accept_join(
                &JoinRequest {
                    witness: false,
                    ephemeral,
                    secret: token.secret,
                    csr_pem: key.csr_pem,
                    advertise: vec![],
                    site: site.into(),
                    eligible,
                    version: "0.1.0".into(),
                },
                None,
            )
            .unwrap()
            .node_id
    };
    let (stale, live, pod) = (
        join(true, false, "pi"),
        join(true, false, "lxc"),
        join(false, true, "k8s"),
    );
    let hello = |node_id: &str| Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: c.identity.meta.cluster_id.clone(),
            node_id: node_id.to_owned(),
            version: "0.1.0".into(),
            site: "x".into(),
            eligible: false,
            advertise: vec![],
            epoch: 0,
            applied_seq: 0,
            primary: false,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    };
    let echo = EchoSlot::default();
    let registry_ids = || -> Vec<String> {
        c.identity
            .registry()
            .into_iter()
            .map(|n| n.node_id)
            .collect()
    };
    let me = c.identity.meta.node_id.clone();

    // Refusals: no such member, and the primary itself.
    assert_eq!(
        c.remove_member("nobody", false, false, "t"),
        Err(RemoveError::Unknown)
    );
    assert_eq!(
        c.remove_member(&me, true, false, "t"),
        Err(RemoveError::IsSelf)
    );

    // A node that is up needs `force`: its Hello made it up.
    let mut peer = Some(live.clone());
    c.on_frame(&mut peer, hello(&live), "inbound", &echo)
        .unwrap();
    assert_eq!(
        c.remove_member(&live, false, false, "t"),
        Err(RemoveError::Up)
    );
    assert!(registry_ids().contains(&live), "refused: still listed");

    // A dry run says what would happen and changes nothing.
    let plan = c.remove_member(&stale, false, true, "t").unwrap();
    assert!(!plan.removed && plan.eligible && plan.held_cluster_key && !plan.up);
    assert_eq!(
        plan.voters_after, 2,
        "the primary and the other eligible node"
    );
    assert!(
        plan.notes
            .iter()
            .any(|n| n.contains("rotate the cluster CA")),
        "{:?}",
        plan.notes
    );
    assert!(registry_ids().contains(&stale) && !c.is_removed(&stale));

    // The stale record goes: out of the registry, onto the removed list, with an event.
    let done = c.remove_member(&stale, false, false, "alice").unwrap();
    assert!(done.removed && !done.up);
    assert!(!registry_ids().contains(&stale));
    assert!(c.is_removed(&stale) && c.identity.removed() == [stale.clone()]);
    assert!(
        c.events()
            .iter()
            .any(|e| e.kind == "removed" && e.node == stale && e.detail.contains("alice")),
        "{:?}",
        c.events()
    );
    assert_eq!(
        c.remove_member(&stale, false, false, "t"),
        Err(RemoveError::Unknown),
        "gone"
    );

    // Its certificate is still valid, but its stream is refused (a Hello, and a stream that
    // was open before the removal).
    let mut peer = Some(stale.clone());
    let err = c
        .on_frame(&mut peer, hello(&stale), "inbound", &echo)
        .unwrap_err();
    assert!(err.contains("removed"), "{err}");
    let mut open = Some(stale.clone());
    let hb = Frame {
        body: Some(Body::Heartbeat(Heartbeat {
            ts_ms: 1,
            ..Heartbeat::default()
        })),
    };
    assert!(c.on_frame(&mut open, hb, "inbound", &echo).is_err());
    assert!(
        !c.members().iter().any(|m| m.node_id == stale),
        "it isn't listed as a member"
    );

    // A node that is up goes with `force`, and the answer says so.
    let forced = c.remove_member(&live, true, false, "alice").unwrap();
    assert!(forced.up && forced.removed);
    assert!(
        forced.notes.iter().any(|n| n.contains("It was up")),
        "{:?}",
        forced.notes
    );
    assert!(c.is_removed(&live));

    // An ephemeral member (a pod) can be removed too, and doesn't mention the key.
    let p = c.remove_member(&pod, false, false, "t").unwrap();
    assert!(p.ephemeral && !p.held_cluster_key);

    // The removed list is what a replica adopts from the manifest: an empty list (an older
    // primary) leaves it alone.
    let dir2 = tempfile::tempdir().unwrap();
    let id2 = Identity::init(
        dir2.path(),
        "other",
        vec!["https://127.0.0.1:2".into()],
        "k8s",
    )
    .unwrap();
    let r = Cluster::new(id2, "0.1.0");
    r.adopt_removed(&c.identity.removed());
    assert!(r.is_removed(&stale) && r.is_removed(&live));
    r.adopt_removed(&[]);
    assert!(r.is_removed(&stale), "an empty list changes nothing");
}

// REQ: CLU-001 (ADR-155) — the removed list is capped: the oldest entries go first.
#[test]
fn clu_001_the_removed_list_keeps_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    for i in 0..(crate::node::MAX_REMOVED + 5) {
        id.add_removed(&format!("n{i}")).unwrap();
    }
    id.add_removed("n7").unwrap();
    let list = id.removed();
    assert_eq!(list.len(), crate::node::MAX_REMOVED);
    assert_eq!(list.first().map(String::as_str), Some("n5"));
    assert_eq!(
        list.last().cloned(),
        Some(format!("n{}", crate::node::MAX_REMOVED + 4))
    );
}

// REQ: CLU-001, CLU-005, CLU-008 (ADR-173) — the silent peers a node keeps: the primary keeps
// everyone, a replica keeps the primary and, under automatic failover, its fellow voters;
// nothing else.
#[test]
fn clu_001_which_silent_peers_a_node_keeps() {
    assert!(
        keeps_silent_peer(true, false, false),
        "the primary keeps its replicas"
    );
    assert!(
        keeps_silent_peer(false, true, false),
        "a replica keeps the primary"
    );
    assert!(
        keeps_silent_peer(false, false, true),
        "a voter keeps the other voters"
    );
    assert!(
        !keeps_silent_peer(false, false, false),
        "a replica forgets another replica"
    );
}

// REQ: CLU-001, CLU-008 (ADR-173) — two replicas that streamed to each other for a while (one
// fell back to the other while the primary didn't answer) forget each other once the stream has
// ended and they've been silent past the up window. They used to keep each other for good as
// down peers, and `WaylineClusterPeerDown` fired on both until they restarted. The stream is
// ended the way a replica leaves a peer for the primary (`switch`), which used to skip marking
// the peer disconnected on the side that dialed. The primary still counts as a peer they
// keep, and the primary forgets no one.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one scenario: link, part, forget
async fn clu_001_replicas_forget_each_other_after_a_passing_stream() {
    let (pdir, adir, bdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (p_addr, b_addr) = (free_port().await, free_port().await);
    let (p_url, b_url) = (format!("https://{p_addr}"), format!("https://{b_addr}"));
    let primary = Identity::init(pdir.path(), "home", vec![p_url.clone()], "k3s").unwrap();
    let token = primary
        .create_token_for(
            600,
            Some(vec![p_url.clone()]),
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let join_node = |dir: &std::path::Path, site: &str, advertise: Vec<String>| {
        let key = pki::new_node_key().unwrap();
        let req = JoinRequest {
            witness: false,
            ephemeral: false,
            secret: token.secret.clone(),
            csr_pem: key.csr_pem.clone(),
            advertise: advertise.clone(),
            site: site.into(),
            eligible: true,
            version: "0.1.0".into(),
        };
        let resp = primary.accept_join(&req, None).unwrap();
        Identity::save_joined(dir, &key.key_pem, &resp, site, true, advertise).unwrap()
    };
    let a = join_node(adir.path(), "proxmox", vec![]);
    let b = join_node(bdir.path(), "pi", vec![b_url.clone()]);
    let (p_id, a_id, b_id) = (
        primary.meta.node_id.clone(),
        a.meta.node_id.clone(),
        b.meta.node_id.clone(),
    );
    let (primary, a, b) = (
        Cluster::new(primary, "0.1.0"),
        Cluster::new(a, "0.1.0"),
        Cluster::new(b, "0.1.0"),
    );
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&primary), p_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&b), b_addr, stop.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Both replicas are attached to the primary.
    for (c, url) in [(&a, &p_url), (&b, &p_url)] {
        let cfg = client_config(&c.identity.reload()).unwrap();
        let (c, url) = (Arc::clone(c), url.clone());
        tokio::spawn(async move {
            let _ = stream_once(c, &url, cfg, false, Arc::new(Notify::new())).await;
        });
    }
    // And `a` streams to `b` for a while, as when it fell back to it.
    let passing = Arc::new(Notify::new());
    let cfg = client_config(&a.identity.reload()).unwrap();
    let (a2, url, sw) = (Arc::clone(&a), b_url.clone(), Arc::clone(&passing));
    let link = tokio::spawn(async move { stream_once(a2, &url, cfg, false, sw).await });
    let knows = |c: &Arc<Cluster>, id: &str, connected: bool| {
        c.members()
            .iter()
            .any(|m| m.node_id == id && m.connected == connected)
    };
    wait_until("the replicas see each other and the primary", || {
        knows(&a, &b_id, true)
            && knows(&b, &a_id, true)
            && knows(&a, &p_id, true)
            && knows(&b, &p_id, true)
            && knows(&primary, &a_id, true)
            && knows(&primary, &b_id, true)
    })
    .await;
    // Still connected: kept, even when silent.
    let later = now_ms() + 3 * u64::try_from(HEARTBEAT.as_millis()).unwrap() + 1_000;
    let none: Vec<String> = Vec::new();
    assert_eq!(a.forget_stray_peers_at(&a.identity.reload(), later), none);

    // The passing stream ends; both sides mark it down.
    passing.notify_one();
    let _ = link.await;
    wait_until(
        "the stream between the replicas is down on both sides",
        || knows(&a, &b_id, false) && knows(&b, &a_id, false),
    )
    .await;
    // The replica that served the stream (`b`) learns that its writer has no reader only when
    // the writer next sends, within a heartbeat; until then its sender looks open, and a peer
    // with an open sender is never forgotten (the real wait is the 15 s window, longer).
    wait_a_heartbeat("b's writer to a has ended", || {
        !b.reachable_peers().contains(&a_id)
    })
    .await;
    // Not silent past the up window yet: kept (it shows as down for at most the up window). Judged
    // at the moment each was last heard from plus the whole window, not by the wall clock: that
    // took the time since the last heartbeat (up to two heartbeats here) off a 15 s margin, and
    // a CI machine that stalled for the rest would have flipped it.
    let heard = |c: &Arc<Cluster>, id: &str| {
        c.members()
            .into_iter()
            .find(|m| m.node_id == id)
            .map(|m| m.last_seen_ms)
            .unwrap()
    };
    let window = 3 * u64::try_from(HEARTBEAT.as_millis()).unwrap();
    assert_eq!(
        a.forget_stray_peers_at(&a.identity.reload(), heard(&a, &b_id) + window),
        none
    );
    assert_eq!(
        b.forget_stray_peers_at(&b.identity.reload(), heard(&b, &a_id) + window),
        none
    );

    // Silent past the up window: each forgets the other. The primary stays, and so does its
    // stream; the primary itself forgets no one.
    let later = now_ms() + 3 * u64::try_from(HEARTBEAT.as_millis()).unwrap() + 1_000;
    assert_eq!(
        a.forget_stray_peers_at(&a.identity.reload(), later),
        vec![b_id.clone()]
    );
    assert_eq!(
        b.forget_stray_peers_at(&b.identity.reload(), later),
        vec![a_id.clone()]
    );
    for c in [&a, &b] {
        let ids: Vec<String> = c.members().into_iter().map(|m| m.node_id).collect();
        assert_eq!(ids, vec![p_id.clone()]);
    }
    assert_eq!(
        primary.forget_stray_peers_at(&primary.identity.reload(), later + 3_600_000),
        none
    );
    assert_eq!(primary.members().len(), 2);
    stop_tx.send(true).unwrap();
}

// ---- ADR-173: what a replica keeps, on plain facts (no streams) ----

/// The time to give [`Cluster::forget_stray_peers_at`] so that every peer heard from now has
/// been silent past the up window: no sleeping.
fn after_the_up_window() -> u64 {
    now_ms() + 3 * u64::try_from(HEARTBEAT.as_millis()).unwrap() + 1_000
}

/// A replica that joined a primary (which isn't running here). Its member table is filled by
/// [`meet`] and emptied by [`Cluster::forget_stray_peers_at`]; there are no streams.
fn lone_replica(eligible: bool) -> (Arc<Cluster>, tempfile::TempDir) {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let primary = Identity::init(
        pdir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let grants = crate::node::TokenGrants {
        eligible,
        witness: false,
    };
    let token = primary.create_token_for(60, None, grants).unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret.clone(),
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "pi".into(),
        eligible,
        version: "0.1.0".into(),
    };
    let resp = primary.accept_join(&req, None).unwrap();
    let id =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "pi", eligible, vec![]).unwrap();
    (Cluster::new(id, "0.1.0"), rdir)
}

/// `node`'s Hello arrives on a stream: it is listed, connected, and says whether it is the
/// primary (a Hello is sent once, when the stream opens).
fn meet(c: &Arc<Cluster>, node: &str, primary: bool) {
    let mut peer = Some(node.to_owned());
    c.on_frame(
        &mut peer,
        Frame {
            body: Some(Body::Hello(Hello {
                protocol: PROTOCOL,
                cluster_id: c.identity.meta.cluster_id.clone(),
                node_id: node.to_owned(),
                version: "0.1.0".into(),
                site: "k8s".into(),
                eligible: true,
                advertise: vec![],
                epoch: 1,
                applied_seq: 0,
                primary,
                config_source: String::new(),
                source_commit: String::new(),
            })),
        },
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
}

/// What `read_frames` does as a stream ends: the peer is no longer connected.
fn stream_ended(c: &Cluster, node: &str) {
    c.members.lock().unwrap().get_mut(node).unwrap().connected = false;
}

/// The node IDs in the member table.
fn listed(c: &Cluster) -> Vec<String> {
    c.members().into_iter().map(|m| m.node_id).collect()
}

fn record(node_id: &str, eligible: bool, witness: bool) -> crate::node::NodeRecord {
    crate::node::NodeRecord {
        node_id: node_id.into(),
        site: "k8s".into(),
        eligible,
        advertise: vec![],
        joined: 1,
        witness,
        ephemeral: false,
    }
}

/// A replica in a cluster whose failover is automatic: `others` are in its registry too.
fn auto_replica(
    eligible: bool,
    others: &[crate::node::NodeRecord],
) -> (Arc<Cluster>, tempfile::TempDir) {
    let (c, dir) = lone_replica(eligible);
    let mut nodes = c.identity.registry();
    nodes.extend(others.iter().cloned());
    c.identity.save_registry(&nodes).unwrap();
    c.identity.save_failover("auto").unwrap();
    (c, dir)
}

// REQ: CLU-001, CLU-008 (ADR-173) — a Hello says whether its sender is the primary, once, and a
// stream stays open through a promotion, so the flag stays false on the replica that heard it.
// The replica keeps whoever the last manifest it applied names the primary: the promoted node
// that goes silent is the one whose outage matters most, and it is still reported, while
// another replica is forgotten.
#[test]
fn clu_001_a_promoted_peer_is_kept_though_its_hello_said_replica() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "promoted", false);
    meet(&c, "sibling", false);
    assert!(
        c.members().iter().all(|m| !m.primary),
        "the Hello flag is stale after a live promotion"
    );
    // The promoted node publishes; this replica applies the version, which names it.
    let applied = ClusterManifest {
        primary: "promoted".into(),
        epoch: 2,
        seq: 5,
        ..ClusterManifest::default()
    };
    std::fs::write(
        c.identity.dir.join("applied.json"),
        serde_json::to_vec(&applied).unwrap(),
    )
    .unwrap();
    // Both streams end and both peers fall silent.
    stream_ended(&c, "promoted");
    stream_ended(&c, "sibling");
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), after_the_up_window()),
        vec!["sibling".to_owned()]
    );
    assert_eq!(listed(&c), vec!["promoted".to_owned()]);
}

// REQ: CLU-001, CLU-008 (ADR-173) — `connected` is one flag per node, cleared by whichever of its
// streams ends, and a heartbeat never adds a peer that was forgotten. A peer with a stream still
// open (its sender is in the outbox) is therefore never forgotten, however long it has been
// silent; once the stream is gone too, it goes.
#[test]
fn clu_001_a_peer_with_an_open_stream_is_never_forgotten() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "streaming", false);
    meet(&c, "gone", false);
    stream_ended(&c, "streaming");
    stream_ended(&c, "gone");
    let (tx, rx) = tokio::sync::mpsc::channel::<Frame>(1);
    c.register_outbox("streaming", c.next_stream_id(), tx, None);
    let later = after_the_up_window();
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        vec!["gone".to_owned()]
    );
    assert_eq!(listed(&c), vec!["streaming".to_owned()]);
    // Its writer ends: nothing holds the peer any more.
    drop(rx);
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        vec!["streaming".to_owned()]
    );
    assert_eq!(listed(&c), Vec::<String>::new());
}

// REQ: CLU-002 (ADR-056) — a witness only votes: reads that fan out across the cluster ask the
// peers that serve them, so a witness with an open stream is reachable but never asked (the UI
// said "Partial results: <witness> didn't answer" on every page).
#[test]
fn clu_002_a_witness_is_reachable_but_serves_no_reads() {
    let (c, _dir) = auto_replica(
        true,
        &[
            record("replica-b", true, false),
            record("witness-w", false, true),
        ],
    );
    let mut rxs = Vec::new();
    for peer in ["replica-b", "witness-w"] {
        let (tx, rx) = tokio::sync::mpsc::channel::<Frame>(1);
        c.register_outbox(peer, c.next_stream_id(), tx, None);
        rxs.push(rx);
    }
    let mut reachable = c.reachable_peers();
    reachable.sort();
    assert_eq!(
        reachable,
        vec!["replica-b".to_owned(), "witness-w".to_owned()]
    );
    assert_eq!(c.witnesses(), vec!["witness-w".to_owned()]);
    assert_eq!(c.serving_peers(), vec!["replica-b".to_owned()]);
    drop(rxs);
}

/// The node IDs of `members`, sorted.
fn ids_of(members: Vec<Member>) -> Vec<String> {
    let mut ids: Vec<String> = members.into_iter().map(|m| m.node_id).collect();
    ids.sort();
    ids
}

// REQ: CLU-002 (ADR-056) — the members that serve leave out the witnesses the registry names,
// connected or not: a cluster-wide pause or flush listed both as nodes that didn't answer, and a
// simulation and a support package listed one that wasn't connected. The member table keeps them
// (the Cluster page shows every node). Who is a witness is the registry's word, never a Hello's:
// these Hellos all say "eligible", and a Hello doesn't carry the witness flag.
#[test]
fn clu_002_the_members_that_serve_leave_out_the_witnesses() {
    let (c, _dir) = auto_replica(
        true,
        &[
            record("replica-b", true, false),
            record("witness-w", false, true),
            record("witness-x", false, true),
        ],
    );
    for n in ["replica-b", "witness-w", "witness-x"] {
        meet(&c, n, false);
    }
    stream_ended(&c, "witness-x");
    assert_eq!(ids_of(c.members()), ["replica-b", "witness-w", "witness-x"]);
    assert_eq!(ids_of(c.serving_members()), ["replica-b"]);
}

// REQ: CLU-002, CLU-005 (ADR-056) — who is a witness is what the registry says now, read at each
// call: nothing keeps an old answer, and a Hello can't claim it. A witness never becomes primary (it
// can't stand, and votes refuse it: `failover::answer`), and a node promoted after a failover keeps
// the registry it last received, witnesses marked. A node stops being a witness only when the
// registry says so (it joined again, and the next signed manifest carries its new record): from the
// next call on, it serves. A registry that can't be read names no witness, so the witness is asked
// and listed as before: seen, never hidden.
#[test]
fn clu_002_who_is_a_witness_follows_the_registry_as_it_is_now() {
    let (c, _dir) = auto_replica(
        true,
        &[
            record("replica-b", true, false),
            record("witness-w", false, true),
        ],
    );
    let mut rxs = Vec::new();
    for peer in ["replica-b", "witness-w"] {
        let (tx, rx) = tokio::sync::mpsc::channel::<Frame>(1);
        c.register_outbox(peer, c.next_stream_id(), tx, None);
        rxs.push(rx);
        meet(&c, peer, false);
    }
    let serving = || {
        let mut peers = c.serving_peers();
        peers.sort();
        (peers, ids_of(c.serving_members()))
    };
    let only_b = || (vec!["replica-b".to_owned()], vec!["replica-b".to_owned()]);
    let both = || {
        let v = vec!["replica-b".to_owned(), "witness-w".to_owned()];
        (v.clone(), v)
    };
    assert_eq!(serving(), only_b(), "a witness in the registry");
    let mark = |witness: bool| {
        let mut nodes = c.identity.registry();
        for n in &mut nodes {
            if n.node_id == "witness-w" {
                n.witness = witness;
                n.eligible = !witness;
            }
        }
        c.identity.save_registry(&nodes).unwrap();
    };
    mark(false);
    assert_eq!(serving(), both(), "the registry no longer marks it");
    mark(true);
    assert_eq!(serving(), only_b(), "the registry marks it again");
    std::fs::write(c.identity.dir.join("nodes.json"), b"{ not json").unwrap();
    assert_eq!(c.witnesses(), Vec::<String>::new());
    assert_eq!(serving(), both(), "an unreadable registry");
    drop(rxs);
}

// REQ: CLU-005, CLU-008 (ADR-173) — who the voters are comes from the registry file, and a read
// that fails leaves only this node in it, which reads as "no automatic failover". That must not
// make a node forget the voters it keeps a stream to: with the registry unreadable in an
// automatic cluster, the sweep leaves everything alone until it can read it.
#[test]
fn clu_005_a_failed_registry_read_forgets_nothing() {
    let (c, _dir) = auto_replica(
        true,
        &[
            record("v2", true, false),
            record("v3", true, false),
            record("plain", false, false),
        ],
    );
    for n in ["v2", "v3", "plain"] {
        meet(&c, n, false);
        stream_ended(&c, n);
    }
    let later = after_the_up_window();
    let registry = c.identity.dir.join("nodes.json");
    let good = std::fs::read(&registry).unwrap();
    std::fs::write(&registry, b"{ not json").unwrap();
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        Vec::<String>::new()
    );
    assert_eq!(listed(&c), ["plain", "v2", "v3"]);
    // Read again: the voters are kept and the plain node is not.
    std::fs::write(&registry, good).unwrap();
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        vec!["plain".to_owned()]
    );
    assert_eq!(listed(&c), ["v2", "v3"]);
}

// REQ: CLU-005, CLU-008 (ADR-173) — a node that doesn't vote (a replica that isn't eligible, in
// an automatic cluster) keeps no stream to the voters, so it forgets a silent one like any
// other stray peer. Failing closed on an unreadable registry must not switch this off.
#[test]
fn clu_005_a_node_that_does_not_vote_forgets_voters_it_has_no_link_to() {
    let (c, _dir) = auto_replica(
        false,
        &[
            record("v2", true, false),
            record("v3", true, false),
            record("v4", true, false),
        ],
    );
    assert!(!crate::failover::active(&c.identity.reload()));
    meet(&c, "v2", false);
    stream_ended(&c, "v2");
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), after_the_up_window()),
        vec!["v2".to_owned()]
    );
}

// REQ: CLU-005, CLU-008 (ADR-173) — under automatic failover a voter keeps a stream to every other
// voter (`mesh`), so it keeps them in its member list when they fall silent: they are down, and
// that is to be reported. A node that doesn't vote is forgotten. In manual mode nobody votes.
#[test]
fn clu_005_voters_are_kept_under_automatic_failover() {
    let (c, _dir) = auto_replica(
        true,
        &[
            record("v2", true, false),
            record("witness", false, true),
            record("plain", false, false),
        ],
    );
    for n in ["v2", "witness", "plain"] {
        meet(&c, n, false);
        stream_ended(&c, n);
    }
    assert!(crate::failover::active(&c.identity.reload()));
    let later = after_the_up_window();
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        vec!["plain".to_owned()]
    );
    assert_eq!(listed(&c), ["v2", "witness"]);
    // The cluster goes back to manual failover: no node is a voter any more.
    c.identity.save_failover("manual").unwrap();
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), later),
        vec!["v2".to_owned(), "witness".to_owned()]
    );
}

// REQ: CLU-001, CLU-008 (ADR-173) — a peer that was forgotten comes back with its next Hello
// (a stream that opens again), listed as connected and kept up to date by its heartbeats.
#[test]
fn clu_001_a_forgotten_peer_returns_with_its_hello() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "sibling", false);
    stream_ended(&c, "sibling");
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), after_the_up_window()),
        vec!["sibling".to_owned()]
    );
    assert_eq!(listed(&c), Vec::<String>::new());
    meet(&c, "sibling", false);
    let mut peer = Some("sibling".to_owned());
    c.on_frame(
        &mut peer,
        Frame {
            body: Some(Body::Heartbeat(Heartbeat {
                epoch: 1,
                applied_seq: 7,
                ..Heartbeat::default()
            })),
        },
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    let back = c.members();
    assert_eq!(back.len(), 1);
    assert!(back[0].connected && back[0].up(now_ms()));
    assert_eq!(back[0].applied_seq, 7);
}

// REQ: CLU-001 (ADR-173) — the sweep is wired into the mesh loop, which runs on every node (in
// any failover mode): a silent peer with no stream, and no reason to be kept, leaves the member
// list without anything else calling for it.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_the_mesh_loop_forgets_stray_peers() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "sibling", false);
    {
        let mut members = c.members.lock().unwrap();
        let m = members.get_mut("sibling").unwrap();
        m.connected = false;
        m.last_seen_ms = 0;
    }
    let (stop_tx, stop) = watch::channel(false);
    let task = tokio::spawn(mesh(Arc::clone(&c), stop));
    wait_until("the mesh loop forgets the silent peer", || {
        c.members().is_empty()
    })
    .await;
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}

// REQ: CLU-001, CLU-008 (ADR-173) — the topology of the incident: during a primary restart two
// replicas each dialed the other (a stream each way), then both moved back to the primary. Each
// stream ends on both sides, and each replica then forgets the other and keeps the primary; the
// primary forgets no one.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one scenario: link both ways, part, forget
async fn clu_001_replicas_that_streamed_both_ways_forget_each_other() {
    let (pdir, adir, bdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (p_addr, a_addr, b_addr) = (free_port().await, free_port().await, free_port().await);
    let (p_url, a_url, b_url) = (
        format!("https://{p_addr}"),
        format!("https://{a_addr}"),
        format!("https://{b_addr}"),
    );
    let primary = Identity::init(pdir.path(), "home", vec![p_url.clone()], "k3s").unwrap();
    let token = primary
        .create_token_for(
            600,
            Some(vec![p_url.clone()]),
            crate::node::TokenGrants {
                eligible: true,
                witness: false,
            },
        )
        .unwrap();
    let join_node = |dir: &std::path::Path, site: &str, advertise: Vec<String>| {
        let key = pki::new_node_key().unwrap();
        let req = JoinRequest {
            witness: false,
            ephemeral: false,
            secret: token.secret.clone(),
            csr_pem: key.csr_pem.clone(),
            advertise: advertise.clone(),
            site: site.into(),
            eligible: true,
            version: "0.1.0".into(),
        };
        let resp = primary.accept_join(&req, None).unwrap();
        Identity::save_joined(dir, &key.key_pem, &resp, site, true, advertise).unwrap()
    };
    let a = join_node(adir.path(), "proxmox", vec![a_url.clone()]);
    let b = join_node(bdir.path(), "pi", vec![b_url.clone()]);
    let (p_id, a_id, b_id) = (
        primary.meta.node_id.clone(),
        a.meta.node_id.clone(),
        b.meta.node_id.clone(),
    );
    let (primary, a, b) = (
        Cluster::new(primary, "0.1.0"),
        Cluster::new(a, "0.1.0"),
        Cluster::new(b, "0.1.0"),
    );
    let (stop_tx, stop) = watch::channel(false);
    for (c, addr) in [(&primary, p_addr), (&a, a_addr), (&b, b_addr)] {
        tokio::spawn(serve(Arc::clone(c), addr, stop.clone()));
    }
    wait_until("the three nodes listen", || {
        [p_addr, a_addr, b_addr].iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    // Both replicas are attached to the primary.
    for c in [&a, &b] {
        let cfg = client_config(&c.identity.reload()).unwrap();
        let (c, url) = (Arc::clone(c), p_url.clone());
        tokio::spawn(async move {
            let _ = stream_once(c, &url, cfg, false, Arc::new(Notify::new())).await;
        });
    }
    // And each streams to the other, as when both fell back while the primary restarted.
    let link = |from: &Arc<Cluster>, to_url: &str| {
        let switch = Arc::new(Notify::new());
        let cfg = client_config(&from.identity.reload()).unwrap();
        let (c, url, s) = (Arc::clone(from), to_url.to_owned(), Arc::clone(&switch));
        let task = tokio::spawn(async move { stream_once(c, &url, cfg, false, s).await });
        (switch, task)
    };
    let (a_to_b, a_task) = link(&a, &b_url);
    let (b_to_a, b_task) = link(&b, &a_url);
    let knows = |c: &Arc<Cluster>, id: &str, connected: bool| {
        c.members()
            .iter()
            .any(|m| m.node_id == id && m.connected == connected)
    };
    wait_until("the replicas see each other and the primary", || {
        knows(&a, &b_id, true)
            && knows(&b, &a_id, true)
            && knows(&a, &p_id, true)
            && knows(&b, &p_id, true)
            && knows(&primary, &a_id, true)
            && knows(&primary, &b_id, true)
    })
    .await;
    // Both leave, as when the primary answers again.
    a_to_b.notify_one();
    b_to_a.notify_one();
    let _ = a_task.await;
    let _ = b_task.await;
    wait_until(
        "the streams between the replicas are down on both sides",
        || knows(&a, &b_id, false) && knows(&b, &a_id, false),
    )
    .await;
    // The side that served a stream learns that its writer has no reader only when it next sends.
    wait_a_heartbeat("the writers between the replicas have ended", || {
        !a.reachable_peers().contains(&b_id) && !b.reachable_peers().contains(&a_id)
    })
    .await;
    let later = after_the_up_window();
    assert_eq!(
        a.forget_stray_peers_at(&a.identity.reload(), later),
        vec![b_id.clone()]
    );
    assert_eq!(
        b.forget_stray_peers_at(&b.identity.reload(), later),
        vec![a_id.clone()]
    );
    for c in [&a, &b] {
        assert_eq!(listed(c), vec![p_id.clone()]);
    }
    let none: Vec<String> = Vec::new();
    assert_eq!(
        primary.forget_stray_peers_at(&primary.identity.reload(), later + 3_600_000),
        none
    );
    assert_eq!(primary.members().len(), 2);
    stop_tx.send(true).unwrap();
}

// ---- ADR-205: a node announces its role on the streams it has; a follower fetches from the
// primary its verified version names; only a node that can lead counts as primary ----

/// A Hello from `node` to `c`: the URL it advertises, whether it says it's primary and eligible,
/// and its epoch.
fn hello_from(
    c: &Cluster,
    node: &str,
    url: &str,
    primary: bool,
    epoch: u64,
    eligible: bool,
) -> Frame {
    Frame {
        body: Some(Body::Hello(Hello {
            protocol: PROTOCOL,
            cluster_id: c.identity.meta.cluster_id.clone(),
            node_id: node.to_owned(),
            version: "0.1.0".into(),
            site: "k8s".into(),
            eligible,
            advertise: vec![url.to_owned()],
            epoch,
            applied_seq: 0,
            primary,
            config_source: String::new(),
            source_commit: String::new(),
        })),
    }
}

/// `node`'s Hello on a stream of its own: what `meet` does, with a URL and an epoch.
fn claims(c: &Arc<Cluster>, node: &str, url: &str, primary: bool) {
    let mut peer = Some(node.to_owned());
    c.on_frame(
        &mut peer,
        hello_from(c, node, url, primary, 1, true),
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
}

/// Joins a node to `primary`'s cluster in `dir`, with what `grants` lets it be, at `advertise`.
fn join_to(
    primary: &Identity,
    dir: &std::path::Path,
    site: &str,
    grants: crate::node::TokenGrants,
    advertise: Vec<String>,
) -> Identity {
    let token = primary.create_token_for(600, None, grants).unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: grants.witness,
        ephemeral: false,
        secret: token.secret,
        csr_pem: key.csr_pem.clone(),
        advertise: advertise.clone(),
        site: site.into(),
        eligible: grants.eligible,
        version: "0.1.0".into(),
    };
    let resp = primary.accept_join(&req, None).unwrap();
    Identity::save_joined(dir, &key.key_pem, &resp, site, grants.eligible, advertise).unwrap()
}

const ELIGIBLE: crate::node::TokenGrants = crate::node::TokenGrants {
    eligible: true,
    witness: false,
};

/// The frames a stream's writer sends, read as the other end of the stream reads them.
struct Frames {
    body: Channel<Bytes>,
    buf: Vec<u8>,
    ready: VecDeque<Frame>,
}

impl Frames {
    fn new(body: Channel<Bytes>) -> Self {
        Self {
            body,
            buf: Vec::new(),
            ready: VecDeque::new(),
        }
    }

    /// The next frame of any kind within `bound`, or `None` if none came.
    async fn next_frame(&mut self, bound: Duration) -> Option<Frame> {
        let (body, buf, ready) = (&mut self.body, &mut self.buf, &mut self.ready);
        tokio::time::timeout(bound, async move {
            loop {
                if let Some(f) = ready.pop_front() {
                    return Some(f);
                }
                let frame = body.frame().await?.ok()?;
                if let Ok(data) = frame.into_data() {
                    buf.extend_from_slice(&data);
                    ready.extend(wire::decode_all(buf).unwrap());
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// The next Hello within `bound` (other frames are passed over), or `None` if none came.
    async fn next_hello(&mut self, bound: Duration) -> Option<Hello> {
        let (body, buf, ready) = (&mut self.body, &mut self.buf, &mut self.ready);
        tokio::time::timeout(bound, async move {
            loop {
                while let Some(f) = ready.pop_front() {
                    if let Some(Body::Hello(h)) = f.body {
                        return Some(h);
                    }
                }
                let frame = body.frame().await?.ok()?;
                if let Ok(data) = frame.into_data() {
                    buf.extend_from_slice(&data);
                    ready.extend(wire::decode_all(buf).unwrap());
                }
            }
        })
        .await
        .ok()
        .flatten()
    }
}

// REQ: CLU-001 (ADR-205) — a stream stays open through an election, and a peer learns who is
// primary from Hellos only, so a node sends its Hello again on every open stream when its role
// or its epoch changes. A Hello used to be sent once, when the stream opened: a node elected on
// an open stream still read as a replica at the other end (GitHub issue #121).
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_role_change_resends_hello_on_open_streams() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (tx, body) = Channel::<Bytes>::new(16);
    let writer = tokio::spawn(write_frames(
        Arc::clone(&c),
        tx,
        EchoSlot::default(),
        Some("peer-b".into()),
        c.next_stream_id(),
    ));
    let mut frames = Frames::new(body);
    let first = frames
        .next_hello(Duration::from_secs(5))
        .await
        .expect("the Hello a stream opens with");
    assert!(first.primary && first.epoch == 1, "{first:?}");
    // A newer epoch fences this node: the open stream hears it now, not when it opens again.
    c.set_role(Role::Replica, 2).unwrap();
    let fenced = frames
        .next_hello(Duration::from_secs(3))
        .await
        .expect("a Hello again on the open stream after the role changed (only heartbeats came)");
    assert!(!fenced.primary && fenced.epoch == 2, "{fenced:?}");
    // Elected in the next epoch: again.
    c.set_role(Role::Primary, 3).unwrap();
    let elected = frames
        .next_hello(Duration::from_secs(3))
        .await
        .expect("a Hello again on the open stream after the election");
    assert!(elected.primary && elected.epoch == 3, "{elected:?}");
    writer.abort();
}

// REQ: CLU-001 (ADR-205) — a second Hello on the same stream is what the peer is now: its role,
// epoch, URLs and eligibility are updated, while the stream keeps the time it came up and the
// figures its heartbeats gave, and the timeline gets no second `connected`. A Hello on another
// stream is still a connection of its own.
#[test]
fn clu_001_a_repeated_hello_is_a_refresh_not_a_new_connection() {
    let (c, _dir) = lone_replica(true);
    let b = "node-b";
    let mut nodes = c.identity.registry();
    nodes.push(record(b, true, false));
    c.identity.save_registry(&nodes).unwrap();
    let (old_url, new_url) = ("https://10.0.0.2:8443", "https://10.0.0.3:8443");
    let connections = |c: &Arc<Cluster>| {
        c.events()
            .iter()
            .filter(|e| e.kind == "connected" && e.node == b)
            .count()
    };
    let stream = EchoSlot::default();
    let mut peer = Some(b.to_owned());
    c.on_frame(
        &mut peer,
        hello_from(&c, b, old_url, false, 4, false),
        "outbound",
        &stream,
    )
    .unwrap();
    let heartbeat = Frame {
        body: Some(Body::Heartbeat(Heartbeat {
            ts_ms: 1,
            epoch: 4,
            qps: 42,
            ..Heartbeat::default()
        })),
    };
    c.on_frame(&mut peer, heartbeat, "outbound", &stream)
        .unwrap();
    // As if the stream came up a while ago.
    c.members.lock().unwrap().get_mut(b).unwrap().connected_ms = 1_234;
    assert_eq!(connections(&c), 1);

    // It is elected while the stream is open, and says so on it.
    c.on_frame(
        &mut peer,
        hello_from(&c, b, new_url, true, 5, true),
        "outbound",
        &stream,
    )
    .unwrap();
    let m = c.members().into_iter().find(|m| m.node_id == b).unwrap();
    assert!(m.primary && m.epoch == 5 && m.eligible, "{m:?}");
    assert_eq!(m.advertise, [new_url]);
    assert_eq!(
        m.connected_ms, 1_234,
        "the stream keeps the time it came up"
    );
    assert_eq!(m.qps, 42, "and what its heartbeats said");
    assert!(m.connected && m.via == "outbound");
    assert_eq!(connections(&c), 1, "a refresh isn't another connection");
    assert_eq!(c.primary_urls().first().map(String::as_str), Some(new_url));

    // A Hello on a stream of its own is one.
    let mut other = Some(b.to_owned());
    c.on_frame(
        &mut other,
        hello_from(&c, b, new_url, true, 5, true),
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    assert_eq!(connections(&c), 2);
    let m = c.members().into_iter().find(|m| m.node_id == b).unwrap();
    assert_ne!(m.connected_ms, 1_234);
    assert_eq!(m.via, "inbound");
}

// REQ: CLU-005 (ADR-205, ADR-143) — only a node that can lead counts as primary. A Hello's
// `primary`, and the URLs it advertises where the primary is looked for, count only from a node
// the registry lists as eligible and not a witness, as votes do. A node whose registry lists no
// other node yet (it has just joined, and the registry comes with the first version it applies)
// takes the claim as before.
#[test]
fn clu_005_a_primary_claim_from_a_node_that_cannot_lead_is_ignored() {
    let (c, _dir) = lone_replica(false);
    // No registry yet: the claim counts, as before.
    claims(&c, "early", "https://10.0.0.9:8443", true);
    assert!(
        c.members()
            .iter()
            .any(|m| m.node_id == "early" && m.primary)
    );
    c.members.lock().unwrap().clear();

    let mut nodes = c.identity.registry();
    nodes.extend([
        record("primary-p", true, false),
        record("plain-x", false, false),
        record("witness-w", false, true),
        crate::node::NodeRecord {
            ephemeral: true,
            ..record("pod-e", false, false)
        },
    ]);
    c.identity.save_registry(&nodes).unwrap();
    let theirs = [
        ("plain-x", "https://10.0.0.66:8443"),
        ("witness-w", "https://10.0.0.67:8443"),
        ("pod-e", "https://10.0.0.68:8443"),
        ("unknown-u", "https://10.0.0.69:8443"),
    ];
    for (node, url) in theirs {
        claims(&c, node, url, true);
    }
    let primaries: Vec<String> = c
        .members()
        .into_iter()
        .filter(|m| m.primary)
        .map(|m| m.node_id)
        .collect();
    assert!(
        primaries.is_empty(),
        "a claim counted from a node that can't lead: {primaries:?}"
    );
    let (looked_at, dialled) = (c.primary_urls(), c.candidate_urls());
    for (_, url) in theirs {
        let url = url.to_owned();
        assert!(!looked_at.contains(&url), "{looked_at:?}");
        assert!(!dialled.contains(&url), "{dialled:?}");
    }
    assert!(!c.connected_to_primary() && c.reachable_primary().is_none());

    // The primary says so. A plain member's Hello that lists the same URL leaves the list as
    // it is: its URLs don't count there.
    let p_url = "https://10.0.0.1:8443";
    claims(&c, "primary-p", p_url, true);
    claims(&c, "plain-x", p_url, false);
    assert!(
        c.members()
            .iter()
            .any(|m| m.node_id == "primary-p" && m.primary)
    );
    assert_eq!(c.primary_urls().first().map(String::as_str), Some(p_url));
    assert_eq!(c.candidate_urls().first().map(String::as_str), Some(p_url));
}

// REQ: CLU-001 (ADR-205) — the old primary of GitHub issue #121: a replica it streams with is
// elected while the stream is open, and the old primary steps down. It must then fetch the new
// primary's version from it. Its member table had the new primary as a replica (its Hello at
// stream open said so) and, as the cluster's founding node, it has no joining URLs: it had no
// URL to fetch from, and logged "not connected to the primary" every 2 s until a restart.
// (One scenario: link, elect on the open stream, publish, fetch.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_001_the_old_primary_fetches_from_a_primary_elected_on_an_open_stream() {
    let (pdir, rdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (p_addr, r_addr) = (free_port().await, free_port().await);
    let (p_url, r_url) = (format!("https://{p_addr}"), format!("https://{r_addr}"));
    let p = Identity::init(pdir.path(), "home", vec![p_url], "home").unwrap();
    let r = join_to(&p, rdir.path(), "pi", ELIGIBLE, vec![r_url]);
    // What replication gives a replica: the registry.
    r.save_registry(&p.registry()).unwrap();
    let (p_id, r_id) = (p.meta.node_id.clone(), r.meta.node_id.clone());
    let (p, r) = (Cluster::new(p, "0.1.0"), Cluster::new(r, "0.1.0"));
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&p), p_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&r), r_addr, stop.clone()));
    wait_until("both nodes listen", || {
        [p_addr, r_addr].iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    // The replica's own stream to the primary: the one that stays open through the election.
    tokio::spawn(dial(Arc::clone(&r), stop.clone()));
    let sees = |c: &Arc<Cluster>, id: &str, primary: bool| {
        c.members()
            .iter()
            .any(|m| m.node_id == id && m.connected && m.primary == primary)
    };
    wait_until("the replica is linked to the primary", || {
        sees(&r, &p_id, true) && sees(&p, &r_id, false)
    })
    .await;

    // The replica is elected on the open stream; the old primary steps down to the new epoch.
    r.set_role(Role::Primary, 2).unwrap();
    p.set_role(Role::Replica, 2).unwrap();
    // The new primary publishes a version with blobs the old primary doesn't have.
    publish(&r, pdir.path(), 1, b"{\"v\":2}", &[random_blob(4096, 7)]);
    let m = verify_now(&p, &r.published().unwrap()).unwrap();
    assert_eq!(m.primary, r_id);
    let refs: Vec<BlobRef> = m.blobs().into_iter().cloned().collect();
    let store = BlobStore::open(pdir.path()).unwrap();
    let mut last = String::new();
    let mut fetched = None;
    for _ in 0..200 {
        match p.fetch(&refs, &store).await {
            Ok(n) => {
                fetched = Some(n);
                break;
            }
            Err(e) => last = e,
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        fetched,
        Some(2),
        "the old primary couldn't fetch from the new one: {last}"
    );
    assert!(
        sees(&p, &r_id, true),
        "the old primary sees the new one as primary"
    );
    let new = p.members().into_iter().find(|m| m.node_id == r_id).unwrap();
    assert_eq!(new.epoch, 2);
    wait_until("the new primary sees the old one as a replica", || {
        sees(&r, &p_id, false)
    })
    .await;
    stop_tx.send(true).unwrap();
}

// REQ: CLU-001 (ADR-205) — a follower fetches a verified version's blobs from the primary the
// version names, even while its member table still says that node is a replica (a primary on an
// older build, elected on an open stream, doesn't say so on it) and no stream of its own is to
// that node. The URLs come from the registry the version carries (here the one this node keeps
// has an old, dead URL for it). Integrity is unchanged: every blob is checked against its hash.
// (One scenario: a stale member table, a signed version, an apply.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_001_fetch_falls_back_to_the_signed_manifests_primary() {
    use crate::sync::blob_ref;
    let (pdir, fdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (p_addr, dead) = (free_port().await, free_port().await);
    let (p_url, dead_url) = (format!("https://{p_addr}"), format!("https://{dead}"));
    let p = Identity::init(pdir.path(), "home", vec![p_url.clone()], "home").unwrap();
    let f = join_to(&p, fdir.path(), "pi", ELIGIBLE, vec![]);
    let p_id = p.meta.node_id.clone();
    // This node's registry has the primary at a URL it no longer answers on.
    let mut kept = p.registry();
    for n in &mut kept {
        if n.node_id == p_id {
            n.advertise = vec![dead_url.clone()];
        }
    }
    f.save_registry(&kept).unwrap();
    let (p, f) = (Cluster::new(p, "0.1.0"), Cluster::new(f, "0.1.0"));
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&p), p_addr, stop.clone()));
    wait_until("the primary listens", || {
        std::net::TcpStream::connect_timeout(&p_addr, Duration::from_millis(200)).is_ok()
    })
    .await;
    // Its member table says the primary is a replica: its Hello on a stream that is still
    // open said so before it was elected.
    claims(&f, &p_id, &p_url, false);

    // The primary's version, signed, with the registry it carries.
    let ca_key = std::fs::read_to_string(crate::node::dir_of(pdir.path()).join("ca.key")).unwrap();
    let config = b"{\"v\":3}".to_vec();
    let config_ref = blob_ref("config.json", &config);
    let mut blobs = HashMap::new();
    blobs.insert(
        config_ref.hash.clone(),
        BlobSource::Bytes(Bytes::from(config)),
    );
    let m = ClusterManifest {
        cluster_id: p.identity.meta.cluster_id.clone(),
        epoch: 1,
        seq: 1,
        created_ms: now_ms(),
        primary: p_id.clone(),
        config: config_ref,
        nodes: p.identity.registry(),
        ..ClusterManifest::default()
    };
    let signed = Signed::sign(&m, &ca_key).unwrap();
    p.publish(signed.clone(), blobs);

    let applied = Arc::new(Mutex::new(Vec::<u64>::new()));
    let a = Arc::clone(&applied);
    tokio::spawn(follow(
        Arc::clone(&f),
        BlobStore::open(fdir.path()).unwrap(),
        (0, 0),
        move |m| {
            let a = Arc::clone(&a);
            async move {
                a.lock().unwrap().push(m.seq);
                Ok(())
            }
        },
        stop.clone(),
    ));
    f.incoming.send_replace(Some(Arc::new(signed)));
    for _ in 0..200 {
        if !applied.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        *applied.lock().unwrap(),
        [1],
        "not applied: {:?}",
        f.sync_status().error
    );
    assert_eq!(f.sync_status().fetched, 1);
    assert!(
        f.members().iter().any(|m| m.node_id == p_id && !m.primary),
        "the version was followed, not the member table"
    );
    stop_tx.send(true).unwrap();
}

// REQ: CLU-005, CLU-001 (ADR-205) — the failback of GitHub issue #121: the witness is linked to
// a node that is a replica when the link comes up, and that node is elected on the open link.
// Then the node that was primary before comes back from a restart still saying it is the
// primary of its older epoch. The witness must stay with the elected node: it learns of the
// election on the open link, so its link is to the primary and it doesn't move to the node that
// came back (which lost the primary its renewals through the witness), and the node that came
// back learns the newer epoch from the witness and says on its link that it is a replica now.
// (One scenario: link, elect, a stale primary comes back, it steps down.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_005_the_witness_stays_with_the_primary_after_a_failback() {
    let (adir, bdir, wdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (a_addr, w_addr, b_addr) = (free_port().await, free_port().await, free_port().await);
    let (a_url, w_url, b_url) = (
        format!("https://{a_addr}"),
        format!("https://{w_addr}"),
        format!("https://{b_addr}"),
    );
    let a = Identity::init(adir.path(), "home", vec![a_url.clone()], "home").unwrap();
    let b = join_to(&a, bdir.path(), "pi", ELIGIBLE, vec![b_url]);
    let witness = crate::node::TokenGrants {
        eligible: false,
        witness: true,
    };
    let w = join_to(&a, wdir.path(), "nas", witness, vec![w_url.clone()]);
    let registry = a.registry();
    b.save_registry(&registry).unwrap();
    w.save_registry(&registry).unwrap();
    let (a_id, b_id) = (a.meta.node_id.clone(), b.meta.node_id.clone());
    let (a, b, w) = (
        Cluster::new(a, "0.1.0"),
        Cluster::new(b, "0.1.0"),
        Cluster::new(w, "0.1.0"),
    );
    // `b` was the primary of epoch 5 and is down; `a` follows it in that epoch.
    a.set_role(Role::Replica, 5).unwrap();
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&a), a_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&w), w_addr, stop.clone()));
    wait_until("the two nodes listen", || {
        [a_addr, w_addr].iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    tokio::spawn(dial(Arc::clone(&w), stop.clone()));
    let member = |c: &Arc<Cluster>, id: &str| c.members().into_iter().find(|m| m.node_id == id);
    wait_until("the witness links to `a` while `a` is a replica", || {
        w.connected_primary().as_ref() == Some(&a_url)
            && member(&w, &a_id).is_some_and(|m| m.connected && !m.primary)
    })
    .await;

    // `a` is elected in epoch 6 on the open link.
    a.set_role(Role::Primary, 6).unwrap();
    wait_until(
        "the witness sees the node elected on its open link as the primary",
        || member(&w, &a_id).is_some_and(|m| m.primary && m.epoch == 6),
    )
    .await;
    assert!(w.main_link_to_primary());

    // `b` comes back from a restart as the primary of epoch 5 (its cluster.json says so) and
    // links to the witness.
    b.set_role(Role::Primary, 5).unwrap();
    let cfg = client_config(&b.identity.reload()).unwrap();
    let (b2, url) = (Arc::clone(&b), w_url);
    tokio::spawn(async move {
        let _ = stream_once(b2, &url, cfg, false, Arc::new(Notify::new())).await;
    });
    wait_until("the witness hears from `b`", || {
        member(&w, &b_id).is_some_and(|m| m.connected)
    })
    .await;
    // The witness's link is to the primary of the newest epoch: nothing to move back to.
    assert!(w.main_link_to_primary());
    assert_eq!(w.primary_urls().first(), Some(&a_url));
    // `b` learns epoch 6 from the witness, steps down, and says so on its link.
    wait_until("`b` steps down and says so on its open link", || {
        b.role() == (Role::Replica, 6) && member(&w, &b_id).is_some_and(|m| !m.primary)
    })
    .await;
    assert_eq!(w.connected_primary(), Some(a_url), "the witness stayed");
    assert!(w.main_link_to_primary());
    assert!(member(&w, &a_id).is_some_and(|m| m.primary && m.connected));
    stop_tx.send(true).unwrap();
}

// REQ: CLU-001 (ADR-205) — a replica that isn't a voter joined while `b` was the primary, so its
// joining URLs are `b`'s, then the ones `b` joined with (`a`'s); its own link is to `b`. The role
// moves back to `a` on open streams: `b` says on that link that it is a replica now, and the
// replica has no stream to `a`. It looks for the primary, finds `a` answering, and moves there
// once. It used to try its candidates again from the top, which put `b` first, so it moved back
// to `b` and left it again at every look (every 1 to 2 s), and never reached `a`.
// (One scenario: join while `b` leads, link to `b`, the role moves back to `a`, one move.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_001_a_plain_replica_moves_to_the_primary_once_after_a_failback() {
    let (adir, bdir, rdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (a_addr, b_addr) = two_free_ports().await;
    let (a_url, b_url) = (format!("https://{a_addr}"), format!("https://{b_addr}"));
    let a = Identity::init(adir.path(), "home", vec![a_url.clone()], "home").unwrap();
    let b = join_to(&a, bdir.path(), "pi", ELIGIBLE, vec![b_url.clone()]);
    let token = a
        .create_token_for(600, None, crate::node::TokenGrants::default())
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret,
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "lxc".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let mut resp = a.accept_join(&req, None).unwrap();
    // What joining through `b` while it led gives: its URLs, then the ones it joined with.
    resp.primary_urls = vec![b_url.clone(), a_url.clone()];
    let r = Identity::save_joined(rdir.path(), &key.key_pem, &resp, "lxc", false, vec![]).unwrap();
    let registry = a.registry();
    b.save_registry(&registry).unwrap();
    r.save_registry(&registry).unwrap();
    let (a_id, b_id) = (a.meta.node_id.clone(), b.meta.node_id.clone());
    let (a, b, r) = (
        Cluster::new(a, "0.1.0"),
        Cluster::new(b, "0.1.0"),
        Cluster::new(r, "0.1.0"),
    );
    // `b` leads epoch 2; `a` follows it.
    b.set_role(Role::Primary, 2).unwrap();
    a.set_role(Role::Replica, 2).unwrap();
    let (stop_tx, stop) = watch::channel(false);
    // Only `b` listens while the replica sets up its link to it, and `a` comes up once the link is
    // there and the member table flags `b` as the primary. The replica's first look for the
    // primary comes 50 to 100 ms after the link has said Hello in a test (1 to 2 s in production),
    // and `b` says in that Hello that it is the primary, so the looks have nothing to do until the
    // role moves. Starting `a` after the link keeps what is counted below one move whatever the
    // order of events: `a` can't answer a look before the member table flags `b`.
    tokio::spawn(serve(Arc::clone(&b), b_addr, stop.clone()));
    wait_until("`b` listens", || {
        std::net::TcpStream::connect_timeout(&b_addr, Duration::from_millis(200)).is_ok()
    })
    .await;
    // The listener is the node it should be.
    assert_eq!(
        node_at(&r, &b_url).await.as_ref(),
        Some(&b_id),
        "b's listener"
    );
    tokio::spawn(dial(Arc::clone(&r), stop.clone()));
    let member = |id: &str| r.members().into_iter().find(|m| m.node_id == id);
    let streams_to_b = || {
        r.events()
            .iter()
            .filter(|e| e.kind == "connected" && e.node == b_id)
            .count()
    };
    wait_until("the replica links to `b`, the primary", || {
        r.connected_primary().as_ref() == Some(&b_url)
            && member(&b_id).is_some_and(|m| m.primary && m.connected)
            && r.main_link_to_primary()
    })
    .await;
    tokio::spawn(serve(Arc::clone(&a), a_addr, stop.clone()));
    wait_until("`a` listens", || {
        std::net::TcpStream::connect_timeout(&a_addr, Duration::from_millis(200)).is_ok()
    })
    .await;
    assert_eq!(
        node_at(&r, &a_url).await.as_ref(),
        Some(&a_id),
        "a's listener"
    );
    // `a` answers now, and the replica is linked to a `b` that the member table flags as the
    // primary: it stays there. In a test it looks for the primary every 50 to 400 ms, so a second
    // is several looks at an answering `a`. The pause can only miss a wandering replica on a busy
    // machine; it never fails the test without one.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(member(&a_id).is_none(), "no stream to `a` yet");
    assert_eq!(
        r.connected_primary(),
        Some(b_url.clone()),
        "still linked to `b`"
    );
    assert_eq!(streams_to_b(), 1, "{:?}", r.events());

    // The role moves back to `a` while the replica's link to `b` stays open.
    a.set_role(Role::Primary, 3).unwrap();
    b.set_role(Role::Replica, 3).unwrap();
    wait_until("the replica moves its link to `a`, the primary", || {
        r.connected_primary().as_ref() == Some(&a_url)
            && member(&a_id).is_some_and(|m| m.primary && m.connected)
    })
    .await;
    // Linked to the primary: it looks no further, so it stays. One move: one stream to `b`.
    assert!(r.main_link_to_primary());
    assert_eq!(streams_to_b(), 1, "{:?}", r.events());
    // And a second later still: a move back to `b` (it answers, too) would show by now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        r.connected_primary(),
        Some(a_url.clone()),
        "{:?}",
        r.events()
    );
    assert!(r.main_link_to_primary());
    assert_eq!(streams_to_b(), 1, "{:?}", r.events());
    stop_tx.send(true).unwrap();
}

/// A TCP relay in front of `target`: each connection to the returned address is held `hold` after
/// it is accepted, then passed on, so a node behind it sets a link up that much late. The count is
/// how many connections it has accepted.
async fn slow_relay(
    target: SocketAddr,
    hold: Duration,
) -> (SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                tokio::time::sleep(hold).await;
                if let Ok(mut to) = TcpStream::connect(target).await {
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                }
            });
        }
    });
    (addr, accepted)
}

/// A replica of `primary`'s cluster that has no URL of its own, joined with `primary_urls` as the
/// URLs of the primary, and the registry replication gives it.
fn replica_of(primary: &Identity, dir: &std::path::Path, primary_urls: Vec<String>) -> Identity {
    let token = primary
        .create_token_for(600, None, crate::node::TokenGrants::default())
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let req = JoinRequest {
        witness: false,
        ephemeral: false,
        secret: token.secret,
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "lxc".into(),
        eligible: false,
        version: "0.1.0".into(),
    };
    let mut resp = primary.accept_join(&req, None).unwrap();
    resp.primary_urls = primary_urls;
    let r = Identity::save_joined(dir, &key.key_pem, &resp, "lxc", false, vec![]).unwrap();
    r.save_registry(&primary.registry()).unwrap();
    r
}

// REQ: CLU-001 (ADR-205) — a replica whose link to the primary takes a while to come up stays
// with the primary. Its joining URLs name `b` (the primary, which it reaches slowly: the link
// takes half a second to set up) and then `a` (a replica, which answers at once). The first look
// for the primary came 1 to 2 seconds after the replica started to dial (50 to 100 ms in a
// test), before the link had said Hello: `b` wasn't known to be the primary yet and `a`
// answered, so the replica moved to `a`, found it was a replica too, and moved back to `b`.
// (One scenario: both nodes listen, the link to `b` is slow, the replica stays on it.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_001_a_replica_does_not_leave_the_primary_while_its_link_is_set_up() {
    let (adir, bdir, rdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (a_addr, b_addr) = two_free_ports().await;
    let (b_via, _) = slow_relay(b_addr, Duration::from_millis(500)).await;
    let (a_url, b_url, relay_url) = (
        format!("https://{a_addr}"),
        format!("https://{b_addr}"),
        format!("https://{b_via}"),
    );
    let a = Identity::init(adir.path(), "home", vec![a_url.clone()], "home").unwrap();
    let b = join_to(&a, bdir.path(), "pi", ELIGIBLE, vec![b_url]);
    // What joining through `b` while it led gives: its URL (here, the one the relay answers on),
    // then the one it joined with.
    let r = replica_of(&a, rdir.path(), vec![relay_url.clone(), a_url.clone()]);
    b.save_registry(&a.registry()).unwrap();
    let (a_id, b_id) = (a.meta.node_id.clone(), b.meta.node_id.clone());
    let (a, b, r) = (
        Cluster::new(a, "0.1.0"),
        Cluster::new(b, "0.1.0"),
        Cluster::new(r, "0.1.0"),
    );
    // `b` leads epoch 2; `a` follows it.
    b.set_role(Role::Primary, 2).unwrap();
    a.set_role(Role::Replica, 2).unwrap();
    let (stop_tx, stop) = watch::channel(false);
    // Both listen from the start: `a` answers the replica's first look.
    tokio::spawn(serve(Arc::clone(&a), a_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&b), b_addr, stop.clone()));
    wait_until("both nodes listen", || {
        [a_addr, b_addr].iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    // Each listener is the node it should be (`b`'s through the relay).
    assert_eq!(
        node_at(&r, &a_url).await.as_ref(),
        Some(&a_id),
        "a's listener"
    );
    assert_eq!(
        node_at(&r, &relay_url).await.as_ref(),
        Some(&b_id),
        "b's listener"
    );
    tokio::spawn(dial(Arc::clone(&r), stop.clone()));
    let member = |id: &str| r.members().into_iter().find(|m| m.node_id == id);
    let streams_to_b = || {
        r.events()
            .iter()
            .filter(|e| e.kind == "connected" && e.node == b_id)
            .count()
    };
    wait_until("the replica links to `b`, the primary", || {
        r.connected_primary().as_ref() == Some(&relay_url)
            && member(&b_id).is_some_and(|m| m.primary && m.connected)
            && r.main_link_to_primary()
    })
    .await;
    // Past the replica's looks that follow: the first and the second (100 to 200 ms later).
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        member(&a_id).is_none(),
        "no stream to `a`: {:?}",
        r.events()
    );
    assert_eq!(streams_to_b(), 1, "{:?}", r.events());
    assert_eq!(r.connected_primary(), Some(relay_url));
    assert!(r.main_link_to_primary());
    stop_tx.send(true).unwrap();
}

/// A stream's slot as `stream_once` makes it: `main` for this node's own link to the primary, else
/// (a stream to a voter, say) not.
fn slot(main: bool) -> EchoSlot {
    Arc::new(StreamSlot {
        main: main.into(),
        ..StreamSlot::default()
    })
}

/// What the tests of the look for the primary share: a replica `r` whose own link is to `b` (set
/// by hand, no socket: `b` is not running), and `a`, a node that answers a look at `a_url` (after
/// `hold` when a relay holds the connection first, counted by `accepted`).
struct Look {
    r: Arc<Cluster>,
    cfg: Arc<ClientConfig>,
    a_url: String,
    b_id: String,
    b_url: String,
    accepted: Arc<std::sync::atomic::AtomicUsize>,
    _stop: watch::Sender<bool>,
    _dirs: [tempfile::TempDir; 3],
}

async fn look_fixture(hold: Option<Duration>) -> Look {
    let dirs = [
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    ];
    let (a_addr, b_addr) = two_free_ports().await;
    let (a_via, accepted) = match hold {
        Some(hold) => slow_relay(a_addr, hold).await,
        None => (a_addr, Arc::default()),
    };
    let (a_url, b_url) = (format!("https://{a_via}"), format!("https://{b_addr}"));
    let a = Identity::init(
        dirs[0].path(),
        "home",
        vec![format!("https://{a_addr}")],
        "home",
    )
    .unwrap();
    let b = join_to(&a, dirs[1].path(), "pi", ELIGIBLE, vec![b_url.clone()]);
    let r = replica_of(&a, dirs[2].path(), vec![a_url.clone()]);
    let b_id = b.meta.node_id.clone();
    let (a, r) = (Cluster::new(a, "0.1.0"), Cluster::new(r, "0.1.0"));
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(a, a_addr, stop));
    wait_until("`a` listens", || {
        std::net::TcpStream::connect_timeout(&a_addr, Duration::from_millis(200)).is_ok()
    })
    .await;
    let cfg = client_config(&r.identity.reload()).unwrap();
    *r.connected.lock().unwrap() = Some(MainLink {
        url: b_url.clone(),
        node: Some(b_id.clone()),
    });
    Look {
        r,
        cfg,
        a_url,
        b_id,
        b_url,
        accepted,
        _stop: stop_tx,
        _dirs: dirs,
    }
}

impl Look {
    /// [`primary_is_back`] for the link to `b`, as `dial` starts it: with the counter of Hellos
    /// as it is now, and `hello_wait` as the bound.
    fn back(&self, hello_wait: Duration) -> impl std::future::Future<Output = String> + '_ {
        primary_is_back(
            &self.r,
            &self.cfg,
            &self.b_url,
            self.r.main_hello.subscribe(),
            hello_wait,
        )
    }

    /// `b`'s Hello, read on `slot` of a stream that is `via`; `primary` is what `b` says it is.
    fn hears_b(&self, primary: bool, via: &'static str, slot: &EchoSlot) {
        let mut peer = Some(self.b_id.clone());
        self.r
            .on_frame(
                &mut peer,
                hello_from(&self.r, &self.b_id, &self.b_url, primary, 1, true),
                via,
                slot,
            )
            .unwrap();
    }
}

// REQ: CLU-001 (ADR-205) — the look for the primary starts when the link has said Hello. Until
// then the member table can't say what the link's node is, and a look would find the primary's
// other URLs answering and leave a link that is only slow to come up. `a` answers throughout.
// (One scenario: no Hello, the Hello of a stream that isn't the main link, the main link's Hello.)
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_the_look_for_the_primary_starts_when_the_link_has_said_hello() {
    let l = look_fixture(None).await;
    let back = l.back(Duration::from_secs(60));
    tokio::pin!(back);
    assert!(
        tokio::time::timeout(5 * REPROBE_MIN, &mut back)
            .await
            .is_err(),
        "it looked before the link said Hello"
    );
    // A Hello on a stream that isn't the main link (this one says `b` is a replica, which a look
    // would act on) doesn't start it.
    l.hears_b(false, "outbound", &slot(false));
    assert!(
        tokio::time::timeout(5 * REPROBE_MIN, &mut back)
            .await
            .is_err(),
        "the Hello of another stream started the look"
    );
    // The main link's Hello does: `b` says it is a replica, so the look finds `a`, and not
    // sooner than the first wait after the Hello.
    let heard = std::time::Instant::now();
    l.hears_b(false, "outbound", &slot(true));
    let found = tokio::time::timeout(WAIT_BUDGET, &mut back)
        .await
        .expect("the look finds `a` after the Hello");
    assert_eq!(found, l.a_url);
    assert!(heard.elapsed() >= REPROBE_MIN / 2, "{:?}", heard.elapsed());
}

// REQ: CLU-001 (ADR-205) — a link whose Hello says its node is the primary is not left: the first
// looks after the Hello find nothing to do. (One scenario: no Hello, then the Hello, then the
// looks it starts.)
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_link_that_says_hello_as_the_primary_is_not_left() {
    let l = look_fixture(None).await;
    let back = l.back(Duration::from_secs(60));
    tokio::pin!(back);
    assert!(
        tokio::time::timeout(5 * REPROBE_MIN, &mut back)
            .await
            .is_err(),
        "it looked before the link said Hello"
    );
    l.hears_b(true, "outbound", &slot(true));
    assert!(l.r.main_link_to_primary());
    // Past the first two looks (within 100 ms and 200 ms of each other) and then some.
    assert!(
        tokio::time::timeout(5 * REPROBE_MIN, &mut back)
            .await
            .is_err(),
        "it left the primary's link"
    );
}

// REQ: CLU-001 (ADR-205) — only the first Hello of this node's own link counts as the one the
// look waits for: not a Hello on a stream the peer dialed, nor one on a stream this node dialed to
// a voter, nor a Hello a stream repeats when its node's role changes.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_only_the_first_hello_of_the_main_link_counts_as_the_links_hello() {
    let l = look_fixture(None).await;
    let count = || *l.r.main_hello.borrow();
    assert_eq!(count(), 0);
    l.hears_b(true, "inbound", &EchoSlot::default());
    assert_eq!(count(), 0, "a stream the peer dialed");
    l.hears_b(true, "outbound", &slot(false));
    assert_eq!(count(), 0, "a stream to a voter");
    let main = slot(true);
    l.hears_b(true, "outbound", &main);
    assert_eq!(count(), 1, "the main link's first Hello");
    l.hears_b(false, "outbound", &main);
    assert_eq!(count(), 1, "the same stream's next Hello");
    l.hears_b(true, "outbound", &slot(true));
    assert_eq!(count(), 2, "the next main link's first Hello");
}

// REQ: CLU-001 (ADR-205) — a link that never says Hello is looked past: the look starts when the
// bound has passed. (A bound of 400 ms stands for the 10 s of a real link.)
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_link_that_never_says_hello_is_looked_past_after_the_bound() {
    let l = look_fixture(None).await;
    let bound = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let found = tokio::time::timeout(Duration::from_secs(10), l.back(bound))
        .await
        .expect("the look starts when the bound has passed");
    assert_eq!(found, l.a_url);
    assert!(
        started.elapsed() >= bound + REPROBE_MIN / 2,
        "{:?}",
        started.elapsed()
    );
}

// REQ: CLU-001 (ADR-205) — a look whose probe is on its way when the link's Hello arrives, and
// says the link is to the primary, doesn't move the link even when the probe answers. The probe
// of `a` is held by a relay for half a second, and the look starts at once (the bound is 50 ms).
// (One scenario: the probe is accepted, the Hello comes, the probe answers.)
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_look_under_way_when_the_hello_comes_leaves_the_link_alone() {
    let l = look_fixture(Some(Duration::from_millis(500))).await;
    let back = l.back(Duration::from_millis(50));
    tokio::pin!(back);
    let accepted = Arc::clone(&l.accepted);
    tokio::select! {
        u = &mut back => panic!("it moved to {u} before the Hello"),
        () = wait_until("the look's probe reaches the relay", move || {
            accepted.load(Ordering::SeqCst) >= 1
        }) => {}
    }
    l.hears_b(true, "outbound", &slot(true));
    assert!(l.r.main_link_to_primary());
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), &mut back)
            .await
            .is_err(),
        "it left the primary's link for the URL a probe found before the Hello"
    );
}

// REQ: CLU-001 (ADR-205) — the fetch tries the primary a verified version names before this
// node's own link to another node that said it's primary: a node serves only the blobs it
// published, and the fetch doesn't go on to the next URL after an answer. Here the member table
// has two primaries (one from a Hello that is stale now, as a node on 0.9.0 or earlier elected on an open
// stream, or one that stepped down there, leaves it), the link is to the stale one, and the
// version names the other. The fetch used to go over the link, get 404, and retry every 2 s.
// (One scenario: two primaries in the member table, the link to the wrong one, an apply.)
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn clu_001_the_named_primary_is_tried_before_a_link_to_another_flagged_primary() {
    use crate::sync::blob_ref;
    let (pdir, xdir, fdir) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (p_addr, x_addr) = two_free_ports().await;
    let (p_url, x_url) = (format!("https://{p_addr}"), format!("https://{x_addr}"));
    let p = Identity::init(pdir.path(), "home", vec![p_url.clone()], "home").unwrap();
    let x = join_to(&p, xdir.path(), "pi", ELIGIBLE, vec![x_url.clone()]);
    let f = join_to(&p, fdir.path(), "lxc", ELIGIBLE, vec![]);
    f.save_registry(&p.registry()).unwrap();
    let (p_id, x_id) = (p.meta.node_id.clone(), x.meta.node_id.clone());
    let (p, x, f) = (
        Cluster::new(p, "0.1.0"),
        Cluster::new(x, "0.1.0"),
        Cluster::new(f, "0.1.0"),
    );
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&p), p_addr, stop.clone()));
    tokio::spawn(serve(Arc::clone(&x), x_addr, stop.clone()));
    wait_until("both nodes listen", || {
        [p_addr, x_addr].iter().all(|addr| {
            std::net::TcpStream::connect_timeout(addr, Duration::from_millis(200)).is_ok()
        })
    })
    .await;
    // Each listener is the node it should be (a port another test took would read as a 404 from
    // `x` below, not as what it is).
    assert_eq!(
        node_at(&f, &p_url).await.as_ref(),
        Some(&p_id),
        "p's listener"
    );
    assert_eq!(
        node_at(&f, &x_url).await.as_ref(),
        Some(&x_id),
        "x's listener"
    );
    // `x` said it's the primary of epoch 1 (stale now), `p` says it's the primary of epoch 2,
    // and this node's own link is to `x`.
    let mut peer = Some(x_id.clone());
    f.on_frame(
        &mut peer,
        hello_from(&f, &x_id, &x_url, true, 1, true),
        "outbound",
        &EchoSlot::default(),
    )
    .unwrap();
    let mut peer = Some(p_id.clone());
    f.on_frame(
        &mut peer,
        hello_from(&f, &p_id, &p_url, true, 2, true),
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    *f.connected.lock().unwrap() = Some(MainLink {
        url: x_url.clone(),
        node: Some(x_id.clone()),
    });
    assert!(f.main_link_to_primary());

    // `p`'s version, signed, naming `p`.
    let ca_key = std::fs::read_to_string(crate::node::dir_of(pdir.path()).join("ca.key")).unwrap();
    let config = b"{\"v\":4}".to_vec();
    let config_ref = blob_ref("config.json", &config);
    let mut blobs = HashMap::new();
    blobs.insert(
        config_ref.hash.clone(),
        BlobSource::Bytes(Bytes::from(config)),
    );
    let m = ClusterManifest {
        cluster_id: p.identity.meta.cluster_id.clone(),
        epoch: 2,
        seq: 1,
        created_ms: now_ms(),
        primary: p_id.clone(),
        config: config_ref,
        nodes: p.identity.registry(),
        ..ClusterManifest::default()
    };
    let signed = Signed::sign(&m, &ca_key).unwrap();
    p.publish(signed.clone(), blobs);
    let applied = Arc::new(Mutex::new(Vec::<u64>::new()));
    let seen = Arc::clone(&applied);
    tokio::spawn(follow(
        Arc::clone(&f),
        BlobStore::open(fdir.path()).unwrap(),
        (0, 0),
        move |m| {
            let seen = Arc::clone(&seen);
            async move {
                seen.lock().unwrap().push(m.seq);
                Ok(())
            }
        },
        stop.clone(),
    ));
    f.incoming.send_replace(Some(Arc::new(signed)));
    for _ in 0..200 {
        if !applied.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        *applied.lock().unwrap(),
        [1],
        "not applied: {:?}",
        f.sync_status().error
    );
    assert_eq!(f.sync_status().fetched, 1);
    // The order itself: the named node first, the link to the other primary after it.
    let named = NamedPrimary::of(&m, &f.identity.registry()).unwrap();
    let urls = f.fetch_urls_for(Some(&named));
    assert_eq!(urls.first(), Some(&p_url), "{urls:?}");
    assert!(urls.contains(&x_url), "{urls:?}");
    stop_tx.send(true).unwrap();
}

// REQ: CLU-001, CLU-002 (GitHub issue #175) — a peer that holds both an inbound stream and an
// outbound stream keeps the first stream in the outbox when the second stream opens and later
// closes: `reachable_peers` still includes it, `call` routes over the surviving stream, and
// closing the second stream does not clear `connected`.
#[tokio::test]
async fn clu_001_second_stream_closing_keeps_first_stream_in_outbox() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "pi", false);

    // 1. First stream (e.g. replica's inbound link) registers its sender.
    let s1 = c.next_stream_id();
    let (tx1, mut rx1) = tokio::sync::mpsc::channel::<Frame>(8);
    c.register_outbox("pi", s1, tx1, None);
    // 2. Second stream (e.g. primary's outbound link failing over to pi) also registers.
    let s2 = c.next_stream_id();
    let (tx2, rx2) = tokio::sync::mpsc::channel::<Frame>(8);
    c.register_outbox("pi", s2, tx2, None);
    assert_eq!(c.reachable_peers(), vec!["pi".to_owned()]);

    // 3. Second stream ends (even before its writer drops rx2): unregistering s2 keeps s1 live.
    c.unregister_outbox(s2);
    drop(rx2);
    c.prune_outbox();

    // 4. First stream is still live: peer stays reachable and `call` delivers on rx1.
    assert_eq!(c.reachable_peers(), vec!["pi".to_owned()]);
    assert!(c.has_open_stream("pi"));

    let c2 = Arc::clone(&c);
    let call_task = tokio::spawn(async move {
        c2.call("pi", "ping", b"hi".to_vec(), Duration::from_secs(2))
            .await
    });
    let req_frame = rx1
        .recv()
        .await
        .expect("RPC sent on surviving first stream");
    let Some(Body::RpcRequest(req)) = req_frame.body else {
        panic!("expected RpcRequest frame");
    };
    assert_eq!(req.kind, "ping");
    // Answer the RPC so `call` finishes cleanly.
    let mut peer = Some("pi".to_owned());
    let echo = EchoSlot::default();
    c.on_frame(
        &mut peer,
        Frame {
            body: Some(Body::RpcResponse(RpcResponse {
                id: req.id,
                body: b"pong".to_vec(),
                error: String::new(),
            })),
        },
        "inbound",
        &echo,
    )
    .unwrap();
    let answer = call_task.await.unwrap().unwrap();
    assert_eq!(answer, b"pong");

    // Once the first stream closes too, the peer leaves `reachable_peers` and `call` fails fast.
    drop(rx1);
    c.prune_outbox();
    assert_eq!(c.reachable_peers(), Vec::<String>::new());
    let err = c
        .call("pi", "ping", Vec::new(), Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.contains("no stream to pi"), "{err}");
}

/// A cluster of one node for the tests of what a stream may ask: `peer` has a stream whose
/// answers go to the returned receiver (room for `room` frames).
fn stream_from(
    peer: &str,
    room: usize,
) -> (
    Arc<Cluster>,
    tempfile::TempDir,
    tokio::sync::mpsc::Receiver<Frame>,
) {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (tx, rx) = tokio::sync::mpsc::channel::<Frame>(room);
    c.register_outbox(peer, 1, tx, None);
    (c, dir, rx)
}

/// A request frame from a peer.
fn request(id: u64, kind: &str) -> Frame {
    Frame {
        body: Some(Body::RpcRequest(RpcRequest {
            id,
            kind: kind.to_owned(),
            body: Vec::new(),
        })),
    }
}

/// The answer in `f`: `(request ID, error)`.
fn answered(f: Frame) -> (u64, String) {
    match f.body {
        Some(Body::RpcResponse(r)) => (r.id, r.error),
        other => panic!("expected an RPC answer, got {other:?}"),
    }
}

// REQ: CLU-002, CLU-004 (ADR-252) — a stream with a lot of requests in flight is told the node is
// busy for the rest, and a vote request on the same stream is still answered: elections and
// leases have their own room.
#[tokio::test]
async fn clu_004_a_stream_with_many_requests_in_flight_is_told_busy_and_votes_still_answer() {
    let (c, _dir, mut rx) = stream_from("peer", 8192);
    let (open, gate) = watch::channel(false);
    let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&started);
    c.set_rpc_handler(Arc::new(move |_peer, kind, _body| {
        let (seen, mut gate) = (Arc::clone(&seen), gate.clone());
        Box::pin(async move {
            if kind == crate::failover::KIND {
                return Ok(b"vote".to_vec());
            }
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = gate.wait_for(|open| *open).await;
            Ok(b"read".to_vec())
        })
    }));
    let mut peer = Some("peer".to_owned());
    let echo = EchoSlot::default();
    for id in 1..=2000 {
        c.on_frame(&mut peer, request(id, "api.read"), "inbound", &echo)
            .unwrap();
    }
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let mut busy = 0;
    while let Ok(f) = rx.try_recv() {
        let (_, error) = answered(f);
        assert!(error.contains("busy"), "{error}");
        busy += 1;
    }
    assert_eq!(
        started.load(Ordering::SeqCst),
        RPC_STREAM_READS,
        "handlers started of 2000 requests"
    );
    assert_eq!(busy, 2000 - RPC_STREAM_READS, "told busy");
    // A vote request still goes through while the reads are held.
    c.on_frame(
        &mut peer,
        request(9000, crate::failover::KIND),
        "inbound",
        &echo,
    )
    .unwrap();
    let vote = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let f = rx.recv().await.expect("the stream is open");
            let (id, error) = answered(f);
            if id == 9000 {
                return error;
            }
        }
    })
    .await
    .expect("the vote request was answered");
    assert_eq!(vote, "", "the vote request was served");
    // Once the reads end, their room is free again.
    let _ = open.send(true);
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    while rx.try_recv().is_ok() {}
    c.on_frame(&mut peer, request(9001, "api.read"), "inbound", &echo)
        .unwrap();
    let again = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (id, error) = answered(rx.recv().await.expect("the stream is open"));
            if id == 9001 {
                return error;
            }
        }
    })
    .await
    .expect("answered");
    assert_eq!(again, "", "a request after the others ended is served");
}

// REQ: CLU-002, CLU-004 (ADR-252) — a peer that never reads its answers holds a bounded number of
// requests: the handlers stop being started once the answers have nowhere to go.
#[tokio::test]
async fn clu_004_a_peer_that_never_reads_its_answers_holds_a_bounded_number_of_requests() {
    // One answer fits on the stream; nobody reads it.
    let (c, _dir, _rx) = stream_from("peer", 1);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    c.set_rpc_handler(Arc::new(move |_peer, _kind, _body| {
        let counted = Arc::clone(&counted);
        Box::pin(async move {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(vec![0_u8; 1024])
        })
    }));
    let mut peer = Some("peer".to_owned());
    let echo = EchoSlot::default();
    for id in 1..=1000 {
        c.on_frame(&mut peer, request(id, "api.read"), "inbound", &echo)
            .unwrap();
        tokio::task::yield_now().await;
    }
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    // The stream's room, plus the one answer that fit on the stream and gave its room back.
    let ran = calls.load(Ordering::SeqCst);
    assert!(
        (RPC_STREAM_READS..=RPC_STREAM_READS + 1).contains(&ran),
        "{ran} handlers ran for 1000 requests whose answers nobody reads"
    );
}

/// The next answer to request `id` on `rx`, as its error text.
async fn answer_to(rx: &mut tokio::sync::mpsc::Receiver<Frame>, id: u64) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (got, error) = answered(rx.recv().await.expect("the stream is open"));
            if got == id {
                return error;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("request {id} wasn't answered"))
}

// REQ: CLU-002, CLU-004 (ADR-252) — the node's own room is shared by every stream: when all of it
// for reads is taken (here by other streams), a read is told busy and a vote is still answered;
// and when all of it for the cluster's upkeep is taken, a vote is told busy and a read is still
// answered. The lanes are independent, and a lane's room comes back once it is given up.
#[tokio::test]
async fn clu_004_the_nodes_room_is_shared_by_streams_and_the_lanes_do_not_hold_each_other() {
    let (c, _dir, mut rx) = stream_from("peer", 64);
    c.set_rpc_handler(Arc::new(|_peer, _kind, _body| {
        Box::pin(async { Ok(b"ok".to_vec()) })
    }));
    let mut peer = Some("peer".to_owned());
    let echo = EchoSlot::default();
    macro_rules! ask {
        ($id:expr, $kind:expr) => {{
            c.on_frame(&mut peer, request($id, $kind), "inbound", &echo)
                .unwrap();
            answer_to(&mut rx, $id).await
        }};
    }
    let vote = crate::failover::KIND;
    assert_eq!(ask!(1, "api.read"), "");
    assert_eq!(ask!(2, vote), "");

    let all_reads = u32::try_from(RPC_NODE_READS).unwrap();
    let held = Arc::clone(&c.rpc_node.reads)
        .try_acquire_many_owned(all_reads)
        .unwrap();
    assert!(ask!(3, "api.read").contains("busy"));
    assert!(ask!(4, "qlog.put").contains("busy"));
    assert_eq!(ask!(5, vote), "", "a vote while every read place is taken");
    drop(held);
    assert_eq!(ask!(7, "api.read"), "");

    let all_control = u32::try_from(RPC_NODE_CONTROL).unwrap();
    let held = Arc::clone(&c.rpc_node.control)
        .try_acquire_many_owned(all_control)
        .unwrap();
    assert!(ask!(8, vote).contains("busy"));
    assert!(ask!(9, crate::renew::KIND).contains("busy"));
    assert_eq!(
        ask!(10, "api.read"),
        "",
        "a read while the upkeep's places are taken"
    );
    drop(held);
    assert_eq!(ask!(11, vote), "");

    // A pod leaving has a lane of its own: it is answered while every read place is taken. (Last:
    // a leave removes the peer's stream from the outbox, so nothing more is asked after it.)
    let held = Arc::clone(&c.rpc_node.reads)
        .try_acquire_many_owned(all_reads)
        .unwrap();
    assert!(!ask!(12, LEAVE).contains("busy"));
    drop(held);
}

// REQ: CLU-009 (ADR-252) — a pod's leave does its registry work (the registry's lock and a synced
// write) on a blocking thread: while it waits for the lock, the runtime's worker goes on with
// other tasks, and its answer and its places come back once it is done.
#[tokio::test]
async fn clu_009_a_leave_does_its_registry_work_off_the_runtime_worker() {
    let (c, _dir, mut rx) = stream_from("peer", 8);
    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Another thread holds the registry's lock until told, or 3 s.
    let holder = {
        let (c, released) = (Arc::clone(&c), Arc::clone(&released));
        std::thread::spawn(move || {
            c.identity
                .update_registry(|_| {
                    held_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(3));
                    released.store(true, Ordering::SeqCst);
                    false
                })
                .unwrap();
        })
    };
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut peer = Some("peer".to_owned());
    c.on_frame(
        &mut peer,
        request(1, LEAVE),
        "inbound",
        &EchoSlot::default(),
    )
    .unwrap();
    // This test's runtime has one worker: a leave that waited for the lock on it would hold this
    // sleep up until the lock was given up.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !released.load(Ordering::SeqCst),
        "the worker was held by a leave waiting for the registry's lock"
    );
    release_tx.send(()).unwrap();
    assert_eq!(answer_to(&mut rx, 1).await, "", "the leave is answered");
    holder.join().unwrap();
    assert_eq!(
        c.rpc_node.lane(RpcLane::Leave).available_permits(),
        RPC_NODE_LEAVE,
        "the node's place came back"
    );
}

// REQ: CLU-002, CLU-004 (ADR-252) — the cluster's upkeep has room on a stream of its own: a stream
// whose reads are all taken still has its votes answered, and a stream's own room is its own (the
// node's other streams are untouched).
#[tokio::test]
async fn clu_004_a_streams_room_is_its_own_and_has_a_lane_for_the_upkeep() {
    let (c, _dir, mut rx) = stream_from("peer", 64);
    c.set_rpc_handler(Arc::new(|_peer, _kind, _body| {
        Box::pin(async { Ok(b"ok".to_vec()) })
    }));
    let mut peer = Some("peer".to_owned());
    let (full, other) = (EchoSlot::default(), EchoSlot::default());
    let reads = u32::try_from(RPC_STREAM_READS).unwrap();
    let held = Arc::clone(&full.rpc.reads)
        .try_acquire_many_owned(reads)
        .unwrap();
    for (id, kind, slot, busy) in [
        (1, "api.read", &full, true),
        (2, crate::failover::KIND, &full, false),
        (3, "api.read", &other, false),
    ] {
        c.on_frame(&mut peer, request(id, kind), "inbound", slot)
            .unwrap();
        assert_eq!(answer_to(&mut rx, id).await.contains("busy"), busy, "{id}");
    }
    drop(held);
}

// REQ: CLU-002, CLU-009 (ADR-252) — a pod leaving has a lane of its own: a burst of leaves that
// fills it is told busy, and the lane of the election's requests is untouched, so a vote is still
// admitted (on the stream's room and on the node's); a read is too. Each request told busy is
// counted by its lane.
#[tokio::test]
async fn clu_009_a_burst_of_pods_leaving_does_not_take_the_places_of_a_vote() {
    let (c, _dir, mut rx) = stream_from("peer", 64);
    c.set_rpc_handler(Arc::new(|_peer, _kind, _body| {
        Box::pin(async { Ok(b"ok".to_vec()) })
    }));
    let mut peer = Some("peer".to_owned());
    let echo = EchoSlot::default();
    macro_rules! ask {
        ($id:expr, $kind:expr) => {{
            c.on_frame(&mut peer, request($id, $kind), "inbound", &echo)
                .unwrap();
            answer_to(&mut rx, $id).await
        }};
    }
    let vote = crate::failover::KIND;

    // The node's places for leaves, all taken (by other streams' leaves).
    let held = Arc::clone(&c.rpc_node.leave)
        .try_acquire_many_owned(u32::try_from(RPC_NODE_LEAVE).unwrap())
        .unwrap();
    assert!(ask!(1, LEAVE).contains("busy"));
    assert!(ask!(2, LEAVE).contains("busy"));
    assert_eq!(
        ask!(3, vote),
        "",
        "a vote while every place for a leave is taken"
    );
    assert_eq!(ask!(4, crate::renew::KIND), "");
    assert_eq!(ask!(5, "api.read"), "");
    assert_eq!(
        c.rpc_node.control.available_permits(),
        RPC_NODE_CONTROL,
        "the leaves took none of the election's places"
    );
    drop(held);

    // This stream's places for leaves, all taken: the same for the stream.
    let held = Arc::clone(&echo.rpc.leave)
        .try_acquire_many_owned(u32::try_from(RPC_STREAM_LEAVE).unwrap())
        .unwrap();
    assert!(ask!(6, LEAVE).contains("busy"));
    assert_eq!(ask!(7, vote), "");
    drop(held);

    // And a full lane of votes doesn't refuse a leave.
    let held = Arc::clone(&c.rpc_node.control)
        .try_acquire_many_owned(u32::try_from(RPC_NODE_CONTROL).unwrap())
        .unwrap();
    assert!(ask!(8, vote).contains("busy"));
    assert!(!ask!(9, LEAVE).contains("busy"));
    drop(held);

    let counts: BTreeMap<_, _> = c.rpc_busy().into_iter().collect();
    assert_eq!(counts["leave"], 3, "{counts:?}");
    assert_eq!(counts["control"], 1, "{counts:?}");
    assert_eq!(counts["reads"], 0, "{counts:?}");
}

// REQ: CLU-004, OBS-005 (ADR-252) — a request told busy is counted in its lane, and said in the log
// once a minute for each lane: the first at once, the rest counted into the next line.
#[test]
fn clu_004_busy_answers_are_counted_by_lane_and_logged_once_a_minute() {
    let busy = RpcBusy::default();
    assert_eq!(busy.record(RpcLane::Reads, 0), Some(1), "the first is said");
    assert_eq!(busy.record(RpcLane::Reads, 1_000), None);
    assert_eq!(busy.record(RpcLane::Reads, 59_000), None);
    assert_eq!(
        busy.record(RpcLane::Control, 2_000),
        Some(1),
        "a lane's line is its own"
    );
    assert_eq!(
        busy.record(RpcLane::Reads, 61_000),
        Some(3),
        "a minute on: the line says how many since the last"
    );
    let counts: BTreeMap<_, _> = busy.counts().into_iter().collect();
    assert_eq!(counts["reads"], 4);
    assert_eq!(counts["control"], 1);
    assert_eq!(counts["leave"], 0);
    assert_eq!(
        RpcLane::ALL.map(RpcLane::label),
        ["reads", "control", "leave"],
        "the labels the metric and the docs use"
    );

    // Through the node: the line names the lane and the metric.
    let (c, _dir, _rx) = stream_from("peer", 1);
    let line = c.rpc_refused(RpcLane::Leave).expect("the first is said");
    assert!(
        line.contains("leave lane") && line.contains("wayline_cluster_rpc_busy_total"),
        "{line}"
    );
    assert!(c.rpc_refused(RpcLane::Leave).is_none(), "once a minute");
}

// REQ: CLU-002, CLU-005 (ADR-252) — the election's frames go on a channel of their own: a vote's
// answer, and a vote request this node sends, are not queued behind the frames of a stream whose
// first channel is full (a peer that is slow to read the answers of its reads).
#[tokio::test]
async fn clu_005_a_vote_does_not_wait_behind_the_answers_of_reads_on_a_stream() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let (data_tx, mut data_rx) = tokio::sync::mpsc::channel::<Frame>(1);
    let (control_tx, mut control_rx) = tokio::sync::mpsc::channel::<Frame>(4);
    c.register_outbox("peer", 1, data_tx.clone(), Some(control_tx));
    // The first channel is full, and nobody takes from it.
    data_tx
        .try_send(Frame {
            body: Some(Body::RpcResponse(RpcResponse {
                id: 1,
                error: String::new(),
                body: Vec::new(),
            })),
        })
        .unwrap();
    c.set_rpc_handler(Arc::new(|_peer, _kind, _body| {
        Box::pin(async { Ok(b"ok".to_vec()) })
    }));
    let mut peer = Some("peer".to_owned());
    let echo = EchoSlot::default();
    let vote = crate::failover::KIND;
    c.on_frame(&mut peer, request(9, vote), "inbound", &echo)
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), control_rx.recv())
        .await
        .expect("the answer to a vote was queued")
        .expect("the stream is open");
    assert_eq!(answered(got), (9, String::new()));

    // A vote request of this node's own goes the same way.
    let asker = Arc::clone(&c);
    let call = tokio::spawn(async move {
        asker
            .call("peer", vote, Vec::new(), Duration::from_secs(5))
            .await
    });
    let sent = tokio::time::timeout(Duration::from_secs(5), control_rx.recv())
        .await
        .expect("the request was queued")
        .expect("the stream is open");
    match sent.body {
        Some(Body::RpcRequest(r)) => assert_eq!(r.kind, vote),
        other => panic!("expected a request, got {other:?}"),
    }
    call.abort();

    // What isn't the election's stays on the first channel: a read's answer waits there.
    c.on_frame(&mut peer, request(10, "api.read"), "inbound", &echo)
        .unwrap();
    tokio::task::yield_now().await;
    assert!(
        control_rx.try_recv().is_err(),
        "a read's answer is not control"
    );
    assert_eq!(answered(data_rx.recv().await.unwrap()).0, 1, "the filler");
    let late = tokio::time::timeout(Duration::from_secs(5), data_rx.recv())
        .await
        .expect("the read's answer reached the first channel once it had room")
        .unwrap();
    assert_eq!(answered(late), (10, String::new()));
}

// REQ: CLU-002, CLU-005 (ADR-252) — the stream's real writer takes the election's frames before
// the frames waiting on the first channel: with 40 answers of reads queued first and 24 of the
// election's after them, the 24 go out first (the frame being written when they arrived is the
// only one ahead of them). Not a draw of the writer's `select!`: all 24, every time (a `select!`
// without `biased` gets this right in about one run in forty).
#[tokio::test(flavor = "multi_thread")]
async fn clu_005_the_writer_sends_the_elections_frames_before_the_queued_answers_of_reads() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    // One frame of room and nobody reading: the writer is parked in its first sends, after it has
    // registered its channels, while both are filled.
    let (tx, body) = Channel::<Bytes>::new(1);
    let writer = tokio::spawn(write_frames(
        Arc::clone(&c),
        tx,
        EchoSlot::default(),
        Some("peer".into()),
        c.next_stream_id(),
    ));
    let (data, control) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let (Some(d), Some(v)) = (c.outbox_lane("peer", false), c.outbox_lane("peer", true))
            {
                return (d, v);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the writer registered its channels");
    let response = |id: u64| Frame {
        body: Some(Body::RpcResponse(RpcResponse {
            id,
            error: String::new(),
            body: Vec::new(),
        })),
    };
    for id in 1..=40 {
        data.try_send(response(id)).unwrap();
    }
    for id in 101..=124 {
        control.try_send(response(id)).unwrap();
    }
    let mut frames = Frames::new(body);
    let mut order = Vec::new();
    while order.len() < 64 {
        let f = frames
            .next_frame(Duration::from_secs(5))
            .await
            .expect("every queued frame is written");
        if let Some(Body::RpcResponse(r)) = f.body {
            order.push(r.id);
        }
    }
    writer.abort();
    let expected: Vec<u64> = (101..=124).chain(1..=40).collect();
    assert_eq!(
        order, expected,
        "the election's frames first, each channel in its own order"
    );
}

// REQ: CLU-005 (ADR-252) — the election's work (`run_control`) runs on threads of its own: it is
// not queued behind jobs on the shared blocking pool, here a pool of one thread that is held.
#[test]
fn clu_005_the_elections_work_runs_on_threads_of_its_own() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let (started_tx, started) = std::sync::mpsc::channel::<()>();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let holder = tokio::task::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            let _ = held.recv();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        // The only thread of the shared pool is held: this job waits for it.
        let queued = tokio::task::spawn_blocking(|| 1);
        let name = tokio::time::timeout(
            Duration::from_secs(5),
            run_control(|| std::thread::current().name().map(str::to_owned)),
        )
        .await
        .expect("the work ran while the shared pool was held")
        .unwrap();
        assert_eq!(name.as_deref(), Some("wayline-control"));
        assert!(!queued.is_finished(), "the shared pool's queue didn't move");
        release.send(()).unwrap();
        holder.await.unwrap();
        assert_eq!(queued.await.unwrap(), 1);
    });
}

// REQ: CLU-009 (ADR-252) — host samples are kept for at most `HOST_HISTORY_NODES` nodes: past
// that, the node heard from longest ago loses them, and the one just heard from keeps them.
#[tokio::test]
async fn clu_009_host_samples_are_kept_for_a_bounded_number_of_nodes() {
    let (c, _dir, _rx) = stream_from("peer", 1);
    for n in 0..HOST_HISTORY_NODES {
        c.record_host(&format!("node-{n}"), &host(1));
    }
    // One is stale, whichever order the clock ticked in.
    c.host_history.lock().unwrap().get_mut("node-7").unwrap().0 = 1;
    c.record_host("newcomer", &host(1));
    assert_eq!(c.host_history.lock().unwrap().len(), HOST_HISTORY_NODES);
    assert!(c.host_history("node-7").is_empty(), "the stalest gave way");
    assert_eq!(c.host_history("newcomer").len(), 1);
    assert_eq!(c.host_history("node-8").len(), 1);
    // A node already kept never takes another's place, and keeps its own samples.
    c.record_host("node-8", &host(2));
    assert_eq!(c.host_history("node-8").len(), 2);
    assert_eq!(c.host_history.lock().unwrap().len(), HOST_HISTORY_NODES);
}

fn host(ts_ms: u64) -> crate::wire::HostStats {
    crate::wire::HostStats {
        ts_ms,
        ..crate::wire::HostStats::default()
    }
}

// REQ: CLU-001, CLU-009 (ADR-252) — a node's host samples go when the node does: forgotten as a
// silent peer, or taken from the removed list a manifest carries.
#[test]
fn clu_001_a_forgotten_or_removed_peers_host_samples_go_with_it() {
    let (c, _dir) = lone_replica(true);
    meet(&c, "gone", false);
    meet(&c, "kept", false);
    c.record_host("gone", &host(1));
    c.record_host("kept", &host(1));
    c.record_host("banned", &host(1));
    stream_ended(&c, "gone");
    assert_eq!(
        c.forget_stray_peers_at(&c.identity.reload(), after_the_up_window()),
        vec!["gone".to_owned()]
    );
    assert!(c.host_history("gone").is_empty(), "forgotten with its peer");
    assert_eq!(
        c.host_history("kept").len(),
        1,
        "a peer that stays keeps them"
    );
    c.adopt_removed(&["banned".to_owned()]);
    assert!(c.host_history("banned").is_empty(), "removed by a manifest");
}

// REQ: CLU-001, CLU-009 (ADR-252) — on the primary: a pod that leaves, a pod that expires and a
// member that is removed take their host samples with them.
#[test]
fn clu_009_a_pod_that_leaves_or_expires_takes_its_host_samples_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let primary = Cluster::new(id, "0.1.0");
    let join = |n: usize| {
        let key = pki::new_node_key().unwrap();
        let req = JoinRequest {
            witness: false,
            ephemeral: true,
            secret: "s3cret".into(),
            csr_pem: key.csr_pem.clone(),
            advertise: vec![],
            site: format!("k8s-{n}"),
            eligible: false,
            version: "0.1.0".into(),
        };
        primary
            .identity
            .accept_join(&req, Some("s3cret"))
            .unwrap()
            .node_id
    };
    let (left, expired, removed) = (join(1), join(2), join(3));
    for pod in [&left, &expired, &removed] {
        primary.record_host(pod, &host(1));
        assert_eq!(primary.host_history(pod).len(), 1);
    }
    primary.remove_ephemeral(&left).unwrap();
    assert!(primary.host_history(&left).is_empty(), "left");
    primary.remove_member(&removed, false, false, "t").unwrap();
    assert!(primary.host_history(&removed).is_empty(), "removed");
    let gone = primary.gc_ephemeral(Duration::ZERO);
    assert_eq!(gone, vec![expired.clone()]);
    assert!(primary.host_history(&expired).is_empty(), "expired");
}
