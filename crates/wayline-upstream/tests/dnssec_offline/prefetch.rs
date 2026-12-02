//! REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the offline harness for the validator's prefetch (the
//! questions of one validation that don't depend on each other, asked together): the fake server
//! and the timing bench's relay as it measures them, and the tests of the prefetch itself. The
//! helpers (the zone, the fake server, the relays, the shapes) are the parent module's.

use super::*;
use wayline_upstream::dnssec::{PrefetchResult, PrefetchType};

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

/// REQ: NFR-001, DNS-011 — the depth column of the timing bench for every shape of the question
/// budget at a hop of 15 ms: today every question waits for the one before, so the chain is as long
/// as the questions asked (the budget); the table is what the relay counts.
#[tokio::test]
async fn dns_011_offline_bench_depth_of_each_shape() {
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
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for s in shapes() {
        let (v, g, _stats) = connect(addr, &anchors, members_of(s));
        bench.start_sample(false);
        warm_up(&v, &g, s, budget).await;
        bench.hops.uniform.store(15, Ordering::Relaxed);
        bench.start_sample(true);
        let r = v
            .resolve(&g, question(s.name, s.qtype), budget, true, false)
            .await;
        assert_eq!(r.ok().map(|r| r.verdict), Some(s.verdict), "{}", s.label);
        let (packets, depth) = (
            bench.packets.load(Ordering::Relaxed),
            bench.depth.load(Ordering::Relaxed),
        );
        eprintln!("{:<26} {packets:>3} packets  chain {depth:>3}", s.label);
        got.push((s.label, depth));
        want.push(
            DEPTH_OFF
                .iter()
                .copied()
                .find(|(l, _)| *l == s.label)
                .unwrap(),
        );
    }
    assert_eq!(got, want);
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

/// REQ: NFR-004 (ADR-230) — a validation that claims nothing makes no plan, no task and no
/// allocation of its own: with the switch off, with every permit of the pool taken, and with the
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
/// held back 400 ms, longer than the validation; after a secure `a. A` the answer is in the question
/// cache (one entry more once it arrives), after a bogus `www.s.t. A` (the first member strips the
/// signature) it is not. Either way it counts as late.
#[tokio::test]
async fn dns_011_offline_prefetch_a_late_answer_is_kept_only_after_a_verdict() {
    for (name, strips, kept) in [("a", false, 1usize), ("www.s.t", true, 0)] {
        let z = Arc::new(zone());
        let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
        let counts = Arc::default();
        let held = recording(&counts, vec![("v.t.", RecordType::NS, 400)]);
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
            took < Duration::from_millis(400) * 2 + Duration::from_millis(300),
            "{what}: within two budgets, took {took:?}"
        );
    }
}
