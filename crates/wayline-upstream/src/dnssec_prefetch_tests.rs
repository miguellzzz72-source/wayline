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
