//! REQ: OBS-001, DNS-011, DNS-013 (ADR-202) — the DNSSEC stage of a client's validated miss:
//! its time in the query event, and what the client is told when it outlasts the client's wait.
//! Through the pipeline, with upstreams on 127.0.0.1 and validation in `permissive` mode (an
//! answer these upstreams can't prove is still served).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayline_cache::{Cache, CachePolicy};
use wayline_net::{QueryHandler, RequestMeta, Response, Transport};
use wayline_policy::ClientTable;
use wayline_proto::{
    EdnsOut, NameBuf, ResponseBuilder, build_query, parse_query, rcode, rtype, summarize,
};
use wayline_telemetry::Status;
use wayline_upstream::Router;
use tokio::net::UdpSocket;
use tokio::sync::Semaphore;

use super::{Handler, Pipeline, Policy, Settings};

/// How long a test waits for something that should happen well within it.
const PATIENCE: Duration = Duration::from_secs(10);

/// The query budget of the tests whose validation outlasts the client's wait: long enough that
/// the held lookups below are answered well within their own attempts, and that, once released
/// after the client's wait (the budget plus 100 ms), they end well before the validation's own
/// lookup limit (one and a half budgets): about 900 ms to spare.
const SLOW_BUDGET: Duration = Duration::from_secs(2);

/// How long the slow upstream takes to answer a name's first A question: so that the lookups the
/// validation makes after it start this late and end after the client's wait (the budget plus
/// 100 ms) only when they are held.
const FIRST_ANSWER: Duration = Duration::from_millis(500);

/// A query for `name` A with DO set (`cd`: checking disabled).
fn query(name: &str, id: u16, cd: bool) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let len = build_query(
        &mut buf,
        id,
        &n,
        rtype::A,
        1,
        true,
        Some(EdnsOut {
            dnssec_ok: true,
            ..EdnsOut::new(1232)
        }),
    )
    .unwrap();
    if cd {
        // The CD bit: header byte 3, 0x10.
        buf[3] |= 0x10;
    }
    buf[..len].to_vec()
}

fn meta() -> RequestMeta {
    RequestMeta {
        peer: "10.0.0.9:1000".parse().unwrap(),
        local: None,
        transport: Transport::Udp,
        client_id: None,
    }
}

/// A pipeline with query budget `budget`, DNSSEC validation in `permissive` mode, and one
/// upstream at `up` in its default group.
fn validating_pipeline(up: SocketAddr, budget: Duration) -> Arc<Pipeline> {
    let toml = format!(
        "[[upstream]]\nname = \"u\"\nurl = \"udp://{up}\"\n\
         [[upstream_group]]\nname = \"default\"\nmembers = [\"u\"]\n\
         [dnssec]\nmode = \"permissive\"\n"
    );
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let p = Pipeline::new(
        Settings {
            budget,
            ..Settings::default()
        },
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::from_config(&cfg).unwrap()),
        Policy {
            clients: Arc::new(ClientTable::from_config(&cfg)),
            ..Policy::open()
        },
    );
    p.set_dnssec(&cfg);
    p
}

/// What the pipeline answers for `req`: the answer, and whether it came at once (a cache answer)
/// rather than after a wait upstream.
async fn answer(p: &Arc<Pipeline>, req: &[u8]) -> (Vec<u8>, bool) {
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

/// An upstream on 127.0.0.1: an address for an A question, an empty NOERROR for anything else
/// (so that the validation, with the real root's keys, can't prove anything). With `slow_first`,
/// it answers a name's first A question after [`FIRST_ANSWER`], and holds every other answer until
/// `release` has permits; without, it answers each question once `release` has a permit.
async fn upstream(release: Arc<Semaphore>, slow_first: bool) -> SocketAddr {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut seen = std::collections::HashSet::new();
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            let name = question.qname.display().to_string().to_ascii_lowercase();
            let first = question.qtype == rtype::A && seen.insert(name);
            let mut out = [0u8; 512];
            let mut reply = ResponseBuilder::new(&question, &mut out, rcode::NOERROR).unwrap();
            if question.qtype == rtype::A {
                reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 7)).unwrap();
            }
            let size = reply.finish(None).unwrap();
            let (bytes, reply_on, release) = (
                out[..size].to_vec(),
                Arc::clone(&sock),
                Arc::clone(&release),
            );
            tokio::spawn(async move {
                if first && slow_first {
                    tokio::time::sleep(FIRST_ANSWER).await;
                } else {
                    // Held until released (a permit is taken and given back, so it stays open).
                    let _open = release.acquire().await;
                }
                let _ = reply_on.send_to(&bytes, from).await;
            });
        }
    });
    addr
}

/// REQ: OBS-001, DNS-011 (ADR-202) — a client's validated miss carries the time its DNSSEC
/// validation took in its query event (within the time it waited upstream); a cache answer, and a
/// miss with checking disabled (not validated), carry none.
#[tokio::test]
async fn obs_001_query_event_carries_validation_time() {
    use wayline_telemetry::event::Record;
    let up = upstream(Arc::new(Semaphore::new(1_000)), false).await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    assert!(
        !answer(&p, &query("timed.example", 1, false)).await.1,
        "a validated miss"
    );
    assert!(
        answer(&p, &query("timed.example", 2, false)).await.1,
        "then a cache answer"
    );
    assert!(
        !answer(&p, &query("plain.example", 3, true)).await.1,
        "a miss with checking disabled"
    );
    let mut events = Vec::new();
    p.telemetry.drainer().drain(|r| events.push(r));
    let queries: Vec<_> = events
        .iter()
        .filter_map(|r| match r {
            Record::Query(e, n) => Some((n.dotted(), e.status, e.t_dnssec_us, e.t_upstream_us)),
            Record::Upstream(_) => None,
        })
        .collect();
    assert_eq!(queries.len(), 3, "{queries:?}");
    let (name, status, dnssec, upstream) = &queries[0];
    assert_eq!(
        (name.as_str(), *status),
        ("timed.example", Status::Forwarded)
    );
    assert!(
        *dnssec > 0 && dnssec <= upstream,
        "the validation's time, within the wait upstream: {queries:?}"
    );
    assert_eq!(
        (queries[1].1, queries[1].2),
        (Status::Cached, 0),
        "a cache answer has no validation time"
    );
    assert_eq!(
        (queries[2].0.as_str(), queries[2].1, queries[2].2),
        ("plain.example", Status::Forwarded, 0),
        "a miss that isn't validated has none"
    );
}

/// Whether `resp` carries EDE `code` with the text `text`.
fn has_ede(resp: &[u8], code: u16, text: &str) -> bool {
    let mut option = vec![0u8, 15];
    option.extend_from_slice(&u16::try_from(2 + text.len()).unwrap().to_be_bytes());
    option.extend_from_slice(&code.to_be_bytes());
    option.extend_from_slice(text.as_bytes());
    resp.windows(option.len()).any(|w| w == option.as_slice())
}

/// A client's validated miss whose validation outlasts its wait: the first A answer comes after
/// [`FIRST_ANSWER`], and the lookups the validation makes after it are held until the client has
/// its SERVFAIL. Returns the pipeline, the client's answer, how long it waited, and the release.
async fn validation_outlasts_the_wait(
    name: &str,
) -> (Arc<Pipeline>, Vec<u8>, Duration, Arc<Semaphore>) {
    let release = Arc::new(Semaphore::new(0));
    let up = upstream(Arc::clone(&release), true).await;
    let p = validating_pipeline(up, SLOW_BUDGET);
    let started = Instant::now();
    let (resp, at_once) = answer(&p, &query(name, 1, false)).await;
    let waited = started.elapsed();
    assert!(!at_once, "a miss");
    (p, resp, waited, release)
}

/// REQ: DNS-011, DNS-013, NFR-001 (`spec/02` §3.3) — a cold validated miss whose validation takes
/// longer than the client waits: the client gets SERVFAIL with EDE 22 when its wait ends (the
/// budget plus 100 ms), and the validation, which goes on in its own task, puts its answer in the
/// cache, so the next question is answered from it at once. This pins how it works before
/// ADR-202, which keeps it.
#[tokio::test]
async fn dns_011_offline_cold_validation_is_cached_after_the_client_gives_up() {
    let (p, resp, waited, release) = validation_outlasts_the_wait("cold.example").await;
    let s = summarize(&resp).unwrap();
    assert_eq!(s.rcode, rcode::SERVFAIL, "the client's wait ended first");
    assert!(
        has_ede(&resp, 22, "validation still running"),
        "EDE 22 (no reachable authority): {resp:02x?}"
    );
    assert!(
        waited >= SLOW_BUDGET + Duration::from_millis(100),
        "the client waits the budget plus 100 ms: {waited:?}"
    );
    // The validation goes on: let the held lookups answer, and its answer lands in the cache.
    release.add_permits(1_000);
    let name = NameBuf::from_presentation("cold.example").unwrap();
    let mut cached = false;
    let start = Instant::now();
    while start.elapsed() < PATIENCE {
        if !p.cache.inspect(&name, Instant::now()).is_empty() {
            cached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(cached, "the late validation's answer is cached");
    let (resp, at_once) = answer(&p, &query("cold.example", 2, false)).await;
    assert!(at_once, "answered from the cache");
    assert_eq!(summarize(&resp).unwrap().rcode, rcode::NOERROR);
    assert!(
        resp.windows(4).any(|w| w == [192, 0, 2, 7]),
        "the address the late validation cached"
    );
}

/// REQ: DNS-013 (ADR-202) — when the client's wait ends while its miss's DNSSEC validation is
/// still running, the SERVFAIL's EDE 22 says so ("validation still running"), not "no upstream
/// answered"; the code and the wait are as before (the budget plus 100 ms, and not much more). The
/// query's event then carries no validation time (it hadn't finished).
#[tokio::test]
async fn dns_013_ede_22_says_when_validation_is_still_running() {
    use wayline_telemetry::event::Record;
    let (p, resp, waited, release) = validation_outlasts_the_wait("running.example").await;
    release.add_permits(1_000);
    assert_eq!(summarize(&resp).unwrap().rcode, rcode::SERVFAIL);
    assert!(
        has_ede(&resp, 22, "validation still running"),
        "EDE 22 with the reason: {resp:02x?}"
    );
    let wait = SLOW_BUDGET + Duration::from_millis(100);
    assert!(
        waited >= wait && waited < wait + Duration::from_millis(500),
        "the wait is unchanged: {waited:?}"
    );
    let mut events = Vec::new();
    p.telemetry.drainer().drain(|r| events.push(r));
    let timed: Vec<u32> = events
        .iter()
        .filter_map(|r| match r {
            Record::Query(e, _) => Some(e.t_dnssec_us),
            Record::Upstream(_) => None,
        })
        .collect();
    assert_eq!(timed, [0], "the client's event: no validation time");
}

/// REQ: OBS-001 (ADR-202) — the validation's time is its own, after its question's
/// answer arrived: with that answer [`FIRST_ANSWER`] late (the keys and proofs after it at once),
/// the query's upstream time holds the wait for it, and its validation time doesn't.
#[tokio::test]
async fn obs_001_validation_time_leaves_out_the_wait_for_the_answer() {
    use wayline_telemetry::event::Record;
    let up = upstream(Arc::new(Semaphore::new(1_000)), true).await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    assert!(
        !answer(&p, &query("late.example", 1, false)).await.1,
        "a validated miss"
    );
    let mut events = Vec::new();
    p.telemetry.drainer().drain(|r| events.push(r));
    let timed: Vec<(u32, u32)> = events
        .iter()
        .filter_map(|r| match r {
            Record::Query(e, _) => Some((e.t_dnssec_us, e.t_upstream_us)),
            Record::Upstream(_) => None,
        })
        .collect();
    let late = u32::try_from(FIRST_ANSWER.as_micros()).unwrap();
    assert!(
        matches!(timed[..], [(dnssec, upstream)] if dnssec > 0 && upstream >= dnssec + late),
        "the validation's own time, without the wait for the answer: {timed:?}"
    );
}

/// An upstream on 127.0.0.1 that never answers.
async fn mute_upstream() -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while sock.recv_from(&mut buf).await.is_ok() {}
    });
    addr
}

/// REQ: DNS-013, DNS-006 (ADR-202, ADR-197) — with an upstream that never answers, a
/// client's wait ends with "no upstream answered", also when another query joined its request and
/// the second try made for that query (ADR-197) is still running then: the first try's validation
/// ended without an answer, and a second try doesn't make it "still running". The query that
/// joined is told the same, and neither query's event carries a validation time.
#[tokio::test]
async fn dns_013_ede_22_keeps_no_upstream_answered_when_a_second_try_runs() {
    use wayline_telemetry::event::Record;
    let p = validating_pipeline(mute_upstream().await, Duration::from_secs(1));
    let leader = {
        let p = Arc::clone(&p);
        tokio::spawn(async move { answer(&p, &query("mute.example", 1, false)).await.0 })
    };
    // Well within the leader's first try (the budget: 1 s), and early enough that the second try,
    // made for this query's wait (until about 1.3 s), still runs when the leader's wait ends
    // (1.1 s).
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (joined, _) = answer(&p, &query("mute.example", 2, false)).await;
    let first = leader.await.unwrap();
    for (resp, who) in [(&first, "the leader"), (&joined, "the query that joined")] {
        assert_eq!(summarize(resp).unwrap().rcode, rcode::SERVFAIL, "{who}");
        assert!(
            has_ede(resp, 22, "no upstream answered"),
            "{who}: {resp:02x?}"
        );
    }
    let mut events = Vec::new();
    p.telemetry.drainer().drain(|r| events.push(r));
    let timed: Vec<u32> = events
        .iter()
        .filter_map(|r| match r {
            Record::Query(e, _) => Some(e.t_dnssec_us),
            Record::Upstream(_) => None,
        })
        .collect();
    assert_eq!(timed, [0, 0], "no validation time: no answer came");
}
