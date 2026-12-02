//! REQ: DNS-011, NFR-004 (ADR-230) — the plan's claim rules, without a network: the bounds of
//! [`super::claim`] that no offline row can reach (the deadline's last 100 ms, a full window, the keys of
//! a plan) and what a plan that ended claims.

use std::time::{Duration, Instant};

use super::*;
use crate::dnssec_questions::{GROUP_BYTES, GROUP_ENTRIES, QuestionCache};
use crate::group::{Group, Strategy};

fn handle(stats: &Arc<Stats>) -> GroupHandle {
    GroupHandle::for_tests(
        Arc::new(Group::new("test", Vec::new(), Strategy::Failover)),
        Arc::clone(stats),
        Arc::new(QuestionCache::new(
            GROUP_ENTRIES,
            GROUP_BYTES,
            Arc::clone(stats),
        )),
    )
}

fn env(stats: &Arc<Stats>, left: Duration) -> Env {
    Env {
        pool: Arc::new(Semaphore::new(PREFETCH_POOL)),
        stats: Arc::clone(stats),
        deadline: Instant::now() + left,
    }
}

fn key(i: usize) -> Candidate {
    Candidate::of(
        NameBuf::from_presentation(&format!("k{i}.example")).unwrap(),
        wayline_proto::rtype::NS,
    )
    .unwrap()
}

/// What a claim came to, apart from the claimed question itself.
fn kind(c: &Claim) -> &'static str {
    match c {
        Claim::Led(_) => "led",
        Claim::Held => "held",
        Claim::Full => "full",
        Claim::Stop => "stop",
    }
}

/// REQ: NFR-004 (ADR-230) — nothing starts with less than 100 ms of the validation's deadline left (the
/// least time for a retry): with 99 ms left a key isn't claimed, with 5 s it is.
#[test]
fn dns_011_a_plan_claims_nothing_with_less_than_100_ms_left() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let mut plan = None;
    let late = env(&stats, Duration::from_millis(99));
    assert_eq!(kind(&claim(&late, &mut plan, &h, &key(0))), "stop");
    assert!(plan.is_none(), "nothing claimed, no plan");
    assert_eq!(stats.prefetch_plans.load(Ordering::Relaxed), 0);
    let early = env(&stats, Duration::from_secs(5));
    assert_eq!(kind(&claim(&early, &mut plan, &h, &key(0))), "led");
    assert!(plan.is_some());
}

/// REQ: NFR-004 (ADR-230) — one plan has at most a window (8) of its questions out: the ninth claim
/// finds the window full, and a question that ends gives its place to the next.
#[test]
fn dns_011_a_ninth_question_of_one_plan_finds_the_window_full() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let env = env(&stats, Duration::from_secs(5));
    let mut plan = None;
    let mut out = Vec::new();
    for i in 0..PREFETCH_WINDOW {
        match claim(&env, &mut plan, &h, &key(i)) {
            Claim::Led(led) => out.push(led),
            other => panic!("claim {i}: {}", kind(&other)),
        }
    }
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(100))), "full");
    assert_eq!(
        env.pool.available_permits(),
        PREFETCH_POOL - PREFETCH_WINDOW,
        "a window's permits of the pool, the full claim holds none"
    );
    out.pop();
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(100))), "led");
}

/// REQ: NFR-004 (ADR-230) — a plan claims 16 keys in all, however many questions it has out at once:
/// the 17th claim stops the plan.
#[test]
fn dns_011_a_plan_claims_16_keys_at_most() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let env = env(&stats, Duration::from_secs(5));
    let mut plan = None;
    for i in 0..PREFETCH_PLAN_KEYS {
        // Each question ends at once: the window is never the limit.
        assert_eq!(
            kind(&claim(&env, &mut plan, &h, &key(i))),
            "led",
            "claim {i}"
        );
    }
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(99))), "stop");
}

/// REQ: NFR-004 (ADR-230) — the pool of a validator has 32 permits: with all taken a claim stops the
/// plan and takes nothing; the pool in use is counted while its permits are held.
#[test]
fn dns_011_the_pool_of_a_validator_bounds_all_its_plans() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let env = env(&stats, Duration::from_secs(5));
    let mut held = Vec::new();
    for i in 0..PREFETCH_POOL {
        // A plan of its own for each window of 8, so that the pool is the limit.
        let mut plan = None;
        match claim(&env, &mut plan, &h, &key(i)) {
            Claim::Led(led) => held.push(led),
            other => panic!("claim {i}: {}", kind(&other)),
        }
    }
    assert_eq!(stats.prefetch_in_flight.load(Ordering::Relaxed), 32);
    let mut plan = None;
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(999))), "stop");
    held.clear();
    assert_eq!(stats.prefetch_in_flight.load(Ordering::Relaxed), 0);
}

/// REQ: NFR-004 (ADR-230) — a plan whose validation ended claims nothing more.
#[test]
fn dns_011_a_plan_that_ended_claims_nothing() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let env = env(&stats, Duration::from_secs(5));
    let mut plan = None;
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(0))), "led");
    let ended = plan.as_ref().unwrap().end(false);
    assert_eq!(ended.kept, []);
    assert_eq!(kind(&claim(&env, &mut plan, &h, &key(1))), "stop");
}

/// REQ: DNS-011, NFR-004 (ADR-230) — a library ask that waits for its own plan's question outlasts it: when
/// the question ends a little after the ask's own budget (a busy runtime fires the two timers in either
/// order), the ask still returns after it, so that what the question's end sets (the member's hint) is set
/// before the validation goes on. Here the budget is 100 ms and the question ends at 120 ms.
#[tokio::test]
async fn dns_011_an_ask_that_waits_for_its_plans_own_question_outlasts_it() {
    use std::sync::atomic::AtomicBool;

    use crate::dnssec::Claimed;
    let stats = Arc::new(Stats::default());
    let h = handle(&stats).with_budget_for_tests(Duration::from_millis(100));
    let env = env(&stats, Duration::from_secs(5));
    let inputs = PlanInputs {
        env: env.clone(),
        own: (NameBuf::from_presentation("own.example").unwrap(), 1),
        anchors: Arc::from(Vec::<NameBuf>::new()),
        proof_free: 8,
        test_keys: Arc::from(Vec::<Candidate>::new()),
    };
    PLAN.scope(PlanSlot::new(inputs), async {
        let led = PLAN
            .with(
                |slot| match claim(&env, &mut slot.plan.borrow_mut(), &h, &key(0)) {
                    Claim::Led(led) => Some(led),
                    _ => None,
                },
            )
            .unwrap();
        let ended = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ended);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            flag.store(true, Ordering::SeqCst);
            drop(led);
        });
        let got = h.claim(&key(0).key).await;
        assert!(
            ended.load(Ordering::SeqCst),
            "the ask went on before its plan's question ended"
        );
        assert!(matches!(
            got,
            Claimed::Ask {
                waited: Some(_),
                ..
            }
        ));
    })
    .await;
}

/// A NOERROR answer of `len` bytes to `x. NS` that holds nothing the cache keeps (no answer or authority
/// record: answered, not kept), made that long by an EDNS padding option.
fn padded_answer(len: usize) -> Vec<u8> {
    let mut m = vec![0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 1];
    m.extend([1, b'x', 0, 0, 2, 0, 1]);
    let pad = len.saturating_sub(m.len() + 11 + 4);
    m.extend([0, 0, 41, 0x10, 0, 0, 0, 0, 0]);
    m.extend(u16::try_from(pad + 4).unwrap().to_be_bytes());
    m.extend([0, 12]);
    m.extend(u16::try_from(pad).unwrap().to_be_bytes());
    m.extend(vec![0u8; pad]);
    m
}

/// `key(i)`'s question of `plan` ends with an answer of `len` bytes that the cache doesn't keep.
fn settle_unkept(plan: &Plan, h: &GroupHandle, i: usize, len: usize) {
    let c = key(i);
    let Lookup::Lead(leader) = h.lookup(&c.key) else {
        return;
    };
    let bytes = padded_answer(len);
    let fetched = Fetched {
        bytes: &bytes,
        by: (1, 1),
        now: Instant::now(),
        unix: unix_now_u32(),
    };
    plan.settle(&c.key, c.ty, leader, &fetched);
}

/// REQ: NFR-004 (ADR-230) — a plan holds no answer over 4 KiB for its validation (one over TCP, TLS or
/// HTTPS can be 64 KiB): a small answer the cache doesn't keep is held, a 60 KiB one is dropped and the
/// validation asks for itself.
#[test]
fn dns_011_a_plan_does_not_hold_an_answer_over_4_kib() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let plan = Plan::new(&env(&stats, Duration::from_secs(5)), h.cache());
    settle_unkept(&plan, &h, 0, 1000);
    settle_unkept(&plan, &h, 1, 60 * 1024);
    settle_unkept(&plan, &h, 2, 4097);
    assert!(plan.take_passed(&key(0).key).is_some(), "1,000 bytes: held");
    assert!(plan.take_passed(&key(1).key).is_none(), "60 KiB: not held");
    assert!(
        plan.take_passed(&key(2).key).is_none(),
        "4,097 bytes: not held"
    );
    assert_eq!(plan.state.lock().passed_bytes, 0);
}

/// REQ: NFR-004 (ADR-230) — a plan holds 16 KiB of such answers at most, whatever their number (its 16
/// keys of 4 KiB each would be 64 KiB): the sixth answer of 3,000 bytes is dropped, and what an ask
/// takes gives its room back.
#[test]
fn dns_011_a_plan_holds_16_kib_of_answers_at_most() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let plan = Plan::new(&env(&stats, Duration::from_secs(5)), h.cache());
    for i in 0..8 {
        settle_unkept(&plan, &h, i, 3000);
    }
    {
        let st = plan.state.lock();
        assert_eq!((st.passed.len(), st.passed_bytes), (5, 15_000));
    }
    assert!(plan.take_passed(&key(0).key).is_some());
    assert_eq!(plan.state.lock().passed_bytes, 12_000);
    settle_unkept(&plan, &h, 20, 3000);
    assert_eq!(plan.state.lock().passed_bytes, 15_000, "room again");
    assert!(
        plan.take_passed(&key(5).key).is_none(),
        "the sixth was dropped"
    );
}

/// REQ: NFR-004 (ADR-230) — a library ask that waited for a key's leader gives up only when that leader is
/// the plan's own question for it: another validation's leader, or a later asking of the same key,
/// whether the key is in the plan's list of failures or its wait ran out, is ADR-217's (the waiter asks for
/// itself).
#[test]
fn dns_011_a_wait_for_another_leader_of_a_planned_key_is_not_given_up() {
    let stats = Arc::new(Stats::default());
    let h = handle(&stats);
    let env = env(&stats, Duration::from_secs(5));
    let mut plan = None;
    let Claim::Led(led) = claim(&env, &mut plan, &h, &key(0)) else {
        panic!("led");
    };
    let id = led.leader.id();
    let (plan, k) = (plan.unwrap(), key(0).key);
    assert!(
        plan.gave_up(&k, id, true),
        "its own leader, the wait ran out"
    );
    assert!(!plan.gave_up(&k, id, false), "its own leader, still out");
    plan.state.lock().failed.push(id);
    assert!(plan.gave_up(&k, id, false), "its own leader, failed");
    assert!(
        !plan.gave_up(&k, id + 1, true),
        "another leader, the wait ran out"
    );
    assert!(
        !plan.gave_up(&k, id + 1, false),
        "another leader, though ours failed"
    );
    assert!(
        !plan.gave_up(&key(1).key, id, true),
        "a key the plan didn't claim"
    );
}

// REQ: NFR-004 (ADR-230) — the planner reads an upstream's answer before the validation library does,
// and the release build aborts on a panic: whatever the bytes, it returns, plans at most twice a plan's
// keys, and plans nothing from an answer that doesn't parse.

/// A wire name, uncompressed.
fn wname(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.split('.').filter(|l| !l.is_empty()) {
        out.push(u8::try_from(label.len()).unwrap());
        out.extend(label.as_bytes());
    }
    out.push(0);
    out
}

/// A record of class IN and TTL 300 at `owner` (wire form).
fn rec(owner: &[u8], rtype: u16, rdata: &[u8]) -> Vec<u8> {
    let mut out = owner.to_vec();
    out.extend(rtype.to_be_bytes());
    out.extend([0, 1, 0, 0, 1, 0x2c]);
    out.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
    out.extend(rdata);
    out
}

/// A NOERROR answer to `x.l.v.t. A` with `counts` (answers, authority, additional) in its header and
/// `body` after the question.
fn message(counts: [u16; 3], body: &[Vec<u8>]) -> Vec<u8> {
    let mut m = vec![0x12, 0x34, 0x81, 0x80, 0, 1];
    for c in counts {
        m.extend(c.to_be_bytes());
    }
    m.extend(wname("x.l.v.t"));
    m.extend([0, 1, 0, 1]);
    for r in body {
        m.extend(r);
    }
    m
}

/// The offset of the first record of [`message`].
fn first_record() -> usize {
    12 + wname("x.l.v.t").len() + 4
}

/// What the planner makes of `answer` to `x.l.v.t. A`, with its keys' count checked.
fn planned_keys(answer: &[u8]) -> Vec<(NameBuf, u16)> {
    let own = (
        NameBuf::from_presentation("x.l.v.t").unwrap(),
        wayline_proto::rtype::A,
    );
    let keys: Vec<(NameBuf, u16)> = plan_keys(answer, &own, 8)
        .iter()
        .map(|c| (*c.key.name(), c.key.qtype()))
        .collect();
    assert!(keys.len() <= 2 * PREFETCH_PLAN_KEYS, "{} keys", keys.len());
    keys
}

/// [`planned_keys`]' count.
fn planned(answer: &[u8]) -> usize {
    planned_keys(answer).len()
}

/// The unsigned NS record set of the plain referral: `l.v.t.`.
fn ns_at(owner: &[u8]) -> Vec<u8> {
    rec(owner, 2, &wname("ns.l.v.t"))
}

/// REQ: NFR-004 (ADR-230) — names the wire format forbids plan nothing: a pointer to itself, to a later
/// byte, to one that points forward in turn, past the message; label types 0x40 and 0x80; a name of 257
/// bytes. The plain referral plans its three keys.
#[test]
fn nfr_004_the_planner_plans_nothing_from_names_the_wire_forbids() {
    let plain = message([0, 1, 0], &[ns_at(&wname("l.v.t"))]);
    assert_eq!(planned(&plain), 3, "the plain referral");
    let q = first_record();
    let to = |at: usize| -> Vec<u8> {
        let [h, l] = u16::try_from(at).unwrap().to_be_bytes();
        vec![0xC0 | h, l]
    };
    for owner in [
        to(q),
        to(q + 40),
        to(0x3FFF),
        vec![0x40, b'a', 0],
        vec![0x80, b'a', 0],
    ] {
        let m = message([0, 1, 0], &[ns_at(&owner)]);
        assert_eq!(planned(&m), 0, "owner {owner:02x?}");
    }
    // Two records whose owners point at each other.
    let size = ns_at(&to(0)).len();
    let looping = message([0, 2, 0], &[ns_at(&to(q + size)), ns_at(&to(q))]);
    assert_eq!(planned(&looping), 0, "pointers in a loop");
    // 128 labels of one byte: 257 bytes, one more than a name has.
    let long = wname(&["a"; 128].join("."));
    assert_eq!(long.len(), 257);
    assert_eq!(
        planned(&message([0, 1, 0], &[ns_at(&long)])),
        0,
        "257 bytes"
    );
}

/// REQ: NFR-004 (ADR-230) — lengths that don't hold: a record whose data runs past the message, a
/// length of 65,535, counts above the records there are, the message cut at every length, and a
/// signature too short to name the type it covers (0 and 1 byte) plan nothing; counts below the records
/// there are, and bytes after the last record, plan what the records say.
#[test]
fn nfr_004_the_planner_plans_nothing_from_lengths_that_do_not_hold() {
    let owner = wname("l.v.t");
    let good = message([0, 1, 0], &[ns_at(&owner)]);
    let mut over = good.clone();
    over.truncate(good.len() - 3);
    assert_eq!(planned(&over), 0, "data past the end");
    let mut huge = good.clone();
    let at = good.len() - wname("ns.l.v.t").len() - 2;
    huge[at..at + 2].copy_from_slice(&[0xFF, 0xFF]);
    assert_eq!(planned(&huge), 0, "a length of 65,535");
    assert_eq!(
        planned(&message([0, 5, 0], &[ns_at(&owner)])),
        0,
        "five records counted, one there"
    );
    assert_eq!(
        planned(&message([9, 1, 0], &[ns_at(&owner)])),
        0,
        "nine answers counted"
    );
    for n in 0..good.len() {
        let _ = planned(&good[..n]);
    }
    for short in [0usize, 1] {
        let m = message(
            [0, 2, 0],
            &[ns_at(&owner), rec(&owner, 46, &vec![0; short])],
        );
        assert_eq!(planned(&m), 0, "a signature of {short} bytes");
    }
    let mut after = good.clone();
    after.extend([0xDE, 0xAD, 0xBE, 0xEF]);
    assert_eq!(planned(&after), 3, "bytes after the last record");
    assert_eq!(
        planned(&message([0, 0, 0], &[ns_at(&owner)])),
        planned(&message([0, 0, 0], &[])),
        "counts below the records there are"
    );
}

/// REQ: NFR-004 (ADR-230) — an answer with more record sets or signatures than the planner reads (64)
/// plans nothing, 64 of them are read and plan at most twice a plan's keys; an owner of 127 labels
/// (255 bytes, a name's longest) plans at most that many keys too.
#[test]
fn nfr_004_the_planner_reads_at_most_64_sets_and_64_signatures() {
    let sets = |n: usize| -> Vec<Vec<u8>> {
        (0..n)
            .map(|i| ns_at(&wname(&format!("n{i}.v.t"))))
            .collect()
    };
    let count = |n: usize| u16::try_from(n).unwrap();
    assert_eq!(
        planned(&message([0, count(65), 0], &sets(65))),
        0,
        "65 sets"
    );
    assert_eq!(
        planned(&message([0, count(64), 0], &sets(64))),
        2 * PREFETCH_PLAN_KEYS,
        "64 sets: the keys are capped"
    );
    let owner = wname("l.v.t");
    let sigs =
        |n: usize| -> Vec<Vec<u8>> { (0..n).map(|_| rec(&owner, 46, &[0, 2, 0, 0])).collect() };
    assert_eq!(
        planned(&message([0, count(65), 0], &sigs(65))),
        0,
        "65 signatures"
    );
    let _ = planned(&message([0, count(64), 0], &sigs(64)));
    let deep = wname(&["a"; 127].join("."));
    assert_eq!(deep.len(), 255);
    assert_eq!(
        planned(&message([0, 1, 0], &[ns_at(&deep)])),
        2 * PREFETCH_PLAN_KEYS,
        "127 labels: the walk up is capped"
    );
}

/// REQ: NFR-004 (ADR-230) — an OPT record in the answer section is no reason to fail; an owner in
/// capitals names the same set as its signature's in lower case (the plan is the lower case one's:
/// nothing, the set being signed).
#[test]
fn nfr_004_the_planner_skips_a_misplaced_opt_and_reads_names_in_any_case() {
    let owner = wname("l.v.t");
    let opt = rec(&[0], 41, &[]);
    let _ = planned(&message([1, 1, 0], &[opt, ns_at(&owner)]));
    let caps = wname("L.V.T");
    let signed = |set: &[u8]| message([0, 2, 0], &[ns_at(set), rec(&owner, 46, &[0, 2, 0, 0])]);
    assert_eq!(
        planned_keys(&signed(&caps)),
        planned_keys(&signed(&owner)),
        "a name in capitals is the same name"
    );
}

/// REQ: NFR-004 (ADR-230) — every byte of an answer set to each value that changes the meaning of one
/// (a zero length, label types, pointers, 0xFF) plans no more than twice a plan's keys and doesn't panic.
#[test]
fn nfr_004_the_planner_survives_every_byte_changed() {
    let owner = wname("l.v.t");
    let base = message(
        [1, 2, 1],
        &[
            rec(&wname("x.l.v.t"), 1, &[192, 0, 2, 1]),
            ns_at(&owner),
            rec(&owner, 46, &[0, 2, 8, 2, 0, 0, 1, 44, 0, 0, 0, 0]),
            rec(&[0], 41, &[]),
        ],
    );
    let _ = planned(&base);
    for i in 0..base.len() {
        for b in [0x00, 0x01, 0x3F, 0x40, 0x80, 0xBF, 0xC0, 0xFF] {
            let mut m = base.clone();
            m[i] = b;
            let _ = planned(&m);
        }
    }
}

/// REQ: NFR-004 — the fuzz target's seed (`fuzz/seeds/prefetch_plan/`) is a real input: its first byte
/// picks `x.l.v.t. A` and 8 free slots of the proof, and the answer is the plain referral, which
/// plans `l.v.t. NS`.
#[test]
fn nfr_004_the_prefetch_plan_seed_is_a_real_answer() {
    let seed = include_bytes!("../../../fuzz/seeds/prefetch_plan/unsigned-ns-referral");
    let (&pick, answer) = seed.split_first().unwrap();
    assert_eq!(pick, 0x80);
    let keys = planned_keys(answer);
    let l = NameBuf::from_presentation("l.v.t").unwrap();
    assert!(keys.contains(&(l, wayline_proto::rtype::NS)), "{keys:?}");
}
