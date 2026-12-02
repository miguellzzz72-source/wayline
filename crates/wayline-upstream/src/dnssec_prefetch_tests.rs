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
