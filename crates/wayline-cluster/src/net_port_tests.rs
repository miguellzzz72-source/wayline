//! REQ: CLU-001, CLU-004 — the cluster port's two kinds of connection, through a real listener on
//! loopback: a connection without a member certificate gets its own HTTP/2 limits, a few seconds
//! and two requests; a member's keeps the limits it had. The listener runs with the production
//! limits scaled down ([`limits`]); every time bound below has at least twice the margin.

use std::net::IpAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::net::tests::{
    H2_DATA, H2_END_HEADERS, H2_END_STREAM, H2_GOAWAY, H2_HEADERS, H2_RST_STREAM, H2_SETTINGS,
    H2_WHOLE_REQUEST, H2_WINDOW_UPDATE, H2Frame, h2_frame, h2_goaways, h2_raw_with, h2_read,
    join_tls, tls_to,
};
use crate::net::*;
use crate::node::{Identity, JoinRequest};
use crate::pki;

/// The listener's limits in these tests: production's with each second 200 ms long, so a
/// connection without a member certificate has 1 s to its first request and lives 2 s.
fn limits() -> Limits {
    Limits::scaled(Duration::from_millis(200))
}

/// The bootstrap secret the test primaries accept.
const SECRET: &str = "s3cret-shared-by-helm-for-the-port-tests";

/// A primary serving its cluster port with [`limits`] on a free loopback port, with [`SECRET`]
/// as its bootstrap secret: the cluster, its URL, its own TLS (a member's), and the sender that
/// stops the listener (kept by the caller). Returns once the listener accepts (the probe
/// connection closes at once, which the port doesn't count as ended).
async fn primary(
    dir: &std::path::Path,
) -> (Arc<Cluster>, String, Arc<ClientConfig>, watch::Sender<bool>) {
    primary_with(dir, limits()).await
}

/// [`primary`] with the listener's limits given.
async fn primary_with(
    dir: &std::path::Path,
    limits: Limits,
) -> (Arc<Cluster>, String, Arc<ClientConfig>, watch::Sender<bool>) {
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let url = format!("https://{addr}");
    let id = Identity::init(dir, "home", vec![url.clone()], "k8s").unwrap();
    let member = client_config(&id).unwrap();
    let cluster = Cluster::new(id, "0.1.0");
    cluster.set_bootstrap_secret(SECRET.into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve_with_limits(Arc::clone(&cluster), addr, stop, limits));
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return (cluster, url, member, stop_tx);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the cluster listener never came up");
}

/// The TLS of a node joining `cluster` with a join token: its CA pinned, no client certificate.
fn joiner(cluster: &Cluster) -> Arc<ClientConfig> {
    join_tls(&cluster.identity.create_token(600, None).unwrap())
}

/// A resolver pod's join request with `secret` and a fresh key.
fn join_request(secret: &str) -> JoinRequest {
    JoinRequest {
        witness: false,
        ephemeral: true,
        secret: secret.into(),
        csr_pem: pki::new_node_key().unwrap().csr_pem,
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    }
}

/// How many connections `cluster`'s port ended for `reason`.
fn ended(cluster: &Cluster, reason: &str) -> u64 {
    cluster
        .port_ended()
        .iter()
        .find(|(r, _)| *r == reason)
        .map_or(u64::MAX, |(_, n)| *n)
}

/// How many joins `cluster` refused, every reason: each is one call of the join handler.
fn join_handler_calls(cluster: &Cluster) -> u64 {
    cluster.join_refusals().iter().map(|(_, n)| n).sum()
}

/// Waits (polling, up to 10 s) until `f` holds; the panic says what didn't.
async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("not met in time: {what}");
}

/// The request headers of `POST <path>` (HPACK: `:method POST`, `:scheme https`, then `:path`
/// as a literal without indexing).
fn post_headers(path: &str) -> Vec<u8> {
    let mut h = vec![0x83, 0x87, 0x04, u8::try_from(path.len()).unwrap()];
    h.extend_from_slice(path.as_bytes());
    h
}

/// Every HTTP/2 frame the listener sends until it closes the connection, and whether it did
/// within `within`.
async fn h2_until_closed_within(
    s: &mut tokio_rustls::client::TlsStream<TcpStream>,
    within: Duration,
) -> (Vec<H2Frame>, bool) {
    let mut seen = Vec::new();
    let closed = tokio::time::timeout(within, async {
        while let Some(f) = h2_read(s).await {
            seen.push(f);
        }
    })
    .await
    .is_ok();
    (seen, closed)
}

/// Whether the listener closed the connection within `within` (bytes it sends are read and
/// dropped).
async fn closed_within(
    s: &mut tokio_rustls::client::TlsStream<TcpStream>,
    within: Duration,
) -> bool {
    let mut buf = [0u8; 4096];
    tokio::time::timeout(within, async {
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                return;
            }
        }
    })
    .await
    .is_ok()
}

/// POSTs `body` to `path` on a connection of its own with `cfg`: the status and the answer's
/// text.
async fn post(
    url: &str,
    cfg: &Arc<ClientConfig>,
    path: &str,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let tls = tls_to(url, cfg).await;
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(conn);
    let r = send
        .send_request(
            Request::post(format!("https://{CLUSTER_NAME}{path}"))
                .body(Full::new(Bytes::from(body)))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = r.status();
    let text = r.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&text).into_owned())
}

/// The value of SETTINGS parameter `id` in a SETTINGS payload.
fn setting(payload: &[u8], id: u16) -> Option<u32> {
    payload.as_chunks::<6>().0.iter().find_map(|p| {
        (u16::from_be_bytes([p[0], p[1]]) == id)
            .then(|| u32::from_be_bytes([p[2], p[3], p[4], p[5]]))
    })
}

/// REQ: CLU-001 — a connection without a member certificate that finishes its TLS handshake and
/// then sends nothing (no HTTP/2 preface at all, or the preface and no request) is closed at its
/// first-request limit, and counted as ended at its time limit.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_connection_without_a_member_certificate_that_sends_nothing_ends_at_its_first_request_limit()
 {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let joiner = joiner(&cluster);
    let mut bare = tls_to(&url, &joiner).await;
    let t = Instant::now();
    assert!(
        closed_within(&mut bare, l.first_request * 4).await,
        "TLS then nothing: still open after {:?}",
        l.first_request * 4
    );
    assert!(
        t.elapsed() >= l.first_request / 2,
        "closed after {:?}",
        t.elapsed()
    );
    let (mut quiet, _) = h2_raw_with(&url, &joiner).await;
    let t = Instant::now();
    let (frames, closed) = h2_until_closed_within(&mut quiet, l.first_request * 4).await;
    assert!(closed, "the preface then nothing: still open: {frames:?}");
    assert!(
        t.elapsed() >= l.first_request / 2,
        "closed after {:?}",
        t.elapsed()
    );
    eventually("both counted", || {
        ended(&cluster, "unauthenticated_lifetime") == 2
    })
    .await;
    assert_eq!(ended(&cluster, "request_budget"), 0);
    assert_eq!(ended(&cluster, "handshake"), 0);
}

/// REQ: CLU-001, CLU-009 — a join whose body never ends is cut at the lifetime of a connection
/// without a member certificate (its body read included): GOAWAY, then the connection is closed,
/// and it counts as ended at its time limit. A whole join right after it is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_slow_join_body_ends_at_the_unauthenticated_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let (mut s, _) = h2_raw_with(&url, &joiner(&cluster)).await;
    let t = Instant::now();
    let mut start = h2_frame(
        H2_HEADERS,
        H2_END_HEADERS,
        1,
        &post_headers("/cluster/v1/join"),
    );
    start.extend(h2_frame(H2_DATA, 0, 1, &[b' '; 100]));
    s.write_all(&start).await.unwrap();
    let (frames, closed) = h2_until_closed_within(&mut s, l.unauthenticated_lifetime * 3).await;
    let took = t.elapsed();
    assert!(closed, "still open after {took:?}: {frames:?}");
    assert!(
        took >= l.unauthenticated_lifetime / 2,
        "closed after {took:?}"
    );
    assert!(
        !h2_goaways(&frames).is_empty(),
        "a GOAWAY first: {frames:?}"
    );
    eventually("counted", || {
        ended(&cluster, "unauthenticated_lifetime") == 1
    })
    .await;

    // The way a resolver pod joins: the CA, then the join.
    let token = bootstrap_token(&url, SECRET).await.unwrap();
    join(&token, &join_request(&token.secret)).await.unwrap();
}

/// REQ: CLU-001 — a connection without a member certificate gets two requests: after the second
/// reaches the handler the connection is sent GOAWAY, and at a third the connection is closed at
/// once, well before its lifetime, without that request reaching the handler or being answered.
/// A new connection is answered as before, and the connection counts as ended by its budget.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_connection_without_a_member_certificate_gets_two_requests() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let joiner = joiner(&cluster);
    let (mut s, _) = h2_raw_with(&url, &joiner).await;
    let body = serde_json::to_vec(&join_request("not-the-bootstrap-secret")).unwrap();
    let request = |stream: u32| {
        let mut req = h2_frame(
            H2_HEADERS,
            H2_END_HEADERS,
            stream,
            &post_headers("/cluster/v1/join"),
        );
        req.extend(h2_frame(H2_DATA, H2_END_STREAM, stream, &body));
        req
    };
    let mut seen = Vec::new();
    for stream in [1u32, 3] {
        s.write_all(&request(stream)).await.unwrap();
        // Its answer (or a reset) before the next one goes.
        while let Ok(Some(f)) = tokio::time::timeout(Duration::from_secs(5), h2_read(&mut s)).await
        {
            let done = f.stream == stream
                && (f.kind == H2_RST_STREAM
                    || (matches!(f.kind, H2_HEADERS | H2_DATA) && f.flags & H2_END_STREAM != 0));
            seen.push(f);
            if done {
                break;
            }
        }
    }
    s.write_all(&request(5)).await.unwrap();
    let (after, closed) = h2_until_closed_within(&mut s, l.unauthenticated_lifetime / 2).await;
    assert!(closed, "still open after the third request: {after:?}");
    assert!(
        !after.iter().any(|f| f.stream == 5 && f.kind == H2_HEADERS),
        "the third request isn't answered: {after:?}"
    );
    seen.extend(after);
    assert_eq!(
        cluster.join_refusals()[0],
        ("secret", 2),
        "two of the three requests reached the handler: {seen:?}"
    );
    assert!(
        !h2_goaways(&seen).is_empty(),
        "GOAWAY after the second: {seen:?}"
    );
    let (status, text) = post(&url, &joiner, "/cluster/v1/join", body).await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::FORBIDDEN,
            "the join token is unknown or expired"
        )
    );
    assert_eq!(cluster.join_refusals()[0], ("secret", 3));
    eventually("counted", || ended(&cluster, "request_budget") == 1).await;
}

/// REQ: CLU-001 (ADR-212) — rapid resets on a connection without a member certificate: of ten
/// requests opened and reset at once, at most two reach the handler, and the connection is closed
/// at the third, well before its lifetime (the reset bounds themselves are tested on a member's
/// connection, `clu_001_h2_resets_past_the_bound_close_the_connection`).
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_rapid_resets_without_a_member_certificate_reach_the_handler_at_most_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let (mut s, _) = h2_raw_with(&url, &joiner(&cluster)).await;
    let mut burst = Vec::new();
    for i in 0..10u32 {
        let id = 1 + 2 * i;
        burst.extend(h2_frame(
            H2_HEADERS,
            H2_END_HEADERS,
            id,
            &post_headers("/cluster/v1/join"),
        ));
        burst.extend(h2_frame(H2_RST_STREAM, 0, id, &8u32.to_be_bytes()));
    }
    s.write_all(&burst).await.unwrap();
    let (frames, closed) = h2_until_closed_within(&mut s, l.unauthenticated_lifetime / 2).await;
    assert!(closed, "still open: {frames:?}");
    let calls = join_handler_calls(&cluster);
    assert!(
        calls <= 2,
        "{calls} of the ten requests reached the handler"
    );
    eventually("counted", || ended(&cluster, "request_budget") == 1).await;
}

/// REQ: CLU-001 — a client without a member certificate that ignores GOAWAY (and the PINGs that
/// come with it) is closed at its lifetime anyway.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_client_that_ignores_goaway_is_closed_at_its_lifetime() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let (mut s, _) = h2_raw_with(&url, &joiner(&cluster)).await;
    let t = Instant::now();
    // One request (`GET /`, answered 404), then the client only reads.
    s.write_all(&h2_frame(
        H2_HEADERS,
        H2_WHOLE_REQUEST,
        1,
        &[0x82, 0x87, 0x84],
    ))
    .await
    .unwrap();
    let (frames, closed) = h2_until_closed_within(&mut s, l.unauthenticated_lifetime * 3).await;
    let took = t.elapsed();
    assert!(closed, "still open after {took:?}: {frames:?}");
    assert!(
        took >= l.unauthenticated_lifetime / 2,
        "closed after {took:?}"
    );
    assert!(
        frames.iter().any(|f| f.kind == H2_GOAWAY),
        "a GOAWAY first: {frames:?}"
    );
    eventually("counted", || {
        ended(&cluster, "unauthenticated_lifetime") == 1
    })
    .await;
}

/// REQ: CLU-001 (ADR-212) — what the listener announces in its SETTINGS and its first connection
/// `WINDOW_UPDATE`, per kind: without a member certificate 2 streams, 64 KiB stream and 128 KiB
/// connection windows, 16 KiB frames, 4 KiB header lists; a member the values it always had
/// (200 streams, 1 MiB windows, 16 KiB frames, 16 KiB header lists).
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_the_listener_announces_each_kinds_h2_limits() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, member, _stop) = primary(dir.path()).await;
    let kinds = [
        (
            "without a member certificate",
            joiner(&cluster),
            [2, 64 << 10, 16 << 10, 4 << 10],
            128 << 10,
        ),
        (
            "member",
            member,
            [200, 1 << 20, 16 << 10, 16 << 10],
            1 << 20,
        ),
    ];
    for (who, cfg, [streams, window, frame, headers], conn_window) in kinds {
        let (mut s, settings) = h2_raw_with(&url, &cfg).await;
        // MAX_CONCURRENT_STREAMS, INITIAL_WINDOW_SIZE, MAX_FRAME_SIZE, MAX_HEADER_LIST_SIZE.
        let got = [3, 4, 5, 6].map(|id| setting(&settings, id));
        assert_eq!(
            got,
            [Some(streams), Some(window), Some(frame), Some(headers)],
            "{who}"
        );
        let update = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let f = h2_read(&mut s).await.expect("the connection stays open");
                if f.kind == H2_WINDOW_UPDATE && f.stream == 0 {
                    return u32::from_be_bytes(f.payload[..4].try_into().unwrap()) & 0x7fff_ffff;
                }
            }
        })
        .await
        .expect("a connection WINDOW_UPDATE");
        assert_eq!(update, conn_window - 65_535, "{who}: the connection window");
    }
}

/// REQ: CLU-001 (ADR-155) — a removed node's certificate is still valid, but its connection is
/// one without a member certificate (it gets those HTTP/2 limits), and asking for a stream it is
/// told why it's refused.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_removed_node_gets_the_limits_without_a_member_certificate_and_its_403() {
    let (dir, ndir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (cluster, url, _member, _stop) = primary(dir.path()).await;
    let token = cluster
        .identity
        .create_token(600, Some(vec![url.clone()]))
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let mut req = join_request(&token.secret);
    req.ephemeral = false;
    req.csr_pem.clone_from(&key.csr_pem);
    let resp = join(&token, &req).await.unwrap();
    let node =
        Identity::save_joined(ndir.path(), &key.key_pem, &resp, "pi", false, vec![]).unwrap();
    cluster.identity.add_removed(&node.meta.node_id).unwrap();
    let cfg = client_config(&node).unwrap();
    let (_s, settings) = h2_raw_with(&url, &cfg).await;
    assert_eq!(setting(&settings, 3), Some(2), "{settings:?}");
    let (status, text) = post(&url, &cfg, "/cluster/v1/stream", Vec::new()).await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::FORBIDDEN,
            "this node was removed from the cluster"
        )
    );
}

/// REQ: CLU-001, CLU-009 — under the port's limits a node joins the way a resolver pod does (the
/// CA, then the join, each on a connection without a member certificate), and its member stream
/// outlives every limit of those connections: it stays connected past twice their lifetime,
/// RPCs go both ways on it, and the port ends no connection.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_joins_and_member_streams_work_under_the_port_limits() {
    let (dir, pdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (primary, url, _member, _stop) = primary(dir.path()).await;
    let l = limits();
    let token = bootstrap_token(&url, SECRET).await.unwrap();
    let key = pki::new_node_key().unwrap();
    let mut req = join_request(&token.secret);
    req.csr_pem.clone_from(&key.csr_pem);
    let resp = join(&token, &req).await.unwrap();
    let pod =
        Identity::save_joined(pdir.path(), &key.key_pem, &resp, "k8s", false, vec![]).unwrap();
    let pod = Cluster::new(pod, "0.1.0");
    let echo: RpcHandler = Arc::new(|_peer, _kind, body| {
        Box::pin(async move {
            let mut b = body;
            b.extend_from_slice(b"!");
            Ok(b)
        })
    });
    primary.set_rpc_handler(Arc::clone(&echo));
    pod.set_rpc_handler(echo);
    let (_pod_stop_tx, pod_stop) = watch::channel(false);
    tokio::spawn(dial(Arc::clone(&pod), pod_stop));
    let (pid, rid) = (
        primary.identity.meta.node_id.clone(),
        pod.identity.meta.node_id.clone(),
    );
    eventually("the pod's stream is up", || {
        primary.reachable_peers().contains(&rid)
    })
    .await;
    tokio::time::sleep(l.unauthenticated_lifetime * 2).await;
    assert!(
        primary
            .members()
            .iter()
            .any(|m| m.node_id == rid && m.connected),
        "the member stream stays up"
    );
    let t = Duration::from_secs(5);
    assert_eq!(
        primary.call(&rid, "echo", b"yo".to_vec(), t).await.unwrap(),
        b"yo!"
    );
    assert_eq!(
        pod.call(&pid, "echo", b"hi".to_vec(), t).await.unwrap(),
        b"hi!"
    );
    assert!(
        primary.port_ended().iter().all(|(_, n)| *n == 0),
        "{:?}",
        primary.port_ended()
    );
}

/// The HTTP/2 client preface and an empty SETTINGS frame.
fn h2_preface() -> Vec<u8> {
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    out.extend(h2_frame(H2_SETTINGS, 0, 0, &[]));
    out
}

/// One connection from `src` without a client certificate: TLS, the HTTP/2 preface, one whole
/// `GET /` (answered 404), and then it waits, reading until the listener closes it. Whether it got
/// that far.
async fn one_request_then_wait(src: IpAddr, to: SocketAddr, cfg: Arc<ClientConfig>) -> bool {
    let sock = TcpSocket::new_v4().and_then(|s| s.bind(SocketAddr::new(src, 0)).map(|()| s));
    let Ok(sock) = sock else {
        return false;
    };
    let Ok(s) = sock.connect(to).await else {
        return false;
    };
    let name = ServerName::try_from(CLUSTER_NAME).unwrap();
    let tls = tokio_rustls::TlsConnector::from(cfg).connect(name, s);
    let Ok(Ok(mut tls)) = tokio::time::timeout(Duration::from_secs(5), tls).await else {
        return false;
    };
    let mut out = h2_preface();
    out.extend(h2_frame(
        H2_HEADERS,
        H2_WHOLE_REQUEST,
        1,
        &[0x82, 0x87, 0x84],
    ));
    if tls.write_all(&out).await.is_err() {
        return false;
    }
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok(n) = tls.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    });
    true
}

/// A node asking for the CA from 127.0.0.1: TLS without a client certificate and the preface at
/// once, then its `POST /cluster/v1/ca` `gap` later (on a link with a round trip of `gap`, a
/// client's small writes after its TLS handshake can wait that long). Whether it was answered.
async fn ca_request_after(url: &str, cfg: &Arc<ClientConfig>, gap: Duration) -> bool {
    let Ok(mut tls) = tls_connect(url, Arc::clone(cfg)).await else {
        return false;
    };
    if tls.write_all(&h2_preface()).await.is_err() {
        return false;
    }
    tokio::time::sleep(gap).await;
    let mut req = h2_frame(
        H2_HEADERS,
        H2_END_HEADERS,
        1,
        &post_headers("/cluster/v1/ca"),
    );
    req.extend(h2_frame(
        H2_DATA,
        H2_END_STREAM,
        1,
        b"00112233445566778899aabbccddeeff",
    ));
    if tls.write_all(&req).await.is_err() {
        return false;
    }
    let answered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match h2_read(&mut tls).await {
                Some(f) if f.kind == H2_HEADERS && f.stream == 1 => return true,
                Some(_) => {}
                None => return false,
            }
        }
    });
    answered.await.unwrap_or(false)
}

/// REQ: CLU-001, CLU-004 — with the production limits, connections from five other addresses
/// (one every 50 ms, each making one request and then waiting) keep the unauthenticated places
/// full; a node asking for the CA from its own address is answered every time, whether its
/// request comes at once or 100 ms or 300 ms after its TLS handshake. A connection that has made a
/// request ranks no higher than one whose request hasn't come yet, so the places that end are
/// those of the addresses holding the most, the oldest first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clu_001_a_request_a_round_trip_after_tls_is_answered_while_the_places_are_full() {
    let dir = tempfile::tempdir().unwrap();
    let (cluster, url, _member, _stop) = primary_with(dir.path(), Limits::default()).await;
    let cfg = joiner(&cluster);
    let addr: SocketAddr = url.trim_start_matches("https://").parse().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let others = {
        let (stop, cfg) = (Arc::clone(&stop), Arc::clone(&cfg));
        tokio::spawn(async move {
            let mut n = 0u8;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let src = IpAddr::from([127, 0, 0, 2 + n % 5]);
                one_request_then_wait(src, addr, Arc::clone(&cfg)).await;
                n = n.wrapping_add(1);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    // 64 places, about 20 new connections a second that each live 10 s: full after about 3 s.
    eventually("the places are full", || {
        ended(&cluster, "unauthenticated_limit") > 0
    })
    .await;
    let mut missed = Vec::new();
    for gap_ms in [0u64, 100, 300] {
        for i in 0..10 {
            if !ca_request_after(&url, &cfg, Duration::from_millis(gap_ms)).await {
                missed.push((gap_ms, i));
            }
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    others.await.unwrap();
    assert!(
        missed.is_empty(),
        "CA requests not answered (gap ms, attempt): {missed:?}; ended {:?}",
        cluster.port_ended()
    );
}

/// A connection from `src` whose TLS handshake is under way: it sent `hello` (a TLS
/// `ClientHello`, the same bytes every time) and the listener answered, so the listener has read
/// it. Then it waits.
async fn handshake_under_way(src: IpAddr, to: SocketAddr, hello: &[u8]) -> TcpStream {
    let sock = TcpSocket::new_v4().unwrap();
    sock.bind(SocketAddr::new(src, 0)).unwrap();
    let mut s = sock.connect(to).await.unwrap();
    s.write_all(hello).await.unwrap();
    let mut first = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut first))
        .await
        .expect("the listener answers the ClientHello")
        .unwrap();
    s
}

/// One `GET` of a blob the primary doesn't have, with `cfg`'s certificate, on a connection of its
/// own: `404` for a member (`401` without a member certificate).
async fn member_get(url: &str, cfg: &Arc<ClientConfig>) -> Result<StatusCode, String> {
    let tls = tls_connect(url, Arc::clone(cfg)).await?;
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let path = format!("https://{CLUSTER_NAME}/cluster/v1/blob/{}", "0".repeat(64));
    let r = send
        .send_request(Request::get(path).body(Full::new(Bytes::new())).unwrap())
        .await
        .map_err(|e| e.to_string())?;
    Ok(r.status())
}

/// REQ: CLU-001, CLU-004 — in the TLS pool too, a place of the address group holding the most
/// places ends first, then the oldest, however far its handshake has come. With 32 TLS places
/// full of handshakes under way from four other addresses, a connection from 127.0.0.1 that hasn't
/// sent its `ClientHello` stays open while 40 more such handshakes arrive; and while they keep
/// arriving, a node joins the way a resolver pod does (the CA, then the join) and a member
/// reconnects, each within 3 attempts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clu_001_a_connection_before_its_client_hello_outlives_handshakes_of_heavier_addresses() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        tls_places: 32,
        tls_places_per_address: 16,
        ..Limits::default()
    };
    let (cluster, url, member, _stop) = primary_with(dir.path(), limits).await;
    let addr: SocketAddr = url.trim_start_matches("https://").parse().unwrap();
    let hello = Arc::new(super::churn_tests::client_hello());
    let from = |n: u8| IpAddr::from([127, 0, 0, 2 + n % 4]);
    let mut held = Vec::new();
    for n in 0..32 {
        held.push(handshake_under_way(from(n), addr, &hello).await);
    }
    let mut early = TcpStream::connect(addr).await.unwrap();
    for n in 0..40 {
        held.push(handshake_under_way(from(n), addr, &hello).await);
    }
    let mut buf = [0u8; 16];
    assert!(
        tokio::time::timeout(Duration::from_millis(300), early.read(&mut buf))
            .await
            .is_err(),
        "the connection without its ClientHello yet was closed; ended {:?}",
        cluster.port_ended()
    );
    assert!(
        ended(&cluster, "unauthenticated_limit") >= 40,
        "the pool was full"
    );

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let more = {
        let (stop, hello) = (Arc::clone(&stop), Arc::clone(&hello));
        tokio::spawn(async move {
            let mut n = 0u8;
            let mut keep = std::collections::VecDeque::new();
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                keep.push_back(handshake_under_way(from(n), addr, &hello).await);
                if keep.len() > 64 {
                    keep.pop_front();
                }
                n = n.wrapping_add(1);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    let mut joined = None;
    for attempt in 1..=3 {
        let tried = async {
            let t = bootstrap_token(&url, SECRET).await?;
            join(&t, &join_request(&t.secret)).await
        };
        if tokio::time::timeout(Duration::from_secs(10), tried)
            .await
            .is_ok_and(|r| r.is_ok())
        {
            joined = Some(attempt);
            break;
        }
    }
    let mut reconnected = None;
    for attempt in 1..=3 {
        let tried = tokio::time::timeout(Duration::from_secs(10), member_get(&url, &member));
        if matches!(tried.await, Ok(Ok(StatusCode::NOT_FOUND))) {
            reconnected = Some(attempt);
            break;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    more.await.unwrap();
    assert!(
        joined.is_some(),
        "the join didn't get through in 3 attempts"
    );
    assert!(
        reconnected.is_some(),
        "the member didn't get through in 3 attempts"
    );
    drop(held);
}
