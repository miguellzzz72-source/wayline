//! UPS-001/005/006 against in-process fake upstreams, plus the T1.5 chaos acceptance test.

#![allow(
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayline_proto::{NameBuf, ResponseBuilder, parse_query, rcode, rtype, summarize};
use wayline_upstream::health::{Admission, Breaker};
use wayline_upstream::{Endpoint, Group, Question, Strategy, Upstream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

#[derive(Clone, Copy)]
enum Fake {
    /// Answers A 192.0.2.<tag>, after `delay`.
    Healthy {
        tag: u8,
        delay: Duration,
    },
    ServFail,
    /// Never answers.
    Blackhole,
    /// Answers over UDP with TC=1 and properly over TCP on the same port.
    Truncating,
    /// Answers over UDP with TC=1; over TCP it reads the query and never answers.
    TruncatingSilentTcp,
    /// Answers A 192.0.2.1 at once, except names whose first label is `slow`, which it
    /// answers after `delay` (a name it has to resolve itself, under a cached-answer EWMA).
    SlowName {
        delay: Duration,
    },
    /// Answers A 192.0.2.<tag> after `base`, and names whose first label is `slow` after
    /// `slow`: a public resolver with its own cached-answer latency.
    Paced {
        tag: u8,
        base: Duration,
        slow: Duration,
    },
    /// Never answers names that start with `dead` (a zone whose servers drop every query) and
    /// answers the others, the root's NS included, at once: an upstream that is up.
    DeadNames,
    /// Answers REFUSED to the root's NS (what a health check asks) and everything else at once: a
    /// forward that answers only names, which the docs say to make a stub zone.
    RefusesRoot,
    /// Answers the error code to names whose first label starts with `bad` (no records), and
    /// NOERROR to the others: a forward that says no to some names (FORMERR, NOTIMP, ...).
    BadNames(u16),
}

fn answer(req: &[u8], rc: u16, tag: u8, tc: bool) -> Option<Vec<u8>> {
    let q = parse_query(req).ok()?;
    let mut out = [0u8; 512];
    let mut b = ResponseBuilder::new(&q, &mut out, rc).ok()?;
    if rc == rcode::NOERROR && !tc {
        b.answer_a(300, Ipv4Addr::new(192, 0, 2, tag)).ok()?;
    }
    let len = b.finish(None).ok()?;
    if tc {
        out[2] |= 0x02;
    }
    Some(out[..len].to_vec())
}

/// Starts a fake upstream on 127.0.0.1 and returns its UDP address.
async fn fake(kind: Fake) -> SocketAddr {
    // The truncating fake needs TCP on the same port as UDP: a random UDP port's TCP twin can
    // be taken by something else, so try a few.
    let mut bound = None;
    for _ in 0..50 {
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        if !matches!(kind, Fake::Truncating | Fake::TruncatingSilentTcp) {
            bound = Some((sock, None));
            break;
        }
        if let Ok(tcp) = TcpListener::bind(addr).await {
            bound = Some((sock, Some(tcp)));
            break;
        }
    }
    let (sock, tcp) = bound.unwrap();
    let sock = Arc::new(sock);
    let addr = sock.local_addr().unwrap();
    if let Some(tcp) = tcp {
        tokio::spawn(async move {
            while let Ok((mut s, _)) = tcp.accept().await {
                tokio::spawn(async move {
                    let mut len = [0u8; 2];
                    s.read_exact(&mut len).await.ok()?;
                    let mut req = vec![0; usize::from(u16::from_be_bytes(len))];
                    s.read_exact(&mut req).await.ok()?;
                    if matches!(kind, Fake::TruncatingSilentTcp) {
                        // Keep the connection open, and never answer.
                        std::future::pending::<()>().await;
                    }
                    let resp = answer(&req, rcode::NOERROR, 99, false)?;
                    let mut framed = (resp.len() as u16).to_be_bytes().to_vec();
                    framed.extend(resp);
                    s.write_all(&framed).await.ok()
                });
            }
        });
    }
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
            let req = buf[..n].to_vec();
            let sock = Arc::clone(&sock);
            tokio::spawn(async move {
                let resp = match kind {
                    Fake::Healthy { tag, delay } => {
                        tokio::time::sleep(delay).await;
                        answer(&req, rcode::NOERROR, tag, false)
                    }
                    Fake::ServFail => answer(&req, rcode::SERVFAIL, 0, false),
                    Fake::Blackhole => None,
                    Fake::Truncating | Fake::TruncatingSilentTcp => {
                        answer(&req, rcode::NOERROR, 0, true)
                    }
                    Fake::SlowName { delay } => {
                        if req.get(12..17) == Some(b"\x04slow".as_slice()) {
                            tokio::time::sleep(delay).await;
                        }
                        answer(&req, rcode::NOERROR, 1, false)
                    }
                    Fake::Paced { tag, base, slow } => {
                        let slow_name = req.get(12..17) == Some(b"\x04slow".as_slice());
                        tokio::time::sleep(if slow_name { slow } else { base }).await;
                        answer(&req, rcode::NOERROR, tag, false)
                    }
                    Fake::DeadNames => {
                        if req.get(13..17) == Some(b"dead".as_slice()) {
                            None
                        } else {
                            answer(&req, rcode::NOERROR, 1, false)
                        }
                    }
                    Fake::RefusesRoot => {
                        if req.get(12) == Some(&0) {
                            answer(&req, rcode::REFUSED, 0, false)
                        } else {
                            answer(&req, rcode::NOERROR, 1, false)
                        }
                    }
                    Fake::BadNames(rc) => {
                        if req.get(13..16) == Some(b"bad".as_slice()) {
                            answer(&req, rc, 0, false)
                        } else {
                            answer(&req, rcode::NOERROR, 1, false)
                        }
                    }
                };
                if let Some(r) = resp {
                    let _ = sock.send_to(&r, peer).await;
                }
            });
        }
    });
    addr
}

fn upstream(id: u16, addr: SocketAddr, weight: u32) -> Arc<Upstream> {
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    Arc::new(Upstream::new(id, format!("u{id}"), ep, Duration::from_millis(400), weight).unwrap())
}

fn question(name: &str) -> Question {
    Question {
        name: NameBuf::from_presentation(name).unwrap(),
        qtype: rtype::A,
        qclass: 1,
        dnssec_ok: false,
        checking_disabled: false,
        client_subnet: 0,
    }
}

fn answer_tag(bytes: &[u8]) -> u8 {
    // Last byte of the single A record.
    bytes[bytes.len() - 1]
}

const HEALTHY: Fake = Fake::Healthy {
    tag: 1,
    delay: Duration::ZERO,
};

#[tokio::test]
async fn ups_001_udp_exchange_validates_and_tc_falls_back_to_tcp() {
    let up = upstream(1, fake(HEALTHY).await, 1);
    let resp = up
        .exchange(&question("example.com"), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(summarize(&resp).unwrap().answers, 1);

    let tc = upstream(2, fake(Fake::Truncating).await, 1);
    let resp = tc
        .exchange(&question("big.example"), Duration::from_secs(1))
        .await
        .unwrap();
    assert!(!wayline_proto::header::flags(&resp).tc());
    assert_eq!(answer_tag(&resp), 99, "answer came over TCP");
}

#[tokio::test]
async fn ups_005_failover_prefers_first_healthy_member() {
    let a = upstream(1, fake(HEALTHY).await, 1);
    let b = upstream(
        2,
        fake(Fake::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    let g = Group::new("default", vec![a, b], Strategy::Failover);
    for _ in 0..10 {
        let ans = g
            .resolve(question("x.example"), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(ans.upstream_id, 1);
    }
}

#[tokio::test]
async fn ups_005_round_robin_and_weighted_distribute() {
    let a = upstream(1, fake(HEALTHY).await, 3);
    let b = upstream(
        2,
        fake(Fake::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    let rr = Group::new(
        "rr",
        vec![Arc::clone(&a), Arc::clone(&b)],
        Strategy::RoundRobin,
    );
    let mut counts = [0u32; 3];
    for _ in 0..40 {
        counts[usize::from(
            rr.resolve(question("x.example"), Duration::from_secs(2))
                .await
                .unwrap()
                .upstream_id,
        )] += 1;
    }
    assert_eq!((counts[1], counts[2]), (20, 20));

    let w = Group::new("w", vec![a, b], Strategy::Weighted);
    let mut counts = [0u32; 3];
    for _ in 0..40 {
        counts[usize::from(
            w.resolve(question("x.example"), Duration::from_secs(2))
                .await
                .unwrap()
                .upstream_id,
        )] += 1;
    }
    assert_eq!((counts[1], counts[2]), (30, 10), "smooth WRR 3:1");
}

#[tokio::test]
async fn ups_005_fastest_prefers_lower_latency() {
    let slow = upstream(
        1,
        fake(Fake::Healthy {
            tag: 1,
            delay: Duration::from_millis(30),
        })
        .await,
        1,
    );
    let fast = upstream(
        2,
        fake(Fake::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    let g = Group::new("f", vec![slow, fast], Strategy::Fastest);
    let mut fast_wins = 0;
    for _ in 0..50 {
        if g.resolve(question("x.example"), Duration::from_secs(2))
            .await
            .unwrap()
            .upstream_id
            == 2
        {
            fast_wins += 1;
        }
    }
    assert!(
        fast_wins >= 45,
        "fastest picked the fast upstream {fast_wins}/50 times"
    );
}

#[tokio::test]
async fn ups_005_parallel_races_and_first_answer_wins() {
    let slow = upstream(
        1,
        fake(Fake::Healthy {
            tag: 1,
            delay: Duration::from_millis(200),
        })
        .await,
        1,
    );
    let fast = upstream(
        2,
        fake(Fake::Healthy {
            tag: 2,
            delay: Duration::from_millis(5),
        })
        .await,
        1,
    );
    let g = Group::new("p", vec![slow, fast], Strategy::Parallel { fanout: 2 });
    let t = Instant::now();
    let ans = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(ans.upstream_id, 2);
    assert!(
        t.elapsed() < Duration::from_millis(150),
        "did not wait for the slow member"
    );
}

/// REQ: UPS-005, UPS-006 (ADR-013) — `failover` hedges like every strategy: a first member that
/// has not answered within its hedge delay (100 ms until it has a measured time) is not waited
/// for until its attempt timeout; the second member is asked as well and its answer wins, so it
/// sees a name the first member is only slow on.
///
/// What tells a hedge from a hand-over after a failure, without a clock: the first member never
/// answers and its attempt may run for a second (its `timeout_ms`, at the 1 s cap), so when the
/// query returns that attempt is still out and nothing has been recorded against the member. After
/// a failure the member's timeout would be recorded before the second member was asked.
#[tokio::test]
async fn ups_005_a_failover_group_hedges_a_slow_first_member_to_the_second() {
    let silent_addr = fake(Fake::Blackhole).await;
    let first = {
        let ep = Endpoint::parse(&format!("udp://{silent_addr}")).unwrap();
        Arc::new(Upstream::new(1, "u1".to_string(), ep, Duration::from_secs(1), 1).unwrap())
    };
    let second = upstream(
        2,
        fake(Fake::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    assert_eq!(
        first.hedge_delay(),
        Duration::from_millis(100),
        "no measured time yet: the hedge delay is 100 ms"
    );
    assert_eq!(first.attempt_timeout(), Duration::from_secs(1));

    let g = Group::new(
        "hedged",
        vec![Arc::clone(&first), Arc::clone(&second)],
        Strategy::Failover,
    );
    let ans = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::NOERROR);
    assert_eq!(ans.upstream_id, 2, "the hedge to the second member won");
    assert_eq!(answer_tag(&ans.bytes), 2);
    assert_eq!(
        ans.attempts, 2,
        "the first member was asked, then the second"
    );
    assert_eq!(
        first.health.snapshot().requests,
        0,
        "the first member's attempt was still out, not failed, when the second answered"
    );

    // The first member's attempt finishes in the background and is recorded then.
    wait_until("the first member's attempt is recorded", 5, || {
        first.health.snapshot().requests == 1
    })
    .await;
    assert_eq!(timeouts_of(&first), 1);
    assert_eq!(first.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(second.health.snapshot().breaker, Breaker::Closed);
}

#[tokio::test]
async fn ups_006_servfail_retries_next_member_and_is_kept_as_fallback() {
    let bad = upstream(1, fake(Fake::ServFail).await, 1);
    let good = upstream(2, fake(HEALTHY).await, 1);
    let g = Group::new("g", vec![Arc::clone(&bad), good], Strategy::Failover);
    let ans = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(ans.upstream_id, 2);
    assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::NOERROR);

    let only_bad = Group::new("b", vec![bad], Strategy::Failover);
    let ans = only_bad
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        summarize(&ans.bytes).unwrap().rcode,
        rcode::SERVFAIL,
        "upstream SERVFAIL passed through"
    );
}

#[tokio::test]
async fn ups_006_all_dead_still_attempts_and_reports() {
    let dead = upstream(1, fake(Fake::Blackhole).await, 1);
    let g = Group::new("d", vec![dead], Strategy::Failover);
    let err = g
        .resolve(question("x.example"), Duration::from_millis(600))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("attempt") || err.to_string().contains("budget"),
        "{err}"
    );
}

/// An upstream with the default `timeout_ms` (400 ms).
fn upstream_default(id: u16, addr: SocketAddr) -> Arc<Upstream> {
    upstream(id, addr, 1)
}

/// Brings each member's EWMA down to the fast, cached answers most queries get.
async fn warm(g: &Group) {
    for m in g.members() {
        let one = Group::new("warm", vec![Arc::clone(m)], Strategy::Failover);
        for i in 0..30 {
            one.resolve(question(&format!("w{i}.example")), Duration::from_secs(2))
                .await
                .unwrap();
        }
        assert!(
            m.attempt_timeout() < Duration::from_millis(600),
            "{:?}",
            m.attempt_timeout()
        );
    }
}

/// REQ: UPS-006 (ADR-165, issue #35) — a group of one: a name the upstream needs 600 ms for
/// is answered, not cut off at the adaptive 3 × EWMA + 50 ms (or the default 400 ms `timeout_ms`)
/// and turned into SERVFAIL.
#[tokio::test]
async fn ups_006_single_member_waits_for_a_slow_answer() {
    let up = upstream_default(
        1,
        fake(Fake::SlowName {
            delay: Duration::from_millis(600),
        })
        .await,
    );
    let g = Group::new("one", vec![up], Strategy::Failover);
    // The adaptive timeout is now below the slow answer (`warm` checks).
    warm(&g).await;
    let a = g
        .resolve(question("slow.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(summarize(&a.bytes).unwrap().rcode, rcode::NOERROR);
    assert_eq!(answer_tag(&a.bytes), 1);
    assert_eq!(a.attempts, 1, "answered by its one attempt, not a retry");
    // The query's budget still bounds it.
    let t = Instant::now();
    let err = g
        .resolve(question("slow.example"), Duration::from_millis(150))
        .await
        .unwrap_err();
    assert!(
        t.elapsed() < Duration::from_millis(280),
        "{err}: {:?}",
        t.elapsed()
    );
}

/// REQ: UPS-006 (ADR-165) — with several members, the earlier ones keep the adaptive timeout
/// (hedging moves on from them) and the last healthy one waits for the slow answer.
#[tokio::test]
async fn ups_006_last_healthy_member_waits_for_a_slow_answer() {
    let slow = Fake::SlowName {
        delay: Duration::from_millis(600),
    };
    let a = upstream_default(1, fake(slow).await);
    let b = upstream_default(2, fake(slow).await);
    let g = Group::new("two", vec![a, b], Strategy::Failover);
    warm(&g).await;
    let ans = g
        .resolve(question("slow.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::NOERROR);
    assert_eq!(
        ans.upstream_id, 2,
        "the first member was cut off at its adaptive timeout"
    );
}

/// REQ: UPS-005, UPS-006 (ADR-165) — `parallel` starts its members together, so none has
/// anyone to hand over to: the faster one isn't cut off at its adaptive timeout on a name it has
/// to resolve itself (its answer would be thrown away, the client would wait for the slower
/// member, and a timeout would be counted against an upstream that was only resolving). The
/// slower one isn't cut off either. Before, whichever member the EWMA order (or its 5%
/// exploration) put first was cut off and had a timeout counted against it, so checking both
/// members makes the test fail without the change every time, not only when the faster one
/// happens to be first.
#[tokio::test]
async fn ups_005_parallel_members_each_wait_for_a_slow_answer() {
    use wayline_upstream::health::Outcome;
    let timeouts = |u: &Upstream| {
        let s = u.health.snapshot();
        Outcome::FAILURES
            .iter()
            .zip(s.failures_by_kind)
            .find(|(x, _)| **x == Outcome::Timeout)
            .map_or(0, |(_, n)| n)
    };
    // Like two public resolvers: the faster answers cached names at once and a cold one in
    // 300 ms; the other answers 20 ms later and the cold name in 700 ms.
    let fast = upstream_default(
        1,
        fake(Fake::Paced {
            tag: 1,
            base: Duration::ZERO,
            slow: Duration::from_millis(300),
        })
        .await,
    );
    let slower = upstream_default(
        2,
        fake(Fake::Paced {
            tag: 2,
            base: Duration::from_millis(20),
            slow: Duration::from_millis(700),
        })
        .await,
    );
    let g = Group::new(
        "p",
        vec![Arc::clone(&fast), Arc::clone(&slower)],
        Strategy::Parallel { fanout: 2 },
    );
    warm(&g).await;
    assert!(
        fast.attempt_timeout() < Duration::from_millis(300),
        "the adaptive timeout is below the cold answer: {:?}",
        fast.attempt_timeout()
    );
    let before = (timeouts(&fast), timeouts(&slower));
    let slower_outcomes = slower.health.snapshot().requests;
    let t = Instant::now();
    let ans = g
        .resolve(question("slow.example"), Duration::from_secs(2))
        .await
        .unwrap();
    let took = t.elapsed();
    // The slower member's attempt goes on in the background: wait (bounded) for its outcome.
    let until = Instant::now() + Duration::from_secs(3);
    while slower.health.snapshot().requests == slower_outcomes && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        ans.upstream_id, 1,
        "the faster member's answer was used, not cut off at its adaptive timeout"
    );
    assert_eq!(answer_tag(&ans.bytes), 1);
    assert!(
        took < Duration::from_millis(600),
        "did not wait for the slower member: {took:?}"
    );
    assert_eq!(
        (timeouts(&fast), timeouts(&slower)),
        before,
        "no timeout counted against either member (faster, slower)"
    );
}

fn p99(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[(v.len() * 99 / 100).min(v.len() - 1)]
}

async fn run_load(g: &Group, n: usize) -> (Vec<Duration>, usize) {
    let mut lat = Vec::with_capacity(n);
    let mut failures = 0;
    for i in 0..n {
        let t = Instant::now();
        match g
            .resolve(question(&format!("q{i}.example")), Duration::from_secs(2))
            .await
        {
            Ok(a) if summarize(&a.bytes).is_ok_and(|s| s.rcode == rcode::NOERROR) => {}
            _ => failures += 1,
        }
        lat.push(t.elapsed());
    }
    (lat, failures)
}

/// T1.5 AC: one upstream at 100% loss → no client-visible failures; p99 within 1.5× of the
/// healthy baseline. (In-process stand-in for the toxiproxy chaos test, which needs Docker.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ups_006_chaos_one_upstream_blackholed() {
    const N: usize = 1000;
    let healthy_addr = fake(HEALTHY).await;
    let baseline = Group::new(
        "base",
        vec![upstream(1, healthy_addr, 1)],
        Strategy::Fastest,
    );
    let (base_lat, base_fail) = run_load(&baseline, N).await;
    assert_eq!(base_fail, 0);
    let base_p99 = p99(base_lat);

    for strategy in [
        Strategy::Fastest,
        Strategy::Failover,
        Strategy::RoundRobin,
        Strategy::Parallel { fanout: 2 },
    ] {
        // Latency on shared CI runners is noisy: a strategy passes if one of three measurements
        // (each against a fresh baseline) is within bounds. Failures must be zero every time.
        let mut results = Vec::new();
        for attempt in 0..3 {
            let base_p99 = if attempt == 0 {
                base_p99
            } else {
                p99(run_load(&baseline, N).await.0)
            };
            let dead = upstream(10, fake(Fake::Blackhole).await, 1);
            let live = upstream(11, healthy_addr, 1);
            let g = Group::new("chaos", vec![dead, live], strategy);
            let (lat, failures) = run_load(&g, N).await;
            let chaos_p99 = p99(lat);
            println!(
                "{strategy:?} #{attempt}: baseline p99 {base_p99:?}, chaos p99 {chaos_p99:?}, failures {failures}"
            );
            assert_eq!(failures, 0, "{strategy:?}: client-visible failures");
            // 1.5× plus 1 ms absolute slack for scheduler noise.
            let limit = base_p99.mul_f64(1.5) + Duration::from_millis(1);
            if chaos_p99 <= limit {
                results.clear();
                break;
            }
            results.push(format!("p99 {chaos_p99:?} > {limit:?}"));
        }
        assert!(results.is_empty(), "{strategy:?}: {results:?}");
    }
}

/// REQ: UPS-006, OBS-011 — what went wrong is counted by kind, not only as "failure".
#[tokio::test]
async fn ups_006_failure_kinds_are_counted() {
    use wayline_upstream::health::Outcome;
    let kind = |u: &Upstream, k: Outcome| {
        let s = u.health.snapshot();
        Outcome::FAILURES
            .iter()
            .zip(s.failures_by_kind)
            .find(|(x, _)| **x == k)
            .map_or(0, |(_, n)| n)
    };
    let bad = upstream(1, fake(Fake::ServFail).await, 1);
    let _ = bad
        .exchange(&question("x.example"), Duration::from_millis(400))
        .await;
    let dead = upstream(2, fake(Fake::Blackhole).await, 1);
    let _ = dead
        .exchange(&question("x.example"), Duration::from_millis(100))
        .await;
    assert_eq!(
        (kind(&bad, Outcome::ServFail), kind(&bad, Outcome::Timeout)),
        (1, 0)
    );
    assert_eq!(
        (
            kind(&dead, Outcome::Timeout),
            kind(&dead, Outcome::ServFail)
        ),
        (1, 0)
    );
    assert_eq!(dead.health.snapshot().failures, 1);
}

/// REQ: UPS-006 — a healthy upstream that answers SERVFAIL (a broken domain a browser keeps
/// retrying) stays in service, with its real latency; a dead one is benched after three.
#[tokio::test]
async fn ups_006_servfail_is_an_answer_not_a_dead_upstream() {
    let timeout = Duration::from_millis(500);
    let healthy = upstream(1, fake(Fake::ServFail).await, 1);
    for _ in 0..5 {
        let _ = healthy.exchange(&question("broken.example"), timeout).await;
    }
    let s = healthy.health.snapshot();
    assert_eq!((s.failures, s.breaker), (5, Breaker::Closed));
    assert_eq!(healthy.health.consecutive_failures(), 0);
    assert!(
        healthy.health.ewma().unwrap() < timeout / 2,
        "SERVFAIL is recorded at its real latency, not the timeout: {:?}",
        healthy.health.ewma()
    );
    let dead = upstream(2, fake(Fake::Blackhole).await, 1);
    for _ in 0..3 {
        let _ = dead
            .exchange(&question("x.example"), Duration::from_millis(50))
            .await;
    }
    assert_eq!(dead.health.snapshot().breaker, Breaker::Open);
}

/// How many of an upstream's attempts ended as `k`.
fn failures_of(u: &Upstream, k: wayline_upstream::health::Outcome) -> u64 {
    wayline_upstream::health::Outcome::FAILURES
        .iter()
        .zip(u.health.snapshot().failures_by_kind)
        .find(|(x, _)| **x == k)
        .map_or(0, |(_, n)| n)
}

/// REQ: UPS-006 (ADR-266) — a forward that answers FORMERR or NOTIMP (any error code that is not
/// SERVFAIL or REFUSED) to three names one after another is up and says no, as one that answers
/// SERVFAIL is: it stays closed with no failure in a row and a real latency, and its answers are
/// still errors by kind (`other_rcode`).
#[tokio::test]
async fn ups_006_formerr_from_a_forwarder_is_an_answer_not_a_dead_upstream() {
    use wayline_upstream::health::Outcome;
    let timeout = Duration::from_millis(500);
    for rc in [rcode::FORMERR, rcode::NOTIMP] {
        let up = upstream(1, fake(Fake::BadNames(rc)).await, 1);
        for i in 0..3 {
            let resp = up
                .exchange(&question(&format!("bad{i}.example")), timeout)
                .await
                .unwrap();
            assert_eq!(summarize(&resp).unwrap().rcode, rc, "answered as asked");
        }
        let s = up.health.snapshot();
        assert_eq!(
            (s.failures, s.breaker),
            (3, Breaker::Closed),
            "rcode {rc}: {s:?}"
        );
        assert_eq!(up.health.consecutive_failures(), 0, "rcode {rc}");
        assert_eq!(s.opens, [0, 0], "rcode {rc}");
        assert_eq!(failures_of(&up, Outcome::OtherRcode), 3, "rcode {rc}");
        assert!(
            up.health.ewma().unwrap() < timeout / 2,
            "rcode {rc}: recorded at its real latency, not the timeout: {:?}",
            up.health.ewma()
        );
    }
}

/// REQ: UPS-006 (ADR-266) — the rolling window still benches a forward that says FORMERR to
/// most of what it is asked: nine of them leave it closed, the tenth (ten samples, more than half
/// errors) opens it, by the rate. Three of ten, three after another and again, never do.
///
/// It runs under a log subscriber (`logged`) on purpose: this test opens a breaker within a few
/// milliseconds, and the opening's log line is a tracing callsite whose first use, on a thread
/// that has no subscriber while `obs_011_an_opening_is_counted_by_cause_and_logged_once` has
/// one on its own thread, caches "nobody listens" for that test too.
#[test]
fn ups_006_formerr_answers_open_by_the_rate_and_a_pattern_below_it_does_not() {
    let _ = logged(async {
        let timeout = Duration::from_millis(500);
        let up = upstream(1, fake(Fake::BadNames(rcode::FORMERR)).await, 1);
        for i in 0..9 {
            let _ = up
                .exchange(&question(&format!("bad{i}.example")), timeout)
                .await;
        }
        assert_eq!(up.health.snapshot().breaker, Breaker::Closed, "nine");
        assert_eq!(up.health.consecutive_failures(), 0);
        let _ = up.exchange(&question("bad9.example"), timeout).await;
        let s = up.health.snapshot();
        assert_eq!(s.breaker, Breaker::Open, "ten: {s:?}");
        assert_eq!(s.opens, [0, 1], "by the rate, not three in a row");

        // Three FORMERR, seven good ones, six times: 30 % of the window, never more than half.
        let up = upstream(2, fake(Fake::BadNames(rcode::FORMERR)).await, 1);
        for i in 0..60 {
            let name = if i % 10 < 3 { "bad" } else { "ok" };
            let _ = up
                .exchange(&question(&format!("{name}{i}.example")), timeout)
                .await;
        }
        let s = up.health.snapshot();
        assert_eq!((s.requests, s.failures), (60, 18));
        assert_eq!((s.breaker, s.opens), (Breaker::Closed, [0, 0]), "{s:?}");
        assert_eq!(up.health.consecutive_failures(), 0);
    });
}

/// REQ: UPS-006 (ADR-266) — what a group does with a member's FORMERR is the same as before
/// the member's health counted it as an answer: the next member is asked (its answer wins), the
/// first stays in its place, closed, and a group with no other member passes the FORMERR on as
/// the answer it has.
#[tokio::test]
async fn ups_006_a_members_formerr_hands_the_query_to_the_next_member_and_is_the_fallback() {
    let bad = upstream(1, fake(Fake::BadNames(rcode::FORMERR)).await, 1);
    let good = upstream(2, fake(HEALTHY).await, 1);
    let g = Group::new(
        "g",
        vec![Arc::clone(&bad), Arc::clone(&good)],
        Strategy::Failover,
    );
    for i in 0..5 {
        let ans = g
            .resolve(question(&format!("bad{i}.example")), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(ans.upstream_id, 2, "the next member answered");
        assert_eq!(ans.attempts, 2, "after the first one's FORMERR");
        assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::NOERROR);
    }
    assert_eq!(bad.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(bad.health.consecutive_failures(), 0);
    assert_eq!(
        failures_of(&bad, wayline_upstream::health::Outcome::OtherRcode),
        5
    );

    let only_bad = Group::new("b", vec![bad], Strategy::Failover);
    let ans = only_bad
        .resolve(question("bad9.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        summarize(&ans.bytes).unwrap().rcode,
        rcode::FORMERR,
        "the upstream's FORMERR passed through, as a SERVFAIL is"
    );
}

/// REQ: UPS-006 (ADR-013) — members with a `timeout_ms` under the hedge delay's 20 ms floor
/// answer the first lookup through them (no latency measured yet), in groups of one and two
/// and with each kind of first launch.
#[tokio::test]
async fn ups_006_short_timeout_member_answers_a_first_miss() {
    let addr = fake(HEALTHY).await;
    let short = |id: u16| {
        let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
        Arc::new(Upstream::new(id, format!("u{id}"), ep, Duration::from_millis(10), 1).unwrap())
    };
    for strategy in [
        Strategy::Failover,
        Strategy::Fastest,
        Strategy::Parallel { fanout: 2 },
    ] {
        for n in [1, 2] {
            let g = Group::new("short", (1..=n).map(short).collect(), strategy);
            let ans = g
                .resolve(question("x.example"), Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(
                summarize(&ans.bytes).unwrap().rcode,
                rcode::NOERROR,
                "{strategy:?}, {n} members"
            );
        }
    }
}

/// How many of an upstream's attempts timed out.
fn timeouts_of(u: &Upstream) -> u64 {
    use wayline_upstream::health::Outcome;
    let s = u.health.snapshot();
    Outcome::FAILURES
        .iter()
        .zip(s.failures_by_kind)
        .find(|(k, _)| **k == Outcome::Timeout)
        .map_or(0, |(_, n)| n)
}

/// Waits until `ok` holds, for at most `secs`.
async fn wait_until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !ok() {
        assert!(Instant::now() < until, "not met in time: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// REQ: UPS-006 (ADR-165) — a query that ends at its deadline with only a SERVFAIL in hand lets
/// the silent member's patient attempt finish in the background: its timeout is recorded, so
/// three such queries bench it. The client still gets the SERVFAIL at the deadline.
#[tokio::test]
async fn ups_006_silent_member_behind_a_servfail_is_benched() {
    let silent = upstream(1, fake(Fake::Blackhole).await, 1);
    let servfail = upstream(2, fake(Fake::ServFail).await, 1);
    let g = Group::new(
        "p",
        vec![Arc::clone(&silent), Arc::clone(&servfail)],
        Strategy::Parallel { fanout: 2 },
    );
    let budget = Duration::from_millis(300);
    for i in 0..3 {
        let t = Instant::now();
        let ans = g
            .resolve(question(&format!("q{i}.example")), budget)
            .await
            .unwrap();
        let took = t.elapsed();
        assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::SERVFAIL);
        assert!(
            took < budget + Duration::from_millis(150),
            "answered at the deadline: {took:?}"
        );
        wait_until("the silent member's attempt is recorded", 2, || {
            silent.health.snapshot().requests == i + 1
        })
        .await;
    }
    assert_eq!(timeouts_of(&silent), 3);
    assert_eq!(silent.health.snapshot().breaker, Breaker::Open);
    assert_eq!(servfail.health.snapshot().breaker, Breaker::Closed);
}

/// REQ: UPS-006 (ADR-165) — a dead sole upstream: each query waits for it up to the budget and
/// ends at its deadline, and the attempt's timeout is still recorded, so three queries bench it.
#[tokio::test]
async fn ups_006_dead_sole_upstream_is_benched() {
    let dead = upstream(1, fake(Fake::Blackhole).await, 1);
    let g = Group::new("one", vec![Arc::clone(&dead)], Strategy::Failover);
    let budget = Duration::from_millis(300);
    for i in 0..3 {
        let t = Instant::now();
        let err = g
            .resolve(question(&format!("q{i}.example")), budget)
            .await
            .unwrap_err();
        let took = t.elapsed();
        assert!(
            took < budget + Duration::from_millis(150),
            "{err}: answered at the deadline: {took:?}"
        );
        wait_until("the dead member's attempt is recorded", 2, || {
            dead.health.snapshot().requests == i + 1
        })
        .await;
    }
    assert_eq!(timeouts_of(&dead), 3);
    assert_eq!(dead.health.snapshot().breaker, Breaker::Open);
}

/// Opens `up`'s breaker with three timeouts recorded `ago`: its 10 s backoff runs out 10 s
/// after that. Each records the whole 400 ms `timeout_ms`, as a real timeout does, so the next
/// attempt's timeout (a check's too) is 400 ms, not one cut down to a few milliseconds.
fn bench(up: &Upstream, ago: Duration) {
    let then = Instant::now().checked_sub(ago).unwrap();
    for _ in 0..3 {
        up.health.record(false, Duration::from_millis(400), then);
    }
    assert_eq!(up.health.snapshot().breaker, Breaker::Open);
    assert_eq!(up.attempt_timeout(), Duration::from_millis(400));
}

/// REQ: UPS-006 (ADR-198) — an upstream benched during an outage, on a node whose clients send
/// it no queries, is closed again by the first active check after its backoff: the check is
/// the half-open probe. Before, only a query's attempt order admitted the probe, so the
/// breaker stayed open for as long as no query came, while every check succeeded.
#[tokio::test]
async fn ups_006_active_check_closes_a_recovered_idle_upstream() {
    let up = upstream(
        1,
        fake(Fake::Healthy {
            tag: 1,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    bench(&up, Duration::from_secs(11));
    up.health_check().await;
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(up.health.admit(Instant::now()), Admission::Yes);
}

/// REQ: UPS-006 (ADR-198) — before its backoff runs out, a benched upstream stays benched
/// whatever the check sees, as with a query's last-resort attempt.
#[tokio::test]
async fn ups_006_active_check_waits_for_the_backoff() {
    let up = upstream(
        1,
        fake(Fake::Healthy {
            tag: 1,
            delay: Duration::ZERO,
        })
        .await,
        1,
    );
    bench(&up, Duration::ZERO);
    up.health_check().await;
    assert_eq!(up.health.snapshot().breaker, Breaker::Open);
}

/// REQ: UPS-006 (ADR-198) — a check that fails as the probe opens the breaker again with the
/// backoff doubled, as a query's failed probe does.
#[tokio::test]
async fn ups_006_failed_active_check_doubles_the_backoff() {
    let up = upstream(1, fake(Fake::Blackhole).await, 1);
    bench(&up, Duration::from_secs(11));
    up.health_check().await;
    assert_eq!(up.health.snapshot().breaker, Breaker::Open);
    let now = Instant::now();
    assert_eq!(
        up.health.admit(now + Duration::from_secs(15)),
        Admission::No,
        "backoff now 20 s"
    );
    assert_eq!(
        up.health.admit(now + Duration::from_secs(21)),
        Admission::Probe
    );
}

/// REQ: UPS-006 (ADR-198, issue #116) — the check loop by itself: an upstream benched 11 s ago,
/// on a node that sends it no queries, is closed again by the loop's own check, with no query
/// and no direct call to `health_check`. Before, the loop's checks were recorded into the open
/// breaker and ignored, so it stayed open for as long as no query came.
#[tokio::test]
async fn ups_006_the_check_loop_closes_an_idle_benched_upstream() {
    let up = upstream(1, fake(HEALTHY).await, 1);
    bench(&up, Duration::from_secs(11));
    let checks = tokio::spawn(wayline_upstream::active_health_checks(
        vec![Arc::clone(&up)],
        Duration::from_millis(100),
    ));
    wait_until("the loop's check closes the breaker", 3, || {
        up.health.snapshot().breaker == Breaker::Closed
    })
    .await;
    checks.abort();
    assert_eq!(up.health.admit(Instant::now()), Admission::Yes);
}

/// REQ: UPS-006 (ADR-198) — while a query's probe is out, the check's outcome still counts: its
/// answer closes the breaker, as the probe's own outcome would (whichever is recorded first
/// settles it). This was already so before ADR-198, and the test passes without it too: it
/// pins that sentence of the record.
#[tokio::test]
async fn ups_006_a_check_settles_the_breaker_while_a_querys_probe_is_out() {
    let up = upstream(1, fake(HEALTHY).await, 1);
    bench(&up, Duration::from_secs(11));
    assert_eq!(
        up.health.admit(Instant::now()),
        Admission::Probe,
        "a query takes the probe"
    );
    up.health_check().await;
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(up.health.admit(Instant::now()), Admission::Yes);
}

/// REQ: UPS-006 (ADR-198, ADR-013) — a check that is the probe holds the one probe slot: a query
/// meanwhile isn't admitted to that member, and a group of one still sends it there as its last
/// resort and gets the answer, so no client waits on the check. Then the breaker is closed.
#[tokio::test]
async fn ups_006_the_check_takes_the_one_probe_and_a_query_is_still_answered() {
    let up = upstream(
        1,
        fake(Fake::Healthy {
            tag: 1,
            delay: Duration::from_millis(150),
        })
        .await,
        1,
    );
    bench(&up, Duration::from_secs(11));
    let check = tokio::spawn({
        let up = Arc::clone(&up);
        async move { up.health_check().await }
    });
    wait_until("the check is the probe", 2, || {
        up.health.snapshot().breaker == Breaker::HalfOpen
    })
    .await;
    assert_eq!(
        up.health.admit(Instant::now()),
        Admission::No,
        "one probe at a time"
    );
    let g = Group::new("one", vec![Arc::clone(&up)], Strategy::Failover);
    let ans = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(summarize(&ans.bytes).unwrap().rcode, rcode::NOERROR);
    assert_eq!(answer_tag(&ans.bytes), 1);
    check.await.unwrap();
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(up.health.admit(Instant::now()), Admission::Yes);
}

/// REQ: UPS-006 (ADR-198) — on a closed breaker a check changes nothing but its own outcome: a
/// healthy upstream stays closed, and a dead one is opened by its third failed check, as
/// before. Passes without ADR-198 as well, by design.
#[tokio::test]
async fn ups_006_a_check_leaves_a_closed_breaker_alone() {
    let healthy = upstream(1, fake(HEALTHY).await, 1);
    healthy.health_check().await;
    assert_eq!(healthy.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(healthy.health.admit(Instant::now()), Admission::Yes);

    let dead = upstream(2, fake(Fake::Blackhole).await, 1);
    for i in 1..=3 {
        assert_eq!(
            dead.health.snapshot().breaker,
            Breaker::Closed,
            "before check {i}"
        );
        dead.health_check().await;
    }
    assert_eq!(timeouts_of(&dead), 3);
    assert_eq!(dead.health.snapshot().breaker, Breaker::Open);
}

/// `name` as the given type.
fn question_of(name: &str, qtype: u16) -> Question {
    Question {
        qtype,
        ..question(name)
    }
}

/// REQ: UPS-006 (ADR-232) — an upstream that is up isn't benched for names it can't resolve:
/// three queries for names whose servers drop everything wait on it together, and it answers a
/// fourth meanwhile. The three timeouts end together: they are no outage. Before, three
/// timeouts ending at the same time were three failures in a row, and benched it.
#[tokio::test]
async fn ups_006_dead_names_asked_together_with_a_live_one_do_not_bench_the_upstream() {
    let up = upstream(1, fake(Fake::DeadNames).await, 1);
    let wait = Duration::from_millis(300);
    let dead = [
        question("dead1.example"),
        question("dead2.example"),
        question("dead3.example"),
    ];
    let alive = question("alive.example");
    let (a, b, c, live) = tokio::join!(
        up.exchange(&dead[0], wait),
        up.exchange(&dead[1], wait),
        up.exchange(&dead[2], wait),
        async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            up.exchange(&alive, wait).await
        },
    );
    assert!(a.is_err() && b.is_err() && c.is_err());
    assert!(live.is_ok());
    assert_eq!(timeouts_of(&up), 3, "the timeouts are still counted");
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(up.health.consecutive_failures(), 0);
    assert_eq!(up.health.snapshot().opens, [0, 0]);
}

/// REQ: UPS-006 (ADR-232) — one name that the upstream can't resolve, asked as A, AAAA and HTTPS
/// at once (what a stub resolver does), is one window, not three failures in a row, so it
/// doesn't bench the upstream. The remaining case: the same name asked again, window after
/// window, with no answer from the upstream in any of them (a client retrying a lookup that
/// failed, on an upstream nothing else uses) is three windows in a row, and benches it, because
/// that looks like an upstream that is down. On a node with other traffic, the answers to
/// the other queries explain the windows.
#[tokio::test]
async fn ups_006_one_dead_name_in_three_types_is_one_window_and_three_windows_still_bench() {
    let up = upstream(1, fake(Fake::DeadNames).await, 1);
    let wait = Duration::from_millis(150);
    let types = [
        question_of("dead.example", rtype::A),
        question_of("dead.example", 28),
        question_of("dead.example", 65),
    ];
    let (a, aaaa, https) = tokio::join!(
        up.exchange(&types[0], wait),
        up.exchange(&types[1], wait),
        up.exchange(&types[2], wait),
    );
    assert!(a.is_err() && aaaa.is_err() && https.is_err());
    assert_eq!(timeouts_of(&up), 3);
    assert_eq!(up.health.consecutive_failures(), 1, "one window");
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);

    // The client asks again after each failure: three windows in a row, nothing answered.
    for _ in 0..2 {
        let _ = up.exchange(&question("dead.example"), wait).await;
    }
    assert_eq!(timeouts_of(&up), 5);
    assert_eq!(up.health.snapshot().breaker, Breaker::Open);
    assert_eq!(up.health.snapshot().opens, [1, 0]);
}

/// REQ: UPS-006 (ADR-232) — three dead names that start one after another (at 0, 100 and 200 ms)
/// around one answer (at 250 ms, inside all three windows) don't bench an upstream that is up:
/// each timeout is explained by that answer. Before, the answer came first and the three
/// timeouts ended after it, at 300, 400 and 500 ms with nothing in between: three failures in a
/// row, and the breaker opened.
#[tokio::test]
async fn ups_006_dead_names_started_one_after_another_around_an_answer_do_not_bench_the_upstream() {
    let up = upstream(1, fake(Fake::DeadNames).await, 1);
    let wait = Duration::from_millis(300);
    let dead = [
        question("dead1.example"),
        question("dead2.example"),
        question("dead3.example"),
    ];
    let alive = question("alive.example");
    let (first, second, third, live) = tokio::join!(
        up.exchange(&dead[0], wait),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            up.exchange(&dead[1], wait).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            up.exchange(&dead[2], wait).await
        },
        async {
            tokio::time::sleep(Duration::from_millis(250)).await;
            up.exchange(&alive, wait).await
        },
    );
    assert!(first.is_err() && second.is_err() && third.is_err());
    assert!(live.is_ok());
    assert_eq!(
        timeouts_of(&up),
        3,
        "all three are still counted as timeouts"
    );
    assert_eq!(
        up.health.consecutive_failures(),
        0,
        "and none of them as a failure in a row"
    );
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(up.health.snapshot().opens, [0, 0]);
}

/// A query every 250 ms at `g`, each its own task with `budget`, for 50 s or until aborted.
fn stream(g: &Arc<Group>, budget: Duration) -> tokio::task::JoinHandle<()> {
    let g = Arc::clone(g);
    tokio::spawn(async move {
        for i in 0..200 {
            let g = Arc::clone(&g);
            tokio::spawn(async move {
                let _ = g.resolve(question(&format!("q{i}.example")), budget).await;
            });
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
}

/// REQ: UPS-006 (ADR-232) — a member that answers nothing is still benched under a concurrent
/// stream of queries, by the three windows one after another and not by the rate: the stream
/// is slow enough (one query per 250 ms, attempts of 300 ms) that fewer than ten attempts have
/// ended when the third window does, at about 1.3 s. Only one attempt per window counts; the
/// rate would take 2.5 s. A rule that never counted overlapping attempts would fail this.
#[tokio::test]
async fn ups_006_a_silent_sole_member_under_a_concurrent_stream_is_benched_in_three_windows() {
    let dead = upstream(1, fake(Fake::Blackhole).await, 1);
    let g = Arc::new(Group::new(
        "one",
        vec![Arc::clone(&dead)],
        Strategy::Failover,
    ));
    let queries = stream(&g, Duration::from_millis(300));
    wait_until("three windows bench the silent member", 2, || {
        dead.health.snapshot().breaker == Breaker::Open
    })
    .await;
    queries.abort();
    assert_eq!(
        dead.health.snapshot().opens,
        [1, 0],
        "by three in a row, not by the rate"
    );
}

/// REQ: UPS-006 (ADR-232) — the same for one member of two (`failover`, the silent one first):
/// the other answers every query at once, the silent one's attempts of 400 ms run on in the
/// background, and its breaker opens on the third window, at about 1.4 s, not by the rate
/// (2.6 s); the member that answers stays closed.
#[tokio::test]
async fn ups_006_a_silent_member_of_two_under_a_concurrent_stream_is_benched_in_three_windows() {
    let dead = upstream(1, fake(Fake::Blackhole).await, 1);
    let live = upstream(2, fake(HEALTHY).await, 1);
    let g = Arc::new(Group::new(
        "two",
        vec![Arc::clone(&dead), Arc::clone(&live)],
        Strategy::Failover,
    ));
    let queries = stream(&g, Duration::from_secs(2));
    wait_until("three windows bench the silent member", 2, || {
        dead.health.snapshot().breaker == Breaker::Open
    })
    .await;
    queries.abort();
    assert_eq!(
        dead.health.snapshot().opens,
        [1, 0],
        "by three in a row, not by the rate"
    );
    assert_eq!(live.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(live.health.snapshot().opens, [0, 0]);
}

/// REQ: UPS-006 (ADR-232) — the claim on an upstream that a check loop makes ends with the loop:
/// while it runs, a query isn't admitted as the probe in the seconds after the backoff; once it
/// is aborted (a reload that replaces it, a shutdown), the first query is the probe again.
#[tokio::test]
async fn ups_006_the_probe_goes_back_to_queries_when_the_check_loop_stops() {
    let up = upstream(1, fake(Fake::Blackhole).await, 1);
    // Benched 5 s ago: the backoff runs out in 5 s, and `then` is a second after that.
    bench(&up, Duration::from_secs(5));
    let checks = tokio::spawn(wayline_upstream::active_health_checks(
        vec![Arc::clone(&up)],
        wayline_upstream::HEALTH_CHECK_INTERVAL,
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    let then = Instant::now() + Duration::from_secs(6);
    assert_eq!(up.health.admit(then), Admission::No, "left to the check");
    checks.abort();
    let _ = checks.await;
    assert_eq!(
        up.health.admit(then),
        Admission::Probe,
        "nobody looks after it now"
    );
}

/// REQ: UPS-006 (ADR-198, ADR-232) — a forward that answers REFUSED to the check's question but
/// answers names (what the docs call a server for a stub zone) isn't kept benched by the check
/// loop on a node with queries: its check is answered, so at the end of the next backoff a query
/// is the probe, and its answer closes the breaker. A member whose check gets no answer at all
/// keeps the check as its probe.
#[tokio::test]
async fn ups_006_an_upstream_that_refuses_the_checks_question_is_closed_by_a_query() {
    let refuser = upstream(1, fake(Fake::RefusesRoot).await, 1);
    let silent = upstream(2, fake(Fake::Blackhole).await, 1);
    bench(&refuser, Duration::from_secs(11));
    bench(&silent, Duration::from_secs(11));
    let checks = tokio::spawn(wayline_upstream::active_health_checks(
        vec![Arc::clone(&refuser), Arc::clone(&silent)],
        wayline_upstream::HEALTH_CHECK_INTERVAL,
    ));
    // The loop's first checks end: REFUSED for the one, a 400 ms timeout for the other. Each
    // opens its breaker again with the backoff doubled to 20 s.
    wait_until("both checks have ended", 3, || {
        refuser.health.snapshot().requests == 4 && silent.health.snapshot().requests == 4
    })
    .await;
    for up in [&refuser, &silent] {
        assert_eq!(up.health.snapshot().breaker, Breaker::Open);
    }

    // The loop still looks after both: at the end of the backoff only the answered one takes a query.
    let end_of_backoff = Instant::now() + Duration::from_secs(21);
    assert_eq!(
        silent.health.admit(end_of_backoff),
        Admission::No,
        "no answer to its check: the check keeps the probe"
    );
    assert_eq!(
        refuser.health.admit(end_of_backoff),
        Admission::Probe,
        "its check was answered: a query is the probe"
    );
    refuser
        .exchange(&question("x.example"), Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(refuser.health.snapshot().breaker, Breaker::Closed);
    checks.abort();
}

/// REQ: UPS-006 (ADR-198, ADR-232) — the check loop closes a benched upstream that queries
/// keep reaching, as it closes an idle one: its check is the probe at the end of the backoff,
/// and a query for a name the upstream can't resolve is not. Before, the loop looked only at
/// upstreams nothing had used for 30 s, and the first query after the backoff was the probe: a
/// dead name failed it, the backoff doubled, and a stream of such names held the upstream
/// benched while it was up.
#[tokio::test]
async fn ups_006_the_check_loop_closes_a_benched_upstream_while_queries_keep_arriving() {
    let up = upstream(1, fake(Fake::DeadNames).await, 1);
    // Benched 9 s ago: the backoff runs out in a second.
    bench(&up, Duration::from_secs(9));
    let checks = tokio::spawn(wayline_upstream::active_health_checks(
        vec![Arc::clone(&up)],
        wayline_upstream::HEALTH_CHECK_INTERVAL,
    ));
    // The loop looks after the upstream before the queries begin, as it does from the start.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let g = Arc::new(Group::new("one", vec![Arc::clone(&up)], Strategy::Failover));
    let queries = tokio::spawn({
        let g = Arc::clone(&g);
        async move {
            // One query every 40 ms for as long as the test lasts (it aborts this task): 20 s.
            for i in 0..500 {
                let g = Arc::clone(&g);
                tokio::spawn(async move {
                    let _ = g
                        .resolve(
                            question(&format!("dead{i}.example")),
                            Duration::from_millis(300),
                        )
                        .await;
                });
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
    });
    wait_until("the loop's check closes the breaker", 3, || {
        up.health.snapshot().breaker == Breaker::Closed
    })
    .await;
    queries.abort();
    checks.abort();
    assert_eq!(
        up.health.snapshot().opens,
        [1, 0],
        "benched once, not again"
    );
}

/// REQ: UPS-006 (ADR-198, ADR-232) — an upstream with no check loop (a draft upstream, no
/// active checks) is probed by its first query once the backoff has run out, as before: a name
/// it can't resolve fails the probe and doubles the backoff.
#[tokio::test]
async fn ups_006_without_a_check_loop_the_first_query_is_the_probe() {
    let up = upstream(1, fake(Fake::DeadNames).await, 1);
    bench(&up, Duration::from_secs(11));
    let g = Group::new("one", vec![Arc::clone(&up)], Strategy::Failover);
    let _ = g
        .resolve(question("dead.example"), Duration::from_millis(300))
        .await;
    wait_until("the probe's failure is recorded", 2, || {
        up.health.snapshot().breaker == Breaker::Open
    })
    .await;
    let now = Instant::now();
    assert_eq!(
        up.health.admit(now + Duration::from_secs(15)),
        Admission::No
    );
    assert_eq!(
        up.health.admit(now + Duration::from_secs(21)),
        Admission::Probe,
        "the backoff is now 20 s"
    );
}

/// Every `wayline_upstream` log line this thread writes, as text: the message, then the fields.
#[derive(Clone, Default)]
struct Lines(Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for Lines {
    fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
        meta.target().starts_with("wayline_upstream")
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = if field.name() == "message" {
                    write!(self.0, "{value:?}")
                } else {
                    write!(self.0, " {}={value:?}", field.name())
                };
            }
        }
        let mut text = Text(String::new());
        event.record(&mut text);
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(text.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Runs `f` on a runtime of its own with `lines` collecting the log, and returns what it wrote
/// at the end.
fn logged<F: std::future::Future<Output = ()>>(f: F) -> Vec<String> {
    let lines = Lines::default();
    tracing::subscriber::with_default(lines.clone(), || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f);
    });
    lines
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// REQ: UPS-006, OBS-011 (ADR-232) — a breaker's opening is counted by cause and logged once:
/// the upstream, the cause and the backoff. Failures that arrive while it is open, and the
/// failed probe that opens it again, add no line and no count.
#[test]
fn obs_011_an_opening_is_counted_by_cause_and_logged_once() {
    let lines = logged(async {
        // Three timeouts one after another: three failures in a row.
        let dead = upstream(7, fake(Fake::Blackhole).await, 1);
        for _ in 0..3 {
            let _ = dead
                .exchange(&question("x.example"), Duration::from_millis(40))
                .await;
        }
        assert_eq!(dead.health.snapshot().breaker, Breaker::Open);
        assert_eq!(dead.health.snapshot().opens, [1, 0]);
        // Attempts that were running meanwhile end: nothing more is reported.
        for _ in 0..2 {
            let _ = dead
                .exchange(&question("x.example"), Duration::from_millis(40))
                .await;
        }
        assert_eq!(dead.health.snapshot().opens, [1, 0]);

        // Two of every three fail, never three in a row: the rate.
        let half = upstream(8, fake(Fake::DeadNames).await, 1);
        for i in 0..12 {
            let name = if i % 3 == 0 { "alive" } else { "dead" };
            let _ = half
                .exchange(
                    &question(&format!("{name}{i}.example")),
                    Duration::from_millis(30),
                )
                .await;
        }
        assert_eq!(half.health.snapshot().breaker, Breaker::Open);
        assert_eq!(half.health.snapshot().opens, [0, 1]);
    });
    let opened: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("circuit breaker opened"))
        .collect();
    assert_eq!(opened.len(), 2, "one line per opening: {lines:?}");
    assert!(
        opened[0].contains("upstream=u7")
            && opened[0].contains("cause=\"consecutive\"")
            && opened[0].contains("backoff_secs=10"),
        "{}",
        opened[0]
    );
    assert!(
        opened[1].contains("upstream=u8")
            && opened[1].contains("cause=\"rate\"")
            && opened[1].contains("backoff_secs=10"),
        "{}",
        opened[1]
    );
}

/// REQ: UPS-006 (ADR-165) — the client gets its answer at the query's deadline and doesn't wait
/// for an attempt that runs past it: this one retries a truncated answer over TCP with
/// `timeout_ms` (400 ms) of its own, after a 200 ms budget. The attempt still finishes in the
/// background, within its own timeout, and its outcome is recorded.
#[tokio::test]
async fn ups_006_query_ends_at_its_deadline_while_its_attempt_finishes() {
    let up = upstream(1, fake(Fake::TruncatingSilentTcp).await, 1);
    let g = Group::new("one", vec![Arc::clone(&up)], Strategy::Failover);
    let t = Instant::now();
    let err = g
        .resolve(question("big.example"), Duration::from_millis(200))
        .await
        .unwrap_err();
    let took = t.elapsed();
    assert!(
        took < Duration::from_millis(300),
        "{err}: answered at the deadline: {took:?}"
    );
    assert_eq!(
        up.health.snapshot().requests,
        0,
        "the attempt was still running when the client got its answer"
    );
    wait_until("the attempt's outcome is recorded", 3, || {
        up.health.snapshot().requests == 1
    })
    .await;
    let ended = t.elapsed();
    assert!(
        ended > Duration::from_millis(350) && ended < Duration::from_secs(1),
        "it ended at its own timeout: {ended:?}"
    );
    assert_eq!(timeouts_of(&up), 1);
}

/// REQ: UPS-006 (ADR-165) — a burst of cache misses through two silent members: every attempt
/// the burst started (one per member per query) ends within its own timeout and records
/// its outcome, and the runtime is back to the tasks it had before: nothing is left running.
#[tokio::test]
async fn ups_006_burst_of_misses_leaves_no_attempt_behind() {
    const N: u64 = 64;
    let first = upstream(1, fake(Fake::Blackhole).await, 1);
    let second = upstream(2, fake(Fake::Blackhole).await, 1);
    let group = Arc::new(Group::new(
        "p",
        vec![Arc::clone(&first), Arc::clone(&second)],
        Strategy::Parallel { fanout: 2 },
    ));
    let budget = Duration::from_millis(300);
    let recorded = || first.health.snapshot().requests + second.health.snapshot().requests;
    let alive = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    let tasks_before = alive();
    let start = Instant::now();
    let burst: Vec<_> = (0..N)
        .map(|i| {
            let group = Arc::clone(&group);
            tokio::spawn(async move {
                group
                    .resolve(question(&format!("b{i}.example")), budget)
                    .await
            })
        })
        .collect();
    let mut launched = 0;
    for query in burst {
        launched += match query.await.unwrap() {
            Ok(ans) => u64::from(ans.attempts),
            Err(
                wayline_upstream::ResolveError::Budget { attempts }
                | wayline_upstream::ResolveError::AllFailed { attempts, .. },
            ) => u64::from(attempts),
            Err(other) => panic!("{other}"),
        };
    }
    let answered = start.elapsed();
    assert!(
        answered < budget + Duration::from_millis(300),
        "every query answered at its deadline: {answered:?}"
    );
    assert_eq!(
        launched,
        2 * N,
        "one attempt per member per query: `parallel` starts both"
    );
    wait_until("every attempt has recorded its outcome", 3, || {
        recorded() == launched
    })
    .await;
    assert!(
        start.elapsed() < budget + Duration::from_secs(1),
        "within the attempts' own timeouts: {:?}",
        start.elapsed()
    );
    wait_until("no task is left running", 3, || alive() <= tasks_before).await;
}

/// REQ: DNS-015 (T9.9) — `ecs = "client"`: the query carries the client's /24, and a
/// question without a subnet (a private client) carries none.
#[tokio::test]
async fn dns_015_ecs_client_reaches_the_upstream() {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = s.recv_from(&mut buf).await {
            let q = parse_query(&buf[..n]).unwrap();
            let _ = tx.send(q.edns.and_then(|e| e.client_subnet()).map(<[u8]>::to_vec));
            if let Some(r) = answer(&buf[..n], rcode::NOERROR, 1, false) {
                let _ = s.send_to(&r, from).await;
            }
        }
    });
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    let opts = wayline_upstream::UpstreamOptions {
        ecs_client: true,
        ..wayline_upstream::UpstreamOptions::default()
    };
    let up = Upstream::build(
        1,
        "ecs",
        ep,
        &opts,
        &wayline_upstream::TlsOptions::default(),
    )
    .unwrap();
    let mut q = question("cdn.example");
    q.client_subnet = wayline_upstream::client_subnet("198.51.100.77".parse().unwrap());
    up.exchange(&q, Duration::from_secs(2)).await.unwrap();
    // family 1, source /24, scope 0, three address bytes.
    assert_eq!(
        rx.recv().await.unwrap().unwrap(),
        vec![0, 1, 24, 0, 198, 51, 100]
    );
    let q = question("cdn.example");
    up.exchange(&q, Duration::from_secs(2)).await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), None);
}

/// REQ: OBS-007 (T9.19) — the exchange observer sees the query exactly as sent, the answer,
/// the upstream's address, and its protocol.
#[tokio::test]
async fn obs_007_exchange_observer() {
    use std::sync::Mutex;
    type Seen = Vec<(
        Vec<u8>,
        Option<Vec<u8>>,
        Option<SocketAddr>,
        wayline_upstream::Protocol,
    )>;
    static SEEN: Mutex<Seen> = Mutex::new(Vec::new());
    wayline_upstream::set_exchange_observer(Box::new(|e| {
        SEEN.lock().unwrap().push((
            e.query.to_vec(),
            e.response.map(<[u8]>::to_vec),
            e.addr,
            e.protocol,
        ));
    }));
    let addr = fake(Fake::Healthy {
        tag: 7,
        delay: Duration::ZERO,
    })
    .await;
    let up = upstream(1, addr, 1);
    let resp = up
        .exchange(&question("seen.example"), Duration::from_secs(2))
        .await
        .unwrap();
    let seen = SEEN.lock().unwrap();
    let (q, r, a, p) = seen.iter().find(|x| x.2 == Some(addr)).expect("observed");
    assert_eq!(&q[..2], &resp[..2], "the query as sent (same ID)");
    assert_eq!(r.as_deref(), Some(resp.as_slice()));
    assert_eq!((*a, *p), (Some(addr), wayline_upstream::Protocol::Udp));
}
