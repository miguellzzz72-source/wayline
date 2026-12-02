//! REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the DNSSEC validator asks the questions of one
//! validation that don't depend on each other's answers together.
//!
//! A cold validation of an answer walks its zone cuts and keys one question after another: the
//! validation library asks each, waits, and asks the next. Every question it asks passes
//! [`GroupHandle::ask`] and the question cache (ADR-217), where a question already in flight is
//! waited for. So when the validation's own question has been answered, a plan claims the cache
//! slots of the questions the library will ask next, in the order it asks them, and asks them
//! together: the library's own asks then find `Wait` or `Hit`.
//!
//! - **Only when the questions are asked changes.** The library still checks every response when it
//!   consumes it, whoever fetched it; a verdict is the same with or without the plan.
//! - **Bounded.** One validation holds at most [`PREFETCH_WINDOW`] questions in flight and claims
//!   [`PREFETCH_PLAN_KEYS`] keys in all; a node holds at most [`PREFETCH_POOL`] together (the pool of
//!   a validator). Nothing starts with less than [`PREFETCH_MIN_LEFT`] of the validation's deadline
//!   left; each question gets what the deadline leaves, at most the handle's budget. The bounds
//!   count questions, not the packets behind them (a question to a recursive upstream is several).
//! - **Fail safe.** No free slot in the pool, a key the cache holds, or no runtime to spawn on means
//!   today's order: the library asks for itself.
//! - **Doubt.** A plan that outlives its validation keeps running questions to their end, but a
//!   validation that ended in doubt (bogus, indeterminate, or without an answer) makes them drop
//!   their answers instead of keeping them, and drops what it kept ([`Plan::end`]).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use parking_lot::Mutex;
use wayline_proto::NameBuf;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::dnssec::{
    GroupHandle, PrefetchResult, PrefetchType, QuestionKind, Stats, left, unix_now_u32,
    upstream_failure, validator_question,
};
use crate::dnssec_questions::{Fetched, Kept, Key, Leader, Lookup, assess};

/// Questions one validation has in flight at once (and so permits of the pool it holds at most).
pub(crate) const PREFETCH_WINDOW: usize = 8;
/// Keys one validation claims in all (the questions of its walk and of its keys' DS together).
pub(crate) const PREFETCH_PLAN_KEYS: usize = 16;
/// Questions in flight at once for a whole validator (a node): a permit of the pool is taken
/// before a key is claimed, and none free means today's order.
pub(crate) const PREFETCH_POOL: usize = 32;
/// Nothing starts with less than this of the validation's deadline left (the least time for a retry,
/// ADR-201).
pub(crate) const PREFETCH_MIN_LEFT: Duration = crate::dnssec::MIN_RETRY;

/// A key to claim, and what it is for (the metrics' type).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Candidate {
    pub(crate) key: Key,
    pub(crate) ty: PrefetchType,
}

impl Candidate {
    /// `name` `qtype` of class IN; `None` for a type the prefetch doesn't ask.
    pub(crate) fn of(name: NameBuf, qtype: u16) -> Option<Self> {
        Some(Self {
            key: Key::new(name, qtype, 1),
            ty: PrefetchType::of_type(qtype)?,
        })
    }
}

/// What a running validation's plan works from, made when the validation starts: plain values, so
/// that a validation that claims nothing costs no allocation.
pub(crate) struct PlanInputs {
    /// The validator's pool, its counters, and the validation's deadline.
    pub(crate) env: Env,
    /// The validation's own question (never claimed).
    pub(crate) own: (NameBuf, u16),
    /// Test support: the keys the plan claims in place of the walk's.
    pub(crate) test_keys: Arc<[Candidate]>,
}

/// What a claim needs of the validator and the validation.
#[derive(Clone)]
pub(crate) struct Env {
    pub(crate) pool: Arc<Semaphore>,
    pub(crate) stats: Arc<Stats>,
    pub(crate) deadline: Instant,
}

tokio::task_local! {
    /// REQ: DNS-011, NFR-001 (ADR-230) — the running validation's plan, set up only with the switch
    /// on. Like [`crate::dnssec`]'s tally, it belongs to the validation's task: a question asked from
    /// another task (the plan's own) never sees it.
    pub(crate) static PLAN: PlanSlot;
}

/// REQ: DNS-011 (ADR-230) — what [`PLAN`] holds.
pub(crate) struct PlanSlot {
    inputs: PlanInputs,
    /// Whether the plan has started (once per validation).
    started: Cell<bool>,
    /// The plan, made at its first claim.
    plan: RefCell<Option<Arc<Plan>>>,
}

impl PlanSlot {
    pub(crate) fn new(inputs: PlanInputs) -> Self {
        Self {
            inputs,
            started: Cell::new(false),
            plan: RefCell::new(None),
        }
    }

    /// The plan, once the validation is over with it ([`Plan::end`]).
    pub(crate) fn take(&self) -> Option<Arc<Plan>> {
        self.plan.try_borrow_mut().ok().and_then(|mut p| p.take())
    }
}

impl Drop for PlanSlot {
    /// A validation dropped before it ended (its future was cancelled) ends its plan in doubt: what
    /// is still out isn't kept.
    fn drop(&mut self) {
        if let Some(plan) = self.plan.get_mut().take() {
            let _ = plan.end(true);
        }
    }
}

/// Where a validation's plan is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Its validation runs.
    Running,
    /// Its validation ended with a verdict (secure or insecure): what is still out is kept.
    Ended,
    /// Its validation ended in doubt, or was dropped: what is still out is not kept.
    Doubtful,
}

/// A key the plan claimed.
#[derive(Debug)]
struct Claimed {
    key: Key,
    ty: PrefetchType,
    /// The library asked it, and found the plan's question (kept or in flight).
    used: bool,
}

#[derive(Debug)]
struct PlanState {
    phase: Phase,
    /// Keys the plan may still claim.
    claims_left: usize,
    claimed: Vec<Claimed>,
    /// What the plan's questions kept, by key and entry (a validation that ends in doubt drops it).
    kept: Vec<(Key, u64)>,
    /// Keys whose question failed: a library ask that waited for one fails at once.
    failed: Vec<Key>,
    /// Answers of the plan's questions that the cache doesn't keep (an empty NOERROR, a TTL of 0,
    /// one too large), for the validation's own first ask of the key.
    passed: Vec<(Key, Kept)>,
    /// This plan's asked, used, skipped and late (the debug line), by [`PrefetchResult::index`].
    counts: [u32; 4],
}

/// REQ: DNS-011, NFR-004 (ADR-230) — one validation's plan: the questions it claimed ahead of the
/// library and their state.
pub(crate) struct Plan {
    state: Mutex<PlanState>,
    env: Env,
    /// Questions of this plan in flight (at most [`PREFETCH_WINDOW`]).
    window: AtomicUsize,
}

/// What a plan did with its validation, when it ended.
#[derive(Debug, Default)]
pub(crate) struct Ended {
    /// What its questions kept: dropped by a validation that ended in doubt.
    pub(crate) kept: Vec<(Key, u64)>,
    /// Asked, used and skipped, for the debug line.
    pub(crate) counts: [u32; 4],
}

impl Ended {
    /// `asked/used/skipped` (the debug line); `none` when the plan did nothing.
    pub(crate) fn summary(&self) -> String {
        let [asked, used, skipped, late] = self.counts;
        if asked + used + skipped + late == 0 {
            return "none".to_owned();
        }
        format!("{asked}/{used}/{skipped}")
    }
}

impl Plan {
    fn new(env: &Env) -> Arc<Self> {
        env.stats.prefetch_plans.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            state: Mutex::new(PlanState {
                phase: Phase::Running,
                claims_left: PREFETCH_PLAN_KEYS,
                claimed: Vec::new(),
                kept: Vec::new(),
                failed: Vec::new(),
                passed: Vec::new(),
                counts: [0; 4],
            }),
            env: env.clone(),
            window: AtomicUsize::new(0),
        })
    }

    /// One of `ty`'s counts: in [`Stats`] and in this plan's account.
    fn count(&self, ty: PrefetchType, result: PrefetchResult) {
        self.env.stats.prefetch_count(ty, result, 1);
        self.state.lock().counts[result.index()] += 1;
    }

    /// The validation is over: nothing new starts, and what is still out is kept only when it ended
    /// with a verdict (`doubtful: false`). What the plan kept so far, for a validation that ended in
    /// doubt to drop.
    pub(crate) fn end(&self, doubtful: bool) -> Ended {
        let mut st = self.state.lock();
        if st.phase != Phase::Running {
            return Ended::default();
        }
        st.phase = if doubtful {
            Phase::Doubtful
        } else {
            Phase::Ended
        };
        Ended {
            kept: std::mem::take(&mut st.kept),
            counts: st.counts,
        }
    }

    /// The library asked `key` and found the plan's question for it, in flight or answered.
    fn used(&self, key: &Key) {
        let mut st = self.state.lock();
        let Some(c) = st.claimed.iter_mut().find(|c| c.key == *key && !c.used) else {
            return;
        };
        c.used = true;
        let ty = c.ty;
        st.counts[PrefetchResult::Used.index()] += 1;
        drop(st);
        self.env.stats.prefetch_count(ty, PrefetchResult::Used, 1);
    }

    /// Whether a library ask that waited for the plan's question for `key` is to fail: that question
    /// failed, or the wait ran out (`timed_out`) for a question the plan asked: it has been out as
    /// long as the wait, which is the budget it was given, so it ends by now.
    fn gave_up(&self, key: &Key, timed_out: bool) -> bool {
        let st = self.state.lock();
        st.failed.contains(key) || (timed_out && st.claimed.iter().any(|c| c.key == *key))
    }

    /// The answer of the plan's question for `key` that the cache didn't keep, once.
    fn take_passed(&self, key: &Key) -> Option<Kept> {
        let mut st = self.state.lock();
        let i = st.passed.iter().position(|(k, _)| k == key)?;
        Some(st.passed.swap_remove(i).1)
    }

    /// Asks `led`'s question, and keeps or drops its answer ([`Self::settle`]).
    async fn fetch(self: Arc<Self>, handle: GroupHandle, led: Led) {
        let Led { cand, leader, .. } = led;
        let (key, ty) = (cand.key, cand.ty);
        let left_now = left(self.env.deadline);
        if self.state.lock().phase != Phase::Running || left_now < PREFETCH_MIN_LEFT {
            self.count(ty, PrefetchResult::Skipped);
            return;
        }
        self.count(ty, PrefetchResult::Asked);
        let question = validator_question(*key.name(), key.qtype(), key.qclass());
        let kind = QuestionKind::of_type(key.qtype());
        // The question went to the group from the question cache's slot: a miss, as the library's
        // own would have been (the library's ask that finds this one is a hit).
        self.env.stats.question_cache_misses[kind.index()].fetch_add(1, Ordering::Relaxed);
        match handle
            .fetch(&question, kind, handle.budget().min(left_now))
            .await
        {
            Err(_) => {
                self.state.lock().failed.push(key);
                // The leader goes: the entry with it, and whoever waits asks for itself.
                drop(leader);
            }
            Ok(a) => {
                let fetched = Fetched {
                    bytes: &a.bytes,
                    by: (a.upstream_id, a.attempts),
                    now: Instant::now(),
                    unix: unix_now_u32(),
                };
                self.settle(&key, ty, leader, &fetched);
            }
        }
    }

    /// The answer of the plan's question for `key`: kept, unless the validation ended in doubt. The
    /// phase is read and the answer kept under the plan's lock, so that [`Self::end`] can't slip
    /// between them (the lock order is the plan's, then the cache's; the cache is never held while
    /// the plan's lock is taken).
    fn settle(&self, key: &Key, ty: PrefetchType, leader: Leader, fetched: &Fetched<'_>) {
        let mut st = self.state.lock();
        let phase = st.phase;
        match phase {
            Phase::Doubtful => drop(leader),
            Phase::Running | Phase::Ended => match leader.finish(fetched) {
                Some(kept) => st.kept.push((*key, kept.id)),
                // REQ: NFR-001 (ADR-230) — an answer the cache doesn't keep is held for the
                // validation's own first ask of the key: the library asks it later than the plan's
                // question is answered, and would ask it again.
                None if assess(fetched.bytes, fetched.unix).answered => {
                    st.passed.push((*key, Kept::passing(fetched)));
                }
                None => {}
            },
        }
        if phase != Phase::Running {
            st.counts[PrefetchResult::Late.index()] += 1;
            drop(st);
            self.env.stats.prefetch_count(ty, PrefetchResult::Late, 1);
        }
    }
}

/// A slot of a plan's window, held while its question is in flight.
struct WindowSlot(Arc<Plan>);

impl WindowSlot {
    /// A slot, when fewer than [`PREFETCH_WINDOW`] are taken.
    fn take(plan: &Arc<Plan>) -> Option<Self> {
        if plan.window.fetch_add(1, Ordering::AcqRel) >= PREFETCH_WINDOW {
            plan.window.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(Arc::clone(plan)))
    }
}

impl Drop for WindowSlot {
    fn drop(&mut self) {
        self.0.window.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A permit of the pool, counted in the gauge while it is held.
struct PoolPermit {
    _permit: OwnedSemaphorePermit,
    stats: Arc<Stats>,
}

impl PoolPermit {
    fn take(env: &Env) -> Option<Self> {
        let permit = Arc::clone(&env.pool).try_acquire_owned().ok()?;
        env.stats.prefetch_in_flight.fetch_add(1, Ordering::Relaxed);
        Some(Self {
            _permit: permit,
            stats: Arc::clone(&env.stats),
        })
    }
}

impl Drop for PoolPermit {
    fn drop(&mut self) {
        self.stats
            .prefetch_in_flight
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// A claimed key: its cache slot is the plan's, to ask and settle, with the permits it holds until
/// its question ends.
pub(crate) struct Led {
    cand: Candidate,
    leader: Leader,
    _pool: PoolPermit,
    _window: WindowSlot,
}

/// What claiming a candidate came to.
#[allow(clippy::large_enum_variant)] // a value returned once per claim and taken apart at once
enum Claim {
    /// Claimed: ask it.
    Led(Led),
    /// The cache holds the key already (a kept answer, or a question in flight): nothing to ask.
    Held,
    /// This plan's window is full: try again when a question ends.
    Full,
    /// No more claims: the validation is over, the keys or the time or the pool are used up.
    Stop,
}

/// REQ: NFR-004 (ADR-230) — claims `cand` for the plan in `plan` (made at the first claim), through
/// `handle`'s question cache. Synchronous: the slot is the plan's before the library asks the key.
/// The permits are taken before the claim, so that no slot stays in the cache without a question
/// to answer it.
fn claim(env: &Env, plan: &mut Option<Arc<Plan>>, handle: &GroupHandle, cand: &Candidate) -> Claim {
    if left(env.deadline) < PREFETCH_MIN_LEFT {
        return Claim::Stop;
    }
    let mut window = None;
    if let Some(p) = plan.as_ref() {
        {
            let st = p.state.lock();
            if st.phase != Phase::Running || st.claims_left == 0 {
                return Claim::Stop;
            }
        }
        match WindowSlot::take(p) {
            Some(w) => window = Some(w),
            None => return Claim::Full,
        }
    }
    let Some(pool) = PoolPermit::take(env) else {
        return Claim::Stop;
    };
    let leader = match handle.lookup(&cand.key) {
        Lookup::Lead(leader) => leader,
        Lookup::Hit(_) | Lookup::Wait(_) | Lookup::Ask => {
            if let Some(p) = plan.as_ref() {
                p.count(cand.ty, PrefetchResult::Skipped);
            } else {
                env.stats
                    .prefetch_count(cand.ty, PrefetchResult::Skipped, 1);
            }
            return Claim::Held;
        }
    };
    let p = plan.get_or_insert_with(|| Plan::new(env));
    let window = window.or_else(|| WindowSlot::take(p));
    let mut st = p.state.lock();
    let Some(window) = window.filter(|_| st.phase == Phase::Running && st.claims_left > 0) else {
        drop(st);
        // Dropped with the slot: its entry goes, and nothing waits for it.
        drop(leader);
        return Claim::Stop;
    };
    st.claims_left -= 1;
    st.claimed.push(Claimed {
        key: cand.key,
        ty: cand.ty,
        used: false,
    });
    drop(st);
    Claim::Led(Led {
        cand: *cand,
        leader,
        _pool: pool,
        _window: window,
    })
}

/// REQ: DNS-011, NFR-001 (ADR-230) — the running validation's own question has been answered
/// (`answer`, through `handle`): its plan claims the keys of the questions the library asks next
/// (the first [`PREFETCH_WINDOW`] before the library gets the answer, so that it finds them in
/// flight) and asks them together. Once per validation; nothing claimed means no task and no plan.
pub(crate) fn start(handle: &GroupHandle, answer: &[u8]) {
    let _ = PLAN.try_with(|slot| {
        if slot.started.replace(true) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let inputs = &slot.inputs;
        let _ = answer;
        let mut candidates = inputs.test_keys.to_vec();
        // The validation's own question is never claimed: it always goes upstream (ADR-217).
        candidates.retain(|c| !(c.key.qtype() == inputs.own.1 && *c.key.name() == inputs.own.0));
        if candidates.len() > PREFETCH_PLAN_KEYS {
            for c in candidates.drain(PREFETCH_PLAN_KEYS..) {
                inputs
                    .env
                    .stats
                    .prefetch_count(c.ty, PrefetchResult::Skipped, 1);
            }
        }
        let mut rest: VecDeque<Candidate> = candidates.into();
        let mut first = Vec::new();
        let mut plan = slot.plan.borrow_mut();
        while first.len() < PREFETCH_WINDOW {
            let Some(cand) = rest.front().copied() else {
                break;
            };
            match claim(&inputs.env, &mut plan, handle, &cand) {
                Claim::Led(led) => {
                    rest.pop_front();
                    first.push(led);
                }
                Claim::Held => {
                    rest.pop_front();
                }
                Claim::Full | Claim::Stop => break,
            }
        }
        let Some(p) = plan.as_ref().map(Arc::clone) else {
            // Nothing claimed: nothing to spawn, and what is left is skipped.
            for c in rest {
                inputs
                    .env
                    .stats
                    .prefetch_count(c.ty, PrefetchResult::Skipped, 1);
            }
            return;
        };
        drop(plan);
        drop(runtime.spawn(coordinate(p, handle.clone(), first, rest)));
    });
}

/// REQ: DNS-011, NFR-004 (ADR-230) — the plan's task: asks the claimed questions together, and
/// claims the rest of the keys one by one as questions end (a key the plan hasn't claimed yet is
/// the library's to lead), until the keys are done, or the validation, the time or the pool run
/// out. Detached: it ends within the questions' budgets.
async fn coordinate(
    plan: Arc<Plan>,
    handle: GroupHandle,
    first: Vec<Led>,
    mut rest: VecDeque<Candidate>,
) {
    let env = plan.env.clone();
    let mut asking = FuturesUnordered::new();
    for led in first {
        asking.push(Arc::clone(&plan).fetch(handle.clone(), led));
    }
    let mut mine = Some(Arc::clone(&plan));
    loop {
        let mut stop = false;
        while let Some(cand) = rest.front().copied() {
            match claim(&env, &mut mine, &handle, &cand) {
                Claim::Led(led) => {
                    rest.pop_front();
                    asking.push(Arc::clone(&plan).fetch(handle.clone(), led));
                }
                Claim::Held => {
                    rest.pop_front();
                }
                Claim::Full => break,
                Claim::Stop => {
                    stop = true;
                    break;
                }
            }
        }
        if stop || rest.is_empty() || asking.next().await.is_none() {
            break;
        }
    }
    // What is left isn't asked.
    for cand in rest {
        plan.count(cand.ty, PrefetchResult::Skipped);
    }
    // The questions still out end within their budgets.
    while asking.next().await.is_some() {}
}

/// The library asked `key` and found a question of the running validation's plan (a kept answer, or
/// one in flight): counts it as used.
pub(crate) fn used(key: &Key) {
    let _ = PLAN.try_with(|slot| {
        if let Ok(plan) = slot.plan.try_borrow()
            && let Some(plan) = plan.as_ref()
        {
            plan.used(key);
        }
    });
}

/// REQ: NFR-001 (ADR-230) — the answer of the running validation's plan question for `key` that the
/// question cache doesn't keep, if the plan has one: the validation uses it for its first ask of the key.
pub(crate) fn take_passed(key: &Key) -> Option<Kept> {
    PLAN.try_with(|slot| {
        slot.plan
            .try_borrow()
            .ok()
            .and_then(|p| p.as_ref().and_then(|p| p.take_passed(key)))
    })
    .ok()
    .flatten()
}

/// Whether a library ask that waited for the running validation's plan question for `key` and got
/// nothing is to fail at once, as its own question would have (ADR-217's waiter asks again with its
/// whole budget, which can outlast the lookup's share of the validation's deadline): the plan's
/// question failed, or the wait ran out (`timed_out`) for a question of the plan.
pub(crate) fn gave_up(key: &Key, timed_out: bool) -> bool {
    PLAN.try_with(|slot| {
        slot.plan
            .try_borrow()
            .ok()
            .and_then(|p| p.as_ref().map(|p| p.gave_up(key, timed_out)))
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

/// The error a library ask that waited for a failed question of the plan gets: as a failure of its
/// own question would give.
pub(crate) fn failed_ahead() -> hickory_net::NetError {
    upstream_failure("a question asked ahead failed")
}

#[cfg(test)]
#[path = "dnssec_prefetch_tests.rs"]
mod tests;
