//! REQ: CLU-009 — the join route of the cluster listener: a join is checked before it counts
//! toward the joins accepted per minute, and the CA bootstrap reads the CA alone.

use std::time::Duration;

use tokio::sync::watch;

use super::*;
use crate::node::{Identity, JoinRequest};
use crate::pki;

/// The bootstrap secret the test primaries accept.
const SECRET: &str = "s3cret-shared-by-helm-for-the-join-tests";

/// A primary serving its cluster port on a free loopback port, with [`SECRET`] as its bootstrap
/// secret: the cluster, its URL, and the sender that stops the listener (kept by the caller).
async fn primary_on_loopback(dir: &std::path::Path) -> (Arc<Cluster>, String, watch::Sender<bool>) {
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let url = format!("https://{addr}");
    let id = Identity::init(dir, "home", vec![url.clone()], "k8s").unwrap();
    let cluster = Cluster::new(id, "0.1.0");
    cluster.set_bootstrap_secret(SECRET.into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&cluster), addr, stop));
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return (cluster, url, stop_tx);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the cluster listener never came up");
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

/// POSTs `body` to `path` on the cluster listener at `url`, on a connection of its own with the
/// join-time TLS (no client certificate), as a joining node does: the status and the answer's text.
async fn post(url: &str, path: &str, body: Vec<u8>) -> (StatusCode, String) {
    let p = provider();
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&p))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer(p)))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tls_connect(url, Arc::new(cfg)).await.unwrap();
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

async fn post_join(url: &str, req: &JoinRequest) -> (StatusCode, String) {
    post(url, "/cluster/v1/join", serde_json::to_vec(req).unwrap()).await
}

/// REQ: CLU-009 (T10.7) — a join is checked before it counts toward the joins accepted per
/// minute: 40 joins with a wrong secret within a minute are each refused for the secret (403),
/// none for the limit (429), and a join with the right secret right after them is accepted. The
/// limit itself is unchanged: with the minute's other 29 joins taken, the right secret gets the
/// same 429 as before, and a wrong secret is still refused for the secret.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_refused_joins_do_not_use_up_the_join_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    let wrong = join_request("not-the-bootstrap-secret");
    let mut answers = Vec::new();
    for _ in 0..40 {
        answers.push(post_join(&url, &wrong).await);
    }
    let count = |s: StatusCode| answers.iter().filter(|(got, _)| *got == s).count();
    assert_eq!(
        (
            count(StatusCode::FORBIDDEN),
            count(StatusCode::TOO_MANY_REQUESTS)
        ),
        (40, 0),
        "40 joins with a wrong secret: (403s, 429s); the first 429: {:?}",
        answers
            .iter()
            .find(|(s, _)| *s == StatusCode::TOO_MANY_REQUESTS)
    );
    assert!(
        answers
            .iter()
            .all(|(_, text)| text == "the join token is unknown or expired"),
        "{answers:?}"
    );

    // The right secret right after them, the way a resolver pod joins: accepted.
    let token = bootstrap_token(&url, SECRET).await.unwrap();
    let joined = join(&token, &join_request(SECRET)).await.unwrap();
    assert!(
        primary
            .identity
            .registry()
            .iter()
            .any(|n| n.node_id == joined.node_id && n.ephemeral)
    );

    // That join took one of the minute's places, and only it did: 29 more fit.
    let now = now_ms();
    for i in 1..MAX_JOINS_PER_MINUTE {
        assert!(primary.admit_join(now), "place {i} of the minute");
    }
    let (status, text) = post_join(&url, &join_request(SECRET)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert_eq!(text, "too many nodes are joining; try again in a minute");
    let (status, text) = post_join(&url, &wrong).await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::FORBIDDEN,
            "the join token is unknown or expired"
        )
    );
}

/// REQ: CLU-001, CLU-009 (T10.7) — the limit on accepted joins, on an injected clock: 30 joins are
/// accepted within a minute and the 31st is refused; each accepted join's place is free again a
/// minute after it, one at a time; a refused join takes no place.
#[test]
fn clu_009_the_join_limit_still_bounds_accepted_joins() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:8443".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let t0 = 1_000_000;
    for i in 0..30u64 {
        assert!(c.admit_join(t0 + i * 100), "join {i}");
    }
    assert!(!c.admit_join(t0 + 3_000), "the 31st within the minute");
    assert!(
        !c.admit_join(t0 + 59_999),
        "the first is not a minute old yet"
    );
    assert!(
        c.admit_join(t0 + 60_000),
        "the first one's place, a minute on"
    );
    assert!(!c.admit_join(t0 + 60_000), "only that one");
    assert!(
        c.admit_join(t0 + 60_100),
        "the second one's place, 100 ms later"
    );
    // The refusals took no place: a minute after the last accepted join, all 30 are free.
    let later = t0 + 60_100 + 60_000;
    for i in 0..30u64 {
        assert!(c.admit_join(later + i), "join {i} of the next minute");
    }
    assert!(!c.admit_join(later + 30), "and the 31st is refused again");
}

/// REQ: CLU-009 — the secret is checked before the cluster CA's key is read. On a node whose CA
/// key can't be read, a join with a wrong secret is refused for its secret: the part that issues
/// the certificate, which reads the key, isn't reached. Only a join with a valid secret (a join
/// token or the bootstrap secret) gets as far as the key. The same through the listener.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_a_join_with_a_wrong_secret_is_refused_without_reading_the_ca_key() {
    // The identity alone: no `ca.key` at all.
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:8443".into()],
        "k8s",
    )
    .unwrap();
    let token = id.create_token(600, None).unwrap();
    std::fs::remove_file(id.dir.join("ca.key")).unwrap();
    let mut req = join_request("tt_wrong");
    for bootstrap in [None, Some(SECRET)] {
        let e = id.accept_join(&req, bootstrap).unwrap_err();
        assert_eq!(e, "the join token is unknown or expired", "{bootstrap:?}");
    }
    for (secret, bootstrap) in [(token.secret.as_str(), None), (SECRET, Some(SECRET))] {
        req.secret = secret.into();
        let e = id.accept_join(&req, bootstrap).unwrap_err();
        assert!(e.contains("doesn't hold the cluster CA"), "{e}");
    }

    // Through the listener: `ca.key` is there (the node holds the CA), but it can't be read.
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    let key = primary.identity.dir.join("ca.key");
    std::fs::remove_file(&key).unwrap();
    std::fs::create_dir(&key).unwrap();
    assert!(primary.identity.holds_ca());
    let (status, text) = post_join(&url, &join_request("tt_wrong")).await;
    assert_eq!(
        (status, text.as_str()),
        (
            StatusCode::FORBIDDEN,
            "the join token is unknown or expired"
        )
    );
    let (status, text) = post_join(&url, &join_request(SECRET)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("doesn't hold the cluster CA"), "{text}");
}

/// REQ: CLU-009 — the CA bootstrap (`POST /cluster/v1/ca`) reads the CA alone (`ca.crt`), not the
/// node's whole identity: with the node's key file gone it still answers, with the CA bundle as
/// `ca.crt` holds it now (here a bundle whose signing CA changed, as in a CA rotation).
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_ca_endpoint_does_not_need_the_node_key() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    let next = pki::new_ca("home").unwrap();
    let bundle = [
        pki::certs_of(&next.cert_pem),
        pki::certs_of(&primary.identity.ca_pem),
    ]
    .concat()
    .concat();
    std::fs::write(primary.identity.dir.join("ca.crt"), &bundle).unwrap();
    std::fs::remove_file(primary.identity.dir.join("node.key")).unwrap();
    let token = bootstrap_token(&url, SECRET).await.unwrap();
    assert_eq!(
        token.ca_fp,
        pki::hex(&pki::fingerprint(&next.cert_pem).unwrap()),
        "the CA as ca.crt holds it now"
    );
}

/// REQ: CLU-009, OBS-005 — refused joins are counted by reason, and each reason's log line is
/// written for the first refusal, then at most once a minute with the number refused since the
/// last line (on an injected clock). One reason's line never takes another's minute, and of
/// refusals at the same instant on many threads, exactly one writes the line, and none is lost
/// from the counts.
#[test]
fn clu_009_refused_joins_are_counted_and_logged_once_a_minute() {
    let r = JoinRefusals::default();
    assert_eq!(r.counts(), [("secret", 0), ("limit", 0), ("request", 0)]);
    assert_eq!(
        r.record(JoinRefusal::Secret, 0),
        Some(1),
        "the first line at once"
    );
    for t in 1..=40 {
        assert_eq!(r.record(JoinRefusal::Secret, t * 1_000), None, "{t} s");
    }
    assert_eq!(
        r.record(JoinRefusal::Limit, 41_000),
        Some(1),
        "another reason's first line, at once"
    );
    assert_eq!(
        r.record(JoinRefusal::Secret, 59_999),
        None,
        "not a minute yet"
    );
    assert_eq!(
        r.record(JoinRefusal::Secret, 60_000),
        Some(42),
        "a minute after the first line: the 42 refused since"
    );
    assert_eq!(r.record(JoinRefusal::Request, 60_000), Some(1));
    assert_eq!(r.record(JoinRefusal::Secret, 60_001), None);
    assert_eq!(r.record(JoinRefusal::Secret, 120_000), Some(2));
    assert_eq!(r.counts(), [("secret", 45), ("limit", 1), ("request", 1)]);

    let r = JoinRefusals::default();
    let lines: Vec<u64> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..8)
            .map(|_| s.spawn(|| r.record(JoinRefusal::Secret, 5)))
            .collect();
        handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect()
    });
    assert_eq!(lines.len(), 1, "one line: {lines:?}");
    let left = r.unlogged[JoinRefusal::Secret.index()].load(Ordering::Relaxed);
    assert_eq!(
        lines[0] + left,
        8,
        "every refusal is in a line or the next one"
    );
    assert_eq!(r.counts()[0], ("secret", 8));
}

/// REQ: CLU-009, OBS-005 — the cluster listener counts each join it refuses by reason: a wrong
/// secret as `secret`, an unreadable or too large request as `request`, an accepted secret past
/// the minute's accepted joins as `limit`. None of the refusals took one of the minute's places.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_the_listener_counts_refused_joins_by_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    for _ in 0..3 {
        let (status, _) = post_join(&url, &join_request("tt_wrong")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let (status, _) = post(&url, "/cluster/v1/join", b"{not json".to_vec()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(&url, "/cluster/v1/join", vec![b' '; 65 * 1024]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        primary.join_refusals(),
        [("secret", 3), ("limit", 0), ("request", 2)]
    );
    let now = now_ms();
    for i in 0..MAX_JOINS_PER_MINUTE {
        assert!(primary.admit_join(now), "place {i}: the refusals took none");
    }
    let (status, _) = post_join(&url, &join_request(SECRET)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        primary.join_refusals(),
        [("secret", 3), ("limit", 1), ("request", 2)]
    );
}

/// REQ: CLU-009, OBS-005 — the line a refused join writes: the first refusal of each reason writes
/// one at once, with its count and the counter it's in; a second one within the minute writes
/// none; a request's line says why it was refused.
#[test]
fn clu_009_a_refused_join_writes_its_reasons_line() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:8443".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let secret = c.join_refused(JoinRefusal::Secret, "").unwrap();
    assert!(
        secret.starts_with("cluster: refused 1 join(s) whose secret is no join token still valid")
            && secret.contains("wayline_cluster_join_refused_total"),
        "{secret}"
    );
    assert_eq!(
        c.join_refused(JoinRefusal::Secret, ""),
        None,
        "not again within the minute"
    );
    let limit = c.join_refused(JoinRefusal::Limit, "").unwrap();
    assert!(
        limit.contains("because 30 joins were accepted in the last minute"),
        "{limit}"
    );
    let request = c
        .join_refused(JoinRefusal::Request, "bad join request")
        .unwrap();
    assert!(
        request.contains("the latest: bad join request"),
        "{request}"
    );
    assert_eq!(
        c.join_refusals(),
        [("secret", 2), ("limit", 1), ("request", 1)]
    );
}

/// Runs `each` for every item of `items` on threads of their own, all started at the same
/// moment; their results, in order.
fn all_at_once<I: Sync, T: Send>(items: &[I], each: impl Fn(&I) -> T + Sync) -> Vec<T> {
    let start = std::sync::Barrier::new(items.len());
    let (start, each) = (&start, &each);
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .iter()
            .map(|item| {
                s.spawn(move || {
                    start.wait();
                    each(item)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

/// REQ: CLU-009 — joins accepted at the same time all stay in the member registry: four times,
/// 16 joins accepted at once (resolver pods, with the bootstrap secret) leave all 64 in it. Then
/// 16 of them leave at the same time as 16 new ones join: the 16 are gone, and every other
/// member is still there.
#[test]
fn clu_009_joins_accepted_at_the_same_time_all_stay_in_the_registry() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:8443".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let join_16 = || {
        let reqs: Vec<JoinRequest> = (0..16).map(|_| join_request(SECRET)).collect();
        all_at_once(&reqs, |req| {
            c.identity.accept_join(req, Some(SECRET)).unwrap().node_id
        })
    };
    let missing = |ids: &[String]| -> Vec<String> {
        let registry: Vec<String> = c
            .identity
            .registry()
            .into_iter()
            .map(|n| n.node_id)
            .collect();
        ids.iter()
            .filter(|n| !registry.contains(n))
            .cloned()
            .collect()
    };
    let mut joined = Vec::new();
    for _ in 0..4 {
        joined.extend(join_16());
    }
    let lost = missing(&joined);
    assert!(
        lost.is_empty(),
        "{} of the {} joins accepted at the same time are missing from the registry",
        lost.len(),
        joined.len()
    );

    // 16 leave while 16 others join, all at once.
    let leaving: Vec<String> = joined.drain(..16).collect();
    let reqs: Vec<JoinRequest> = (0..16).map(|_| join_request(SECRET)).collect();
    let work: Vec<(Option<&String>, Option<&JoinRequest>)> = leaving
        .iter()
        .map(|l| (Some(l), None))
        .chain(reqs.iter().map(|r| (None, Some(r))))
        .collect();
    let new: Vec<String> = all_at_once(&work, |(leave, join)| match (leave, join) {
        (Some(l), _) => {
            c.remove_ephemeral(l).unwrap();
            None
        }
        (None, Some(r)) => Some(c.identity.accept_join(r, Some(SECRET)).unwrap().node_id),
        (None, None) => None,
    })
    .into_iter()
    .flatten()
    .collect();
    joined.extend(new);
    let registry: Vec<String> = c
        .identity
        .registry()
        .into_iter()
        .map(|n| n.node_id)
        .collect();
    let stayed: Vec<&String> = leaving.iter().filter(|l| registry.contains(l)).collect();
    let lost = missing(&joined);
    assert!(
        stayed.is_empty() && lost.is_empty(),
        "{} members that left are still listed; {} of the {} others are missing",
        stayed.len(),
        lost.len(),
        joined.len()
    );
}

/// REQ: CLU-001, CLU-009 (ADR-155) — removals made at the same time all stay on the list of
/// removed nodes: 16 nodes removed at once are all on it and none is in the registry. Then 16
/// more are removed while 16 others join, all at once: all 32 are on the list, none of them is
/// in the registry, and the 16 that joined are.
#[test]
fn clu_009_removals_made_at_the_same_time_all_stay_on_the_list_of_removed_nodes() {
    enum Work<'a> {
        Remove(&'a str),
        Join(&'a JoinRequest),
    }
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:8443".into()],
        "k8s",
    )
    .unwrap();
    let c = Cluster::new(id, "0.1.0");
    let members: Vec<String> = (0..32)
        .map(|_| {
            c.identity
                .accept_join(&join_request(SECRET), Some(SECRET))
                .unwrap()
                .node_id
        })
        .collect();
    let remove = |node: &str| {
        c.remove_member(node, false, false, "test")
            .map(|r| r.removed)
    };
    let check = |gone: &[String], joined: &[String]| {
        let removed = c.identity.removed();
        let registry: Vec<String> = c
            .identity
            .registry()
            .into_iter()
            .map(|n| n.node_id)
            .collect();
        let off_list = gone.iter().filter(|n| !removed.contains(n)).count();
        let listed = gone.iter().filter(|n| registry.contains(n)).count();
        let lost = joined.iter().filter(|n| !registry.contains(n)).count();
        assert!(
            off_list == 0 && listed == 0 && lost == 0,
            "{off_list} of the {} nodes removed at the same time are missing from the list of \
             removed nodes; {listed} are still in the registry; {lost} of the {} joins are missing",
            gone.len(),
            joined.len()
        );
    };

    let first = all_at_once(&members[..16], |n| remove(n));
    assert!(first.iter().all(|r| matches!(r, Ok(true))), "{first:?}");
    check(&members[..16], &[]);

    let reqs: Vec<JoinRequest> = (0..16).map(|_| join_request(SECRET)).collect();
    let work: Vec<Work<'_>> = members[16..]
        .iter()
        .map(|n| Work::Remove(n))
        .chain(reqs.iter().map(Work::Join))
        .collect();
    let joined: Vec<String> = all_at_once(&work, |w| match w {
        Work::Remove(n) => {
            assert_eq!(remove(n), Ok(true));
            None
        }
        Work::Join(r) => Some(c.identity.accept_join(r, Some(SECRET)).unwrap().node_id),
    })
    .into_iter()
    .flatten()
    .collect();
    check(&members, &joined);
}

/// REQ: CLU-001, CLU-009 (T5.4c) — a join accepted after a CA rotation's switch is signed by the CA
/// now in use: its certificate verifies against the bundle in the answer and against the new CA,
/// and the answer's bundle is `ca.crt` as it is now.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_a_join_after_a_ca_switch_is_signed_by_the_ca_now_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    crate::rotation::start(&primary.identity, "next").unwrap();
    let step = crate::rotation::step(&primary).unwrap_or_default();
    assert!(step.contains("now signs"), "{step}");
    let now = primary.identity.ca_pem_now();
    let cas = pki::certs_of(&now);
    assert_eq!(cas.len(), 2, "the new CA and the old one");

    let (status, body) = post_join(&url, &join_request(SECRET)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let joined: crate::node::JoinResponse = serde_json::from_str(&body).unwrap();
    assert_eq!(
        pki::certs_of(&joined.ca_pem),
        cas,
        "the answer's bundle is ca.crt now"
    );
    assert_eq!(
        pki::verify_issued(&joined.cert_pem, &cas[0]).map_err(|e| e.to_string()),
        Ok(()),
        "signed by the new CA"
    );
    assert_eq!(
        pki::verify_issued(&joined.cert_pem, &joined.ca_pem).map_err(|e| e.to_string()),
        Ok(())
    );
}

/// REQ: CLU-001 (ADR-228) — a join over the cluster port names the node that answered: the joining
/// side's `issuer` is the node ID in the certificate the cluster port presented (the one the token's
/// CA fingerprint pinned), not the new node's own, and the identity stored from the answer keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_a_join_over_the_cluster_port_names_the_node_that_answered() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, url, _stop) = primary_on_loopback(dir.path()).await;
    let token = primary
        .identity
        .create_token_for(
            600,
            Some(vec![url.clone()]),
            crate::node::TokenGrants {
                eligible: true,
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
        eligible: true,
        version: "0.1.0".into(),
    };
    let resp = join(&token, &req).await.unwrap();
    let answering = primary.identity.meta.node_id.clone();
    assert_eq!(resp.issuer, answering);
    assert_ne!(resp.node_id, answering, "the new node's own ID is another");
    let rdir = tempfile::tempdir().unwrap();
    let joiner =
        Identity::save_joined(rdir.path(), &key.key_pem, &resp, "pi", true, vec![]).unwrap();
    assert_eq!(joiner.meta.joined_via.as_deref(), Some(answering.as_str()));
}

/// REQ: CLU-001, CLU-005 (ADR-228) — a node's ID in its certificate is the one the cluster's CA
/// chose, whatever the node asked for: a join request whose advertised URL spells another node's
/// name (`<id>.node.wayline.invalid`) gets a certificate that still names the new node first, so
/// the node ID read from it (`peer_node_id`, which takes the first such name) is its own. The same
/// for the first node of a cluster, whose advertised URL is its own choice.
#[test]
fn clu_001_a_join_request_cannot_choose_the_node_id_in_its_certificate() {
    let spelled = "0123456789abcdef.node.wayline.invalid";
    let dns_names = |cert_pem: &str| -> Vec<String> {
        let der = pki::der_of(cert_pem).unwrap();
        let (_, c) = x509_parser::parse_x509_certificate(&der).unwrap();
        let san = c.subject_alternative_name().unwrap().unwrap();
        san.value
            .general_names
            .iter()
            .filter_map(|n| match n {
                x509_parser::extensions::GeneralName::DNSName(d) => Some((*d).to_owned()),
                _ => None,
            })
            .collect()
    };
    let node_id_of = |cert_pem: &str| {
        let der = pki::der_of(cert_pem).unwrap();
        peer_node_id(&CertificateDer::from(der))
    };

    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let mut req = join_request(SECRET);
    req.advertise = vec![format!("https://{spelled}:8443")];
    let resp = id.accept_join(&req, Some(SECRET)).unwrap();
    assert!(
        dns_names(&resp.cert_pem).contains(&spelled.to_owned()),
        "the request's host is in the certificate (the test is about the order): {:?}",
        dns_names(&resp.cert_pem)
    );
    assert_ne!(resp.node_id, "0123456789abcdef");
    assert_eq!(
        node_id_of(&resp.cert_pem).as_deref(),
        Some(resp.node_id.as_str())
    );

    let other = tempfile::tempdir().unwrap();
    let first = Identity::init(
        other.path(),
        "home",
        vec![format!("https://{spelled}:8443")],
        "k8s",
    )
    .unwrap();
    assert!(dns_names(&first.cert_pem).contains(&spelled.to_owned()));
    assert_eq!(
        node_id_of(&first.cert_pem).as_deref(),
        Some(first.meta.node_id.as_str())
    );
}

/// REQ: CLU-001 (ADR-228) — what the joining side puts in `issuer` is the certificate's node ID and
/// nothing the answer says: an `issuer` in an answer is not read at all (the field is skipped in both
/// directions), the joining side sets it from the certificate, and a certificate that names no node
/// leaves it empty.
#[test]
fn clu_001_the_issuer_comes_from_the_certificate_and_not_from_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let resp = id.accept_join(&join_request(SECRET), Some(SECRET)).unwrap();
    let mut wire: serde_json::Value = serde_json::to_value(&resp).unwrap();
    wire["issuer"] = "someone-elses-id".into();
    // The bytes a hostile answer would send, parsed as `join_one` parses them.
    let bytes = serde_json::to_vec(&wire).unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("someone-elses-id"));
    let answer: crate::node::JoinResponse = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.issuer, "", "an issuer in an answer is not read");
    assert_eq!(answer.node_id, resp.node_id, "the rest of the answer is");
    assert_eq!(
        with_issuer(answer.clone(), Some("0123456789abcdef".into())).issuer,
        "0123456789abcdef"
    );
    assert_eq!(with_issuer(answer, None).issuer, "");
}
