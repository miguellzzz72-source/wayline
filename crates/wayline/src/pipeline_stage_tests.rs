//! REQ: OBS-001, DNS-011, DNS-013 (ADR-202, ADR-098) — the DNSSEC stage of a client's validated
//! miss: its time in the query event, what the client is told when it outlasts the client's wait,
//! and the AD bit of an answer the miss fetches without validation. Through the pipeline, with
//! upstreams on 127.0.0.1 and validation mostly in `permissive` mode (an answer these upstreams
//! can't prove is still served).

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
    typed_query(name, rtype::A, id, cd)
}

/// A query for `name` `qtype` with DO set (`cd`: checking disabled).
fn typed_query(name: &str, qtype: u16, id: u16, cd: bool) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let len = build_query(
        &mut buf,
        id,
        &n,
        qtype,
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
    pipeline_in_mode(up, budget, Some("permissive"), "")
}

/// The configuration of these tests: one upstream at `up` in the default group, DNSSEC
/// validation in `mode` (`None`: no `[dnssec]` section, so off), then `extra` (more `[dnssec]`
/// keys, or tables of their own).
fn config(up: SocketAddr, mode: Option<&str>, extra: &str) -> wayline_config::Config {
    let dnssec = mode.map_or_else(String::new, |m| format!("[dnssec]\nmode = \"{m}\"\n"));
    let toml = format!(
        "[[upstream]]\nname = \"u\"\nurl = \"udp://{up}\"\n\
         [[upstream_group]]\nname = \"default\"\nmembers = [\"u\"]\n\
         {dnssec}{extra}"
    );
    wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config
}

/// [`validating_pipeline`] with [`config`]`(up, mode, extra)`.
fn pipeline_in_mode(
    up: SocketAddr,
    budget: Duration,
    mode: Option<&str>,
    extra: &str,
) -> Arc<Pipeline> {
    let cfg = config(up, mode, extra);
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
    upstream_counting(release, slow_first).await.0
}

/// [`upstream`], with how many questions with CD set it got (the validator's: a client's here
/// don't set it).
async fn upstream_counting(
    release: Arc<Semaphore>,
    slow_first: bool,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    let checked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&checked);
    tokio::spawn(async move {
        let mut seen = std::collections::HashSet::new();
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            if question.header.flags.cd() {
                count.fetch_add(1, Ordering::Relaxed);
            }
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
    (addr, checked)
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

/// The DNSSEC validator's questions `p` counted so far, of every kind (ADR-216).
fn validator_questions(p: &Pipeline) -> u64 {
    wayline_upstream::dnssec::QuestionKind::ALL
        .iter()
        .map(|k| p.dnssec_stats.questions_of(*k))
        .sum()
}

/// REQ: OBS-001, DNS-011 (ADR-216) — the validator's questions are counted also after the client's
/// wait has ended: a cold validated miss whose lookups after its question's answer are held until
/// the client has its SERVFAIL (as in `dns_011_offline_cold_validation_is_cached_after_the_client_gives_up`).
/// When its late answer is cached, the counts have grown since the wait ended, and they are every
/// question with CD set that the upstream got (the validator's).
#[tokio::test]
async fn obs_001_offline_questions_are_counted_after_the_client_gives_up() {
    let release = Arc::new(Semaphore::new(0));
    let (up, checked) = upstream_counting(Arc::clone(&release), true).await;
    let p = validating_pipeline(up, SLOW_BUDGET);
    let (resp, at_once) = answer(&p, &query("counted.example", 1, false)).await;
    assert!(!at_once, "a miss");
    assert_eq!(
        summarize(&resp).unwrap().rcode,
        rcode::SERVFAIL,
        "the client's wait ended first"
    );
    let at_the_wait = validator_questions(&p);
    release.add_permits(1_000);
    let start = Instant::now();
    while start.elapsed() < PATIENCE && !cached(&p, "counted.example") {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        cached(&p, "counted.example"),
        "the late validation's answer is cached"
    );
    let after = validator_questions(&p);
    assert!(
        after > at_the_wait,
        "questions made after the wait are counted: {at_the_wait} then {after}"
    );
    assert_eq!(
        after,
        u64::try_from(checked.load(Ordering::Relaxed)).unwrap(),
        "every validator question counted once"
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
    assert!(
        !cached(&p, "running.example"),
        "the client returned while validation was still held"
    );
    release.add_permits(1_000);
    assert_eq!(summarize(&resp).unwrap().rcode, rcode::SERVFAIL);
    assert!(
        has_ede(&resp, 22, "validation still running"),
        "EDE 22 with the reason: {resp:02x?}"
    );
    let wait = SLOW_BUDGET + Duration::from_millis(100);
    // Allow up to one full budget of scheduler slack under load while still distinguishing a
    // single client wait from waiting a second budget.
    assert!(
        waited >= wait && waited < wait + SLOW_BUDGET,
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

/// An upstream on 127.0.0.1 that never answers. `first` is notified once its first question
/// arrives, so a test can wait for the leader's flight to be active before joining it.
async fn mute_upstream() -> (SocketAddr, Arc<tokio::sync::Notify>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let first = Arc::new(tokio::sync::Notify::new());
    let first_seen = Arc::clone(&first);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        let mut notified = false;
        while sock.recv_from(&mut buf).await.is_ok() {
            if !notified {
                notified = true;
                first_seen.notify_one();
            }
        }
    });
    (addr, first)
}

/// REQ: DNS-013, DNS-006 (ADR-202, ADR-197) — with an upstream that never answers, a
/// client's wait ends with "no upstream answered", also when another query joined its request and
/// the second try made for that query (ADR-197) is still running then: the first try's validation
/// ended without an answer, and a second try doesn't make it "still running". The query that
/// joined is told the same, and neither query's event carries a validation time.
#[tokio::test]
async fn dns_013_ede_22_keeps_no_upstream_answered_when_a_second_try_runs() {
    use wayline_telemetry::event::Record;
    let (up, first_sent) = mute_upstream().await;
    let p = validating_pipeline(up, Duration::from_secs(1));
    let leader = {
        let p = Arc::clone(&p);
        tokio::spawn(async move { answer(&p, &query("mute.example", 1, false)).await.0 })
    };
    tokio::time::timeout(PATIENCE, first_sent.notified())
        .await
        .expect("the leader sent its first question");
    // Past MIN_TRY (100 ms) so the joining query's deadline triggers a second try, while still
    // well within the leader's 1 s first-try budget.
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

/// The questions a [`recording_upstream`] got: each name's wire form, its type, and whether CD
/// was set (the validator's questions set it; a client's here don't).
type Seen = Arc<std::sync::Mutex<Vec<(Vec<u8>, u16, bool)>>>;

/// An upstream on 127.0.0.1 that answers an A question with an address and anything else with a
/// NODATA with an SOA, and records every question it gets.
async fn recording_upstream() -> (SocketAddr, Seen) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            record.lock().unwrap().push((
                question.qname.as_wire().to_vec(),
                question.qtype,
                question.header.flags.cd(),
            ));
            let mut out = [0u8; 512];
            let mut reply = ResponseBuilder::new(&question, &mut out, rcode::NOERROR).unwrap();
            if question.qtype == rtype::A {
                reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 8)).unwrap();
            } else {
                reply.authority_soa(60).unwrap();
            }
            let size = reply.finish(None).unwrap();
            let _ = sock.send_to(&out[..size], from).await;
        }
    });
    (addr, seen)
}

/// Whether `seen` holds an A question for `name` with CD set: the validator asked it.
fn validator_asked(seen: &Seen, name: &str) -> bool {
    let wire = NameBuf::from_presentation(name).unwrap();
    seen.lock()
        .unwrap()
        .iter()
        .any(|(n, t, cd)| *n == wire.as_wire() && *t == rtype::A && *cd)
}

/// An answer to `name` A with the address 192.0.2.99, which no upstream of these tests gives: the
/// answer planted in a question cache.
fn planted_answer(name: &str) -> Vec<u8> {
    let req = typed_query(name, rtype::A, 9, false);
    let q = parse_query(&req).unwrap();
    let mut out = [0u8; 512];
    let mut reply = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
    reply.answer_a(600, Ipv4Addr::new(192, 0, 2, 99)).unwrap();
    let size = reply.finish(None).unwrap();
    out[..size].to_vec()
}

/// Whether `resp` holds the planted address.
fn has_planted(resp: &[u8]) -> bool {
    resp.windows(4).any(|w| w == [192, 0, 2, 99])
}

/// How many questions for `name` `qtype` with CD set `seen` holds: for a client that sets CD, its
/// own question passed on; for one that doesn't, the validator's (the fetch without validation that
/// follows a validation with nothing to serve doesn't set it).
fn questions_for(seen: &Seen, name: &str, qtype: u16) -> usize {
    let wire = NameBuf::from_presentation(name).unwrap();
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(n, t, cd)| *n == wire.as_wire() && *t == qtype && *cd)
        .count()
}

/// REQ: DNS-011 (ADR-217) — the validator's question cache never answers a client: with an answer
/// planted in it for each client question below (an SOA and an NS question with CD set, and two
/// without), a client that sets CD gets the upstream's answer (it isn't validated, and the question
/// cache is neither read nor filled), and for a client that doesn't, the validator asks the
/// upstream its question (the validation's own question is never answered from the cache), and the
/// planted answer is never served.
#[tokio::test]
async fn dns_011_the_question_cache_never_answers_a_clients_question() {
    let (up, seen) = recording_upstream().await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    let state = p.state.load_full();
    let group = state.router.group("default").unwrap();
    let dnssec = p.dnssec.load_full().unwrap();
    let questions = [
        ("soa.cd.example", rtype::SOA, true),
        ("ns.cd.example", rtype::NS, true),
        ("soa.planted.example", rtype::SOA, false),
        ("ns.planted.example", rtype::NS, false),
    ];
    for (name, qtype, _) in questions {
        assert!(
            dnssec
                .validator
                .remember_question_for_tests(group, name, qtype, &planted_answer(name)),
            "{name} {qtype}: planted"
        );
    }
    assert_eq!(dnssec.validator.question_cache_entries(), 4);
    let mut got = Vec::new();
    for ((name, qtype, cd), id) in questions.into_iter().zip(1u16..) {
        let (resp, _) = answer(&p, &typed_query(name, qtype, id, cd)).await;
        got.push((
            name,
            has_planted(&resp),
            questions_for(&seen, name, qtype) > 0,
        ));
        if cd {
            assert_eq!(
                dnssec.validator.question_cache_entries(),
                4,
                "{name}: a client that sets CD neither reads nor fills the question cache"
            );
        }
    }
    assert_eq!(
        got,
        questions.map(|(name, _, _)| (name, false, true)),
        "for each question: whether the answer is the planted one, and whether the upstream got it \
         with CD set"
    );
}

/// REQ: DNS-011, NFR-001 (ADR-217) — a reload starts the validator with an empty question cache,
/// whatever it changes (the same setting, another mode, a negative trust anchor, a trust anchors
/// file): the new validator keeps nothing, and the old one's answers leave the counts with it.
#[tokio::test]
async fn dns_011_reload_starts_the_validator_with_an_empty_question_cache() {
    use std::sync::atomic::Ordering::Relaxed;
    let (up, _) = recording_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    // An Ed25519 key (algorithm 15) of 32 bytes of 0x11: it parses; nothing validates with it.
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}ERE=\n", "ERER".repeat(10)),
    )
    .unwrap();
    let file = format!("trust_anchors_file = \"{}\"\n", anchors.display());
    let nta = "negative_trust_anchors = [\"corp.example\"]\n";
    for (what, mode, extra) in [
        ("the same setting", "permissive", ""),
        ("another mode", "validate", ""),
        ("a negative trust anchor", "permissive", nta),
        ("a trust anchors file", "permissive", file.as_str()),
    ] {
        let p = validating_pipeline(up, Duration::from_secs(2));
        {
            let state = p.state.load_full();
            let group = state.router.group("default").unwrap();
            let dnssec = p.dnssec.load_full().unwrap();
            assert!(dnssec.validator.remember_question_for_tests(
                group,
                "kept.example",
                rtype::NS,
                &planted_answer("kept.example")
            ));
            assert_eq!(dnssec.validator.question_cache_entries(), 1, "{what}");
        }
        assert_eq!(p.dnssec_stats.question_cache_entries.load(Relaxed), 1);
        p.set_dnssec(&config(up, Some(mode), extra));
        let dnssec = p.dnssec.load_full().unwrap();
        assert_eq!(
            dnssec.validator.question_cache_entries(),
            0,
            "{what}: the new validator's question cache is empty"
        );
        assert_eq!(
            (
                p.dnssec_stats.question_cache_entries.load(Relaxed),
                p.dnssec_stats.question_cache_bytes.load(Relaxed)
            ),
            (0, 0),
            "{what}: the old validator's answers left the counts"
        );
    }
}

/// REQ: DNS-011, NFR-001 (ADR-230) — `[dnssec] prefetch` is read at start and on every reload, with no
/// restart: the validator a reload builds has it as the file says, and a validation that began
/// before the reload (it holds the old validator) finishes as it was. It isn't a reason to empty the
/// answer cache: the same answers are cached, only when their questions are asked changes.
#[tokio::test]
async fn dns_011_a_reload_sets_the_prefetch_of_the_new_validator() {
    let (up, _) = recording_upstream().await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    let first = p.dnssec.load_full().unwrap();
    assert!(first.validator.prefetching(), "on by default");
    let epoch = p.dnssec_epoch.load(std::sync::atomic::Ordering::Acquire);
    p.set_dnssec(&config(up, Some("permissive"), "prefetch = false\n"));
    assert!(
        !p.dnssec.load_full().unwrap().validator.prefetching(),
        "off"
    );
    assert!(
        first.validator.prefetching(),
        "a validation that began before the reload finishes as it was"
    );
    assert_eq!(
        p.dnssec_epoch.load(std::sync::atomic::Ordering::Acquire),
        epoch,
        "no flush of the cache"
    );
    p.set_dnssec(&config(up, Some("permissive"), ""));
    assert!(
        p.dnssec.load_full().unwrap().validator.prefetching(),
        "on again"
    );
}

/// REQ: DNS-011 — a negative trust anchor covers its own name and the names below it, label by
/// label: under the anchor `corp.example.com`, the anchor and `www.corp.example.com` aren't
/// validated, while the name whose first label is `x.corp`, under `example.com`, is.
#[tokio::test]
async fn dns_011_a_negative_trust_anchor_is_matched_by_label() {
    let (up, seen) = recording_upstream().await;
    let nta = "negative_trust_anchors = [\"corp.example.com\"]\n";
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("permissive"), nta);
    let names = [
        r"x\.corp.example.com",
        "www.corp.example.com",
        "corp.example.com",
    ];
    for (id, name) in (1u16..).zip(names) {
        let _ = answer(&p, &typed_query(name, rtype::A, id, false)).await;
    }
    assert_eq!(
        names.map(|n| validator_asked(&seen, n)),
        [true, false, false],
        "validated: the dotted label; not: below the anchor, the anchor"
    );
}

/// REQ: DNS-011 — the question's name reaches the validation library and the upstream as it was
/// asked, label by label: a label byte 0x8D (`\141` in decimal escapes) is not taken for another
/// name in the memory of unsigned zones (`a.example.` is remembered), and every A question the
/// upstream gets is for that name as asked.
#[tokio::test]
async fn dns_011_a_question_name_is_passed_on_label_by_label() {
    let (up, seen) = recording_upstream().await;
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("validate"), "");
    let state = p.state.load_full();
    let group = state.router.group("default").unwrap();
    let dnssec = p.dnssec.load_full().unwrap();
    dnssec
        .validator
        .remember_unsigned_zone_for_tests(group, "a.example");
    let name = r"www.\141.example";
    let _ = answer(&p, &typed_query(name, rtype::A, 1, false)).await;
    let wire = NameBuf::from_presentation(name).unwrap();
    let questions: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, t, _)| *t == rtype::A)
        .cloned()
        .collect();
    assert!(
        validator_asked(&seen, name),
        "validated, not taken for a name under a.example.: {questions:02x?}"
    );
    assert!(
        questions.iter().all(|(n, _, _)| *n == wire.as_wire()),
        "every A question for the name as asked: {questions:02x?}"
    );
}

/// REQ: DNS-011 — a name with a label that starts with `-`, or holds a character other than a
/// letter, a digit, `-` or `_`, is validated and answered as any other name is.
#[tokio::test]
async fn dns_011_any_label_is_validated_and_answered() {
    let (up, seen) = recording_upstream().await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    let names = ["-lead.example", "b!ng.example"];
    let mut got = Vec::new();
    for (id, name) in (1u16..).zip(names) {
        let (resp, _) = answer(&p, &typed_query(name, rtype::A, id, false)).await;
        got.push((
            summarize(&resp).unwrap().rcode,
            resp.windows(4).any(|w| w == [192, 0, 2, 8]),
            validator_asked(&seen, name),
        ));
    }
    assert_eq!(
        got,
        [(rcode::NOERROR, true, true); 2],
        "for each name: the RCODE, the address in the answer, and whether it was validated"
    );
}

/// REQ: DNS-011 — the same names in `validate`, under a zone in the memory of unsigned zones: an
/// ordinary name there asks the validator nothing and is answered; a name with such a label isn't
/// matched against that memory (its key is no name the memory reads), so it is validated in full,
/// and these upstreams' unsigned answers stay refused (SERVFAIL).
#[tokio::test]
async fn dns_011_any_label_is_validated_in_validate_mode_too() {
    let (up, seen) = recording_upstream().await;
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("validate"), "");
    let state = p.state.load_full();
    let group = state.router.group("default").unwrap();
    let dnssec = p.dnssec.load_full().unwrap();
    dnssec
        .validator
        .remember_unsigned_zone_for_tests(group, "unsigned.example");
    let names = [
        "www.unsigned.example",
        "-lead.unsigned.example",
        "b!ng.unsigned.example",
    ];
    let mut got = Vec::new();
    for (id, name) in (1u16..).zip(names) {
        let (resp, _) = answer(&p, &typed_query(name, rtype::A, id, false)).await;
        got.push((
            summarize(&resp).unwrap().rcode,
            validator_asked(&seen, name),
        ));
    }
    assert_eq!(
        got,
        [
            (rcode::NOERROR, false),
            (rcode::SERVFAIL, true),
            (rcode::SERVFAIL, true)
        ],
        "for each name: the RCODE, and whether the validator asked for it"
    );
}

/// An upstream on 127.0.0.1 that sets AD on every answer: an address for an A question, a NODATA
/// with an SOA for anything else. With how many questions of type `counted` it got.
async fn ad_upstream(counted: u16) -> (SocketAddr, Arc<AtomicUsize>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            if question.qtype == counted {
                seen.fetch_add(1, Ordering::Relaxed);
            }
            let mut out = [0u8; 512];
            let mut reply = ResponseBuilder::new(&question, &mut out, rcode::NOERROR).unwrap();
            if question.qtype == rtype::A {
                reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 8)).unwrap();
            } else {
                reply.authority_soa(60).unwrap();
            }
            let size = reply.finish(None).unwrap();
            // The AD bit: header byte 3, 0x20.
            out[3] |= 0x20;
            let _ = sock.send_to(&out[..size], from).await;
        }
    });
    (addr, asked)
}

/// Whether `resp` has the AD bit set.
fn has_ad(resp: &[u8]) -> bool {
    wayline_proto::header::flags(resp).ad()
}

/// REQ: DNS-011 (ADR-098) — an answer fetched without validation never carries AD, whatever the
/// upstream set, to a client that sets DO, neither when it is served nor later from the cache:
/// - (a) a name under a zone proven unsigned, in `validate` (the validator asks nothing, and the
///   pipeline fetches the answer);
/// - (b) a validation that left nothing to serve, in `permissive` (a NODATA these upstreams can't
///   prove with the real root's keys: it ends bogus, and the pipeline fetches it).
#[tokio::test]
async fn dns_011_unvalidated_fetch_never_carries_the_upstreams_ad() {
    let (up, asked) = ad_upstream(rtype::A).await;
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("validate"), "");
    let state = p.state.load_full();
    let group = state.router.group("default").unwrap();
    let dnssec = p.dnssec.load_full().unwrap();
    dnssec
        .validator
        .remember_unsigned_zone_for_tests(group, "unsigned.example");
    let a = asked_twice(&p, "www.unsigned.example", rtype::A, false, &asked).await;

    let (up, asked) = ad_upstream(rtype::AAAA).await;
    let p = validating_pipeline(up, Duration::from_secs(2));
    let b = asked_twice(&p, "nodata.example", rtype::AAAA, false, &asked).await;

    assert_eq!(
        [a, b],
        [
            ([false, false], true, 1, NO_AD),
            ([false, false], true, 2, NO_AD)
        ],
        "for (a) and (b): AD on the answer served and on the one from the cache, whether the \
         second came from the cache, the questions of its type the upstream got for the first \
         (the fetch's; then the validator's and the fetch's), and the served header's flags"
    );
}

/// The flag bytes (header bytes 2 and 3) of an answer of [`ad_upstream`] to a client that set RD:
/// QR and RD, then RA and AD. [`NO_AD`] is the same without AD.
const WITH_AD: [u8; 2] = [0x81, 0xa0];
const NO_AD: [u8; 2] = [0x81, 0x80];

/// What `p` answers a client that sets DO (and CD with `cd`) for `name` `qtype`, asked twice:
/// whether each answer has AD, whether the second came from the cache, how many questions of that
/// type `asked` counted for the first, and the first answer's flag bytes (header bytes 2 and 3).
async fn asked_twice(
    p: &Arc<Pipeline>,
    name: &str,
    qtype: u16,
    cd: bool,
    asked: &AtomicUsize,
) -> ([bool; 2], bool, usize, [u8; 2]) {
    let (first, at_once) = answer(p, &typed_query(name, qtype, 1, cd)).await;
    assert!(!at_once, "{name}: a miss");
    let questions = asked.load(Ordering::Relaxed);
    let (cached, at_once) = answer(p, &typed_query(name, qtype, 2, cd)).await;
    for resp in [&first, &cached] {
        assert_eq!(summarize(resp).unwrap().rcode, rcode::NOERROR, "{name}");
    }
    (
        [has_ad(&first), has_ad(&cached)],
        at_once,
        questions,
        [first[2], first[3]],
    )
}

/// [`asked_twice`] for `name` A through a new pipeline in `mode` with `extra` (see [`config`]) in
/// front of a new [`ad_upstream`].
async fn ad_case(
    mode: Option<&str>,
    extra: &str,
    name: &str,
    cd: bool,
) -> ([bool; 2], bool, usize, [u8; 2]) {
    let (up, asked) = ad_upstream(rtype::A).await;
    let p = pipeline_in_mode(up, Duration::from_secs(2), mode, extra);
    asked_twice(&p, name, rtype::A, cd, &asked).await
}

/// REQ: DNS-011 (ADR-098) — with DNSSEC validation on, an answer not validated here never carries
/// AD, whatever the upstream set, neither when it is served nor later from the cache; only that
/// bit of the header differs from the upstream's:
/// - (c) a client that sets CD (and DO), in `validate`;
/// - (d) a name under a negative trust anchor;
/// - (e) a name under a route with `dnssec_nta = true`;
/// - (f) with validation off (no `[dnssec]`), the upstream's AD is kept for a client that sets DO.
#[tokio::test]
async fn dns_011_answers_not_validated_here_never_carry_the_upstreams_ad() {
    let validate = Some("validate");
    let c = ad_case(validate, "", "checking.example", true).await;
    let nta = "negative_trust_anchors = [\"corp.example\"]\n";
    let d = ad_case(validate, nta, "www.corp.example", false).await;
    let route = "[[route]]\nmatch_suffix = [\"lan.example\"]\nupstream_group = \"default\"\n\
                 dnssec_nta = true\n";
    let e = ad_case(validate, route, "www.lan.example", false).await;
    let f = ad_case(None, "", "plain.example", false).await;
    // With CD, the upstream's answer (and so ours) has CD set too.
    let cd = 0x10;
    assert_eq!(
        [c, d, e, f],
        [
            ([false, false], true, 1, [NO_AD[0], NO_AD[1] | cd]),
            ([false, false], true, 1, NO_AD),
            ([false, false], true, 1, NO_AD),
            ([true, true], true, 1, WITH_AD),
        ],
        "for (c) to (f): AD on the answer served and on the one from the cache, whether the second \
         came from the cache, the A questions the upstream got for the first, and its flag bytes"
    );
}

/// REQ: DNS-011 (ADR-098) — clearing AD changes that bit only: the answer keeps its length, and
/// every other byte is as it was.
#[test]
fn dns_011_clearing_ad_changes_only_that_bit() {
    let req = query("bit.example", 7, true);
    let q = parse_query(&req).unwrap();
    let mut out = [0u8; 512];
    let mut reply = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
    reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 9)).unwrap();
    let size = reply.finish(None).unwrap();
    let mut msg = out[..size].to_vec();
    msg[3] |= 0x20;
    let before = msg.clone();
    super::without_ad(&mut msg);
    let changed: Vec<(usize, u8, u8)> = before
        .iter()
        .zip(&msg)
        .enumerate()
        .filter(|(_, (was, now))| was != now)
        .map(|(i, (was, now))| (i, *was, *now))
        .collect();
    assert_eq!(msg.len(), before.len(), "the same length");
    assert_eq!(
        changed,
        [(3, before[3], before[3] & !0x20)],
        "byte 3's 0x20 only"
    );
}

/// What a client's query sets: (AD, an OPT record, DO in it, CD). `dig +adflag +nodnssec` sends
/// AD with an OPT record and no DO.
type Shape = (bool, bool, bool, bool);
const AD_ONLY: Shape = (true, true, false, false);
const AD_ONLY_NO_OPT: Shape = (true, false, false, false);
const DO_ONLY: Shape = (false, true, true, false);
const DO_AND_AD: Shape = (true, true, true, false);
const NEITHER: Shape = (false, true, false, false);
const CD_AND_DO: Shape = (false, true, true, true);
const AD_AND_CD: Shape = (true, true, false, true);
const CD_ONLY: Shape = (false, true, false, true);

/// A query for `name` `qtype` of `shape`.
fn shaped_query(name: &str, qtype: u16, id: u16, shape: Shape) -> Vec<u8> {
    let (ad, opt, dnssec_ok, cd) = shape;
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let edns = opt.then(|| EdnsOut {
        dnssec_ok,
        ..EdnsOut::new(1232)
    });
    let len = build_query(&mut buf, id, &n, qtype, 1, true, edns).unwrap();
    // AD and CD: header byte 3, 0x20 and 0x10.
    if ad {
        buf[3] |= 0x20;
    }
    if cd {
        buf[3] |= 0x10;
    }
    buf[..len].to_vec()
}

/// The questions a [`rfc6840_upstream`] got: each name's wire form, its type, and the (AD, DO, CD)
/// bits it came with.
type Asked = Arc<std::sync::Mutex<Vec<(Vec<u8>, u16, (bool, bool, bool))>>>;

/// An upstream on 127.0.0.1 that sets AD as a validating resolver following RFC 6840 §5.8 does:
/// only when the query set DO or AD. An address for an A question, a NODATA with an SOA for anything
/// else; and it records every question it gets.
async fn rfc6840_upstream() -> (SocketAddr, Asked) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let asked: Asked = Arc::default();
    let record = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            let ad = question.header.flags.ad();
            let dnssec_ok = question.edns.is_some_and(|e| e.dnssec_ok);
            record.lock().unwrap().push((
                question.qname.as_wire().to_vec(),
                question.qtype,
                (ad, dnssec_ok, question.header.flags.cd()),
            ));
            let mut out = [0u8; 512];
            let mut reply = ResponseBuilder::new(&question, &mut out, rcode::NOERROR).unwrap();
            if question.qtype == rtype::A {
                reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 8)).unwrap();
            } else {
                reply.authority_soa(60).unwrap();
            }
            let size = reply.finish(None).unwrap();
            if ad || dnssec_ok {
                // The AD bit: header byte 3, 0x20.
                out[3] |= 0x20;
            }
            let _ = sock.send_to(&out[..size], from).await;
        }
    });
    (addr, asked)
}

/// The (AD, DO, CD) bits of the questions for `name` `qtype` that `asked` holds, in order.
fn asked_bits(asked: &Asked, name: &str, qtype: u16) -> Vec<(bool, bool, bool)> {
    let wire = NameBuf::from_presentation(name).unwrap();
    asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(n, t, _)| *n == wire.as_wire() && *t == qtype)
        .map(|(_, _, bits)| *bits)
        .collect()
}

/// REQ: DNS-011 (ADR-222) — with validation off, every query forwarded asks the upstream for the AD
/// bit (RFC 6840 §5.7), and the upstream's AD bit reaches each client that set DO or AD (§5.8),
/// with or without an OPT record, and with CD too, in front of an upstream that sets AD only when
/// the query has DO or AD. A client that set neither (with or without CD) gets no AD. Only that bit
/// of the client's header depends on it; CD and DO are passed on as before.
#[tokio::test]
async fn dns_011_dnssec_off_asks_the_upstream_for_ad() {
    let shapes = [
        ("AD only", AD_ONLY),
        ("AD only, no OPT", AD_ONLY_NO_OPT),
        ("DO only", DO_ONLY),
        ("DO and AD", DO_AND_AD),
        ("neither", NEITHER),
        ("CD and DO", CD_AND_DO),
        ("AD and CD", AD_AND_CD),
        ("CD only", CD_ONLY),
    ];
    let mut got = Vec::new();
    for (id, (what, shape)) in (1u16..).zip(shapes) {
        let (up, asked) = rfc6840_upstream().await;
        let p = pipeline_in_mode(up, Duration::from_secs(2), None, "");
        let (resp, at_once) = answer(&p, &shaped_query("shape.example", rtype::A, id, shape)).await;
        assert!(!at_once, "{what}: a miss");
        let bits = asked_bits(&asked, "shape.example", rtype::A);
        let flags = [resp[2], resp[3]];
        eprintln!("{what}: the upstream got (AD, DO, CD) {bits:?}; served {flags:02x?}");
        got.push((what, bits, flags));
    }
    let cd = 0x10;
    assert_eq!(
        got,
        [
            ("AD only", vec![(true, false, false)], WITH_AD),
            ("AD only, no OPT", vec![(true, false, false)], WITH_AD),
            ("DO only", vec![(true, true, false)], WITH_AD),
            ("DO and AD", vec![(true, true, false)], WITH_AD),
            ("neither", vec![(true, false, false)], NO_AD),
            (
                "CD and DO",
                vec![(true, true, true)],
                [WITH_AD[0], WITH_AD[1] | cd]
            ),
            (
                "AD and CD",
                vec![(true, false, true)],
                [WITH_AD[0], WITH_AD[1] | cd]
            ),
            (
                "CD only",
                vec![(true, false, true)],
                [NO_AD[0], NO_AD[1] | cd]
            ),
        ],
        "for each client: the (AD, DO, CD) bits of the query the upstream got, and the flag bytes \
         of the answer"
    );
}

/// REQ: DNS-011, DNS-006 (ADR-222) — with validation off, whether a client gets the upstream's AD
/// bit doesn't depend on which client asked first: a name asked by a client that set neither DO nor
/// AD and then by one that set AD only (one cache entry for both), and the other way round. The
/// upstream is asked once; AD only for the client that set AD.
#[tokio::test]
async fn dns_011_dnssec_off_ad_does_not_depend_on_who_asked_first() {
    let mut got = Vec::new();
    for (what, first, second) in [
        ("neither, then AD only", NEITHER, AD_ONLY),
        ("AD only, then neither", AD_ONLY, NEITHER),
    ] {
        let (up, asked) = rfc6840_upstream().await;
        let p = pipeline_in_mode(up, Duration::from_secs(2), None, "");
        let (a, _) = answer(&p, &shaped_query("order.example", rtype::A, 1, first)).await;
        let (b, at_once) = answer(&p, &shaped_query("order.example", rtype::A, 2, second)).await;
        let questions = asked_bits(&asked, "order.example", rtype::A).len();
        got.push((what, has_ad(&a), has_ad(&b), at_once, questions));
    }
    assert_eq!(
        got,
        [
            ("neither, then AD only", false, true, true, 1),
            ("AD only, then neither", true, false, true, 1),
        ],
        "for each order: AD on the first answer and on the second, whether the second came from \
         the cache, and the questions the upstream got"
    );
}

/// What `p` answers a client of `shape` for `name` `qtype`, asked twice: whether each answer has
/// AD, whether the second came from the cache, and the first answer's flag bytes.
async fn shaped_twice(
    p: &Arc<Pipeline>,
    name: &str,
    qtype: u16,
    shape: Shape,
) -> ([bool; 2], bool, [u8; 2]) {
    let (first, at_once) = answer(p, &shaped_query(name, qtype, 1, shape)).await;
    assert!(!at_once, "{name}: a miss");
    let (cached, at_once) = answer(p, &shaped_query(name, qtype, 2, shape)).await;
    for resp in [&first, &cached] {
        assert_eq!(summarize(resp).unwrap().rcode, rcode::NOERROR, "{name}");
    }
    (
        [has_ad(&first), has_ad(&cached)],
        at_once,
        [first[2], first[3]],
    )
}

/// REQ: DNS-011 (ADR-098, ADR-222) — with validation on, an answer not validated here never carries
/// AD to a client that set AD without DO, whatever the upstream set, neither when it is served nor
/// later from the cache. In front of an upstream that sets AD when the query has DO or AD (every
/// query it gets from Wayline asks for AD):
/// - (a) a name under a zone proven unsigned, in `validate`;
/// - (b) a validation that left nothing to serve, in `permissive` (a NODATA these upstreams can't
///   prove with the real root's keys);
/// - (c) an answer that isn't secure, served in `permissive` (an address these upstreams can't
///   prove);
/// - (d) a client that sets CD too, in `validate`;
/// - (e) a name under a negative trust anchor;
/// - (f) a name under a route with `dnssec_nta = true`.
#[tokio::test]
async fn dns_011_with_validation_on_unvalidated_answers_never_carry_ad_for_ad_only_clients() {
    let validate = Some("validate");
    let budget = Duration::from_secs(2);
    let nta = "negative_trust_anchors = [\"corp.example\"]\n";
    let route = "[[route]]\nmatch_suffix = [\"lan.example\"]\nupstream_group = \"default\"\n\
                 dnssec_nta = true\n";
    let cases = [
        ("a", validate, "", "www.unsigned.example", rtype::A, AD_ONLY),
        (
            "b",
            Some("permissive"),
            "",
            "nodata.example",
            rtype::AAAA,
            AD_ONLY,
        ),
        (
            "c",
            Some("permissive"),
            "",
            "unproven.example",
            rtype::A,
            AD_ONLY,
        ),
        ("d", validate, "", "checking.example", rtype::A, AD_AND_CD),
        ("e", validate, nta, "www.corp.example", rtype::A, AD_ONLY),
        ("f", validate, route, "www.lan.example", rtype::A, AD_ONLY),
    ];
    let mut got = Vec::new();
    for (case, mode, extra, name, qtype, shape) in cases {
        let (up, asked) = rfc6840_upstream().await;
        let p = pipeline_in_mode(up, budget, mode, extra);
        if case == "a" {
            let state = p.state.load_full();
            let group = state.router.group("default").unwrap();
            let dnssec = p.dnssec.load_full().unwrap();
            dnssec
                .validator
                .remember_unsigned_zone_for_tests(group, "unsigned.example");
        }
        let (ad, at_once, flags) = shaped_twice(&p, name, qtype, shape).await;
        let bits = asked_bits(&asked, name, qtype);
        eprintln!("({case}) {name}: the upstream got (AD, DO, CD) {bits:?}; served {flags:02x?}");
        got.push((case, ad, at_once, bits.len(), flags));
    }
    // With CD, the upstream's answer (and so ours) has CD set too.
    let cd = 0x10;
    assert_eq!(
        got,
        [
            ("a", [false, false], true, 1, NO_AD),
            ("b", [false, false], true, 2, NO_AD),
            ("c", [false, false], true, 1, NO_AD),
            ("d", [false, false], true, 1, [NO_AD[0], NO_AD[1] | cd]),
            ("e", [false, false], true, 1, NO_AD),
            ("f", [false, false], true, 1, NO_AD),
        ],
        "for (a) to (f): AD on the answer served and on the one from the cache, whether the second \
         came from the cache, the questions of its name and type the upstream got (the fetch's, \
         or the validator's and the fetch's), and the served answer's flag bytes"
    );
}

/// Whether `p`'s cache holds an answer for `name`.
fn cached(p: &Pipeline, name: &str) -> bool {
    let n = NameBuf::from_presentation(name).unwrap();
    !p.cache.inspect(&n, Instant::now()).is_empty()
}

/// REQ: DNS-011, DNS-009 (ADR-098) — answers cached under one DNSSEC setting don't outlive a change
/// of it: a change of mode (off to `validate`, `permissive` to `validate`, `validate` to off)
/// drops the cache; a negative trust anchor that is removed, or added, drops the names under it,
/// and only them; the same setting again drops nothing.
#[tokio::test]
async fn dns_011_a_dnssec_change_drops_what_was_cached_under_the_old_setting() {
    let (up, _) = ad_upstream(rtype::A).await;
    let p = pipeline_in_mode(up, Duration::from_secs(2), None, "");
    let _ = answer(&p, &typed_query("www.example", rtype::A, 1, false)).await;
    assert!(cached(&p, "www.example"), "cached with validation off");
    p.set_dnssec(&config(up, Some("validate"), ""));
    assert!(
        !cached(&p, "www.example"),
        "dropped when validation is turned on"
    );

    let nta = "negative_trust_anchors = [\"corp.example\"]\n";
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("validate"), nta);
    let _ = answer(&p, &typed_query("www.corp.example", rtype::A, 2, false)).await;
    // With CD: cached without validation, under no anchor.
    let _ = answer(&p, &typed_query("keep.example", rtype::A, 3, true)).await;
    assert!(cached(&p, "www.corp.example") && cached(&p, "keep.example"));
    p.set_dnssec(&config(up, Some("validate"), ""));
    assert_eq!(
        (cached(&p, "www.corp.example"), cached(&p, "keep.example")),
        (false, true),
        "the removed anchor's names, and only them"
    );
    p.set_dnssec(&config(up, Some("validate"), ""));
    assert!(cached(&p, "keep.example"), "the same setting drops nothing");

    // An anchor added drops the names under it (cached with CD before), and only them.
    let _ = answer(&p, &typed_query("www.corp.example", rtype::A, 4, true)).await;
    assert!(cached(&p, "www.corp.example"));
    p.set_dnssec(&config(up, Some("validate"), nta));
    assert_eq!(
        (cached(&p, "www.corp.example"), cached(&p, "keep.example")),
        (false, true),
        "the added anchor's names, and only them"
    );

    // The other changes of mode: `permissive` to `validate`, then `validate` to off.
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("permissive"), "");
    let _ = answer(&p, &typed_query("first.example", rtype::A, 5, true)).await;
    assert!(cached(&p, "first.example"));
    p.set_dnssec(&config(up, Some("validate"), ""));
    assert!(!cached(&p, "first.example"), "permissive to validate");
    let _ = answer(&p, &typed_query("second.example", rtype::A, 6, true)).await;
    assert!(cached(&p, "second.example"));
    p.set_dnssec(&config(up, None, ""));
    assert!(!cached(&p, "second.example"), "validate to off");
}

/// A trust anchors file's line for an Ed25519 key (algorithm 15) of 32 bytes of 0x11 (`one`) or
/// 0x22: it parses; nothing validates with it.
fn anchor_line(one: bool) -> String {
    let key = if one {
        format!("{}ERE=", "ERER".repeat(10))
    } else {
        format!("{}IiI=", "IiIi".repeat(10))
    };
    format!(". 3600 IN DNSKEY 257 3 15 {key}\n")
}

/// Whether `name`, answered to a client that sets CD (so cached without validation), is still
/// cached after `p` reloads `cfg`.
async fn kept_across(
    p: &Arc<Pipeline>,
    name: &str,
    id: u16,
    cfg: &wayline_config::Config,
) -> bool {
    let _ = answer(p, &typed_query(name, rtype::A, id, true)).await;
    assert!(cached(p, name), "{name}: cached first");
    p.set_dnssec(cfg);
    cached(p, name)
}

/// REQ: DNS-011, DNS-009 — a reload that changes the trust anchors flushes the answer cache like a
/// change of mode: a trust anchors file set in place of the built-in anchors, the key in it
/// changed, and the file left out again; the same file with the same key, and the built-in anchors
/// again, drop nothing.
#[tokio::test]
async fn dns_011_a_change_of_trust_anchors_drops_the_cache() {
    let (up, _) = ad_upstream(rtype::A).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("root.key");
    std::fs::write(&path, anchor_line(true)).unwrap();
    let file = format!("trust_anchors_file = \"{}\"\n", path.display());
    let p = pipeline_in_mode(up, Duration::from_secs(2), Some("validate"), "");
    let with_file = config(up, Some("validate"), &file);
    let built_in = config(up, Some("validate"), "");
    let mut got = vec![(
        "a file",
        kept_across(&p, "one.example", 1, &with_file).await,
    )];
    assert_eq!(
        p.dnssec.load_full().unwrap().validator.anchor_count(),
        1,
        "the file's key is in use"
    );
    got.push((
        "the same file",
        kept_across(&p, "two.example", 2, &with_file).await,
    ));
    std::fs::write(&path, anchor_line(false)).unwrap();
    got.push((
        "another key in it",
        kept_across(&p, "three.example", 3, &with_file).await,
    ));
    got.push((
        "no file",
        kept_across(&p, "four.example", 4, &built_in).await,
    ));
    got.push((
        "no file again",
        kept_across(&p, "five.example", 5, &built_in).await,
    ));
    assert_eq!(
        got,
        [
            ("a file", false),
            ("the same file", true),
            ("another key in it", false),
            ("no file", false),
            ("no file again", true),
        ],
        "for each reload: whether the answer cached before it is still cached"
    );
}

/// An upstream on 127.0.0.1 that answers as [`ad_upstream`] does (with AD), wakes `received` at
/// each question, and holds every answer until `release` has permits.
async fn held_upstream() -> (SocketAddr, Arc<tokio::sync::Notify>, Arc<Semaphore>) {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    let received = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let (got, gate) = (Arc::clone(&received), Arc::clone(&release));
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(question) = parse_query(&buf[..len]) else {
                continue;
            };
            let mut out = [0u8; 512];
            let mut reply = ResponseBuilder::new(&question, &mut out, rcode::NOERROR).unwrap();
            if question.qtype == rtype::A {
                reply.answer_a(60, Ipv4Addr::new(192, 0, 2, 8)).unwrap();
            } else {
                reply.authority_soa(60).unwrap();
            }
            let size = reply.finish(None).unwrap();
            // The AD bit: header byte 3, 0x20.
            out[3] |= 0x20;
            got.notify_one();
            let (bytes, sock, gate) = (out[..size].to_vec(), Arc::clone(&sock), Arc::clone(&gate));
            tokio::spawn(async move {
                // Held until released (a permit is taken and given back, so it stays open).
                let _open = gate.acquire().await;
                let _ = sock.send_to(&bytes, from).await;
            });
        }
    });
    (addr, received, release)
}

/// REQ: DNS-011, DNS-009 (ADR-098) — an answer still being fetched when the DNSSEC setting changes
/// is served, and not cached: the reload's change happens while the upstream holds the answer,
/// which is then released.
/// - (i) validation turned on (off to `validate`): the answer carries the upstream's AD;
/// - (ii) `permissive` to `validate`: the answer that `permissive` would cache;
/// - (iii) a negative trust anchor removed while a name under it is fetched.
#[tokio::test]
async fn dns_011_an_answer_fetched_across_a_dnssec_change_is_not_cached() {
    let nta = "negative_trust_anchors = [\"corp.example\"]\n";
    let cases = [
        (None, "", "on.example"),
        (Some("permissive"), "", "strict.example"),
        (Some("validate"), nta, "www.corp.example"),
    ];
    let mut got = Vec::new();
    for (mode, extra, name) in cases {
        let (up, received, release) = held_upstream().await;
        let p = pipeline_in_mode(up, Duration::from_secs(2), mode, extra);
        let client = {
            let (p, req) = (Arc::clone(&p), typed_query(name, rtype::A, 1, false));
            tokio::spawn(async move { answer(&p, &req).await })
        };
        received.notified().await;
        p.set_dnssec(&config(up, Some("validate"), ""));
        release.add_permits(1_000);
        let (resp, at_once) = client.await.unwrap();
        got.push((name, at_once, summarize(&resp).is_ok(), cached(&p, name)));
    }
    assert_eq!(
        got,
        [
            ("on.example", false, true, false),
            ("strict.example", false, true, false),
            ("www.corp.example", false, true, false),
        ],
        "for each change: the name, whether it was answered at once, whether it was answered, and \
         whether it is cached"
    );
}
