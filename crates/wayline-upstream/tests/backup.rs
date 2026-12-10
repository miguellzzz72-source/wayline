//! UPS-013 (ADR-264) against in-process fake upstreams that count what they are asked: backup
//! upstreams are asked only while no regular member has a closed breaker.

#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayline_proto::{NameBuf, ResponseBuilder, parse_query, rcode, rtype, summarize};
use wayline_upstream::health::{Breaker, Finished, Outcome};
use wayline_upstream::{Endpoint, Group, Question, Strategy, Upstream};
use tokio::net::UdpSocket;

const MS: Duration = Duration::from_millis(1);

/// What a fake upstream does with a query.
#[derive(Clone, Copy)]
enum Mode {
    /// Answers A 192.0.2.<tag>, after `delay`.
    Healthy { tag: u8, delay: Duration },
    /// Answers every name SERVFAIL.
    ServFail,
    /// Answers names that start with `fail` SERVFAIL and the others A 192.0.2.<tag>.
    FailingNames { tag: u8 },
    /// Never answers names that start with `dead`; answers the others (and the root's NS) at once.
    DeadNames,
    /// Never answers.
    Blackhole,
}

/// A fake upstream and what it was asked.
struct Stub {
    addr: SocketAddr,
    asked: Arc<AtomicUsize>,
    /// The `(name, type)` of every question, in the order they arrived.
    seen: Arc<Mutex<Vec<(String, u16)>>>,
}

impl Stub {
    fn count(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }

    fn questions(&self) -> Vec<(String, u16)> {
        self.seen.lock().unwrap().clone()
    }
}

fn reply(req: &[u8], rc: u16, tag: u8) -> Option<Vec<u8>> {
    let q = parse_query(req).ok()?;
    let mut out = [0u8; 512];
    let mut b = ResponseBuilder::new(&q, &mut out, rc).ok()?;
    if rc == rcode::NOERROR {
        b.answer_a(300, Ipv4Addr::new(192, 0, 2, tag)).ok()?;
    }
    let len = b.finish(None).ok()?;
    Some(out[..len].to_vec())
}

async fn stub(mode: Mode) -> Stub {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (n, log) = (Arc::clone(&asked), Arc::clone(&seen));
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((len, peer)) = sock.recv_from(&mut buf).await {
            let req = buf[..len].to_vec();
            if let Ok(q) = parse_query(&req) {
                log.lock()
                    .unwrap()
                    .push((q.qname.display().to_string(), q.qtype));
            }
            n.fetch_add(1, Ordering::SeqCst);
            let sock = Arc::clone(&sock);
            tokio::spawn(async move {
                let first_label = req.get(13..17).unwrap_or_default();
                let resp = match mode {
                    Mode::Healthy { tag, delay } => {
                        tokio::time::sleep(delay).await;
                        reply(&req, rcode::NOERROR, tag)
                    }
                    Mode::ServFail => reply(&req, rcode::SERVFAIL, 0),
                    Mode::FailingNames { tag } => {
                        if first_label == b"fail" {
                            reply(&req, rcode::SERVFAIL, 0)
                        } else {
                            reply(&req, rcode::NOERROR, tag)
                        }
                    }
                    Mode::DeadNames => {
                        if first_label == b"dead" {
                            None
                        } else {
                            reply(&req, rcode::NOERROR, 1)
                        }
                    }
                    Mode::Blackhole => None,
                };
                if let Some(r) = resp {
                    let _ = sock.send_to(&r, peer).await;
                }
            });
        }
    });
    Stub { addr, asked, seen }
}

fn upstream(id: u16, s: &Stub) -> Arc<Upstream> {
    upstream_with_timeout(id, s, 400 * MS)
}

/// [`upstream`] with its own attempt timeout (a member that is slow on purpose needs room).
fn upstream_with_timeout(id: u16, s: &Stub, timeout: Duration) -> Arc<Upstream> {
    let ep = Endpoint::parse(&format!("udp://{}", s.addr)).unwrap();
    Arc::new(Upstream::new(id, format!("u{id}"), ep, timeout, 1).unwrap())
}

/// A backup that is already measured at 300 ms, so that its hedge delay is long by construction.
///
/// With every regular member benched, a query asks the backup first and the benched members only
/// as last resorts, one hedge delay later. A backup that has not been measured hedges after 100 ms,
/// and one that has been measured at a millisecond after the 20 ms floor (three times the latency,
/// 10 ms more), so a test that counts what a benched member was asked would race its own stub: a
/// loaded machine takes longer than 20 ms to answer now and then, and the hedge starts the benched
/// members (the flake of `ups_013_with_all_regular_members_benched_the_backup_answers`). Measured at
/// 300 ms, the hedge delay is 910 ms for a first query and about 730 ms for a second (each answer
/// of the stub lowers the measure; the attempt timeout, 950 ms, bounds it): the stub answers
/// before it can matter. What this leaves out: the benched members asked as the last resorts once
/// the hedge delay has run out; the attempt order tests in `group.rs` hold that.
fn slow_hedging(id: u16, s: &Stub) -> Arc<Upstream> {
    let up = upstream_with_timeout(id, s, 2000 * MS);
    up.health.record(true, 300 * MS, Instant::now());
    let hedge = up.hedge_delay();
    assert!(
        hedge >= 800 * MS,
        "the hedge delay is long by construction: {hedge:?}"
    );
    up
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

fn tag(bytes: &[u8]) -> u8 {
    bytes[bytes.len() - 1]
}

/// Opens an upstream's breaker: three failures in a row.
fn bench(up: &Upstream) {
    let now = Instant::now();
    for _ in 0..3 {
        up.health.record(false, MS, now);
    }
    assert_eq!(up.health.snapshot().breaker, Breaker::Open);
}

/// Closes a benched breaker as an active check does once the backoff has run out: it takes the
/// half-open probe and its answer settles it. (The backoff is 10 s of wall clock, so the check's
/// own clock is read ahead.)
fn recover(up: &Upstream) {
    let later = Instant::now() + Duration::from_secs(11);
    assert!(up.health.begin_check(later), "the check takes the probe");
    let _ = up.health.record_attempt(Finished {
        outcome: Outcome::Ok,
        started: later,
        ended: later,
        latency: MS,
        probe: true,
    });
    assert_eq!(up.health.snapshot().breaker, Breaker::Closed);
}

/// REQ: UPS-013, UPS-005 (ADR-013, ADR-264) — a regular member that is slow, and hedged to the next
/// member as a member would be (`failover` too), never hedges to a backup: the backup sees nothing.
/// The control, the same resolver as a regular member, is asked by the hedge.
///
/// The member answers after 800 ms against a 100 ms hedge delay (an unmeasured member's) and a
/// 1.5 s attempt timeout, so a loaded machine has 700 ms to spare on either side: the control's
/// hedge wins long before the member's answer, and the member's answer comes long before its
/// attempt times out. The three names are asked together, so each is held to the 100 ms hedge of
/// an unmeasured member (a measured one hedges later).
#[tokio::test]
async fn ups_013_a_slow_regular_member_is_never_hedged_to_a_backup() {
    let slow_for = 800 * MS;
    let patient = 1500 * MS;
    let slow = Mode::Healthy {
        tag: 1,
        delay: slow_for,
    };
    let fast = Mode::Healthy {
        tag: 2,
        delay: Duration::ZERO,
    };
    // Control: the second resolver is a member: asked once the first has not answered in its hedge
    // delay (100 ms until it is measured), and its answer wins.
    let (a, x) = (stub(slow).await, stub(fast).await);
    let g = Group::new(
        "g",
        vec![upstream_with_timeout(1, &a, patient), upstream(2, &x)],
        Strategy::Failover,
    );
    let r = g
        .resolve(question("slow.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!((tag(&r.bytes), x.count()), (2, 1), "hedged as a member");

    // As a backup: the slow member answers, and the backup is never asked.
    let (a, x) = (stub(slow).await, stub(fast).await);
    let g = Group::new(
        "g",
        vec![upstream_with_timeout(1, &a, patient)],
        Strategy::Failover,
    )
    .with_backups(vec![upstream(2, &x)]);
    let budget = Duration::from_secs(2);
    let (one, two, three) = tokio::join!(
        g.resolve(question("one.example"), budget),
        g.resolve(question("two.example"), budget),
        g.resolve(question("three.example"), budget),
    );
    for (name, r) in [("one", one), ("two", two), ("three", three)] {
        assert_eq!(
            tag(&r.unwrap().bytes),
            1,
            "the member answered: {name}.example"
        );
    }
    assert_eq!(x.count(), 0, "the backup was never asked");
    assert_eq!(a.count(), 3);
}

/// REQ: UPS-013, UPS-006 (ADR-264) — a SERVFAIL from the only regular member is that member's
/// answer: it is returned as the fallback, and no backup is asked. The control: as a member, the
/// resolver is asked at once and its good answer wins.
#[tokio::test]
async fn ups_013_a_servfail_from_the_regular_member_does_not_reach_a_backup() {
    let (a, x) = (
        stub(Mode::ServFail).await,
        stub(Mode::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
    );
    let g = Group::new(
        "g",
        vec![upstream(1, &a), upstream(2, &x)],
        Strategy::Failover,
    );
    let r = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!((summarize(&r.bytes).unwrap().rcode, x.count()), (0, 1));

    let (a, x) = (
        stub(Mode::ServFail).await,
        stub(Mode::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
    );
    let ups = upstream(1, &a);
    let g = Group::new("g", vec![Arc::clone(&ups)], Strategy::Failover)
        .with_backups(vec![upstream(2, &x)]);
    let r = g
        .resolve(question("x.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(summarize(&r.bytes).unwrap().rcode, rcode::SERVFAIL);
    assert_eq!(x.count(), 0, "the backup was never asked");
    assert_eq!(ups.health.snapshot().breaker, Breaker::Closed);
}

/// REQ: UPS-013, UPS-006 (ADR-264) — the issue: names the regular member cannot resolve (it
/// answers SERVFAIL for them, or never answers) never reach the backup while that member's breaker
/// is closed, however many are asked. The control as a member sees them.
#[tokio::test]
async fn ups_013_a_failing_name_never_reaches_a_backup_while_a_regular_member_is_healthy() {
    let good = Mode::Healthy {
        tag: 2,
        delay: Duration::ZERO,
    };
    // SERVFAIL names: nine would open the breaker by rate only from ten samples, so ask four.
    let (a, x) = (stub(Mode::FailingNames { tag: 1 }).await, stub(good).await);
    let member = upstream(1, &a);
    let g = Group::new("g", vec![Arc::clone(&member)], Strategy::Failover)
        .with_backups(vec![upstream(2, &x)]);
    for name in [
        "fail1.example",
        "fail2.example",
        "fail3.example",
        "ok.example",
    ] {
        let _ = g.resolve(question(name), Duration::from_secs(2)).await;
    }
    assert_eq!(x.count(), 0, "SERVFAIL names stay off the backup");
    assert_eq!(member.health.snapshot().breaker, Breaker::Closed);

    // Names that are never answered, asked together with one that is (so the timeouts are
    // explained by the member's answer, ADR-232: the member is up).
    let (a, x) = (stub(Mode::DeadNames).await, stub(good).await);
    let member = upstream(1, &a);
    let g = Group::new("g", vec![Arc::clone(&member)], Strategy::Failover)
        .with_backups(vec![upstream(2, &x)]);
    let wait = 300 * MS;
    let (r1, r2, r3, live) = tokio::join!(
        g.resolve(question("dead1.example"), wait),
        g.resolve(question("dead2.example"), wait),
        g.resolve(question("dead3.example"), wait),
        async {
            tokio::time::sleep(30 * MS).await;
            g.resolve(question("alive.example"), wait).await
        },
    );
    assert!(r1.is_err() && r2.is_err() && r3.is_err() && live.is_ok());
    assert_eq!(x.count(), 0, "names nobody answers stay off the backup");
    assert_eq!(member.health.snapshot().breaker, Breaker::Closed);

    // The control: as a member, the second resolver is asked for the failing names.
    let (a, x) = (stub(Mode::FailingNames { tag: 1 }).await, stub(good).await);
    let g = Group::new(
        "g",
        vec![upstream(1, &a), upstream(2, &x)],
        Strategy::Failover,
    );
    let _ = g
        .resolve(question("fail1.example"), Duration::from_secs(2))
        .await;
    assert_eq!(x.count(), 1, "a member gets a failing name");
}

/// REQ: UPS-013 (ADR-264) — with every regular member benched, the backup answers; it keeps
/// answering while they are benched, and the benched members are not asked while it does: not
/// before it, and not at the moment each answer arrives.
///
/// The backup is measured at 300 ms ([`slow_hedging`]), so the hedge delay that would start the
/// benched members as last resorts is some 730 ms or more, not the 20 ms floor of a backup that
/// answers in a millisecond: a loaded machine that takes longer than that to run the stub (it
/// did, once: the benched members were each asked once) does not change what is asserted.
#[tokio::test]
async fn ups_013_with_all_regular_members_benched_the_backup_answers() {
    let (a, b, x) = (
        stub(Mode::Blackhole).await,
        stub(Mode::Blackhole).await,
        stub(Mode::Healthy {
            tag: 3,
            delay: Duration::ZERO,
        })
        .await,
    );
    let (ua, ub) = (upstream(1, &a), upstream(2, &b));
    bench(&ua);
    bench(&ub);
    let backup = slow_hedging(3, &x);
    let group = Group::new("g", vec![ua, ub], Strategy::Failover).with_backups(vec![backup]);
    assert!(group.on_backup());
    for (i, name) in ["one.example", "two.example"].into_iter().enumerate() {
        let answer = group
            .resolve(question(name), Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!((tag(&answer.bytes), answer.upstream_id), (3, 3), "{name}");
        assert_eq!(
            (a.count(), b.count(), x.count()),
            (0, 0, i + 1),
            "the benched members were not asked as {name} was answered"
        );
    }
    assert_eq!((a.count(), b.count(), x.count()), (0, 0, 2));
}

/// REQ: UPS-013, UPS-006 (ADR-264) — every member and every backup benched: all are asked at
/// once, a benched backup too, and the one that is up answers.
#[tokio::test]
async fn ups_013_with_every_member_and_backup_benched_all_are_asked() {
    let (a, x1, x2) = (
        stub(Mode::Blackhole).await,
        stub(Mode::Blackhole).await,
        stub(Mode::Healthy {
            tag: 9,
            delay: Duration::ZERO,
        })
        .await,
    );
    let (ua, u1, u2) = (upstream(1, &a), upstream(2, &x1), upstream(3, &x2));
    for u in [&ua, &u1, &u2] {
        bench(u);
    }
    let g = Group::new("g", vec![ua], Strategy::Failover).with_backups(vec![u1, u2]);
    let r = g
        .resolve(question("last.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(tag(&r.bytes), 9);
    assert_eq!((a.count(), x1.count(), x2.count()), (1, 1, 1));
}

/// REQ: UPS-013 (ADR-264) — it switches back: once a regular member's breaker closes (the check's
/// probe), the next query is built without the backup, and the backup is asked no more.
#[tokio::test]
async fn ups_013_it_switches_back_when_a_regular_member_recovers() {
    let (a, x) = (
        stub(Mode::Healthy {
            tag: 1,
            delay: Duration::ZERO,
        })
        .await,
        stub(Mode::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
    );
    let member = upstream(1, &a);
    bench(&member);
    // A backup that hedges late by construction ([`slow_hedging`]): the benched member is a last
    // resort, asked only once the backup's hedge delay has run out, and `a.count()` is zero below.
    let g = Group::new("g", vec![Arc::clone(&member)], Strategy::Failover)
        .with_backups(vec![slow_hedging(2, &x)]);
    let r = g
        .resolve(question("before.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!((tag(&r.bytes), x.count(), a.count()), (2, 1, 0));
    recover(&member);
    assert!(!g.on_backup());
    for i in 0..20 {
        let r = g
            .resolve(
                question(&format!("after{i}.example")),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(tag(&r.bytes), 1);
    }
    assert_eq!(
        (a.count(), x.count()),
        (20, 1),
        "the backup is not asked again"
    );
}

/// REQ: UPS-013, UPS-005 (ADR-264) — `parallel` races members only: with a member closed, the
/// backup is not asked (members racing two at once see every name); with every member benched, the
/// backups are asked one at a time in their listed order, the first one answering alone.
#[tokio::test]
async fn ups_013_parallel_does_not_race_the_backups() {
    let good = |tag| Mode::Healthy {
        tag,
        delay: Duration::ZERO,
    };
    let (a, b, x1, x2) = (
        stub(good(1)).await,
        stub(good(2)).await,
        stub(good(3)).await,
        stub(good(4)).await,
    );
    let g = Group::new(
        "p",
        vec![upstream(1, &a), upstream(2, &b)],
        Strategy::Parallel { fanout: 2 },
    )
    .with_backups(vec![upstream(3, &x1), upstream(4, &x2)]);
    for i in 0..5 {
        let _ = g
            .resolve(question(&format!("n{i}.example")), Duration::from_secs(2))
            .await
            .unwrap();
    }
    assert_eq!((x1.count(), x2.count()), (0, 0), "members closed");

    let (a, b, x1, x2) = (
        stub(Mode::Blackhole).await,
        stub(Mode::Blackhole).await,
        stub(good(3)).await,
        stub(good(4)).await,
    );
    let (ua, ub) = (upstream(1, &a), upstream(2, &b));
    bench(&ua);
    bench(&ub);
    // Measured late-hedging backups ([`slow_hedging`]): the second backup and the benched members
    // follow the first only after its hedge delay, which its prompt answer never lets run out.
    let g = Group::new("p", vec![ua, ub], Strategy::Parallel { fanout: 2 })
        .with_backups(vec![slow_hedging(3, &x1), slow_hedging(4, &x2)]);
    let r = g
        .resolve(question("n.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(tag(&r.bytes), 3, "the first backup answers");
    assert_eq!(
        (x1.count(), x2.count(), a.count(), b.count()),
        (1, 0, 0, 0),
        "the second backup was not raced"
    );
}

/// REQ: UPS-013, UPS-006 (ADR-232, ADR-264) — a backup is health-checked like any upstream, and the
/// check sends no client name: the root's NS records and nothing else, however long it runs and
/// whichever outcome it has; and while a member is closed no query reaches it either.
#[tokio::test]
async fn ups_013_checks_of_a_backup_send_only_the_roots_ns() {
    let (a, x) = (
        stub(Mode::Healthy {
            tag: 1,
            delay: Duration::ZERO,
        })
        .await,
        stub(Mode::Healthy {
            tag: 2,
            delay: Duration::ZERO,
        })
        .await,
    );
    let backup = upstream(2, &x);
    let g = Group::new("g", vec![upstream(1, &a)], Strategy::Failover)
        .with_backups(vec![Arc::clone(&backup)]);
    for i in 0..5 {
        let _ = g
            .resolve(question(&format!("q{i}.example")), Duration::from_secs(2))
            .await
            .unwrap();
        backup.health_check().await;
    }
    let seen = x.questions();
    assert_eq!(seen.len(), 5, "five checks, no query: {seen:?}");
    assert!(
        seen.iter()
            .all(|(name, qtype)| name == "." && *qtype == rtype::NS),
        "{seen:?}"
    );
    assert!(
        a.questions().iter().all(|(name, _)| name != "."),
        "queries only"
    );
}
