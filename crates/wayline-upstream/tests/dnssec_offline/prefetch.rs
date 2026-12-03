//! REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the offline harness for the validator's prefetch (the
//! questions of one validation that don't depend on each other, asked together): the fake server
//! and the timing bench's relay as it measures them, and the tests of the prefetch itself. The
//! helpers (the zone, the fake server, the relays, the shapes) are the parent module's.

use super::*;
use wayline_upstream::dnssec::{PrefetchResult, PrefetchType};
use wayline_upstream::health::Breaker;

/// A UDP question for `name` `qtype` sent from a socket of its own to `server`: the time it took
/// to be answered, and the answer's response code.
async fn raw_question(
    server: std::net::SocketAddr,
    id: u16,
    name: &str,
    qtype: RecordType,
) -> (Duration, ResponseCode) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut q = Message::query();
    q.metadata.id = id;
    q.add_query(hickory_net::proto::op::Query::query(n(name), qtype));
    let started = std::time::Instant::now();
    sock.send_to(&q.to_vec().unwrap(), server).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let (len, _) = tokio::time::timeout(Duration::from_secs(5), sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let m = Message::from_vec(&buf[..len]).unwrap();
    (started.elapsed(), m.metadata.response_code)
}

/// REQ: DNS-011, NFR-001 — the fake server holds each answer back on its own (`lag_ms`), as a
/// network round trip does: two questions that each take 150 ms, asked at once, are both answered
/// within 220 ms. (It slept in its receive loop before, so the second waited for the first: 300 ms.)
#[tokio::test]
async fn dns_011_offline_fake_server_answers_held_questions_together() {
    let z = Arc::new(zone());
    z.lag_ms.store(150, Ordering::Relaxed);
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let started = std::time::Instant::now();
    let ((first, rc1), (second, rc2)) = tokio::join!(
        raw_question(server, 1, "a.", RecordType::A),
        raw_question(server, 2, "t.", RecordType::NS),
    );
    let both = started.elapsed();
    eprintln!("held 150 ms each: {first:?} and {second:?}, both after {both:?}");
    assert_eq!((rc1, rc2), (ResponseCode::NoError, ResponseCode::NoError));
    assert!(
        first >= Duration::from_millis(150) && second >= Duration::from_millis(150),
        "each answer is held back: {first:?} and {second:?}"
    );
    assert!(
        both < Duration::from_millis(220),
        "two held questions are answered together, not one after the other: {both:?}"
    );
}

/// A question for `name` `qtype`, as a relay's lag and edit closures see an answer.
fn answer_to(name: &str, qtype: RecordType) -> Message {
    let mut m = Message::response(1, OpCode::Query);
    m.add_query(hickory_net::proto::op::Query::query(n(name), qtype));
    m
}

/// REQ: NFR-001 — the timing bench's per-zone delays (`DNSSEC_BENCH_HOP_ZONES`): a question takes
/// the delay of the longest zone its name lies in, a DS question the delay of its parent's zone (the
/// parent's servers answer it), and a name in no listed zone none.
#[test]
fn dns_011_offline_bench_zone_hops_follow_the_asked_zone() {
    let hops = Hops::per_zone(Hops::parse_zones("v.t=300, t=12 ,.=7"));
    for (name, qtype, ms) in [
        ("x.l.v.t.", RecordType::NS, 300),
        ("v.t.", RecordType::DNSKEY, 300),
        ("v.t.", RecordType::NS, 300),
        ("v.t.", RecordType::DS, 12),
        ("t.", RecordType::DNSKEY, 12),
        ("t.", RecordType::DS, 7),
        ("www.s.t.", RecordType::A, 12),
        ("www.s.t.", RecordType::DS, 12),
        ("a.", RecordType::A, 7),
        (".", RecordType::DNSKEY, 7),
        ("x.u.", RecordType::NS, 7),
    ] {
        assert_eq!(
            hops.ms_of(&n(name), qtype),
            ms,
            "{name} {qtype}: held back by the zone it lies in"
        );
    }
    let two = Hops::per_zone(Hops::parse_zones("v.t=300"));
    assert_eq!(two.ms_of(&n("x.v.t."), RecordType::A), 300);
    assert_eq!(
        two.ms_of(&n("v.t."), RecordType::DS),
        0,
        "no listed zone, no delay"
    );
    assert_eq!(two.ms_of(&n("a."), RecordType::A), 0);
    let uniform = Hops::per_zone(Vec::new());
    uniform.uniform.store(20, Ordering::Relaxed);
    assert_eq!(uniform.ms_of(&n("anything.t."), RecordType::NS), 20);
}

/// REQ: NFR-001 — through the relay: with `v.t.` far and `t.` near, an NS question for `v.t.` is
/// held back by `v.t.`'s delay and the DNSKEY question for `t.` by `t.`'s, and only while the bench
/// is armed (a shape's warm-up isn't delayed).
#[tokio::test]
async fn dns_011_offline_bench_relay_holds_each_answer_by_its_zone() {
    let z = Arc::new(zone());
    let bench = Bench::new(
        Hops::per_zone(Hops::parse_zones("v.t=200,t=10")),
        0.0,
        1,
        false,
    );
    let relay = serve_apart(z, Arc::clone(&bench));
    bench.start_sample(false);
    let (cold, _) = raw_question(relay, 1, "v.t.", RecordType::NS).await;
    assert!(
        cold < Duration::from_millis(100),
        "not armed: answered at once, {cold:?}"
    );
    bench.start_sample(true);
    let (far, _) = raw_question(relay, 2, "v.t.", RecordType::NS).await;
    let (near, _) = raw_question(relay, 3, "t.", RecordType::DNSKEY).await;
    assert!(far >= Duration::from_millis(200), "v.t. is far: {far:?}");
    assert!(
        near >= Duration::from_millis(10) && near < Duration::from_millis(150),
        "t. is near: {near:?}"
    );
}

/// REQ: NFR-001 — the timing bench's loss is seeded: the same seed drops the same answers (each
/// decided by the seed, the question and how often it was asked, not by the order answers come in),
/// another seed other ones, 0 % none and 100 % all, and the share dropped is about the percentage.
#[test]
fn dns_011_offline_bench_loss_is_seeded() {
    let asked: Vec<Message> = (0..2000)
        .map(|i| answer_to(&format!("n{}.v.t.", i % 500), RecordType::A))
        .collect();
    let draws = |pct: f64, seed: u64| -> Vec<bool> {
        let bench = Bench::new(Hops::per_zone(Vec::new()), pct, seed, false);
        bench.start_sample(true);
        asked.iter().map(|m| bench.keeps(m)).collect()
    };
    let (a, again, other) = (draws(30.0, 7), draws(30.0, 7), draws(30.0, 8));
    assert_eq!(a, again, "the same seed drops the same answers");
    assert_ne!(a, other, "another seed drops others");
    let dropped = a.iter().filter(|k| !**k).count();
    assert!(
        (500..=700).contains(&dropped),
        "about 30 % of 2000 dropped: {dropped}"
    );
    // A question asked again is another draw: the 500 names come round four times.
    assert!(
        (0..500).any(|i| (1..4).any(|r| a[i] != a[i + 500 * r])),
        "a repeated question isn't dropped or kept every time"
    );
    assert!(draws(0.0, 7).iter().all(|k| *k), "0 % drops nothing");
    assert!(
        draws(100.0, 7).iter().all(|k| !*k),
        "100 % drops everything"
    );
    // Not armed (a warm-up): nothing is dropped.
    let bench = Bench::new(Hops::per_zone(Vec::new()), 100.0, 7, false);
    bench.start_sample(false);
    assert!(asked.iter().all(|m| bench.keeps(m)), "not armed: kept");
}

/// REQ: NFR-001 — the samples of one run drop different answers: the second armed sample of a
/// bench is not the first one's pattern again (the same sample number of another bench of the same
/// seed is), and a warm-up (not armed) doesn't count as a sample.
#[test]
fn dns_011_offline_bench_loss_differs_from_one_sample_to_the_next() {
    let asked: Vec<Message> = (0..400)
        .map(|i| answer_to(&format!("n{i}.v.t."), RecordType::A))
        .collect();
    let samples = |bench: &Bench, n: usize| -> Vec<Vec<bool>> {
        (0..n)
            .map(|_| {
                bench.start_sample(false);
                bench.start_sample(true);
                asked.iter().map(|m| bench.keeps(m)).collect()
            })
            .collect()
    };
    let first = Bench::new(Hops::per_zone(Vec::new()), 30.0, 7, false);
    let second = Bench::new(Hops::per_zone(Vec::new()), 30.0, 7, false);
    let (a, b) = (samples(&first, 3), samples(&second, 3));
    assert_eq!(
        a, b,
        "the same seed and sample number drop the same answers"
    );
    assert_ne!(a[0], a[1], "the second sample is not the first one again");
    assert_ne!(a[1], a[2], "nor the third the second");
}

/// REQ: NFR-001 — what the relay counts: a cold secure validation (`www.s.t. A`) asks 6 questions
/// one after another: 6 packets at the relay, never more than 1 in flight, a chain of 6; three
/// questions asked at once are 3 packets, 3 in flight and a chain of 1; and the model adds the
/// packets a recursive upstream would send for an NS question (1 + the labels below the zone's apex,
/// at most 10).
#[tokio::test]
async fn dns_011_offline_bench_counts_packets_depth_and_peak() {
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, true);
    let relay = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let (v, g, stats) = connect(relay, &anchors, 1);
    // With the plan off: every question waits for the one before.
    let v = v.with_prefetch(false);
    bench.hops.uniform.store(15, Ordering::Relaxed);
    bench.start_sample(true);
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure);
    let counted = (
        questions_total(&stats),
        bench.packets.load(Ordering::Relaxed),
        bench.peak.load(Ordering::Relaxed),
        bench.depth.load(Ordering::Relaxed),
    );
    assert_eq!(
        counted,
        (6, 6, 1, 6),
        "questions, packets, most in flight, chain: one after another"
    );
    // The same questions, none waiting for another: a chain of 1.
    bench.start_sample(true);
    let (a, b, c) = tokio::join!(
        raw_question(relay, 1, "v.t.", RecordType::NS),
        raw_question(relay, 2, "x.l.v.t.", RecordType::NS),
        raw_question(relay, 3, "t.", RecordType::DNSKEY),
    );
    assert!(
        [a.1, b.1, c.1]
            .iter()
            .all(|rc| *rc == ResponseCode::NoError)
    );
    assert_eq!(
        (
            bench.packets.load(Ordering::Relaxed),
            bench.peak.load(Ordering::Relaxed),
            bench.depth.load(Ordering::Relaxed)
        ),
        (3, 3, 1),
        "packets, most in flight, chain: asked together"
    );
    // The model: NS v.t. is 1 + 0 labels below v.t.'s apex, NS x.l.v.t. 1 + 2, DNSKEY t. 1.
    assert_eq!(bench.modelled.load(Ordering::Relaxed), 1 + 3 + 1);
}

/// The longest chain of dependent questions of each shape of the question budget, as the relay
/// counts it at a hop of 15 ms (the validator's own work between two questions is far shorter, so
/// every question that waits for another sees it answered): one after another, the validator's
/// questions asked in turn. A validator that asks some together has a shorter chain than its
/// questions. In the order of [`shapes`].
const DEPTH_OFF: [(&str, usize); 30] = [
    ("secure-root-cold", 2),
    ("secure-cold", 6),
    ("secure-warm", 1),
    ("secure-zone-warm", 1),
    ("secure-nxdomain", 1),
    ("secure-nxdomain-cached", 0),
    ("insecure-cold", 8),
    ("insecure-tld-warm", 5),
    ("insecure-zone-warm", 2),
    ("insecure-proof", 5),
    ("insecure-proven", 0),
    ("insecure-denial-proven", 0),
    ("nx-u-depth-2", 5),
    ("nx-u-depth-5", 8),
    ("nx-u-depth-10", 13),
    ("nx-v.t-depth-2", 6),
    ("nx-v.t-depth-5", 9),
    ("nx-v.t-depth-10", 14),
    ("cname-secure", 3),
    ("cname-nodata-links", 7),
    ("cname-two-links", 9),
    ("cname-nxdomain-links", 7),
    ("cname-misjudged-links", 11),
    ("cname-unsigned-child", 12),
    ("cname-into-unsigned", 7),
    ("cname-order-u", 5),
    ("cname-order-u.t", 9),
    ("cname-three-in-unsigned", 7),
    ("bogus-signature", 4),
    ("bogus-cname", 15),
];

/// The same with the plan on: questions the library asks one after another that the plan asked
/// together are one step.
const DEPTH_ON: [(&str, usize); 30] = [
    ("secure-root-cold", 2),
    ("secure-cold", 4),
    ("secure-warm", 1),
    ("secure-zone-warm", 1),
    ("secure-nxdomain", 1),
    ("secure-nxdomain-cached", 0),
    ("insecure-cold", 5),
    ("insecure-tld-warm", 3),
    ("insecure-zone-warm", 2),
    ("insecure-proof", 4),
    ("insecure-proven", 0),
    ("insecure-denial-proven", 0),
    ("nx-u-depth-2", 3),
    ("nx-u-depth-5", 3),
    ("nx-u-depth-10", 3),
    ("nx-v.t-depth-2", 3),
    ("nx-v.t-depth-5", 3),
    ("nx-v.t-depth-10", 3),
    ("cname-secure", 2),
    ("cname-nodata-links", 6),
    ("cname-two-links", 8),
    ("cname-nxdomain-links", 6),
    ("cname-misjudged-links", 9),
    ("cname-unsigned-child", 9),
    ("cname-into-unsigned", 3),
    ("cname-order-u", 4),
    ("cname-order-u.t", 5),
    ("cname-three-in-unsigned", 3),
    ("bogus-signature", 4),
    ("bogus-cname", 12),
];

/// The longest chain of each shape at a hop of 15 ms, with the plan on or off.
async fn depths(prefetch: bool) -> Vec<(&'static str, usize)> {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, false);
    let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let mut got = Vec::new();
    for s in shapes() {
        let (v, g, _stats) = connect(addr, &anchors, members_of(s));
        let v = v.with_prefetch(prefetch);
        bench.start_sample(false);
        warm_up(&v, &g, s, budget).await;
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        bench.hops.uniform.store(15, Ordering::Relaxed);
        bench.start_sample(true);
        let r = v
            .resolve(&g, question(s.name, s.qtype), budget, true, false)
            .await;
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        assert_eq!(r.ok().map(|r| r.verdict), Some(s.verdict), "{}", s.label);
        let (packets, depth) = (
            bench.packets.load(Ordering::Relaxed),
            bench.depth.load(Ordering::Relaxed),
        );
        eprintln!(
            "{:<26} {} {packets:>3} packets  chain {depth:>3}",
            s.label,
            if prefetch { "on " } else { "off" }
        );
        got.push((s.label, depth));
    }
    got
}

/// REQ: NFR-001, DNS-011 — the depth column of the timing bench for every shape of the question
/// budget at a hop of 15 ms: with the plan off every question waits for the one before, so the chain
/// is as long as the questions asked (the budget); the tables are what the relay counts.
#[tokio::test]
async fn dns_011_offline_bench_depth_of_each_shape() {
    assert_eq!(depths(false).await, DEPTH_OFF);
}

/// REQ: NFR-001, DNS-011 (ADR-230) — the same with the plan on: the chains the plan shortens.
#[tokio::test]
async fn dns_011_offline_prefetch_depth_of_each_shape() {
    assert_eq!(depths(true).await, DEPTH_ON);
}

// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — a validation's plan claims questions before the library
// asks them and asks them together. The tests below give the plan the keys to claim (the hidden
// `with_prefetch_keys_for_tests`), so that the plan's rules (the synchronous claim, the bounds, the
// switch, the doubt flag) are pinned apart from the walk that works the keys out from an answer.

/// The prefetch's counts of one type: asked, used, skipped and late.
fn prefetch_counts(stats: &Stats, ty: PrefetchType) -> [u64; 4] {
    PrefetchResult::ALL.map(|r| stats.prefetch_of(ty, r))
}

/// A fresh validator whose plan claims `keys`, and its counters and anchors directory.
fn planning(z: &Zone, keys: &[(&str, u16)]) -> (Validator, Arc<Stats>, tempfile::TempDir) {
    let (v, stats, dir) = validator_of(z);
    (
        v.with_prefetch(true).with_prefetch_keys_for_tests(keys),
        stats,
        dir,
    )
}

/// The three NS questions the validation library asks first for `x.l.v.t. A`, in the unsigned zone
/// `v.t.`: at the name, at its parent and at the zone's apex (where the walk finds NS).
const WALK: [(&str, u16); 3] = [
    ("x.l.v.t", rtype::NS),
    ("l.v.t", rtype::NS),
    ("v.t", rtype::NS),
];

/// How many times `m` was asked for `name` `qtype`, by the question counts a relay keeps by name.
fn counting(
    counts: &Arc<std::sync::Mutex<Vec<(String, RecordType)>>>,
    name: &str,
    t: RecordType,
) -> usize {
    counts
        .lock()
        .unwrap()
        .iter()
        .filter(|(n_, rt)| n_ == name && *rt == t)
        .count()
}

/// A lag for a relay that records every question it answers by name and type (the second of the
/// pair) and holds back the ones `hold` names, each by its milliseconds.
fn recording(
    counts: &Arc<std::sync::Mutex<Vec<(String, RecordType)>>>,
    hold: Vec<(&'static str, RecordType, u64)>,
) -> Lag {
    let counts = Arc::clone(counts);
    Arc::new(move |m: &Message| {
        let Some(q) = m.queries.first() else {
            return 0;
        };
        let name = q.name().to_ascii();
        counts.lock().unwrap().push((name.clone(), q.query_type()));
        hold.iter()
            .find(|(h, t, _)| *h == name && *t == q.query_type())
            .map_or(0, |(_, _, ms)| *ms)
    })
}

/// REQ: DNS-011, NFR-004 (ADR-230) — the plan claims a key before the library asks it: the key the
/// library asks right after it parses the answer is in flight already (`Wait`), not led by the
/// library, so the plan asked all three NS questions of `x.l.v.t. A`'s walk and the library took all
/// three; each was asked of the upstream once. (A claim made by a task spawned after the answer is
/// handed over loses the first key to the library, which asks without yielding: 2 asked, 2 used.)
#[tokio::test]
async fn dns_011_offline_prefetch_claims_a_key_before_the_library_asks_it() {
    let z = Arc::new(zone());
    let counts = Arc::default();
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
    let (v, stats, _dir) = planning(&z, &WALK);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns),
        [3, 3, 0, 0],
        "asked, used, skipped, late: the library found all three in flight or kept"
    );
    for name in ["x.l.v.t.", "l.v.t.", "v.t."] {
        assert_eq!(
            counting(&counts, name, RecordType::NS),
            1,
            "{name} NS was asked of the upstream once"
        );
    }
    assert_eq!(
        (
            stats.question_cache_of(QuestionKind::Ns, true),
            stats.question_cache_of(QuestionKind::Ns, false)
        ),
        (3, 3),
        "the plan's three went upstream from the cache's slot (misses), the library's found them (hits)"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-230) — a planned key is asked once however the plan and the library
/// meet: the same walk validated again by the same validator finds the three answers kept, claims
/// none of them (no plan at all), and the upstream gets no NS question again.
#[tokio::test]
async fn dns_011_offline_prefetch_asks_a_planned_key_once() {
    let z = Arc::new(zone());
    let counts = Arc::default();
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
    let (v, stats, _dir) = planning(&z, &WALK);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let ask = || {
        v.resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
    };
    assert_eq!(ask().await.unwrap().verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    let (plans, before) = (
        stats.prefetch_plans.load(Ordering::Relaxed),
        counting(&counts, "v.t.", RecordType::NS),
    );
    assert_eq!(ask().await.unwrap().verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(plans, 1, "the first validation made a plan");
    assert_eq!(
        stats.prefetch_plans.load(Ordering::Relaxed),
        plans,
        "the second found its keys kept: no plan"
    );
    assert_eq!(counting(&counts, "v.t.", RecordType::NS), before);
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns),
        [3, 3, 3, 0],
        "the second validation skipped the three keys the cache held"
    );
}

/// REQ: NFR-004 (ADR-230) — a validation that claims nothing makes no plan and no task: with the
/// switch off, with every permit of the pool taken, and with the
/// keys all held by the cache, `wayline_dnssec_prefetch_plans_total` stays 0.
#[tokio::test]
async fn dns_011_offline_prefetch_starts_nothing_when_nothing_is_claimed() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let budget = Duration::from_secs(5);
    // The switch off.
    let (v, stats, _dir) = planning(&z, &WALK);
    let v = v.with_prefetch(false);
    let g = group_at(&[server], Strategy::Failover);
    let r = v
        .resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert_eq!(stats.prefetch_plans.load(Ordering::Relaxed), 0, "off");
    assert_eq!(prefetch_counts(&stats, PrefetchType::Ns), [0, 0, 0, 0]);
    // No permit free.
    let (v, stats, _dir) = planning(&z, &WALK);
    let _held = v.hold_prefetch_slots(0);
    let g = group_at(&[server], Strategy::Failover);
    let r = v
        .resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert_eq!(stats.prefetch_plans.load(Ordering::Relaxed), 0, "pool full");
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns),
        [0, 0, 3, 0],
        "asked, used, skipped, late: the first key found no permit, and planning stopped"
    );
}

/// REQ: NFR-004 (ADR-230) — with the pool full the validation is today's: the same verdict and the
/// same upstream questions (8 for `x.l.v.t. A` on a cold validator); with 3 permits free the plan
/// asks three keys and skips the fourth, and the library asks the rest itself.
#[tokio::test]
async fn dns_011_offline_prefetch_falls_back_when_the_pool_is_full() {
    let z = Arc::new(zone());
    let budget = Duration::from_secs(5);
    let four = [
        ("x.l.v.t", rtype::NS),
        ("l.v.t", rtype::NS),
        ("v.t", rtype::NS),
        ("q.v.t", rtype::NS),
    ];
    for (leave, want) in [(0usize, [0u64, 0, 4, 0]), (3, [3, 3, 1, 0])] {
        let counts = Arc::default();
        let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
        let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
        let (v, stats, _dir) = validator_of(&z);
        let v = v.with_prefetch(true).with_prefetch_keys_for_tests(&four);
        let g = group_at(&[relay.addr], Strategy::Failover);
        let held = v.hold_prefetch_slots(leave);
        let r = v
            .resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
            .await
            .unwrap();
        drop(held);
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        assert_eq!(r.verdict, Verdict::Insecure, "{leave} free");
        assert_eq!(
            asked(&relay),
            8,
            "{leave} free: the questions of today's walk"
        );
        assert_eq!(
            prefetch_counts(&stats, PrefetchType::Ns),
            want,
            "{leave} free: asked, used, skipped, late"
        );
    }
}

/// REQ: NFR-004 (ADR-230) — one validation holds at most a window (8) of its questions in flight: 14
/// keys are two waves, the second claimed as the first ends. At most 9 questions are at the
/// upstream at once (the plan's 8 and the library's one), and all 14 are asked.
#[tokio::test]
async fn dns_011_offline_prefetch_holds_at_most_a_window() {
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, false);
    let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let names: Vec<String> = (0..14).map(|i| format!("w{i}.v.t")).collect();
    let keys: Vec<(&str, u16)> = names.iter().map(|n_| (n_.as_str(), rtype::NS)).collect();
    let (v, g, stats) = connect(addr, &anchors, 1);
    let v = v.with_prefetch(true).with_prefetch_keys_for_tests(&keys);
    bench.hops.uniform.store(30, Ordering::Relaxed);
    bench.start_sample(true);
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    let peak = bench.peak.load(Ordering::Relaxed);
    assert!(
        (8..=9).contains(&peak),
        "at most the window and the library's own question at once: {peak}"
    );
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns)[0],
        14,
        "all 14 asked, in two waves"
    );
}

/// REQ: NFR-004 (ADR-230) — a plan claims 16 keys at most: 30 keys are 16 asked and 14 skipped.
#[tokio::test]
async fn dns_011_offline_prefetch_plans_at_most_16_keys() {
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, false);
    let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let names: Vec<String> = (0..30).map(|i| format!("k{i}.v.t")).collect();
    let keys: Vec<(&str, u16)> = names.iter().map(|n_| (n_.as_str(), rtype::NS)).collect();
    let (v, g, stats) = connect(addr, &anchors, 1);
    let v = v.with_prefetch(true).with_prefetch_keys_for_tests(&keys);
    bench.hops.uniform.store(30, Ordering::Relaxed);
    bench.start_sample(true);
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    let c = prefetch_counts(&stats, PrefetchType::Ns);
    assert_eq!((c[0], c[2]), (16, 14), "asked 16, skipped 14: {c:?}");
}

/// REQ: DNS-011, NFR-004 (ADR-230) — the validation's own question is never claimed: with the client's
/// own `v.t. NS` among the keys, it went upstream once (it is the validation's question, asked by
/// the library's handle), and the plan asked only the other key.
#[tokio::test]
async fn dns_011_offline_prefetch_never_claims_the_validations_own_question() {
    let z = Arc::new(zone());
    let counts = Arc::default();
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
    let (v, stats, _dir) = planning(&z, &[("v.t", rtype::NS), ("l.v.t", rtype::NS)]);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("v.t", rtype::NS),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert!(r.upstream_id == 1, "named by the member that answered it");
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    // The validation library asks for the zone cut at the question's own name, which is the
    // validation's own question again and goes upstream as it does without a plan: twice.
    let with_plan = counting(&counts, "v.t.", RecordType::NS);
    let alone = Arc::default();
    let relay = member_lagged(server, as_served(), recording(&alone, Vec::new())).await;
    let (v, _stats, _dir) = validator_of(&z);
    let v = v.with_prefetch(false);
    let g = group_at(&[relay.addr], Strategy::Failover);
    v.resolve(
        &g,
        question("v.t", rtype::NS),
        Duration::from_secs(5),
        true,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        with_plan,
        counting(&alone, "v.t.", RecordType::NS),
        "v.t. NS: as many times as without a plan"
    );
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns)[0],
        1,
        "the plan asked l.v.t. only"
    );
}

/// REQ: DNS-011, UPS-006, OBS-019 (ADR-201, ADR-202) — the member a validation names is the one that
/// answered its question, whichever members its plan's questions go to: the first member holds the
/// planned key past the hedge, the second answers it, and the validation still names the first.
#[tokio::test]
async fn dns_011_offline_prefetch_the_member_that_answered_is_the_questions() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let held = recording(&counts, vec![("held.v.t.", RecordType::NS, 600)]);
    let first = member_lagged(server, as_served(), held).await;
    let second = member(server, as_served(), 0).await;
    let (v, _stats, _dir) = planning(&z, &[("held.v.t", rtype::NS)]);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id),
        (Verdict::Insecure, 1),
        "the first member answered the question"
    );
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
}

/// REQ: DNS-011, UPS-006 (ADR-201) — a bogus answer's second validation has a plan of its own, and
/// that plan asks the other members only: the first member (whose `www.s.t. A` was bogus) gets the
/// planned `s.t. NS` once, from the first validation's plan, the second member once, from the
/// retry's.
#[tokio::test]
async fn dns_011_offline_prefetch_a_retry_asks_only_the_other_members() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let (first_seen, second_seen) = (Arc::default(), Arc::default());
    let first = member_lagged(server, strips_www(), recording(&first_seen, Vec::new())).await;
    let second = member_lagged(server, as_served(), recording(&second_seen, Vec::new())).await;
    let (v, stats, _dir) = planning(&z, &[("s.t", rtype::NS)]);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 2, 1),
        "served by the second member after the first's bogus answer"
    );
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        (
            counting(&first_seen, "s.t.", RecordType::NS),
            counting(&second_seen, "s.t.", RecordType::NS)
        ),
        (1, 1),
        "each member got the planned key once"
    );
    assert_eq!(
        stats.prefetch_plans.load(Ordering::Relaxed),
        2,
        "a plan for each validation"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-230) — a question of the plan still out when its validation ends is
/// kept if the validation ended with a verdict and dropped if it ended in doubt: `held.v.t. NS` is
/// held back 1 s, longer than the validation; after a secure `a. A` the answer is in the question
/// cache (one entry more once it arrives), after a bogus `www.s.t. A` (the first member strips the
/// signature) it is not. Either way it counts as late.
#[tokio::test]
async fn dns_011_offline_prefetch_a_late_answer_is_kept_only_after_a_verdict() {
    for (name, strips, kept) in [("a", false, 1usize), ("www.s.t", true, 0)] {
        let z = Arc::new(zone());
        let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
        let counts = Arc::default();
        let held = recording(&counts, vec![("v.t.", RecordType::NS, 1_000)]);
        let edit = if strips { strips_www() } else { as_served() };
        let relay = member_lagged(server, edit, held).await;
        let (v, stats, _dir) = planning(&z, &[("v.t", rtype::NS)]);
        let g = group_at(&[relay.addr], Strategy::Failover);
        let r = v
            .resolve(
                &g,
                question(name, rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            r.verdict,
            if strips {
                Verdict::Bogus
            } else {
                Verdict::Secure
            },
            "{name}"
        );
        let before = v.question_cache_entries();
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        let after = v.question_cache_entries();
        assert_eq!(
            after.saturating_sub(before),
            kept,
            "{name}: the held answer is kept after a verdict only (entries {before} then {after})"
        );
        assert_eq!(
            prefetch_counts(&stats, PrefetchType::Ns),
            [1, 0, 0, 1],
            "{name}: asked, used, skipped, late"
        );
    }
}

/// REQ: DNS-011, NFR-004 (ADR-230) — with the switch off a validation is today's: the same upstream
/// questions as one with a plan that has nothing to claim, no plan counted, and nothing in the
/// prefetch's counts.
#[tokio::test]
async fn dns_011_offline_prefetch_off_is_todays_behaviour() {
    let z = Arc::new(zone());
    let counts = Arc::default();
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
    let (v, stats, _dir) = planning(&z, &WALK);
    let v = v.with_prefetch(false);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert_eq!(asked(&relay), 8, "the questions of today's walk");
    assert_eq!(stats.prefetch_plans.load(Ordering::Relaxed), 0);
    for ty in PrefetchType::ALL {
        assert_eq!(prefetch_counts(&stats, ty), [0, 0, 0, 0], "{}", ty.label());
    }
    assert_eq!(stats.prefetch_in_flight.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011, NFR-001 (ADR-230) — an answer the question cache doesn't keep is used once by the
/// validation whose plan asked ahead: `steer.s.t.`'s server answers an NS question with an empty NOERROR
/// (nothing to keep), and `dns.s.t. A` asks it a few hops after the plan's question has been answered.
/// With the plan on, the upstream gets as many NS questions at `steer.s.t.` as with it off, not one more.
#[tokio::test]
async fn dns_011_offline_prefetch_an_answer_the_cache_does_not_keep_is_used_by_its_validation() {
    let z = Arc::new(zone());
    let mut counted = Vec::new();
    for on in [false, true] {
        let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
        let counts = Arc::default();
        let relay = member_lagged(server, as_served(), recording(&counts, Vec::new())).await;
        let (v, stats, _dir) = if on {
            planning(&z, &[("steer.s.t", rtype::NS)])
        } else {
            let (v, stats, dir) = validator_of(&z);
            (v.with_prefetch(false), stats, dir)
        };
        let g = group_at(&[relay.addr], Strategy::Failover);
        let r = v
            .resolve(
                &g,
                question("dns.s.t", rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        assert_eq!(r.verdict, Verdict::Insecure, "plan {on}");
        counted.push((
            counting(&counts, "steer.s.t.", RecordType::NS),
            prefetch_counts(&stats, PrefetchType::Ns),
        ));
    }
    assert!(
        counted[0].0 >= 1,
        "the library asks for the zone cut at steer.s.t."
    );
    assert_eq!(
        counted[0].0, counted[1].0,
        "NS steer.s.t.: as many with the plan as without ({counted:?})"
    );
    assert_eq!(
        counted[1].1[..2],
        [1, 1],
        "the plan's question was asked and used: {counted:?}"
    );
}

/// What a validation of `x.l.v.t. A` through two members came to, with the first member holding
/// `l.v.t. NS` for `hold_ms` (past the budget): its verdict if it had one, and how long it took.
async fn held_key_row(prefetch: bool, hold_ms: u64) -> (Option<Verdict>, Duration) {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let held = recording(&counts, vec![("l.v.t.", RecordType::NS, hold_ms)]);
    let first = member_lagged(server, as_served(), held).await;
    let second = member(server, as_served(), 0).await;
    let (v, _stats, _dir) = planning(&z, &[("l.v.t", rtype::NS)]);
    let v = v.with_prefetch(prefetch);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    // The group's handle is made with this question's budget.
    let budget = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let r = v
        .resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
        .await;
    let took = started.elapsed();
    let _ = v.wait_prefetch_idle(Duration::from_secs(5)).await;
    (r.ok().map(|r| r.verdict), took)
}

/// REQ: DNS-011, NFR-004 (ADR-201, ADR-230) — the failure corner: a question the plan asked ahead
/// is held past the budget at the first member. Without a plan, the library's own ask of it fails
/// one budget after it began, the validation ends bogus, and ADR-201 asks it again at the second
/// member. With a plan, the library's ask waits for the plan's question, which fails at the same
/// time; it fails at once (as its own question would have), not asking again with a whole budget
/// that would outlast the lookup's share of the deadline: the same verdict class within two
/// budgets.
#[tokio::test]
async fn dns_011_offline_prefetch_a_plan_leader_held_past_the_budget_leaves_the_verdict_class() {
    let off = held_key_row(false, 1_500).await;
    let on = held_key_row(true, 1_500).await;
    eprintln!("held past the budget: off {off:?}, on {on:?}");
    assert_eq!(
        off.0,
        Some(Verdict::Insecure),
        "today: retried at the second member"
    );
    assert_eq!(on.0, off.0, "the same verdict class with a plan");
    for (what, took) in [("off", off.1), ("on", on.1)] {
        assert!(
            took < Duration::from_millis(1_500),
            "{what}: the validation didn't wait for the held answer, took {took:?}"
        );
    }
}

// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — what the plan claims from an answer: the questions the
// validation library asks next for the unsigned owners of the answer (its walk to each zone cut), the
// cut's proof, and nothing that would change a verdict: the same shapes with the plan on and off.

/// A name in wire form, uncompressed.
fn wire_name(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.').filter(|l| !l.is_empty()) {
        out.push(u8::try_from(label.len()).unwrap());
        out.extend(label.bytes());
    }
    out.push(0);
    out
}

/// A record of a hand-made answer: its owner, type and RDATA.
type Raw<'a> = (&'a str, u16, Vec<u8>);

/// An unsigned record at `name` of type `qtype`.
fn raw(name: &str, qtype: u16) -> Raw<'_> {
    (name, qtype, vec![0, 0, 0, 0])
}

/// A signature over the `covered` records of `name`.
fn sig(name: &str, covered: u16) -> Raw<'_> {
    let mut rd = covered.to_be_bytes().to_vec();
    rd.extend([0u8; 16]);
    rd.extend(wire_name("t."));
    rd.extend([0u8; 8]);
    (name, rtype::RRSIG, rd)
}

/// A response to `qname` `qtype` with response code `rc` and these records of its answer, authority and
/// additional sections, written by hand (names uncompressed): what the planner reads of an answer.
fn raw_answer(rc: u8, qname: &str, qtype: u16, sections: [&[Raw<'_>]; 3]) -> Vec<u8> {
    let mut m = vec![0x12, 0x34, 0x81, 0x80 | rc, 0, 1];
    for s in sections {
        m.extend(u16::try_from(s.len()).unwrap().to_be_bytes());
    }
    m.extend(wire_name(qname));
    m.extend(qtype.to_be_bytes());
    m.extend([0, 1]);
    for (name, t, rd) in sections.iter().flat_map(|s| s.iter()) {
        m.extend(wire_name(name));
        m.extend(t.to_be_bytes());
        m.extend([0, 1, 0, 0, 1, 0x2C]);
        m.extend(u16::try_from(rd.len()).unwrap().to_be_bytes());
        m.extend(rd);
    }
    m
}

/// The keys the plan claims for `answer` to `qname` `qtype`, as `name type` (the proof gate free).
fn plan_of(answer: &[u8], qname: &str, qtype: u16) -> Vec<(String, u16)> {
    plan_gated(answer, qname, qtype, 8)
}

/// [`plan_of`] with `free` slots of the unsigned-zone proof free.
fn plan_gated(answer: &[u8], qname: &str, qtype: u16, free: usize) -> Vec<(String, u16)> {
    wayline_upstream::dnssec::prefetch_keys_gated_for_tests(answer, qname, qtype, free)
        .into_iter()
        .map(|(name, t)| (name.display().to_string(), t))
        .collect()
}

fn keys(list: &[(&str, u16)]) -> Vec<(String, u16)> {
    list.iter().map(|(n_, t)| ((*n_).to_owned(), *t)).collect()
}

/// REQ: DNS-011 (ADR-230) — an unsigned record set is looked for a zone cut at its owner and at each
/// ancestor with at least two labels (the library stops at the first with NS of its own, which the
/// answer doesn't say): `x.l.v.t. A` unsigned is NS at `x.l.v.t`, `l.v.t`, `v.t`, and not at `t`
/// (a top-level domain is left to the library); a signed set, and the DS and DNSKEY sets, are no
/// walk.
#[test]
fn dns_011_offline_prefetch_plan_walks_an_unsigned_owner() {
    let a = raw_answer(
        0,
        "x.l.v.t",
        rtype::A,
        [&[raw("x.l.v.t", rtype::A)], &[], &[]],
    );
    assert_eq!(
        plan_of(&a, "x.l.v.t", rtype::A),
        keys(&[
            ("x.l.v.t", rtype::NS),
            ("l.v.t", rtype::NS),
            ("v.t", rtype::NS)
        ])
    );
    let signed_set = raw_answer(
        0,
        "x.l.v.t",
        rtype::A,
        [
            &[raw("x.l.v.t", rtype::A), sig("x.l.v.t", rtype::A)],
            &[],
            &[],
        ],
    );
    assert!(
        plan_of(&signed_set, "x.l.v.t", rtype::A).is_empty(),
        "a signed set is no walk"
    );
    // A signature over another type isn't this set's.
    let other = raw_answer(
        0,
        "x.l.v.t",
        rtype::A,
        [
            &[raw("x.l.v.t", rtype::A), sig("x.l.v.t", rtype::AAAA)],
            &[],
            &[],
        ],
    );
    assert_eq!(plan_of(&other, "x.l.v.t", rtype::A).len(), 3);
    let keys_sets = raw_answer(
        0,
        "x.l.v.t",
        rtype::A,
        [
            &[],
            &[raw("v.t", rtype::DS), raw("v.t", rtype::DNSKEY)],
            &[],
        ],
    );
    assert!(
        plan_of(&keys_sets, "x.l.v.t", rtype::A).is_empty(),
        "DS and DNSKEY sets are no walk"
    );
}

/// REQ: DNS-011 (ADR-230) — the sets of the answer are walked in the library's order, sections one after
/// another and each by first appearance, without a question twice: answer, authority, additional.
#[test]
fn dns_011_offline_prefetch_plan_follows_the_librarys_order() {
    let a = raw_answer(
        0,
        "x.v.t",
        rtype::A,
        [
            &[
                raw("x.v.t", rtype::A),
                raw("y.u.t", rtype::A),
                raw("x.v.t", rtype::A),
            ],
            &[raw("v.t", rtype::NS)],
            &[raw("ns.u.t", rtype::A)],
        ],
    );
    assert_eq!(
        plan_of(&a, "x.v.t", rtype::A),
        keys(&[
            ("x.v.t", rtype::NS),
            ("v.t", rtype::NS),
            ("y.u.t", rtype::NS),
            ("u.t", rtype::NS),
            ("ns.u.t", rtype::NS),
        ])
    );
}

/// REQ: DNS-011 (ADR-230) — an NSEC3 set at an owner name looks for the cut at its parent; a name of
/// one label is asked itself and its (1-label) ancestor is left to the library.
#[test]
fn dns_011_offline_prefetch_plan_nsec3_uses_its_parent_and_one_label_names_stand_alone() {
    let a = raw_answer(
        3,
        "x.v.t",
        rtype::A,
        [&[], &[raw("abcd.v.t", rtype::NSEC3)], &[]],
    );
    assert_eq!(
        plan_of(&a, "x.v.t", rtype::A)[0],
        ("v.t".to_owned(), rtype::NS),
        "the walk starts at the NSEC3 owner's parent"
    );
    let one = raw_answer(3, "nx.u", rtype::A, [&[], &[raw("u", rtype::SOA)], &[]]);
    let plan = plan_of(&one, "nx.u", rtype::A);
    assert_eq!(
        plan[0],
        ("u".to_owned(), rtype::NS),
        "a one-label owner: its own NS"
    );
    assert!(
        !plan[1..].iter().any(|(n_, _)| n_ == "t" || n_.is_empty()),
        "no NS question at a one-label ancestor: {plan:?}"
    );
    let two = raw_answer(0, "a.u", rtype::A, [&[raw("a.u", rtype::A)], &[], &[]]);
    assert_eq!(
        plan_of(&two, "a.u", rtype::A),
        keys(&[("a.u", rtype::NS)]),
        "a.u. asks its own NS; u. is left to the library"
    );
}

/// REQ: DNS-011 (ADR-230) — for a DS question, an unsigned record at or below the question's name
/// looks for the cut from the question's parent (the library's special case for servers that answer
/// a DS question from the child zone): `v.t. DS` answered with the child's unsigned SOA walks from
/// `t`.
#[test]
fn dns_011_offline_prefetch_plan_a_ds_question_starts_at_the_parent() {
    let a = raw_answer(0, "v.t", rtype::DS, [&[], &[raw("v.t", rtype::SOA)], &[]]);
    let plan = plan_of(&a, "v.t", rtype::DS);
    assert_eq!(
        plan[0],
        ("t".to_owned(), rtype::NS),
        "from the parent: {plan:?}"
    );
    assert!(
        !plan.contains(&("v.t".to_owned(), rtype::NS)),
        "not from the question's own name: {plan:?}"
    );
}

/// REQ: DNS-011 (ADR-230) — a denial whose authority sets are all unsigned (and none a DS) is also
/// walked from the question's name, as the library does when every authority set is insecure:
/// `a.b.nx.v.t. A` NXDOMAIN with an unsigned SOA at `v.t` is NS at `v.t` first, then at the name and
/// each ancestor down to `v.t`; with a signed authority set it is not.
#[test]
fn dns_011_offline_prefetch_plan_an_insecure_denial_walks_from_the_question() {
    let a = raw_answer(
        3,
        "a.b.nx.v.t",
        rtype::A,
        [&[], &[raw("v.t", rtype::SOA)], &[]],
    );
    assert_eq!(
        plan_of(&a, "a.b.nx.v.t", rtype::A),
        keys(&[
            ("v.t", rtype::NS),
            ("a.b.nx.v.t", rtype::NS),
            ("b.nx.v.t", rtype::NS),
            ("nx.v.t", rtype::NS),
            ("v.t", rtype::SOA),
        ])
    );
    let signed = raw_answer(
        3,
        "a.b.nx.v.t",
        rtype::A,
        [&[], &[raw("v.t", rtype::SOA), sig("v.t", rtype::SOA)], &[]],
    );
    assert_eq!(plan_of(&signed, "a.b.nx.v.t", rtype::A), []);
}

/// REQ: DNS-011 (ADR-230) — the SOA the unsigned-zone proof starts with is asked only for an unsigned
/// SOA in the authority section of an answer with no answer records, with the proof's slots to spare
/// (more than half free): a signed denial's SOA is no hint (one more question for every signed
/// denial), and neither is a gate with 4 free.
#[test]
fn dns_011_offline_prefetch_plan_asks_the_proofs_soa_for_an_unsigned_hint_only() {
    let unsigned = raw_answer(
        3,
        "a.nx.v.t",
        rtype::A,
        [&[], &[raw("v.t", rtype::SOA)], &[]],
    );
    let last = |plan: Vec<(String, u16)>| plan.last().cloned();
    assert_eq!(
        last(plan_of(&unsigned, "a.nx.v.t", rtype::A)),
        Some(("v.t".to_owned(), rtype::SOA))
    );
    assert_eq!(
        last(plan_gated(&unsigned, "a.nx.v.t", rtype::A, 4)),
        Some(("nx.v.t".to_owned(), rtype::NS)),
        "no SOA with the proof's slots half taken"
    );
    let deep = raw_answer(
        3,
        "a.nx.v.t",
        rtype::A,
        [&[], &[raw("nx.v.t", rtype::SOA)], &[]],
    );
    assert_eq!(
        last(plan_of(&deep, "a.nx.v.t", rtype::A)),
        Some(("v.t".to_owned(), rtype::SOA)),
        "the proof's first level: the hint's top two labels"
    );
    let signed = raw_answer(
        3,
        "a.nx.v.t",
        rtype::A,
        [&[], &[raw("v.t", rtype::SOA), sig("v.t", rtype::SOA)], &[]],
    );
    assert_eq!(plan_of(&signed, "a.nx.v.t", rtype::A), []);
    let with_answer = raw_answer(
        0,
        "a.nx.v.t",
        rtype::A,
        [&[raw("a.nx.v.t", rtype::A)], &[raw("v.t", rtype::SOA)], &[]],
    );
    assert!(
        !plan_of(&with_answer, "a.nx.v.t", rtype::A).contains(&("v.t".to_owned(), rtype::SOA)),
        "an answer with records starts no proof"
    );
}

/// REQ: DNS-011 (ADR-230) — the walk is for the answer to the validation's own question only, never
/// its own question again, and a truncated answer, a response code other than NOERROR and NXDOMAIN, and one
/// that doesn't parse plan nothing.
#[test]
fn dns_011_offline_prefetch_plan_leaves_the_own_question_and_bad_answers_alone() {
    let a = raw_answer(0, "v.t", rtype::NS, [&[raw("v.t", rtype::NS)], &[], &[]]);
    assert!(
        plan_of(&a, "v.t", rtype::NS).is_empty(),
        "v.t. NS is the validation's own question"
    );
    let servfail = raw_answer(2, "x.v.t", rtype::A, [&[raw("x.v.t", rtype::A)], &[], &[]]);
    assert_eq!(plan_of(&servfail, "x.v.t", rtype::A), []);
    let mut truncated = raw_answer(0, "x.v.t", rtype::A, [&[raw("x.v.t", rtype::A)], &[], &[]]);
    truncated[2] |= 0x02;
    assert_eq!(plan_of(&truncated, "x.v.t", rtype::A), []);
    assert_eq!(plan_of(&[1, 2, 3], "x.v.t", rtype::A), []);
}

/// What a validation came to, as the plan on and off are compared: its verdict (none: no answer),
/// the reason code, the response code, the member named, the member a retry came from, the AD bit and
/// the record sets of the answer (TTLs left out).
#[derive(Debug, PartialEq)]
struct Outcome {
    verdict: Option<Verdict>,
    ede: u16,
    rcode: Option<u16>,
    upstream: u16,
    retried_from: u16,
    authentic: bool,
    sets: Vec<String>,
}

fn outcome(
    r: &Result<wayline_upstream::dnssec::Validated, wayline_upstream::ResolveError>,
) -> Outcome {
    let Ok(v) = r else {
        return Outcome {
            verdict: None,
            ede: 0,
            rcode: None,
            upstream: 0,
            retried_from: 0,
            authentic: false,
            sets: Vec::new(),
        };
    };
    let m = Message::from_vec(&v.bytes).ok();
    let mut sets: Vec<String> = m
        .iter()
        .flat_map(|m| {
            [
                ("answer", &m.answers),
                ("authority", &m.authorities),
                ("additional", &m.additionals),
            ]
            .into_iter()
            .flat_map(|(section, records)| {
                records.iter().map(move |r| {
                    format!("{section} {} {:?} {:?}", r.name, r.record_type(), r.data)
                })
            })
            .collect::<Vec<_>>()
        })
        .collect();
    sets.sort();
    Outcome {
        verdict: Some(v.verdict),
        ede: v.ede,
        rcode: m.as_ref().map(|m| u16::from(m.metadata.response_code)),
        upstream: v.upstream_id,
        retried_from: v.retried_from,
        authentic: m.as_ref().is_some_and(|m| m.metadata.authentic_data),
        sets,
    }
}

/// `s` asked of a fresh validator with the plan on or off: what it came to, and the upstream questions
/// of its own question (leftover ones of the plan waited for).
async fn shape_outcome(s: &Shape, z: &Arc<Zone>, prefetch: bool) -> (Outcome, usize) {
    let budget = Duration::from_secs(5);
    let (v, g, asked, _stats, _dir) = setup_members(Arc::clone(z), members_of(s)).await;
    let v = v.with_prefetch(prefetch);
    warm_up(&v, &g, s, budget).await;
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    let before = asked.load(Ordering::Relaxed);
    let r = v
        .resolve(&g, question(s.name, s.qtype), budget, true, false)
        .await;
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    (outcome(&r), asked.load(Ordering::Relaxed) - before)
}

/// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the plan changes when questions are asked, never what a
/// validation comes to: every one of the 30 shapes of the question budget with the plan on and off
/// gives the same verdict, reason code, response code, member, AD bit and record sets (TTLs left
/// out), and the plan asks the budget's questions, no more (a row that goes up means a rule of the
/// plan is wrong for it).
#[tokio::test]
async fn dns_011_offline_prefetch_matches_the_sequential_walk_on_every_shape() {
    let (mut different, mut counts) = (Vec::new(), Vec::new());
    // One zone for both: its signatures are part of the record sets compared.
    let z = Arc::new(zone());
    for s in shapes() {
        let (off, off_questions) = shape_outcome(s, &z, false).await;
        let (on, on_questions) = shape_outcome(s, &z, true).await;
        eprintln!(
            "{:<26} off {off_questions:>3}  on {on_questions:>3}  {:?}",
            s.label, on.verdict
        );
        if off != on {
            different.push(format!("{}: off {off:?}, on {on:?}", s.label));
        }
        if (off_questions, on_questions) != (s.questions, s.questions) {
            counts.push((s.label, s.questions, off_questions, on_questions));
            // What the plan asked that the library alone doesn't (a multiset difference).
            let (off_list, _, _) = walked(s, false).await;
            let (on_list, _, _) = walked(s, true).await;
            let mut rest = off_list.clone();
            let extra: Vec<&(String, u16)> = on_list
                .iter()
                .filter(|k| match rest.iter().position(|o| o == *k) {
                    Some(i) => {
                        rest.remove(i);
                        false
                    }
                    None => true,
                })
                .collect();
            eprintln!(
                "{}: asked with the plan beyond the library's own: {extra:?}\n  off {off_list:?}\n  on {on_list:?}",
                s.label
            );
        }
    }
    assert!(different.is_empty(), "shapes that differ: {different:#?}");
    assert!(
        counts.is_empty(),
        "(label, budget, off, on) questions that differ from the budget: {counts:?}"
    );
}

/// The questions the validation library asked for `s`'s question with the plan off, in order (what a
/// relay in front of the fake upstream saw after the shape's warm-up), the questions the warm-up asked,
/// and the answer to the shape's own question.
async fn walked_by_the_library(s: &Shape) -> (Vec<(String, u16)>, Vec<(String, u16)>, Vec<u8>) {
    walked(s, false).await
}

/// [`walked_by_the_library`] with the plan on or off, on a runtime of its own ([`apart`]).
async fn walked(s: &Shape, prefetch: bool) -> (Vec<(String, u16)>, Vec<(String, u16)>, Vec<u8>) {
    let s = *s;
    apart(move || walked_run(s, prefetch)).await
}

async fn walked_run(s: Shape, prefetch: bool) -> (Vec<(String, u16)>, Vec<(String, u16)>, Vec<u8>) {
    let s = &s;
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let seen: Arc<std::sync::Mutex<Vec<(String, u16)>>> = Arc::default();
    let own: Arc<std::sync::Mutex<Option<Vec<u8>>>> = Arc::default();
    let (name, qtype) = (n(&format!("{}.", s.name)), RecordType::from(s.qtype));
    let (log, answers) = (Arc::clone(&seen), Arc::clone(&own));
    let relay = member_lagged(
        server,
        Arc::new(move |m: &mut Message| {
            if let Some(q) = m.queries.first() {
                log.lock()
                    .unwrap()
                    .push((q.name().to_ascii(), u16::from(q.query_type())));
                if *q.name() == name && q.query_type() == qtype {
                    answers
                        .lock()
                        .unwrap()
                        .get_or_insert_with(|| m.to_vec().unwrap());
                }
            }
            true
        }),
        Arc::new(|_: &Message| 0),
    )
    .await;
    let (v, _stats, _dir) = validator_of(&z);
    let v = v.with_prefetch(prefetch);
    let g = group_at(&vec![relay.addr; members_of(s)], Strategy::Failover);
    warm_up(&v, &g, s, budget).await;
    let mark = seen.lock().unwrap().len();
    // The answer to the shape's own question is the one after the warm-up.
    own.lock().unwrap().take();
    let _ = v
        .resolve(&g, question(s.name, s.qtype), budget, true, false)
        .await;
    let all = seen.lock().unwrap().clone();
    let answer = own.lock().unwrap().clone().unwrap_or_default();
    (all[mark..].to_vec(), all[..mark].to_vec(), answer)
}

/// Whether `plan` is a subsequence of `asked`.
fn in_order(plan: &[(String, u16)], asked: &[(String, u16)]) -> bool {
    let mut rest = asked.iter();
    plan.iter().all(|k| rest.any(|a| a == k))
}

/// REQ: DNS-011, NFR-001 (ADR-230) — the plan predicts the library's walk: on every shape of the
/// question budget the keys the plan works out from the answer (those the warm-up didn't keep) are,
/// in order, questions the library really asked with the plan off: no waste on the corpus. A change of
/// the validation library (a bump) that changes its walk shows here.
#[tokio::test]
async fn dns_011_offline_prefetch_predicts_the_librarys_walk() {
    let mut waste = Vec::new();
    for s in shapes() {
        let (asked, warm, answer) = walked_by_the_library(s).await;
        let plan: Vec<(String, u16)> =
            wayline_upstream::dnssec::prefetch_keys_for_tests(&answer, s.name, s.qtype)
                .into_iter()
                .map(|(name, t)| (format!("{}.", name.display()), t))
                .filter(|k| !warm.contains(k))
                .collect();
        eprintln!("{:<26} plan {plan:?}", s.label);
        if !in_order(&plan, &asked) {
            waste.push(format!("{}: plan {plan:?} asked {asked:?}", s.label));
        }
    }
    assert!(waste.is_empty(), "keys the library didn't ask: {waste:#?}");
}

/// What the faults of the fault table do to the answer to a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The answer is held back past the query budget.
    Held,
    ServFail,
    /// No answer comes.
    Dropped,
    /// The answer says there are no records.
    Lie,
    Truncated,
    /// The signatures of the answer are altered: what it says is no longer signed by its zone.
    Forged,
}

const FAULTS: [Fault; 6] = [
    Fault::Held,
    Fault::ServFail,
    Fault::Dropped,
    Fault::Lie,
    Fault::Truncated,
    Fault::Forged,
];

/// The faults of a member that fails to answer (or answers with an error or a truncated answer), as
/// against one that answers wrongly ([`Fault::Lie`], [`Fault::Forged`]): with a second member that is up,
/// the verdict of a run that has a wrong answer depends on which member answers which question, and the
/// plan asks the first member alone (before it has failed) where the sequential walk, after the first
/// failure, asks both and takes the first answer (ADR-230, what differs).
const TRANSPORT_FAULTS: [Fault; 4] = [
    Fault::Held,
    Fault::ServFail,
    Fault::Dropped,
    Fault::Truncated,
];

/// The budget of the fault table, and how long a held answer is held: twice it.
const FAULT_BUDGET: Duration = Duration::from_millis(200);
const FAULT_HOLD_MS: u64 = 400;

/// The time constants of a faulted run: the validation's query budget, the members' attempt timeout, and
/// how long a held answer is held. The tests' own are short, and a budget shorter than an attempt
/// timeout (200 ms against 400 ms) is a regime no deployment has: a question that gets no answer from
/// the first member ends the whole budget there, with no hand-over to the second. A deployment's default
/// budget is 2 s and its attempt timeout 400 ms ([`REALISTIC_TIMING`] has their ratio).
#[derive(Debug, Clone, Copy)]
struct Timing {
    budget: Duration,
    attempt: Duration,
    hold_ms: u64,
}

/// The fault table's and the generator's: a budget of 200 ms, attempts of 400 ms, holds of 400 ms.
const TEST_TIMING: Timing = Timing {
    budget: FAULT_BUDGET,
    attempt: Duration::from_millis(400),
    hold_ms: FAULT_HOLD_MS,
};

/// The ratios of a deployment's at half of the cost: a query budget five times the attempt timeout (1 s
/// and 200 ms; a deployment's are 2 s and 400 ms), so that a question that gets no answer from the first
/// member is handed over to the second inside its budget, and a held answer held for twice the attempt
/// timeout (400 ms).
const REALISTIC_TIMING: Timing = Timing {
    budget: Duration::from_secs(1),
    attempt: Duration::from_millis(200),
    hold_ms: 400,
};

/// A relay's edit and lag that apply `faults` (by the question's name, with its trailing dot, and
/// type) to the answers, and hold back every answer by `lag_ms(name, type)` more. With `times`, a
/// fault applies to the first `times` asks of its question only (a transient one; a held answer, which
/// is the lag's, always).
fn faulty(
    faults: Vec<((String, u16), Fault)>,
    lag_ms: impl Fn(&str, u16) -> u64 + Send + Sync + 'static,
    times: Option<usize>,
    hold_ms: u64,
) -> (Edit, Lag) {
    let find = move |m: &Message| {
        let q = m.queries.first()?;
        let key = (q.name().to_ascii(), u16::from(q.query_type()));
        faults
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, f)| (*f, key))
    };
    let find = Arc::new(find);
    let for_lag = Arc::clone(&find);
    let lag: Lag = Arc::new(move |m: &Message| {
        let q = m.queries.first();
        let base = q.map_or(0, |q| {
            lag_ms(&q.name().to_ascii(), u16::from(q.query_type()))
        });
        match (*for_lag)(m) {
            Some((Fault::Held, _)) => base + hold_ms,
            _ => base,
        }
    });
    let seen = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        (String, u16),
        usize,
    >::new()));
    let edit: Edit = Arc::new(move |m: &mut Message| {
        let Some((fault, key)) = (*find)(m) else {
            return true;
        };
        if let Some(times) = times {
            let mut seen = seen.lock().unwrap();
            let n = seen.entry(key).or_insert(0);
            *n += 1;
            if *n > times {
                return true;
            }
        }
        match fault {
            Fault::ServFail => {
                m.metadata.response_code = ResponseCode::ServFail;
                m.answers.clear();
                m.authorities.clear();
                m.additionals.clear();
                true
            }
            Fault::Dropped => false,
            Fault::Lie => {
                m.metadata.response_code = ResponseCode::NoError;
                m.answers.clear();
                m.authorities.clear();
                true
            }
            Fault::Truncated => {
                m.metadata.truncation = true;
                m.answers.clear();
                m.authorities.clear();
                true
            }
            Fault::Forged => {
                for r in m.answers.iter_mut().chain(m.authorities.iter_mut()) {
                    if let RData::DNSSEC(DNSSECRData::RRSIG(sig)) = &r.data {
                        let mut bytes = sig.sig().to_vec();
                        if let Some(first) = bytes.first_mut() {
                            *first ^= 0xff;
                        }
                        r.data = RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(
                            sig.input().clone(),
                            bytes,
                        )));
                    }
                }
                true
            }
            Fault::Held => true,
        }
    });
    (edit, lag)
}

/// How [`faulted_with`] runs a validation.
#[derive(Debug, Clone, Copy)]
struct Run {
    /// The plan on or off.
    prefetch: bool,
    /// A second member without faults after the first, where ADR-201's retry can go.
    second_member: bool,
    /// Each fault applies to the first `times` asks of its question only, or to every one.
    times: Option<usize>,
    /// The budget, the attempt timeout and the hold of the run.
    timing: Timing,
}

/// What `s`'s question comes to through a fresh validator and one member that applies `faults`, with
/// the plan on or off: the verdict, or none.
async fn faulted(
    s: &Shape,
    faults: Vec<((String, u16), Fault)>,
    lag_ms: impl Fn(&str, u16) -> u64 + Send + Sync + 'static,
    prefetch: bool,
) -> Option<Verdict> {
    let run = Run {
        prefetch,
        second_member: false,
        times: None,
        timing: TEST_TIMING,
    };
    faulted_with(s, faults, lag_ms, run).await
}

/// [`faulted`], through the members and the faults' lifetime `run` says, on a runtime of its own
/// ([`apart`]: a run of the 1,000 seeds would otherwise keep thousands of sockets open).
async fn faulted_with(
    s: &Shape,
    faults: Vec<((String, u16), Fault)>,
    lag_ms: impl Fn(&str, u16) -> u64 + Send + Sync + 'static,
    run: Run,
) -> Option<Verdict> {
    let s = *s;
    apart(move || faulted_run(s, faults, lag_ms, run)).await
}

async fn faulted_run(
    s: Shape,
    faults: Vec<((String, u16), Fault)>,
    lag_ms: impl Fn(&str, u16) -> u64 + Send + Sync + 'static,
    run: Run,
) -> Option<Verdict> {
    let s = &s;
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let (edit, lag) = faulty(faults, lag_ms, run.times, run.timing.hold_ms);
    let relay = member_lagged(server, edit, lag).await;
    let clean = if run.second_member {
        Some(member(server, as_served(), 0).await)
    } else {
        None
    };
    let (v, _stats, _dir) = validator_of(&z);
    let v = v.with_prefetch(run.prefetch);
    let mut addrs = vec![relay.addr];
    addrs.extend(clean.iter().map(|m| m.addr));
    let options = UpstreamOptions {
        timeout: run.timing.attempt,
        ..UpstreamOptions::default()
    };
    let g = Arc::new(Group::new(
        "default",
        addrs
            .iter()
            .zip(1u16..)
            .map(|(addr, id)| slow_to_hedge_with(id, *addr, &options))
            .collect(),
        Strategy::Failover,
    ));
    // The keys of the root and `t.` first, as a node that has been running has them.
    if !s.before.is_empty() {
        for &(name, qtype) in s.before {
            let _ = v
                .resolve(
                    &g,
                    question(name, qtype),
                    Duration::from_secs(5),
                    true,
                    false,
                )
                .await;
        }
    }
    let r = v
        .resolve(
            &g,
            question(s.name, s.qtype),
            run.timing.budget,
            true,
            false,
        )
        .await;
    let _ = v.wait_prefetch_idle(Duration::from_secs(5)).await;
    r.ok().map(|r| r.verdict)
}

/// A question of a shape a fault can hit: what it is called in the table, its name and its type.
type Position = (&'static str, &'static str, u16);

/// A shape of the fault table and its positions.
type FaultRow = (&'static str, Vec<Position>);

/// The positions of the fault table, by row: the questions each shape asks that a fault can hit.
fn fault_positions() -> Vec<FaultRow> {
    vec![
        (
            "nx-v.t-depth-5",
            vec![
                ("the question", "a.b.c.nope.nx.v.t.", rtype::A),
                ("first NS", "a.b.c.nope.nx.v.t.", rtype::NS),
                ("last NS", "nx.v.t.", rtype::NS),
                ("apex NS", "v.t.", rtype::NS),
                ("DS of the cut", "v.t.", rtype::DS),
                ("SOA hint", "v.t.", rtype::SOA),
            ],
        ),
        (
            "secure-cold",
            vec![
                ("the question", "www.s.t.", rtype::A),
                ("a DNSKEY", "s.t.", rtype::DNSKEY),
                ("a chain DS", "s.t.", rtype::DS),
                ("the TLD's DNSKEY", "t.", rtype::DNSKEY),
                ("the TLD's DS", "t.", rtype::DS),
            ],
        ),
    ]
}

/// REQ: DNS-011, NFR-004 (ADR-230) — every fault at every position of a walk comes to the same verdict
/// class with the plan on as off: a question of the walk held past the budget, answered SERVFAIL,
/// dropped, answered with a lie (no records) or truncated, each of the two rows' positions; a plan
/// that is better than today's would be listed in `BETTER` with why (none is).
#[tokio::test]
async fn dns_011_offline_prefetch_faults_at_every_position_leave_the_verdict_class() {
    let mut worse = Vec::new();
    for (row, positions) in fault_positions() {
        let s = shapes().find(|s| s.label == row).unwrap();
        for (position, name, qtype) in positions {
            for fault in FAULTS {
                let faults = vec![((name.to_owned(), qtype), fault)];
                let off = faulted(s, faults.clone(), |_, _| 0, false).await;
                let on = faulted(s, faults, |_, _| 0, true).await;
                eprintln!("{row:<16} {position:<18} {fault:?}: off {off:?} on {on:?}");
                if off != on {
                    worse.push(format!(
                        "{row} {position} {fault:?}: off {off:?}, on {on:?}"
                    ));
                }
            }
        }
    }
    assert!(
        worse.is_empty(),
        "plan on differs from plan off: {worse:#?}"
    );
}

/// The generator's hold-back of every answer for `seed`: 0 to 4 ms, by the question.
fn seeded_lag(seed: u64) -> impl Fn(&str, u16) -> u64 + Send + Sync + Copy + 'static {
    move |name: &str, qtype: u16| {
        let mut h = seed ^ u64::from(qtype);
        for b in name.bytes() {
            h = h.rotate_left(5) ^ u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01B3);
        }
        SplitMix64(h).draw() % 5
    }
}

/// REQ: DNS-011, NFR-004 (ADR-230) — a seeded generator of faults: for each seed, the questions of a
/// validation (of `a.b.c.nope.nx.v.t. A` or of `www.s.t. A`, with one member or with a second one
/// without faults, by the seed's remainder of 4) with the plan off are recorded, a few of them (by
/// identity: the same questions fail in both runs) get a fault, and every answer is held back 0 to 4 ms
/// (also by identity); the verdict class with the plan on is the plan off's. With a second member the
/// faults are the transport ones ([`TRANSPORT_FAULTS`]), and the run's constants a deployment's ratios
/// ([`REALISTIC_TIMING`]). 40 seeds run (1,000 in the ignored run); the seed is in the failure.
async fn generated(seeds: u64) {
    // Four kinds of run, in turn: the fixture (a denial in an unsigned zone, or a secure answer
    // from a cold validator) with one member or with a second one without faults.
    let kinds = [
        ("nx-v.t-depth-5", false),
        ("secure-cold", false),
        ("nx-v.t-depth-5", true),
        ("secure-cold", true),
    ];
    let mut worse = Vec::new();
    for seed in 1..=seeds {
        let (label, second_member) = kinds[usize::try_from(seed % 4).unwrap()];
        let s = shapes().find(|s| s.label == label).unwrap();
        let lag = seeded_lag(seed);
        let (asked, _, _) = walked_by_the_library(s).await;
        let mut rng = SplitMix64(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut faults: Vec<((String, u16), Fault)> = Vec::new();
        for k in &asked {
            if rng.draw().is_multiple_of(8) {
                let pool: &[Fault] = if second_member {
                    &TRANSPORT_FAULTS
                } else {
                    &FAULTS
                };
                let f =
                    pool[usize::try_from(rng.draw() % u64::try_from(pool.len()).unwrap()).unwrap()];
                faults.push((k.clone(), f));
            }
        }
        // With a second member the questions that get no answer are handed over inside the budget, as a
        // deployment's are: the tests' own constants (a budget of 200 ms against attempts of 400 ms) leave
        // no time for that, and a run there differs for reasons of its own (ADR-230, what differs).
        let timing = if second_member {
            REALISTIC_TIMING
        } else {
            TEST_TIMING
        };
        let run = |prefetch| Run {
            prefetch,
            second_member,
            times: None,
            timing,
        };
        let off = faulted_with(s, faults.clone(), lag, run(false)).await;
        let on = faulted_with(s, faults.clone(), lag, run(true)).await;
        if off != on {
            worse.push(format!(
                "seed {seed} ({label}, second member {second_member}): faults {faults:?}: off {off:?}, on {on:?}"
            ));
        }
    }
    assert!(
        worse.is_empty(),
        "plan on differs from plan off: {worse:#?}"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-230) — 40 seeds of the generator above.
#[tokio::test]
async fn dns_011_offline_prefetch_generated_faults_leave_the_verdict_class() {
    generated(40).await;
}

/// REQ: DNS-011, NFR-004 (ADR-230) — 1,000 seeds of the generator above (`--ignored`).
#[tokio::test]
#[ignore = "1,000 seeds: run with --ignored"]
async fn dns_011_offline_prefetch_generated_faults_leave_the_verdict_class_1000_seeds() {
    generated(1000).await;
}

/// REQ: NFR-001, NFR-004 (ADR-230) — what a plan sends to a recursive upstream is bounded: the plan's
/// questions are at most a window at once beside the library's own (at most 9 at the relay), and
/// the packets a recursive upstream would send for them (1 + the labels below the zone's apex for
/// an NS question) are, beyond today's, at most 11 for each question asked and not used. Over every
/// shape, and `nx-v.t-depth-10`'s ten-deep walk in particular.
#[tokio::test]
async fn dns_011_offline_prefetch_packets_on_the_recursive_path_are_bounded() {
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, true);
    let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let budget = Duration::from_secs(5);
    let mut bad = Vec::new();
    for s in shapes() {
        let mut modelled = [0usize; 2];
        let (mut asked_used, mut peak) = ((0u64, 0u64), 0);
        for (i, on) in [false, true].into_iter().enumerate() {
            let (v, g, stats) = connect(addr, &anchors, members_of(s));
            let v = v.with_prefetch(on);
            bench.start_sample(false);
            warm_up(&v, &g, s, budget).await;
            assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
            bench.hops.uniform.store(15, Ordering::Relaxed);
            bench.start_sample(true);
            let _ = v
                .resolve(&g, question(s.name, s.qtype), budget, true, false)
                .await;
            assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
            modelled[i] = bench.modelled.load(Ordering::Relaxed);
            if on {
                peak = bench.peak.load(Ordering::Relaxed);
                let mut asked = 0;
                let mut used = 0;
                for ty in PrefetchType::ALL {
                    asked += stats.prefetch_of(ty, PrefetchResult::Asked);
                    used += stats.prefetch_of(ty, PrefetchResult::Used);
                }
                asked_used = (asked, used);
            }
        }
        let (asked, used) = asked_used;
        let extra = modelled[1].saturating_sub(modelled[0]);
        eprintln!(
            "{:<26} modelled off {} on {}  asked {asked} used {used}  peak {peak}",
            s.label, modelled[0], modelled[1]
        );
        if modelled[1] > 16 * 11
            || u64::try_from(extra).unwrap() > 11 * asked.saturating_sub(used)
            || peak > 9
        {
            bad.push(format!(
                "{}: modelled {modelled:?}, asked {asked}, used {used}, peak {peak}",
                s.label
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "packets or questions out of bounds: {bad:#?}"
    );
}

// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — a zone's DS is asked beside its keys: the library asks
// a zone's DS right after the answer to its DNSKEY question (unless its keys are trust anchors or it
// is the root), so a plan that leads the DNSKEY question claims the DS question with it.

/// A validator for `z` whose anchors file holds the root's key and a key of `t.`.
fn validator_with_a_key_of_t(z: &Zone) -> (Validator, Arc<Stats>, tempfile::TempDir) {
    use hickory_net::proto::dnssec::PublicKey as _;
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    let t_key = z.tld.sets[&(n("t."), RecordType::DNSKEY)]
        .iter()
        .find_map(|r| match &r.data {
            RData::DNSSEC(DNSSECRData::DNSKEY(k)) => Some(k.clone()),
            _ => None,
        })
        .unwrap();
    std::fs::write(
        &anchors,
        format!(
            ". 3600 IN DNSKEY 257 3 15 {}\nt. 3600 IN DNSKEY 257 3 15 {}\n",
            b64(&z.key[4..]),
            b64(t_key.public_key().public_bytes())
        ),
    )
    .unwrap();
    let stats = Arc::new(Stats::default());
    let v = Validator::new(&[], Arc::clone(&stats))
        .with_anchors_file(anchors.to_str())
        .with_prefetch(prefetch_on());
    (v, stats, dir)
}

/// REQ: DNS-011, NFR-001 (ADR-230) — `www.s.t. A` on a cold validator asks the same 6 questions with the
/// plan on, but the chain is 4 deep, not 6: the DS of `s.t.` and of `t.` are asked with their keys.
#[tokio::test]
async fn dns_011_offline_prefetch_a_zones_ds_is_asked_beside_its_dnskey() {
    let z = Arc::new(zone());
    let bench = Bench::new(Hops::per_zone(Vec::new()), 0.0, 1, false);
    let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let (v, g, stats) = connect(addr, &anchors, 1);
    let v = v.with_prefetch(true);
    bench.hops.uniform.store(15, Ordering::Relaxed);
    bench.start_sample(true);
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        (
            questions_total(&stats),
            bench.packets.load(Ordering::Relaxed),
            bench.depth.load(Ordering::Relaxed)
        ),
        (6, 6, 4),
        "questions, packets, chain"
    );
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ds),
        [2, 2, 0, 0],
        "asked, used, skipped, late: the DS of s.t. and t."
    );
}

/// REQ: DNS-011 (ADR-230) — no DS is asked ahead for the root (it has none, and its keys are the
/// anchors), nor for a zone that owns a trust anchor of its own (a key of `t.` in the anchors file):
/// the same questions as with the plan off, and the validation's own `s.t. DNSKEY` question is
/// never claimed beside either.
#[tokio::test]
async fn dns_011_offline_prefetch_asks_no_ds_for_the_root_an_anchor_or_its_own_question() {
    let z = Arc::new(zone());
    let (v, stats, _dir) = validator_of(&z);
    let v = v.with_prefetch(true);
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let g = group_at(&[server], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("a", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        (
            stats.prefetch_plans.load(Ordering::Relaxed),
            prefetch_counts(&stats, PrefetchType::Ds)
        ),
        (0, [0, 0, 0, 0]),
        "the root's keys: no plan, no DS"
    );
    // A key of t. among the anchors: the DS of s.t. is asked beside its keys, t.'s is not.
    let mut seen = Vec::new();
    for on in [false, true] {
        let (v, stats, _dir) = validator_with_a_key_of_t(&z);
        let v = v.with_prefetch(on);
        let r = v
            .resolve(
                &g,
                question("www.s.t", rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(r.verdict, Verdict::Secure, "prefetch {on}");
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        seen.push((
            questions_total(&stats),
            prefetch_counts(&stats, PrefetchType::Ds),
        ));
    }
    assert_eq!(
        seen[0].0, seen[1].0,
        "the same questions with the plan on and off"
    );
    assert_eq!(
        seen[1].1,
        [1, 1, 0, 0],
        "asked, used, skipped, late: s.t.'s DS beside its keys, none for t. (an anchor)"
    );
    // The validation's own question is a DNSKEY question: asked as it is, with the same total.
    let mut totals = Vec::new();
    for on in [false, true] {
        let (v, stats, _dir) = validator_of(&z);
        let v = v.with_prefetch(on);
        let r = v
            .resolve(
                &g,
                question("s.t", rtype::DNSKEY),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        totals.push((r.verdict, questions_total(&stats)));
    }
    assert_eq!(
        totals[0], totals[1],
        "own DNSKEY question: the same with the plan on and off"
    );
}

/// What a validation of `qname` `qtype` through two members comes to, the first holding `held` past
/// the budget (400 ms), with the plan on or off.
async fn held_row(
    prefetch: bool,
    qname: &str,
    qtype: u16,
    held: (&'static str, RecordType),
) -> (Option<Verdict>, Duration) {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let lag = recording(&counts, vec![(held.0, held.1, 1_500)]);
    let first = member_lagged(server, as_served(), lag).await;
    let second = member(server, as_served(), 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let v = v.with_prefetch(prefetch);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let started = std::time::Instant::now();
    let r = v
        .resolve(
            &g,
            question(qname, qtype),
            Duration::from_millis(400),
            true,
            false,
        )
        .await;
    let took = started.elapsed();
    let _ = v.wait_prefetch_idle(Duration::from_secs(5)).await;
    (r.ok().map(|r| r.verdict), took)
}

/// REQ: DNS-011, NFR-004 (ADR-201, ADR-230) — the failure corner at the DS position: `s.t. DS` held
/// past the budget at the first member leaves the verdict class of today's walk (the bogus answer is
/// asked again at the second member) within two budgets.
#[tokio::test]
async fn dns_011_offline_prefetch_a_ds_held_past_the_budget_leaves_the_verdict_class() {
    let held = ("s.t.", RecordType::DS);
    let off = held_row(false, "www.s.t", rtype::A, held).await;
    let on = held_row(true, "www.s.t", rtype::A, held).await;
    eprintln!("DS held past the budget: off {off:?}, on {on:?}");
    assert_eq!(on.0, off.0, "the same verdict class with the plan on");
    for (what, took) in [("off", off.1), ("on", on.1)] {
        assert!(
            took < Duration::from_millis(1_500),
            "{what}: the validation didn't wait for the held answer, took {took:?}"
        );
    }
}

/// Eight NS names at `v.t.` that the relay holds for 1.5 s, longer than any budget of these tests.
const HELD_EIGHT: [&str; 8] = [
    "h1.v.t.", "h2.v.t.", "h3.v.t.", "h4.v.t.", "h5.v.t.", "h6.v.t.", "h7.v.t.", "h8.v.t.",
];

/// REQ: UPS-006, DNS-011, NFR-004 (ADR-230) — what questions asked ahead come to is the member's
/// health too, but their failures are not held against it: one cold query whose plan asks eight NS
/// questions that all time out at the member is eight timeouts at once (three in a row open a
/// breaker, for 10 s and longer), and the member is no less healthy for it. The member counts the
/// eight failures (the metrics show them), its breaker stays closed, and no failure is consecutive.
#[tokio::test]
async fn dns_011_offline_prefetch_questions_asked_ahead_that_time_out_leave_the_breaker_closed() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let hold = HELD_EIGHT
        .iter()
        .map(|name| (*name, RecordType::NS, 1_500))
        .collect();
    let relay = member_lagged(server, as_served(), recording(&counts, hold)).await;
    let keys: Vec<(&str, u16)> = HELD_EIGHT
        .iter()
        .map(|name| (name.trim_end_matches('.'), rtype::NS))
        .collect();
    let (v, stats, _dir) = planning(&z, &keys);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let r = v
        .resolve(
            &g,
            question("a", rtype::A),
            Duration::from_millis(400),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    // The attempts that outlived their questions end at their own timeouts.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns)[0],
        8,
        "the plan asked all eight"
    );
    let health = &g.members()[0].health;
    let snapshot = health.snapshot();
    assert_eq!(snapshot.failures, 8, "the member counts the eight timeouts");
    assert_eq!(health.consecutive_failures(), 0, "none of them in a row");
    assert_eq!(
        snapshot.breaker,
        Breaker::Closed,
        "and its breaker is closed"
    );
}

/// REQ: UPS-006 (ADR-230) — a real question's timeouts count against the member exactly as before:
/// three in a row open the breaker (the same relay, the same hold, asked through the group).
/// Attempts that run at the same time count once (ADR-232), so each question is asked only after
/// the member has recorded the timeout of the one before: the client's budget and the attempt's own
/// timeout end together, and on a slow runner the next question could start before the end of the
/// previous attempt was recorded.
#[tokio::test]
async fn dns_011_offline_real_questions_that_time_out_still_open_the_breaker() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let hold = vec![("h1.v.t.", RecordType::NS, 1_500)];
    let relay = member_lagged(server, as_served(), recording(&counts, hold)).await;
    let g = group_at(&[relay.addr], Strategy::Failover);
    let health = &g.members()[0].health;
    for recorded in 1..=3 {
        let r = g
            .resolve(question("h1.v.t", rtype::NS), Duration::from_millis(150))
            .await;
        assert!(r.is_err(), "held past the budget");
        let waited = std::time::Instant::now();
        while health.snapshot().failures < recorded && waited.elapsed() < Duration::from_secs(2) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            health.snapshot().failures,
            recorded,
            "the timeout of question {recorded} was recorded before the next one"
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snapshot = health.snapshot();
    assert_eq!(snapshot.failures, 3, "the three timeouts counted");
    assert_eq!(
        snapshot.breaker,
        Breaker::Open,
        "and three in a row open it"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-230) — a validation dropped before it ended (its future cancelled, as a
/// client that gives up does) ends in doubt, as one that ended bogus does: what its plan kept is
/// dropped from the question cache. `v.t. NS` is asked ahead and kept at once while the validation
/// waits for the root's keys, which are held for longer than the test runs.
#[tokio::test]
async fn dns_011_offline_prefetch_a_cancelled_validation_drops_what_its_plan_kept() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let held = recording(&counts, vec![(".", RecordType::DNSKEY, 3_000)]);
    let relay = member_lagged(server, as_served(), held).await;
    let (v, stats, _dir) = planning(&z, &[("v.t", rtype::NS)]);
    let g = group_at(&[relay.addr], Strategy::Failover);
    {
        let resolving = v.resolve(
            &g,
            question("a", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        );
        tokio::pin!(resolving);
        tokio::select! {
            _ = &mut resolving => panic!("the validation waits for the root's keys"),
            () = tokio::time::sleep(Duration::from_millis(300)) => {}
        }
        assert_eq!(
            v.question_cache_entries(),
            1,
            "the plan's answer is kept while the validation waits"
        );
        // `resolving` is dropped here: the validation is cancelled.
    }
    assert_eq!(
        v.question_cache_entries(),
        0,
        "and it is dropped with the validation"
    );
    assert_eq!(prefetch_counts(&stats, PrefetchType::Ns)[..2], [1, 0]);
}

/// Eight more NS names at `v.t.`, which a plan claims after the first eight.
const LATER_EIGHT: [&str; 8] = [
    "h9.v.t.", "h10.v.t.", "h11.v.t.", "h12.v.t.", "h13.v.t.", "h14.v.t.", "h15.v.t.", "h16.v.t.",
];

/// REQ: DNS-011, NFR-004 (ADR-230) — a validation cancelled while its plan has questions out leaves
/// nothing behind: the questions out end, their answers dropped, the count in flight and the pool come
/// back, and the plan starts none afterwards: the eight keys it had left are never asked.
#[tokio::test]
async fn dns_011_offline_prefetch_a_cancelled_validation_leaves_nothing_in_flight() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let mut hold: Vec<(&'static str, RecordType, u64)> = HELD_EIGHT
        .iter()
        .map(|name| (*name, RecordType::NS, 600))
        .collect();
    hold.push((".", RecordType::DNSKEY, 3_000));
    let relay = member_lagged(server, as_served(), recording(&counts, hold)).await;
    let keys: Vec<(&str, u16)> = HELD_EIGHT
        .iter()
        .chain(&LATER_EIGHT)
        .map(|name| (name.trim_end_matches('.'), rtype::NS))
        .collect();
    let (v, stats, _dir) = planning(&z, &keys);
    let g = group_at(&[relay.addr], Strategy::Failover);
    {
        let resolving = v.resolve(
            &g,
            question("a", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        );
        tokio::pin!(resolving);
        tokio::select! {
            _ = &mut resolving => panic!("the validation waits for the root's keys"),
            () = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        assert_eq!(
            stats.prefetch_in_flight.load(Ordering::Relaxed),
            8,
            "a window of the plan's questions is out"
        );
    }
    assert!(
        v.wait_prefetch_idle(Duration::from_secs(5)).await,
        "the questions out end at their budgets"
    );
    assert_eq!(v.prefetch_slots_free(), 32, "the pool is whole again");
    for name in HELD_EIGHT {
        assert_eq!(counting(&counts, name, RecordType::NS), 1, "{name}");
    }
    for name in LATER_EIGHT {
        assert_eq!(counting(&counts, name, RecordType::NS), 0, "{name}");
    }
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns),
        [8, 0, 8, 8],
        "asked, used, skipped, late: the eight answers came late, the other eight were skipped"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-217, ADR-230) — two validations meet at a planned key: the first one's
/// plan leads `v.t. NS` (held 400 ms) and its validation ends bogus; the second one's library waits
/// for that question, and when the answer comes after a doubtful end it is dropped, not shared: the
/// second validation asks for itself and has its own verdict.
#[tokio::test]
async fn dns_011_offline_prefetch_a_leader_of_a_validation_that_ended_in_doubt_is_asked_again() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let held = recording(&counts, vec![("v.t.", RecordType::NS, 1_000)]);
    let relay = member_lagged(server, strips_www(), held).await;
    let (v, _stats, _dir) = planning(&z, &[("v.t", rtype::NS)]);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let budget = Duration::from_secs(5);
    let first = async {
        v.resolve(&g, question("www.s.t", rtype::A), budget, true, false)
            .await
    };
    let second = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        v.resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
            .await
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap().verdict, Verdict::Bogus, "the first");
    assert_eq!(second.unwrap().verdict, Verdict::Insecure, "the second");
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        counting(&counts, "v.t.", RecordType::NS),
        2,
        "the plan's question, and the second validation's own"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-230) — two validations whose plans share a pool of four free permits: the
/// first one's plan takes all four, the second one's finds none and goes the sequential way, with the
/// verdict of one without a plan and no plan of its own.
#[tokio::test]
async fn dns_011_offline_prefetch_two_plans_share_the_pool_and_the_second_goes_sequentially() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let hold = HELD_EIGHT[..4]
        .iter()
        .map(|name| (*name, RecordType::NS, 1_500))
        .collect();
    let relay = member_lagged(server, as_served(), recording(&counts, hold)).await;
    let keys: Vec<(&str, u16)> = HELD_EIGHT[..4]
        .iter()
        .map(|name| (name.trim_end_matches('.'), rtype::NS))
        .collect();
    let (v, stats, _dir) = planning(&z, &keys);
    let g = group_at(&[relay.addr], Strategy::Failover);
    let permits = v.hold_prefetch_slots(4);
    let budget = Duration::from_millis(600);
    let first = async {
        v.resolve(&g, question("a", rtype::A), budget, true, false)
            .await
    };
    let second = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        v.resolve(&g, question("x.l.v.t", rtype::A), budget, true, false)
            .await
    };
    let (first, second) = tokio::join!(first, second);
    drop(permits);
    assert_eq!(first.unwrap().verdict, Verdict::Secure);
    assert_eq!(second.unwrap().verdict, Verdict::Insecure);
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
    assert_eq!(
        stats.prefetch_plans.load(Ordering::Relaxed),
        1,
        "only the first validation has a plan"
    );
    assert_eq!(
        prefetch_counts(&stats, PrefetchType::Ns)[0],
        4,
        "its four questions asked, the second's none"
    );
}

/// A verdict class a transient fault may turn into with the plan on, compared with the plan off's:
/// the plan's question meets the fault in place of the library's ask, so what the library asks next is
/// a second sample.
fn never_worse(clean: Option<Verdict>, off: Option<Verdict>, on: Option<Verdict>) -> bool {
    // The run without a fault, or what today's walk comes to, or (a SERVFAIL leader is asked again,
    // while an error one fails the waiting ask at once, so a validation that would have ended without
    // a verdict after two sequential failures ends bogus after two at once) the stricter of the two.
    on == clean || on == off || (off.is_none() && on == Some(Verdict::Bogus))
}

/// REQ: DNS-011, NFR-004 (ADR-201, ADR-230) — a fault that comes once (the first ask of a question
/// is answered SERVFAIL, dropped or forged, the second as the zone says), at every position of both
/// rows, with one member and with a second one: with the plan on, the validation comes to what it would
/// without the fault, or to what today's walk comes to (the fault meets the plan's question, and the
/// library's later ask is a second sample, so the plan can be better than today's), or, where today's
/// walk has no verdict, to a bogus one. Never anything else.
#[tokio::test]
async fn dns_011_offline_prefetch_a_fault_that_comes_once_is_never_worse_with_the_plan() {
    let (mut worse, mut differs) = (Vec::new(), 0);
    for (row, positions) in fault_positions() {
        let s = shapes().find(|s| s.label == row).unwrap();
        let run = |prefetch, second_member, times| Run {
            prefetch,
            second_member,
            times,
            timing: TEST_TIMING,
        };
        let clean = faulted_with(s, Vec::new(), |_, _| 0, run(true, false, None)).await;
        for (position, name, qtype) in positions {
            for fault in [Fault::ServFail, Fault::Dropped, Fault::Forged] {
                for second_member in [false, true] {
                    let faults = vec![((name.to_owned(), qtype), fault)];
                    let once = Some(1);
                    let off =
                        faulted_with(s, faults.clone(), |_, _| 0, run(false, second_member, once))
                            .await;
                    let on =
                        faulted_with(s, faults, |_, _| 0, run(true, second_member, once)).await;
                    eprintln!(
                        "once {row:<16} {position:<18} {fault:?} second {second_member:<5}: clean {clean:?} off {off:?} on {on:?}"
                    );
                    differs += usize::from(on != off);
                    if !never_worse(clean, off, on) {
                        worse.push(format!(
                            "{row} {position} {fault:?} second {second_member}: clean {clean:?}, off {off:?}, on {on:?}"
                        ));
                    }
                }
            }
        }
    }
    eprintln!("once: the plan comes to another class than today's in {differs} rows");
    assert!(worse.is_empty(), "worse than today's: {worse:#?}");
}

/// REQ: DNS-011, NFR-004 (ADR-201, ADR-230) — two failures in a row at one member (the first two asks of
/// a question are SERVFAIL, dropped or forged; a second member answers as the zone says), at every
/// position of both rows: the plan's question takes the first, the library's ask the second, and ADR-201
/// retries the validation at the other member, as it does after the two sequential asks of today's walk:
/// the same verdict class, or (as above) a bogus one where today's has none.
#[tokio::test]
async fn dns_011_offline_prefetch_two_failures_at_one_member_leave_the_verdict_class() {
    let mut worse = Vec::new();
    for (row, positions) in fault_positions() {
        let s = shapes().find(|s| s.label == row).unwrap();
        let run = |prefetch| Run {
            prefetch,
            second_member: true,
            times: Some(2),
            timing: TEST_TIMING,
        };
        let clean = faulted_with(s, Vec::new(), |_, _| 0, run(true)).await;
        for (position, name, qtype) in positions {
            for fault in [Fault::ServFail, Fault::Dropped, Fault::Forged] {
                let faults = vec![((name.to_owned(), qtype), fault)];
                let off = faulted_with(s, faults.clone(), |_, _| 0, run(false)).await;
                let on = faulted_with(s, faults, |_, _| 0, run(true)).await;
                eprintln!(
                    "twice {row:<16} {position:<18} {fault:?}: clean {clean:?} off {off:?} on {on:?}"
                );
                if !never_worse(clean, off, on) {
                    worse.push(format!(
                        "{row} {position} {fault:?}: clean {clean:?}, off {off:?}, on {on:?}"
                    ));
                }
            }
        }
    }
    assert!(worse.is_empty(), "worse than today's: {worse:#?}");
}

/// REQ: NFR-001 (ADR-230) — a warm-up waits for the questions its validation's plan still has out: the
/// plan asks `v.t. NS` ahead (held 300 ms), the validation of `x.t. A` ends long before, and when
/// `warm_tld` returns nothing is in flight, so that the counts of the sample that follows don't include
/// a question of the warm-up.
#[tokio::test]
async fn dns_011_offline_bench_a_warm_up_waits_for_the_questions_of_its_plan() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let counts = Arc::default();
    let held = recording(&counts, vec![("v.t.", RecordType::NS, 300)]);
    let relay = member_lagged(server, as_served(), held).await;
    let (v, stats, _dir) = planning(&z, &[("v.t", rtype::NS)]);
    let g = group_at(&[relay.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    assert_eq!(
        stats.prefetch_in_flight.load(Ordering::Relaxed),
        0,
        "nothing of the warm-up is in flight"
    );
    assert_eq!(counting(&counts, "v.t.", RecordType::NS), 1, "it was asked");
}

/// REQ: DNS-011, UPS-006 (ADR-230) — a member that doesn't answer a question is handed over from with the
/// plan on as it is with the plan off: the DS of `s.t.` held, or dropped, at the first of two members (the
/// plan asks it beside the DNSKEY, and its failure doesn't count against the member). With the failure
/// of a question asked ahead counting for nothing at all (no hint to hand the member's next attempt over
/// at once), the runs of these two seeds of the generator, which end secure with the plan off, ended
/// bogus with it on.
#[tokio::test]
async fn dns_011_offline_prefetch_a_member_that_times_out_is_handed_over_from_as_before() {
    let s = shapes().find(|s| s.label == "secure-cold").unwrap();
    let run = |prefetch| Run {
        prefetch,
        second_member: true,
        times: None,
        timing: TEST_TIMING,
    };
    for (seed, fault) in [(223, Fault::Held), (399, Fault::Dropped)] {
        let faults = vec![(("s.t.".to_owned(), rtype::DS), fault)];
        let off = faulted_with(s, faults.clone(), seeded_lag(seed), run(false)).await;
        let on = faulted_with(s, faults, seeded_lag(seed), run(true)).await;
        assert_eq!(on, off, "seed {seed}: {fault:?} at the DS of s.t.: on, off");
    }
}

/// REQ: DNS-011, NFR-004 (ADR-230) — the two runs of the 1,000 seeds that differed at the tests' constants
/// (seed 143: the DS of `s.t.` and of `t.` dropped; seed 986: two NS questions held and one truncated, at
/// the first of two members) come to the same verdict with the plan on as off when the budget is five times
/// the attempt timeout, as a deployment's is: the question that gets no answer from the first member is
/// handed over to the second inside the budget, by the plan's question and by the library's alike.
#[tokio::test]
async fn dns_011_offline_prefetch_the_runs_that_differed_at_the_tests_budgets_agree_at_a_deployments()
 {
    let runs = [
        (
            "secure-cold",
            143,
            vec![
                (("s.t.".to_owned(), rtype::DS), Fault::Dropped),
                (("t.".to_owned(), rtype::DS), Fault::Dropped),
            ],
        ),
        (
            "nx-v.t-depth-5",
            986,
            vec![
                (
                    ("a.b.c.nope.nx.v.t.".to_owned(), rtype::NS),
                    Fault::Truncated,
                ),
                (("b.c.nope.nx.v.t.".to_owned(), rtype::NS), Fault::Held),
                (("v.t.".to_owned(), rtype::SOA), Fault::Held),
            ],
        ),
    ];
    for (label, seed, faults) in runs {
        let s = shapes().find(|s| s.label == label).unwrap();
        let run = |prefetch| Run {
            prefetch,
            second_member: true,
            times: None,
            timing: REALISTIC_TIMING,
        };
        let off = faulted_with(s, faults.clone(), seeded_lag(seed), run(false)).await;
        let on = faulted_with(s, faults, seeded_lag(seed), run(true)).await;
        assert!(on.is_some(), "seed {seed}: a verdict with the plan on");
        assert_eq!(on, off, "seed {seed} ({label}): on, off");
    }
}
