//! REQ: UPS-006, DNS-012, DNS-007, DNS-013 (ADR-265) — what a client is told when a name's
//! authoritative servers answer lame to a `recursive://` member. A lame name is a failed lookup,
//! as it always was: with an expired answer in the cache the client is served that, stale (EDE 3);
//! with nothing cached the client gets SERVFAIL with Extended DNS Error 22 (No Reachable
//! Authority), and the SERVFAIL is not cached. The member's health accounting (a lame name counts
//! like a forwarder's SERVFAIL) is checked in `wayline-upstream`'s tests; these are the
//! pipeline's side, which the accounting must not change. Through the pipeline, against a root
//! (127.0.0.2) that refers `example` to a server (127.0.0.3) that answers SERVFAIL to everything.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wayline_cache::{Cache, CachePolicy};
use wayline_net::{QueryHandler, RequestMeta, Response, Transport};
use wayline_policy::ClientTable;
use wayline_proto::{
    EdnsOut, HEADER_LEN, NameBuf, ResponseBuilder, build_query, parse_query, rcode, rtype,
    summarize,
};
use wayline_telemetry::Status;
use wayline_telemetry::event::Record;
use wayline_upstream::{
    Endpoint, Group, Question, Router, Strategy, TlsOptions, Upstream, UpstreamOptions,
};
use tokio::net::UdpSocket;

use super::{Handler, Pipeline, Policy, Settings};

/// How long a test waits for something that should happen well within it.
const PATIENCE: Duration = Duration::from_secs(10);

/// EDE (option 15), two bytes long: info code 3 (Stale Answer), no text.
const EDE_STALE: [u8; 6] = [0, 15, 0, 2, 0, 3];

fn contains(msg: &[u8], needle: &[u8]) -> bool {
    msg.windows(needle.len()).any(|w| w == needle)
}

fn wire(name: &str) -> Vec<u8> {
    NameBuf::from_presentation(name).unwrap().as_wire().to_vec()
}

/// The root's referral of `example` to `ns.example` at 127.0.0.3, as a response to `query`.
fn referral(query: &[u8]) -> Option<Vec<u8>> {
    let mut name = NameBuf::default();
    let end = wayline_proto::read_name_uncompressed(query, HEADER_LEN, &mut name).ok()?;
    let mut out = query.get(..2)?.to_vec();
    out.extend(0x8000u16.to_be_bytes()); // QR, NOERROR, not authoritative
    out.extend([0, 1, 0, 0, 0, 1, 0, 1]); // one question, no answer, one NS, one glue
    out.extend(query.get(HEADER_LEN..end + 4)?);
    let mut rr = |name: &str, t: u16, rdata: &[u8]| {
        out.extend(wire(name));
        out.extend(t.to_be_bytes());
        out.extend(1u16.to_be_bytes());
        out.extend(3600u32.to_be_bytes());
        out.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
        out.extend(rdata);
    };
    rr("example", rtype::NS, &wire("ns.example"));
    rr("ns.example", rtype::A, &[127, 0, 0, 3]);
    Some(out)
}

/// A server on 127.0.0.`ip`:`port` that answers every question with `reply` and counts them.
async fn server(
    ip: u8,
    port: u16,
    reply: impl Fn(&[u8]) -> Option<Vec<u8>> + Send + 'static,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, ip)),
        port,
    ))
    .await
    .unwrap();
    let addr = sock.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            seen.fetch_add(1, Ordering::Relaxed);
            if let Some(r) = reply(&buf[..n]) {
                let _ = sock.send_to(&r, from).await;
            }
        }
    });
    (addr, hits)
}

/// The tree, and a pipeline over one `recursive://` member in the default group (the default
/// stale wait, the default cache). With the number of questions the lame server got.
async fn pipeline() -> (Arc<Pipeline>, Arc<AtomicUsize>) {
    let (root, _) = server(2, 0, referral).await;
    let port = root.port();
    let (_, lame_hits) = server(3, port, |q| {
        let q = parse_query(q).ok()?;
        let mut out = [0u8; 512];
        let len = ResponseBuilder::new(&q, &mut out, rcode::SERVFAIL)
            .ok()?
            .finish(None)
            .ok()?;
        Some(out[..len].to_vec())
    })
    .await;
    let mut opts = UpstreamOptions::default();
    opts.recursive.roots = vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))];
    opts.recursive.port = port;
    opts.recursive.prime = false;
    // At least 250 ms: the recursor clamps a server's timeout between that and this.
    opts.recursive.server_timeout = Duration::from_millis(300);
    let member = Arc::new(
        Upstream::build(
            1,
            "rec",
            Endpoint::parse("recursive://").unwrap(),
            &opts,
            &TlsOptions::default(),
        )
        .unwrap(),
    );
    let router = Router::from_groups(vec![Arc::new(Group::new(
        "default",
        vec![member],
        Strategy::Failover,
    ))]);
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str(
            "t.toml",
            "[[upstream]]\nname = \"u\"\nurl = \"udp://127.0.0.1:9\"\n\
             [[upstream_group]]\nname = \"default\"\nmembers = [\"u\"]\n",
        )
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let p = Pipeline::new(
        Settings::default(),
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(router),
        Policy {
            clients: Arc::new(ClientTable::from_config(&cfg)),
            ..Policy::open()
        },
    );
    (p, lame_hits)
}

fn meta() -> RequestMeta {
    RequestMeta {
        peer: "10.0.0.9:1000".parse().unwrap(),
        local: None,
        transport: Transport::Udp,
        client_id: None,
    }
}

/// An A query for `name` with EDNS (no DO).
fn query(name: &str) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let len = build_query(&mut buf, 7, &n, rtype::A, 1, true, Some(EdnsOut::new(1232))).unwrap();
    buf[..len].to_vec()
}

/// What the pipeline answers for `req`, and whether it came at once (a cache answer) rather than
/// after a wait upstream.
async fn ask(p: &Arc<Pipeline>, req: &[u8]) -> (Vec<u8>, bool) {
    let mut out = [0u8; 4096];
    match Handler(Arc::clone(p)).handle(req, &meta(), &mut out) {
        Response::Ready(len) => (out[..len].to_vec(), true),
        Response::Deferred(later) => {
            let bytes = tokio::time::timeout(PATIENCE, later)
                .await
                .expect("answered within its wait")
                .expect("an answer");
            (bytes, false)
        }
        _ => panic!("a query is answered"),
    }
}

/// The statuses of the query events since the last call.
fn statuses(p: &Arc<Pipeline>) -> Vec<Status> {
    let mut v = Vec::new();
    p.telemetry.drainer().drain(|r| {
        if let Record::Query(e, _) = r {
            v.push(e.status);
        }
    });
    v
}

/// REQ: UPS-006, DNS-007 (ADR-265) — a lame name with an expired answer in the cache is served
/// that answer, stale with EDE 3, as before lame names were counted as answers: the lookup failed,
/// the pipeline's fallback takes over. (A SERVFAIL taken for an upstream's answer would be
/// forwarded instead, and the stale one left unused.)
#[tokio::test]
async fn ups_006_a_lame_name_with_an_expired_answer_is_served_stale() {
    let (p, lame_hits) = pipeline().await;
    // An answer for www.lame.example that expired 100 s ago (TTL 300, cached 400 s ago).
    let req = query("www.lame.example");
    let q = parse_query(&req).unwrap();
    let mut out = [0u8; 512];
    let mut b = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
    b.answer_a(300, Ipv4Addr::new(198, 51, 100, 1)).unwrap();
    let len = b.finish(None).unwrap();
    let view = p
        .current()
        .router
        .select(&Question::from_query(&q), &["default"])
        .unwrap()
        .view;
    let then = Instant::now()
        .checked_sub(Duration::from_secs(400))
        .unwrap();
    p.cache
        .insert(&p.key(&q, view), &q, &out[..len], then)
        .unwrap();

    let (resp, ready) = ask(&p, &req).await;
    assert!(!ready, "the lame name was looked up first");
    assert!(
        lame_hits.load(Ordering::Relaxed) >= 1,
        "the lame server was asked, and failed"
    );
    assert_eq!(summarize(&resp).unwrap().rcode, rcode::NOERROR);
    assert!(contains(&resp, &[198, 51, 100, 1]), "the expired answer");
    assert!(contains(&resp, &EDE_STALE), "EDE 3 (Stale Answer)");
    assert_eq!(statuses(&p), vec![Status::Stale]);
}

/// REQ: UPS-006, DNS-013 (ADR-265) — a lame name with nothing cached is SERVFAIL with EDE 22 (No
/// Reachable Authority), as before lame names were counted as answers, and the SERVFAIL is not
/// cached: the next question looks the name up again.
#[tokio::test]
async fn ups_006_a_lame_name_with_nothing_cached_is_servfail_with_ede_22_and_not_cached() {
    let (p, lame_hits) = pipeline().await;
    let req = query("www.lame.example");

    let (first, ready) = ask(&p, &req).await;
    assert!(!ready, "a miss");
    assert_eq!(summarize(&first).unwrap().rcode, rcode::SERVFAIL);
    assert_eq!(
        wayline_proto::first_ede(&first),
        Some(wayline_proto::ede::NO_REACHABLE_AUTHORITY),
        "EDE 22"
    );
    let asked = lame_hits.load(Ordering::Relaxed);
    assert!(asked >= 1, "the lame server was asked");

    let (second, ready) = ask(&p, &req).await;
    assert!(!ready, "not answered from the cache");
    assert_eq!(summarize(&second).unwrap().rcode, rcode::SERVFAIL);
    assert_eq!(
        wayline_proto::first_ede(&second),
        Some(wayline_proto::ede::NO_REACHABLE_AUTHORITY),
        "EDE 22"
    );
    assert!(
        lame_hits.load(Ordering::Relaxed) > asked,
        "the name was looked up again"
    );
    assert_eq!(statuses(&p), vec![Status::ServFail, Status::ServFail]);
}
