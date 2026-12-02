//! REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the offline harness for the validator's prefetch (the
//! questions of one validation that don't depend on each other, asked together): the fake server
//! and the timing bench's relay as it measures them, and the tests of the prefetch itself. The
//! helpers (the zone, the fake server, the relays, the shapes) are the parent module's.

use super::*;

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
