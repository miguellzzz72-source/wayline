//! REQ: UPS-006, DNS-007, DNS-013 (ADR-266) — what a client is told when a forwarder answers an
//! error code that is not SERVFAIL or REFUSED (FORMERR here), and when it answers nothing. The
//! forwarder's health counts its FORMERR as an answer (no failure in a row, the latency it took);
//! the pipeline's side must not change: the group still sees the FORMERR as an attempt that did
//! not succeed and keeps it as the answer it has, which the client is given, as it is given a
//! forwarder's SERVFAIL (an expired answer in the cache is not used, and nothing is cached). A
//! forwarder that answers nothing is the failure path, as before: an expired answer is served
//! stale (EDE 3), and with nothing cached the client gets SERVFAIL with Extended DNS Error 22
//! (No Reachable Authority).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wayline_cache::{Cache, CachePolicy};
use wayline_net::{QueryHandler, RequestMeta, Response, Transport};
use wayline_policy::ClientTable;
use wayline_proto::{
    EdnsOut, NameBuf, ResponseBuilder, build_query, parse_query, rcode, rtype, summarize,
};
use wayline_telemetry::Status;
use wayline_telemetry::event::Record;
use wayline_upstream::{Question, Router};
use tokio::net::UdpSocket;

use super::{Handler, Pipeline, Policy, Settings};

/// How long a test waits for something that should happen well within it.
const PATIENCE: Duration = Duration::from_secs(10);

/// EDE (option 15), two bytes long: info code 3 (Stale Answer), no text.
const EDE_STALE: [u8; 6] = [0, 15, 0, 2, 0, 3];

fn contains(msg: &[u8], needle: &[u8]) -> bool {
    msg.windows(needle.len()).any(|w| w == needle)
}

/// A forwarder on 127.0.0.1 that answers every question with `rc` and no records, or with
/// nothing at all when `rc` is `None`. With the number of questions it got.
async fn forwarder(rc: Option<u16>) -> (SocketAddr, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            seen.fetch_add(1, Ordering::Relaxed);
            let Some(rc) = rc else { continue };
            let Ok(q) = parse_query(&buf[..n]) else {
                continue;
            };
            let mut out = [0u8; 512];
            let Some(len) = ResponseBuilder::new(&q, &mut out, rc)
                .ok()
                .and_then(|b| b.finish(None).ok())
            else {
                continue;
            };
            let _ = sock.send_to(&out[..len], from).await;
        }
    });
    (addr, hits)
}

/// A pipeline over one forwarder at `addr` (the default stale wait, the default cache).
fn pipeline(addr: SocketAddr) -> Arc<Pipeline> {
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str(
            "t.toml",
            format!(
                "[[upstream]]\nname = \"u\"\nurl = \"udp://{addr}\"\ntimeout_ms = 150\n\
                 [[upstream_group]]\nname = \"default\"\nmembers = [\"u\"]\n"
            ),
        )
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    Pipeline::new(
        Settings::default(),
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::from_config(&cfg).unwrap()),
        Policy {
            clients: Arc::new(ClientTable::from_config(&cfg)),
            ..Policy::open()
        },
    )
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

/// Puts an A answer for `name` in the cache that expired 100 s ago (TTL 300, cached 400 s ago).
fn expired_answer(p: &Arc<Pipeline>, name: &str) {
    let req = query(name);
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
}

/// REQ: UPS-006, DNS-013 (ADR-266) — a forwarder's FORMERR is the answer the client gets, as
/// before FORMERR counted as an answer for the forwarder's health, and it is not cached: the next
/// question asks the forwarder again. The client is not told "no upstream answered".
#[tokio::test]
async fn ups_006_a_forwarders_formerr_reaches_the_client_and_is_not_cached() {
    let (addr, hits) = forwarder(Some(rcode::FORMERR)).await;
    let p = pipeline(addr);
    let req = query("www.formerr.example");

    let (first, ready) = ask(&p, &req).await;
    assert!(!ready, "a miss");
    assert_eq!(summarize(&first).unwrap().rcode, rcode::FORMERR);
    assert_ne!(
        wayline_proto::first_ede(&first),
        Some(wayline_proto::ede::NO_REACHABLE_AUTHORITY),
        "an upstream answered: this is not the failure path"
    );
    let asked = hits.load(Ordering::Relaxed);
    assert!(asked >= 1, "the forwarder was asked");

    let (second, ready) = ask(&p, &req).await;
    assert!(!ready, "not answered from the cache");
    assert_eq!(summarize(&second).unwrap().rcode, rcode::FORMERR);
    assert!(hits.load(Ordering::Relaxed) > asked, "asked again");
    assert_eq!(statuses(&p), vec![Status::Forwarded, Status::Forwarded]);
}

/// REQ: UPS-006, DNS-007 (ADR-266) — with an expired answer in the cache, a forwarder's FORMERR is
/// still what the client gets (forwarded, as a forwarder's SERVFAIL is): an answer arrived, so the
/// pipeline's fallback (stale, or SERVFAIL with EDE 22) is not taken. Nothing about this depends on
/// how the forwarder's health counts the answer.
#[tokio::test]
async fn ups_006_a_forwarders_formerr_is_forwarded_over_an_expired_answer() {
    let (addr, _) = forwarder(Some(rcode::FORMERR)).await;
    let p = pipeline(addr);
    expired_answer(&p, "www.formerr.example");

    let (resp, ready) = ask(&p, &query("www.formerr.example")).await;
    assert!(!ready, "the name was looked up first");
    assert_eq!(summarize(&resp).unwrap().rcode, rcode::FORMERR);
    assert!(
        !contains(&resp, &[198, 51, 100, 1]),
        "not the expired answer"
    );
    assert!(!contains(&resp, &EDE_STALE), "not stale");
    assert_eq!(statuses(&p), vec![Status::Forwarded]);
}

/// REQ: UPS-006, DNS-007, DNS-013 (ADR-266) — a forwarder that answers nothing is the failure
/// path, as before: an expired answer is served stale with EDE 3, and with nothing cached the
/// client gets SERVFAIL with EDE 22 (No Reachable Authority), which is not cached. The health
/// classification of FORMERR and the other error codes doesn't reach this path.
#[tokio::test]
async fn ups_006_a_silent_forwarder_is_still_stale_or_servfail_with_ede_22() {
    let (addr, hits) = forwarder(None).await;
    let p = pipeline(addr);
    expired_answer(&p, "www.silent.example");

    let (stale, _) = ask(&p, &query("www.silent.example")).await;
    assert_eq!(summarize(&stale).unwrap().rcode, rcode::NOERROR);
    assert!(contains(&stale, &[198, 51, 100, 1]), "the expired answer");
    assert!(contains(&stale, &EDE_STALE), "EDE 3 (Stale Answer)");
    assert!(hits.load(Ordering::Relaxed) >= 1, "the forwarder was asked");

    let (none, ready) = ask(&p, &query("nothing.silent.example")).await;
    assert!(!ready, "a miss");
    assert_eq!(summarize(&none).unwrap().rcode, rcode::SERVFAIL);
    assert_eq!(
        wayline_proto::first_ede(&none),
        Some(wayline_proto::ede::NO_REACHABLE_AUTHORITY),
        "EDE 22"
    );
    assert_eq!(statuses(&p), vec![Status::Stale, Status::ServFail]);
}
