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
use wayline_proto::{
    NameBuf, Section, rcode, read_name, read_name_uncompressed, records, rtype, summarize,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::dnssec::{
    DENIAL_PROOF_LEAVES, GroupHandle, PrefetchResult, PrefetchType, QuestionKind, Stats, left,
    unix_now_u32, upstream_failure, validator_question,
};
use crate::dnssec_questions::{
    Fetched, Kept, Key, Leader, Lookup, MAX_ANSWER, QuestionCache, assess,
};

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
/// The ancestors of an owner whose NS the walk asks for have at least this many labels (the owner
/// itself whatever it has): a top-level domain is left to the library.
pub(crate) const PREFETCH_NS_MIN_LABELS: usize = 2;
/// REQ: DNS-011, NFR-004 (ADR-230) — a library ask that waits for its own plan's question waits this much
/// longer than the handle's budget. The question ends by its own deadline, the same budget counted from a
/// moment before the ask began to wait, but on a busy runtime the two timers fire in either order: the
/// ask must not give up before the question's group call has returned, because the member's failure
/// is recorded (and its hint set) before that, and the validation goes on from what the ask returns.
pub(crate) const PREFETCH_WAIT_MARGIN: Duration = Duration::from_millis(50);
/// The bytes of answers a plan holds that the cache doesn't keep, for its validation's own ask of
/// the key (each at most [`MAX_ANSWER`]): an answer beyond is dropped, and the library asks for itself.
pub(crate) const PREFETCH_STASH_BYTES: usize = 16 * 1024;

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

/// What a running validation's plan works from, made when the validation starts: plain values (a
/// few `Arc` clones and one name), so that the validation costs no task and no plan until a key is
/// claimed; the planner itself allocates two small vectors for each answer that has records.
pub(crate) struct PlanInputs {
    /// The validator's pool, its counters, and the validation's deadline.
    pub(crate) env: Env,
    /// The validation's own question (never claimed).
    pub(crate) own: (NameBuf, u16),
    /// The owners of the validator's trust anchors beside the root's.
    pub(crate) anchors: Arc<[NameBuf]>,
    /// The unsigned-zone proof's slots free when the validation started.
    pub(crate) proof_free: usize,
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
    /// A validation dropped before it ended (its future was cancelled) ends its plan in doubt, as a
    /// validation that ended bogus does: what is still out isn't kept, and what the plan kept is
    /// dropped from the question cache (a synchronous call under the cache's lock, which no code
    /// that could drop a validation holds).
    fn drop(&mut self) {
        if let Some(plan) = self.plan.get_mut().take() {
            let ended = plan.end(true);
            plan.cache.forget(&ended.kept);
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
    /// The id of the cache's leader of the plan's question ([`Leader::id`]).
    lead: u64,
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
    /// The leaders (their ids) of the plan's questions that failed: a library ask that waited for
    /// one fails at once.
    failed: Vec<u64>,
    /// Answers of the plan's questions that the cache doesn't keep (an empty NOERROR, a TTL of 0,
    /// an expired signature), for the validation's own first ask of the key, with their sizes. At
    /// most [`MAX_ANSWER`] each and [`PREFETCH_STASH_BYTES`] in all.
    passed: Vec<(Key, Kept, usize)>,
    /// The bytes of `passed`.
    passed_bytes: usize,
    /// This plan's asked, used, skipped and late (the debug line), by [`PrefetchResult::index`].
    counts: [u32; 4],
}

/// REQ: DNS-011, NFR-004 (ADR-230) — one validation's plan: the questions it claimed ahead of the
/// library and their state.
pub(crate) struct Plan {
    state: Mutex<PlanState>,
    env: Env,
    /// The question cache the plan's questions keep their answers in.
    cache: Arc<QuestionCache>,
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
    fn new(env: &Env, cache: &Arc<QuestionCache>) -> Arc<Self> {
        env.stats.prefetch_plans.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            state: Mutex::new(PlanState {
                phase: Phase::Running,
                claims_left: PREFETCH_PLAN_KEYS,
                claimed: Vec::new(),
                kept: Vec::new(),
                failed: Vec::new(),
                passed: Vec::new(),
                passed_bytes: 0,
                counts: [0; 4],
            }),
            env: env.clone(),
            cache: Arc::clone(cache),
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

    /// Whether a library ask that waited for the leader `lead` of `key` is to fail: `lead` is the
    /// plan's own question for `key`, and it failed, or the wait ran out (`timed_out`): the question
    /// has been out as long as the wait, which is the budget it was given, so it ends by now. A
    /// question of another validation, or another asking of the key, is ADR-217's: the waiter asks
    /// for itself.
    fn gave_up(&self, key: &Key, lead: u64, timed_out: bool) -> bool {
        let st = self.state.lock();
        st.claimed.iter().any(|c| c.key == *key && c.lead == lead)
            && (timed_out || st.failed.contains(&lead))
    }

    /// Whether `lead` is this plan's own leader of `key`.
    fn owns(&self, key: &Key, lead: u64) -> bool {
        self.state
            .lock()
            .claimed
            .iter()
            .any(|c| c.key == *key && c.lead == lead)
    }

    /// The answer of the plan's question for `key` that the cache didn't keep, once.
    fn take_passed(&self, key: &Key) -> Option<Kept> {
        let mut st = self.state.lock();
        let i = st.passed.iter().position(|(k, ..)| k == key)?;
        let (_, kept, len) = st.passed.swap_remove(i);
        st.passed_bytes = st.passed_bytes.saturating_sub(len);
        Some(kept)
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
            .fetch(&question, kind, handle.budget().min(left_now), true)
            .await
        {
            Err(_) => {
                self.state.lock().failed.push(leader.id());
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
                // REQ: NFR-004 (ADR-230) — its bytes are bounded: an answer over `MAX_ANSWER`, or one
                // that doesn't fit in the plan's `PREFETCH_STASH_BYTES`, is dropped, and the library
                // asks it for itself.
                None if assess(fetched.bytes, fetched.unix).answered
                    && fetched.bytes.len() <= MAX_ANSWER
                    && st.passed_bytes + fetched.bytes.len() <= PREFETCH_STASH_BYTES =>
                {
                    st.passed_bytes += fetched.bytes.len();
                    st.passed
                        .push((*key, Kept::passing(fetched), fetched.bytes.len()));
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
        Lookup::Hit(_) | Lookup::Wait(..) | Lookup::Ask => {
            if let Some(p) = plan.as_ref() {
                p.count(cand.ty, PrefetchResult::Skipped);
            } else {
                env.stats
                    .prefetch_count(cand.ty, PrefetchResult::Skipped, 1);
            }
            return Claim::Held;
        }
    };
    let p = plan.get_or_insert_with(|| Plan::new(env, handle.cache()));
    let lead = leader.id();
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
        lead,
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
        let mut candidates = if inputs.test_keys.is_empty() {
            plan_keys(answer, &inputs.own, inputs.proof_free)
        } else {
            inputs.test_keys.to_vec()
        };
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
        let Ok(mut plan) = slot.plan.try_borrow_mut() else {
            return;
        };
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

/// REQ: DNS-011, NFR-001 (ADR-230) — the library's ask for the DNSKEY of a zone is led by the running
/// validation (`dnskey`, through `handle`): its plan claims the zone's DS beside it, which the library
/// asks right after the keys' answer unless every key is a trust anchor or the zone is the root.
/// Not for the root, a zone whose own name holds a trust anchor, or before the validation's own
/// question was answered; the same window, pool and keys as the walk's.
pub(crate) fn beside(handle: &GroupHandle, dnskey: &Key) {
    let _ = PLAN.try_with(|slot| {
        let (inputs, zone) = (&slot.inputs, dnskey.name());
        if !slot.started.get() || zone.is_root() || inputs.anchors.contains(zone) {
            return;
        }
        let (Some(cand), Ok(runtime)) = (
            Candidate::of(*zone, rtype::DS),
            tokio::runtime::Handle::try_current(),
        ) else {
            return;
        };
        let Ok(mut plan) = slot.plan.try_borrow_mut() else {
            return;
        };
        match claim(&inputs.env, &mut plan, handle, &cand) {
            Claim::Led(led) => {
                let Some(p) = plan.as_ref().map(Arc::clone) else {
                    return;
                };
                drop(plan);
                drop(runtime.spawn(p.fetch(handle.clone(), led)));
            }
            Claim::Held => {}
            Claim::Full | Claim::Stop => {
                inputs
                    .env
                    .stats
                    .prefetch_count(cand.ty, PrefetchResult::Skipped, 1);
            }
        }
    });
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

/// Whether a library ask that waited for the leader `lead` of `key` and got nothing is to fail at
/// once, as its own question would have (ADR-217's waiter asks again with its whole budget, which can
/// outlast the lookup's share of the validation's deadline): `lead` is the running validation's plan
/// question for `key`, and it failed, or the wait ran out (`timed_out`).
pub(crate) fn gave_up(key: &Key, lead: u64, timed_out: bool) -> bool {
    PLAN.try_with(|slot| {
        slot.plan
            .try_borrow()
            .ok()
            .and_then(|p| p.as_ref().map(|p| p.gave_up(key, lead, timed_out)))
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

/// REQ: DNS-011, NFR-004 (ADR-230) — how much longer than its budget a library ask waits for the leader
/// `lead` of `key`: [`PREFETCH_WAIT_MARGIN`] when it is the running validation's own plan's question for
/// the key (which ends by its own deadline), nothing for any other leader (ADR-217).
pub(crate) fn wait_margin(key: &Key, lead: u64) -> Duration {
    let own = PLAN
        .try_with(|slot| {
            slot.plan
                .try_borrow()
                .ok()
                .and_then(|p| p.as_ref().map(|p| p.owns(key, lead)))
                .unwrap_or(false)
        })
        .unwrap_or(false);
    if own {
        PREFETCH_WAIT_MARGIN
    } else {
        Duration::ZERO
    }
}

/// The error a library ask that waited for a failed question of the plan gets: as a failure of its
/// own question would give.
pub(crate) fn failed_ahead() -> hickory_net::NetError {
    upstream_failure("a question asked ahead failed")
}

/// An answer with more record sets or signatures than this is left to the library: the planner reads
/// no more than a small, bounded part of any answer.
const MAX_SETS: usize = 64;

/// A record set of an answer, as the validation library sees it (`verify_rrsets`): by section,
/// owner and type, and whether its own section holds a signature of it.
struct Set {
    section: Section,
    name: NameBuf,
    rtype: u16,
    signed: bool,
}

/// `name` without its first label: its parent (the root's is the root).
fn parent(name: &NameBuf) -> NameBuf {
    let wire = name.as_wire();
    let mut out = NameBuf::default();
    let skip = 1 + usize::from(wire[0]);
    if let Some(rest) = wire.get(skip..)
        && !rest.is_empty()
    {
        let _ = read_name_uncompressed(rest, 0, &mut out);
    }
    out
}

/// The keys a plan collects, without those it must not claim.
struct Keys<'a> {
    own: &'a (NameBuf, u16),
    out: Vec<Candidate>,
}

impl Keys<'_> {
    /// Keys beyond twice a plan's are not collected: they would be skipped anyway.
    fn full(&self) -> bool {
        self.out.len() >= 2 * PREFETCH_PLAN_KEYS
    }

    /// `name` `qtype`, unless it is the validation's own question, already collected, or out of
    /// room.
    fn push(&mut self, name: NameBuf, qtype: u16) {
        if self.full() || (qtype == self.own.1 && name == self.own.0) {
            return;
        }
        if self
            .out
            .iter()
            .any(|c| c.key.qtype() == qtype && *c.key.name() == name)
        {
            return;
        }
        if let Some(c) = Candidate::of(name, qtype) {
            self.out.push(c);
        }
    }

    /// REQ: DNS-011 (ADR-230) — the NS questions of the library's search for the zone cut at `start`
    /// (`find_ds_records`): at `start` itself, then at each ancestor, until one has NS records of its
    /// own. Asked for each ancestor with at least [`PREFETCH_NS_MIN_LABELS`] labels (the place the
    /// search stops is data; a top-level domain's NS is left to the library).
    fn walk(&mut self, start: &NameBuf) {
        let mut at = *start;
        let mut first = true;
        while !at.is_root() && !self.full() {
            if first || at.label_count() >= PREFETCH_NS_MIN_LABELS {
                self.push(at, rtype::NS);
            }
            first = false;
            at = parent(&at);
        }
    }
}

/// REQ: DNS-011, NFR-001 (ADR-230) — the questions the validation library asks next when it validates
/// `answer` to the validation's own question `own` (name and type), in the order it asks them, as far
/// as the answer says (`proof_free`: the unsigned-zone proof's free slots). Nothing for an answer
/// that is truncated, isn't NOERROR or NXDOMAIN, or doesn't parse. At most twice a plan's keys.
///
/// - Each record set of the answer, authority and additional sections in that order and by first
///   appearance (the library's `verify_rrsets`), that has no signature in its own section and isn't
///   a DS or DNSKEY set (the library looks for its zone cut): the NS walk from its owner (an NSEC3
///   set's parent; for a DS question, from the question's parent when the set is at or below it).
/// - A denial whose authority sets are all unsigned and none a DS: the same walk from the question's
///   name (from its parent for a DS question), which the library does when every authority set is
///   judged insecure.
/// - Last, an answer with no answer records whose closest SOA at or above the question's name, of
///   at least two labels, is unsigned: that SOA's top two labels' SOA question, where the unsigned-zone
///   proof starts when the library judges the denial insecure, and only while that proof has free
///   slots to spare ([`DENIAL_PROOF_LEAVES`]).
pub(crate) fn plan_keys(answer: &[u8], own: &(NameBuf, u16), proof_free: usize) -> Vec<Candidate> {
    let Ok(s) = summarize(answer) else {
        return Vec::new();
    };
    if s.header.flags.tc() || (s.rcode != rcode::NOERROR && s.rcode != rcode::NXDOMAIN) {
        return Vec::new();
    }
    let Ok(all) = records(answer) else {
        return Vec::new();
    };
    let mut sets: Vec<Set> = Vec::new();
    let mut sigs: Vec<(Section, NameBuf, u16)> = Vec::new();
    for r in all {
        let Ok(r) = r else {
            return Vec::new();
        };
        if r.is_opt() || r.rclass != 1 {
            continue;
        }
        let mut name = NameBuf::default();
        if read_name(answer, r.name_off, &mut name).is_err() {
            return Vec::new();
        }
        if r.rtype == rtype::RRSIG {
            let d = r.rdata(answer);
            if d.len() < 2 || sigs.len() >= MAX_SETS {
                return Vec::new();
            }
            sigs.push((r.section, name, u16::from_be_bytes([d[0], d[1]])));
        } else if !sets
            .iter()
            .any(|x| x.section == r.section && x.rtype == r.rtype && x.name == name)
        {
            if sets.len() >= MAX_SETS {
                return Vec::new();
            }
            sets.push(Set {
                section: r.section,
                name,
                rtype: r.rtype,
                signed: false,
            });
        }
    }
    for set in &mut sets {
        set.signed = sigs
            .iter()
            .any(|(sec, n, t)| *sec == set.section && *t == set.rtype && *n == set.name);
    }
    let (qname, qtype) = *own;
    let mut keys = Keys {
        own,
        out: Vec::new(),
    };
    for section in [Section::Answer, Section::Authority, Section::Additional] {
        for set in sets.iter().filter(|x| {
            x.section == section && !x.signed && x.rtype != rtype::DS && x.rtype != rtype::DNSKEY
        }) {
            let mut search = if set.rtype == rtype::NSEC3 {
                parent(&set.name)
            } else {
                set.name
            };
            if qtype == rtype::DS && search.is_subdomain_of(&qname) {
                search = parent(&qname);
            }
            keys.walk(&search);
        }
    }
    let authority: Vec<&Set> = sets
        .iter()
        .filter(|x| x.section == Section::Authority)
        .collect();
    if !authority.is_empty() && authority.iter().all(|x| !x.signed && x.rtype != rtype::DS) {
        let start = if qtype == rtype::DS {
            parent(&qname)
        } else {
            qname
        };
        keys.walk(&start);
    }
    if s.answers == 0
        && proof_free > DENIAL_PROOF_LEAVES
        && let Some(hint) = authority
            .iter()
            .filter(|x| x.rtype == rtype::SOA && qname.is_subdomain_of(&x.name))
            .max_by_key(|x| x.name.label_count())
        && hint.name.label_count() >= 2
        && !hint.signed
    {
        let mut apex = hint.name;
        while apex.label_count() > 2 {
            apex = parent(&apex);
        }
        keys.push(apex, rtype::SOA);
    }
    keys.out
}

#[cfg(test)]
#[path = "dnssec_prefetch_tests.rs"]
mod tests;
