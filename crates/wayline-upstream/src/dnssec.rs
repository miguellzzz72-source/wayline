//! DNSSEC validation of forwarded answers (REQ: DNS-011; `spec/03` §5, T6.1, ADR-060).
//!
//! The chain of trust is checked with `hickory-net`'s validating handle (the `Validator` of
//! `spec/03` §5), over a [`DnsHandle`] that sends through one of our upstream groups: the
//! question itself, and every DNSKEY and DS lookup the proof needs, go to the same upstreams
//! with DO=1 and CD=1 (we check; the upstream mustn't drop what it thinks is bogus).
//! Validated results are cached by the handle, per group, for their TTLs.
//!
//! The verdict is the weakest proof among the answer records (or, for NXDOMAIN and NODATA,
//! the authority records that prove the denial):
//! - **secure** gets AD (for clients that asked);
//! - **insecure** is served without AD;
//! - **bogus** becomes SERVFAIL with EDE 6 (or is served, in permissive mode).
//!
//! An answer whose denial is about a CNAME's target, which the library checks for the name that
//! was asked, is validated link by link (`Validator::validate_links`). A positive answer is secure
//! only when it reaches the question (ADR-195): the asked type at the name, or at the end of its
//! CNAME chain, or that name's own proof that it has none; otherwise it is indeterminate.
//!
//! Validation runs only on cache misses: the validated answer goes into the cache with its AD
//! bit, so hits cost nothing extra.
//!
//! (T9.16) Secure negative answers also teach the per-group NSEC cache (RFC 8198,
//! [`crate::nsec`]): a later miss inside a proven range is answered from it, signed, without
//! asking upstream.
//!
//! (ADR-201) A bogus answer is validated once more through another member of the group before it
//! is refused (`Validator::ask_again`): every lookup of that second validation leaves out the member
//! that answered the question, and only a secure or insecure answer replaces it.
//!
//! (ADR-216) Every question the validator sends to the upstream group is counted by what it is for
//! ([`QuestionKind`]), with the time it waited, in [`Stats`] and in one debug line per validation.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::{self, Stream};
use hickory_net::dnssec::DnssecDnsHandle;
use hickory_net::proto::dnssec::rdata::{DNSSECRData, NSEC, NSEC3};
use hickory_net::proto::dnssec::{Proof, TrustAnchors};
use hickory_net::proto::op::{
    DnsRequest, DnsRequestOptions, DnsResponse, Edns, Message, OpCode, Query, ResponseCode,
};
use hickory_net::proto::rr::{Name, RData, Record, RecordType, RecordTypeSet};
use hickory_net::proto::serialize::binary::BinEncodable as _;
use hickory_net::runtime::TokioRuntimeProvider;
use hickory_net::{DnsHandle, NetError};
use parking_lot::Mutex;
use wayline_proto::{NameBuf, read_name_uncompressed};

use crate::dnssec_prefetch::{Candidate, Env, PLAN, PREFETCH_POOL, PlanInputs, PlanSlot};
use crate::dnssec_questions::{
    Fetched, GROUP_BYTES, GROUP_ENTRIES, Key, Leader, Lookup, QuestionCache, RETRY_SHARE, keeps,
    shared,
};
use crate::group::{Answer, Group, ResolveError};
use crate::upstream::Question;

/// What validation concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Secure,
    Insecure,
    Bogus,
    /// Couldn't decide (e.g. a DNSKEY lookup failed): served without AD.
    Indeterminate,
}

impl Verdict {
    /// The weaker of the two.
    fn weakest(self, other: Self) -> Self {
        match (self, other) {
            (Self::Bogus, _) | (_, Self::Bogus) => Self::Bogus,
            (Self::Indeterminate, _) | (_, Self::Indeterminate) => Self::Indeterminate,
            (Self::Insecure, _) | (_, Self::Insecure) => Self::Insecure,
            _ => Self::Secure,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Secure => "secure",
            Self::Insecure => "insecure",
            Self::Bogus => "bogus",
            Self::Indeterminate => "indeterminate",
        }
    }
}

/// Validation counters, by verdict (for `/metrics`).
#[derive(Debug, Default)]
pub struct Stats {
    pub secure: AtomicU64,
    pub insecure: AtomicU64,
    pub bogus: AtomicU64,
    pub indeterminate: AtomicU64,
    /// REQ: DNS-011 (T9.16) — negative answers made from cached NSEC ranges (RFC 8198).
    pub synthesized: AtomicU64,
    /// REQ: DNS-011, UPS-006 (ADR-201) — bogus answers validated once more through another
    /// member of the group, by what that gave: an answer that was served in their place...
    pub retry_served: AtomicU64,
    /// ...one that was bogus too (the question isn't asked again for a minute)...
    pub retry_bogus: AtomicU64,
    /// ...or nothing to serve: no answer in time, an indeterminate verdict, or an upstream
    /// failure (the bogus verdict stands).
    pub retry_failed: AtomicU64,
    /// REQ: OBS-001, DNS-011 (ADR-216) — the validator's questions to the upstream group, by
    /// [`QuestionKind::index`]: each counted once when it is sent (however many attempts the group
    /// makes), also when its validation ends after the client's wait.
    pub questions: [AtomicU64; 6],
    /// ...and the microseconds they waited on the group, added when each one ends (a question whose
    /// validation stops waiting for it adds the time it waited).
    pub question_us: [AtomicU64; 6],
    /// REQ: DNS-011, NFR-001 (ADR-217) — the validator's NS, DS, DNSKEY and SOA questions the
    /// question cache answered (a kept answer, or the outcome of the same question another
    /// validation was asking), by [`QuestionKind::index`]...
    pub question_cache_hits: [AtomicU64; 6],
    /// ...and those it could have answered that went to the upstream group (counted in
    /// `questions` too).
    pub question_cache_misses: [AtomicU64; 6],
    /// REQ: NFR-001 (ADR-217) — the answers kept in the question caches of the validators in use
    /// (an old validator's leave the counts when it is dropped, after a reload)...
    pub question_cache_entries: AtomicU64,
    /// ...and their bytes.
    pub question_cache_bytes: AtomicU64,
    /// REQ: DNS-011, NFR-001, OBS-001 (ADR-230) — the questions a validation's plan claimed ahead of
    /// the validation library, by [`PrefetchType::index`] and [`PrefetchResult::index`]: asked, used
    /// by the validation that planned them, skipped (planned, not asked), and late (answered after
    /// their validation ended)...
    pub prefetch: [[AtomicU64; 4]; 3],
    /// ...the validations that started a plan...
    pub prefetch_plans: AtomicU64,
    /// ...and the permits of the validators' pools in use now (a validator that a reload replaced
    /// still holds its questions in flight).
    pub prefetch_in_flight: AtomicU64,
}

/// REQ: OBS-001, NFR-001 (ADR-230) — the type of a question the prefetch asks ahead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefetchType {
    Ns,
    Ds,
    Soa,
}

impl PrefetchType {
    /// Every type, in the order of [`Self::index`].
    pub const ALL: [Self; 3] = [Self::Ns, Self::Ds, Self::Soa];

    /// Its `type` label, in `/metrics`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ns => "ns",
            Self::Ds => "ds",
            Self::Soa => "soa",
        }
    }

    /// Its place in the counters of [`Stats`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// The type of the question of `qtype`; `None` for a type the prefetch doesn't ask.
    pub(crate) fn of_type(qtype: u16) -> Option<Self> {
        use wayline_proto::rtype;
        match qtype {
            rtype::NS => Some(Self::Ns),
            rtype::DS => Some(Self::Ds),
            rtype::SOA => Some(Self::Soa),
            _ => None,
        }
    }
}

/// REQ: OBS-001, NFR-001 (ADR-230) — what became of a question the prefetch planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefetchResult {
    /// Sent to the upstream group.
    Asked,
    /// Taken by the validation that planned it: its library asked for the same key and found it.
    Used,
    /// Planned and not asked: the cache held the key, the window, the plan's keys, the pool or the
    /// deadline had no room, or the validation was over.
    Skipped,
    /// Answered after its validation ended (kept, or dropped when it ended in doubt).
    Late,
}

impl PrefetchResult {
    /// Every result, in the order of [`Self::index`].
    pub const ALL: [Self; 4] = [Self::Asked, Self::Used, Self::Skipped, Self::Late];

    /// Its `result` label, in `/metrics`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Asked => "asked",
            Self::Used => "used",
            Self::Skipped => "skipped",
            Self::Late => "late",
        }
    }

    /// Its place in the counters of [`Stats`].
    pub fn index(self) -> usize {
        self as usize
    }
}

impl Stats {
    fn count(&self, v: Verdict) {
        match v {
            Verdict::Secure => &self.secure,
            Verdict::Insecure => &self.insecure,
            Verdict::Bogus => &self.bogus,
            Verdict::Indeterminate => &self.indeterminate,
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    /// REQ: OBS-001 (ADR-216) — the questions of kind `k` sent so far.
    pub fn questions_of(&self, k: QuestionKind) -> u64 {
        self.questions[k.index()].load(Ordering::Relaxed)
    }

    /// REQ: OBS-001 (ADR-216) — the seconds the questions of kind `k` waited on the group so far.
    #[allow(clippy::cast_precision_loss)] // microseconds: exact far beyond any uptime
    pub fn question_seconds_of(&self, k: QuestionKind) -> f64 {
        self.question_us[k.index()].load(Ordering::Relaxed) as f64 / 1e6
    }

    /// REQ: OBS-001 (ADR-230) — the prefetch's questions of type `t` that ended as `r` so far.
    pub fn prefetch_of(&self, t: PrefetchType, r: PrefetchResult) -> u64 {
        self.prefetch[t.index()][r.index()].load(Ordering::Relaxed)
    }

    /// REQ: OBS-001 (ADR-230) — `n` more of the prefetch's questions of type `t` ended as `r`.
    pub(crate) fn prefetch_count(&self, t: PrefetchType, r: PrefetchResult, n: u64) {
        self.prefetch[t.index()][r.index()].fetch_add(n, Ordering::Relaxed);
    }

    /// REQ: NFR-001 (ADR-217) — the questions of kind `k` the question cache answered so far
    /// (`hit`), or could have answered and didn't (`miss`).
    pub fn question_cache_of(&self, k: QuestionKind, hit: bool) -> u64 {
        let counts = if hit {
            &self.question_cache_hits
        } else {
            &self.question_cache_misses
        };
        counts[k.index()].load(Ordering::Relaxed)
    }
}

/// REQ: OBS-001, DNS-011 (ADR-216) — what one of the validator's questions to the upstream group is
/// for: the validation's own question (the client's, as it was asked), or a lookup the proof of its
/// answer needs, by type: NS (where a zone is cut), DS, DNSKEY, SOA (whether a name is a zone's
/// apex), or another type (link-by-link validation's CNAME and end questions, ADR-188; one of the
/// four types above counts as that type).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionKind {
    Question,
    Ns,
    Ds,
    Dnskey,
    Soa,
    Other,
}

impl QuestionKind {
    /// Every kind, in the order of [`Self::index`].
    pub const ALL: [Self; 6] = [
        Self::Question,
        Self::Ns,
        Self::Ds,
        Self::Dnskey,
        Self::Soa,
        Self::Other,
    ];

    /// Its `type` label, in `/metrics` and the debug line.
    pub fn label(self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Ns => "ns",
            Self::Ds => "ds",
            Self::Dnskey => "dnskey",
            Self::Soa => "soa",
            Self::Other => "other",
        }
    }

    /// Its place in the counters of [`Stats`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// The kind of a lookup the proof of an answer needs, by its type.
    pub(crate) fn of_type(qtype: u16) -> Self {
        use wayline_proto::rtype;
        match qtype {
            rtype::NS => Self::Ns,
            rtype::DS => Self::Ds,
            rtype::DNSKEY => Self::Dnskey,
            rtype::SOA => Self::Soa,
            _ => Self::Other,
        }
    }
}

tokio::task_local! {
    /// REQ: OBS-001, DNS-011 (ADR-216) — the running validation's questions: what each validation
    /// (a bogus answer's second one, ADR-201, included) asked of the upstream group. It starts with
    /// the validation's own question, which is how that question is told from the proofs' lookups:
    /// a proof can also run while no answer has come ([`ANSWERED`] is empty then too).
    static TALLY: RefCell<Tally>;
}

/// REQ: OBS-001 (ADR-216) — what [`TALLY`] holds: the validation's own question (its name and type),
/// and its questions by [`QuestionKind::index`], with the microseconds each kind waited.
///
/// REQ: DNS-011 (ADR-217) — and, for the question cache: the validation's other own questions
/// (link-by-link validation's, whose answers become the served answer: never answered from the
/// cache either), the kept answers it used (served from the cache, or kept from its own questions:
/// dropped when it ends bogus, indeterminate or without an answer), and the cache's answers by kind.
#[derive(Debug, Default)]
struct Tally {
    question: Option<(NameBuf, u16)>,
    counts: [u32; 6],
    us: [u64; 6],
    own: Vec<(NameBuf, u16)>,
    used: Vec<(crate::dnssec_questions::Key, u64)>,
    hits: [u32; 6],
}

impl Tally {
    /// A tally for a validation of `q`.
    fn of(q: &Question) -> Self {
        Self {
            question: Some((q.name, q.qtype)),
            ..Self::default()
        }
    }

    /// What `name` `qtype` is for, in this validation.
    fn kind_of(&self, name: &NameBuf, qtype: u16) -> QuestionKind {
        if self
            .question
            .as_ref()
            .is_some_and(|(n, t)| *t == qtype && n == name)
        {
            QuestionKind::Question
        } else {
            QuestionKind::of_type(qtype)
        }
    }

    /// REQ: DNS-011 (ADR-217) — whether `name` `qtype` is one of the validation's own questions:
    /// the client's, or a link's (never answered from the question cache).
    fn is_own(&self, name: &NameBuf, qtype: u16) -> bool {
        self.kind_of(name, qtype) == QuestionKind::Question
            || self.own.iter().any(|(n, t)| *t == qtype && n == name)
    }

    /// Every question it counted.
    fn total(&self) -> u32 {
        self.counts.iter().sum()
    }

    /// Every answer the question cache gave it.
    fn kept(&self) -> u32 {
        self.hits.iter().sum()
    }
}

/// The debug line's account: `kind count/ms` for each kind with a question, in [`QuestionKind`]'s
/// order, with `+n kept` for the answers of that kind the question cache gave (`none` when there
/// is nothing).
impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for k in QuestionKind::ALL {
            let i = k.index();
            if self.counts[i] == 0 && self.hits[i] == 0 {
                continue;
            }
            if !first {
                f.write_str(" ")?;
            }
            first = false;
            write!(
                f,
                "{} {}/{}ms",
                k.label(),
                self.counts[i],
                self.us[i] / 1000
            )?;
            if self.hits[i] > 0 {
                write!(f, " +{} kept", self.hits[i])?;
            }
        }
        if first {
            f.write_str("none")?;
        }
        Ok(())
    }
}

/// REQ: OBS-001 (ADR-216) — one validator question on its way: counted, in [`Stats`] and the
/// running validation's [`TALLY`], when it is made; the time it waited is added when it is dropped,
/// whether it was answered, failed, or its validation stopped waiting for it.
struct Asking<'a> {
    stats: &'a Stats,
    kind: QuestionKind,
    since: std::time::Instant,
}

impl<'a> Asking<'a> {
    fn start(stats: &'a Stats, kind: QuestionKind) -> Self {
        let i = kind.index();
        stats.questions[i].fetch_add(1, Ordering::Relaxed);
        let _ = TALLY.try_with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                t.counts[i] = t.counts[i].saturating_add(1);
            }
        });
        Self {
            stats,
            kind,
            since: std::time::Instant::now(),
        }
    }
}

impl Drop for Asking<'_> {
    fn drop(&mut self) {
        let i = self.kind.index();
        let us = u64::try_from(self.since.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.stats.question_us[i].fetch_add(us, Ordering::Relaxed);
        let _ = TALLY.try_with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                t.us[i] = t.us[i].saturating_add(us);
            }
        });
    }
}

/// A validated answer: the response to cache and serve, its verdict, and who answered.
#[derive(Debug)]
pub struct Validated {
    pub bytes: Vec<u8>,
    pub verdict: Verdict,
    /// REQ: DNS-013 (T9.8) — for a bogus answer, the EDE code saying why: 7 (a signature
    /// expired), 8 (not yet valid), 10 (no signatures), else 6.
    pub ede: u16,
    /// REQ: OBS-019 (ADR-201) — the member that answered the question (0: none), and after how
    /// many attempts.
    pub upstream_id: u16,
    pub attempts: u8,
    /// REQ: OBS-019, DNS-011 (ADR-201) — when this answer replaced a bogus one asked again at
    /// another member: the member that gave the bogus answer (its verdict counts for it); else 0.
    pub retried_from: u16,
}

tokio::task_local! {
    /// REQ: OBS-019, OBS-001, DNS-011 (ADR-201, ADR-202) — the member that answered a validation's
    /// own question, after how many attempts, and when. Each validation starts it empty; the first
    /// answer that comes through a [`GroupHandle`] meanwhile fills it, and that is the question's
    /// (it is sent before the keys and proofs it needs). So a validation names the member that
    /// answered it, also while other validations go through the same group.
    static ANSWERED: Cell<Option<Answered>>;
}

/// REQ: OBS-019, OBS-001 (ADR-201, ADR-202) — what [`ANSWERED`] holds.
#[derive(Debug, Clone, Copy)]
struct Answered {
    upstream_id: u16,
    attempts: u8,
    /// When the answer arrived: the validation's own time starts there.
    at: std::time::Instant,
}

/// The member that answered the running validation's question, and after how many attempts
/// ([`ANSWERED`]); `(0, 0)` when none has.
fn answered() -> (u16, u8) {
    ANSWERED
        .try_with(Cell::get)
        .ok()
        .flatten()
        .map_or((0, 0), |a| (a.upstream_id, a.attempts))
}

/// When the running validation's question was answered ([`ANSWERED`]); `None` when it wasn't.
fn answered_at() -> Option<std::time::Instant> {
    ANSWERED.try_with(Cell::get).ok().flatten().map(|a| a.at)
}

/// REQ: OBS-019, OBS-001 (ADR-201, ADR-202) — a validation's first answer is its question's: the
/// running validation's [`ANSWERED`] names member `upstream_id` (after `attempts`) unless an answer
/// came before. The clock is read for it only (once per validation, off the cache-hit path).
fn answered_by(upstream_id: u16, attempts: u8) {
    let _ = ANSWERED.try_with(|slot| {
        if slot.get().is_none() {
            slot.set(Some(Answered {
                upstream_id,
                attempts,
                at: std::time::Instant::now(),
            }));
        }
    });
}

/// REQ: DNS-011 (ADR-217) — the question a group handle sends for `name` `qtype` `qclass`: DO and
/// CD set (we check; the upstream mustn't drop what it thinks is bogus), no client subnet. Every
/// question of a group handle is sent so, which is why the question cache's key leaves them out.
pub(crate) fn validator_question(name: NameBuf, qtype: u16, qclass: u16) -> Question {
    Question {
        name,
        qtype,
        qclass,
        dnssec_ok: true,
        checking_disabled: true,
        client_subnet: 0,
    }
}

/// Sends a hickory request through one of our upstream groups.
#[derive(Clone)]
pub(crate) struct GroupHandle {
    group: Arc<Group>,
    budget: Duration,
    /// REQ: UPS-006, DNS-011 (ADR-201) — the member this handle never asks: for a retry, the one
    /// that gave the bogus answer.
    without: Option<u16>,
    /// REQ: OBS-001 (ADR-216) — where its questions are counted.
    stats: Arc<Stats>,
    /// REQ: DNS-011, NFR-001 (ADR-217) — the group's answers to its NS, DS, DNSKEY and SOA questions,
    /// kept: one cache per validator, group and member left out (a retry's is its own); the
    /// unsigned-zone proof's plain handle shares its validating handle's.
    cache: Arc<QuestionCache>,
}

impl DnsHandle for GroupHandle {
    type Response = Pin<Box<dyn Stream<Item = Result<DnsResponse, NetError>> + Send>>;
    type Runtime = TokioRuntimeProvider;

    fn send(&self, request: DnsRequest) -> Self::Response {
        let handle = self.clone();
        Box::pin(stream::once(async move {
            let q = request
                .queries
                .first()
                .ok_or_else(|| NetError::from("no question".to_owned()))?;
            let name = name_buf_of(q.name())
                .ok_or_else(|| NetError::from(format!("unusable name {}", q.name())))?;
            let question =
                validator_question(name, u16::from(q.query_type()), u16::from(q.query_class()));
            handle.ask(&question).await
        }))
    }
}

/// REQ: DNS-011, NFR-004 (ADR-217) — what claiming a question's slot in the question cache came to.
#[allow(clippy::large_enum_variant)] // a value returned once per claim and taken apart at once
pub(crate) enum Claimed {
    /// A kept answer, or the outcome of the same question another validation was asking.
    Found(crate::dnssec_questions::Kept),
    /// Nothing: ask, and tell the validations waiting for the question its outcome through the
    /// leader.
    Lead(Leader),
    /// Ask without sharing the question: there was no room to note it, or the question another
    /// validation was asking gave nothing within the wait (`waited`: the id of the leader it
    /// waited for, which failed or took longer; `timed_out`: the wait ran out the handle's budget).
    Ask {
        waited: Option<u64>,
        timed_out: bool,
    },
}

impl GroupHandle {
    /// The handle's query budget.
    pub(crate) fn budget(&self) -> Duration {
        self.budget
    }

    /// REQ: DNS-011 (ADR-230) — the handle's question cache.
    pub(crate) fn cache(&self) -> &Arc<QuestionCache> {
        &self.cache
    }

    /// REQ: DNS-011 (ADR-230) — a handle over `group` and `cache` (budget 2 s, no member left out),
    /// for the plan's unit tests.
    #[cfg(test)]
    pub(crate) fn for_tests(
        group: Arc<Group>,
        stats: Arc<Stats>,
        cache: Arc<QuestionCache>,
    ) -> Self {
        Self {
            group,
            budget: Duration::from_secs(2),
            without: None,
            stats,
            cache,
        }
    }

    /// REQ: DNS-011 (ADR-230) — this handle with another budget, for the plan's unit tests.
    #[cfg(test)]
    pub(crate) fn with_budget_for_tests(mut self, budget: Duration) -> Self {
        self.budget = budget;
        self
    }

    /// REQ: DNS-011, NFR-004 (ADR-217) — what the question cache has for `key` now (its lookup, for
    /// a claim that must not wait).
    pub(crate) fn lookup(&self, key: &Key) -> Lookup {
        self.cache.lookup(key, std::time::Instant::now())
    }

    /// REQ: DNS-011, NFR-004 (ADR-217) — the question cache's part of asking `key`: a kept answer,
    /// or the outcome of the same question in flight (waited for within the handle's budget), or the
    /// lead of asking it.
    pub(crate) async fn claim(&self, key: &Key) -> Claimed {
        match self.lookup(key) {
            Lookup::Hit(kept) => Claimed::Found(kept),
            // REQ: NFR-004 (ADR-217) — a question whose wait gave nothing (the one it waited
            // for failed) asks with its whole budget: the validation's own deadlines bound it.
            Lookup::Wait(outcome, leader) => {
                let began = std::time::Instant::now();
                // REQ: DNS-011, NFR-004 (ADR-230) — a wait for the validation's own plan's question
                // outlasts it by a margin, so that the question's end is processed first.
                let wait = self.budget + crate::dnssec_prefetch::wait_margin(key, leader);
                match shared(outcome, wait).await {
                    Some(kept) => Claimed::Found(kept),
                    None => Claimed::Ask {
                        waited: Some(leader),
                        timed_out: began.elapsed() >= self.budget,
                    },
                }
            }
            Lookup::Lead(l) => Claimed::Lead(l),
            Lookup::Ask => Claimed::Ask {
                waited: None,
                timed_out: false,
            },
        }
    }

    /// REQ: OBS-001 (ADR-216) — `question` through the group, within `budget`, counted as `kind`
    /// with the time it waits: the group's answer, or why there is none.
    ///
    /// REQ: UPS-006, DNS-011 (ADR-230) — `speculative`: the question is a plan's, asked ahead of the
    /// one that needs it: its failures don't count against the member's health.
    pub(crate) async fn fetch(
        &self,
        question: &Question,
        kind: QuestionKind,
        budget: Duration,
        speculative: bool,
    ) -> Result<Answer, NetError> {
        let asking = Asking::start(&self.stats, kind);
        let a = self
            .group
            .resolve_without(*question, budget, self.without, speculative)
            .await;
        drop(asking);
        a.map_err(upstream_failure)
    }

    /// `question` through the group, within the handle's budget.
    ///
    /// REQ: OBS-001 (ADR-216) — counted by what it is for, with the time it waits.
    ///
    /// REQ: DNS-011, NFR-001, NFR-004 (ADR-217) — an NS, DS, DNSKEY or SOA question of class IN that
    /// isn't one of the validation's own (the client's, a link's) is answered from the question
    /// cache while a kept answer holds, or by the same question another validation is asking (it
    /// waits for that one's answer within its own budget, and takes it kept or not; a failure isn't
    /// shared: it asks itself, with its whole budget). What it asks the group is kept when it may
    /// be. Either way the validation library checks the answer as it checks any other.
    async fn ask(&self, question: &Question) -> Result<DnsResponse, NetError> {
        let (kind, own) = TALLY
            .try_with(|t| {
                t.try_borrow().ok().map(|t| {
                    (
                        t.kind_of(&question.name, question.qtype),
                        t.is_own(&question.name, question.qtype),
                    )
                })
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| (QuestionKind::of_type(question.qtype), false));
        let key = (!own && keeps(question.qtype, question.qclass))
            .then(|| Key::new(question.name, question.qtype, question.qclass));
        let mut leader = None;
        if let Some(key) = key {
            // REQ: NFR-001 (ADR-230) — an answer of the plan's own question that the cache doesn't keep.
            let passed = crate::dnssec_prefetch::take_passed(&key);
            let found = match passed {
                Some(kept) => Some(kept),
                None => match self.claim(&key).await {
                    Claimed::Found(kept) => Some(kept),
                    Claimed::Lead(l) => {
                        leader = Some(l);
                        // REQ: DNS-011, NFR-001 (ADR-230) — the zone's DS is asked beside its keys.
                        if key.qtype() == wayline_proto::rtype::DNSKEY {
                            crate::dnssec_prefetch::beside(self, &key);
                        }
                        None
                    }
                    Claimed::Ask { waited, timed_out } => {
                        // REQ: DNS-011, NFR-004 (ADR-230) — the question this one waited for was its
                        // own plan's, asked ahead, and it failed (a leader of any other validation,
                        // or another leader of the same key, keeps ADR-217's rule: the waiter asks
                        // for itself): it fails at once, as its own question would have, one budget
                        // after it began. Asking again with a whole budget would outlast the lookup's
                        // share of the validation's deadline, and a bogus verdict that another member
                        // could have corrected would be lost.
                        if let Some(leader) = waited
                            && crate::dnssec_prefetch::gave_up(&key, leader, timed_out)
                        {
                            return Err(crate::dnssec_prefetch::failed_ahead());
                        }
                        None
                    }
                },
            };
            let i = kind.index();
            if let Some(kept) = found {
                self.stats.question_cache_hits[i].fetch_add(1, Ordering::Relaxed);
                let _ = TALLY.try_with(|t| {
                    if let Ok(mut t) = t.try_borrow_mut() {
                        t.hits[i] = t.hits[i].saturating_add(1);
                        // An answer passed on without being kept has no entry to drop.
                        if kept.is_entry() {
                            t.used.push((key, kept.id));
                        }
                    }
                });
                // REQ: DNS-011, NFR-004 (ADR-230) — a question the validation's plan asked ahead.
                crate::dnssec_prefetch::used(&key);
                answered_by(kept.upstream_id, kept.attempts);
                let bytes = kept.bytes_at(std::time::Instant::now());
                return DnsResponse::from_buffer(bytes).map_err(|e| NetError::from(e.to_string()));
            }
            self.stats.question_cache_misses[i].fetch_add(1, Ordering::Relaxed);
        }
        let a = self.fetch(question, kind, self.budget, false).await?;
        if let Some(leader) = leader
            && let Some(key) = key
            && let Some(kept) = leader.finish(&Fetched {
                bytes: &a.bytes,
                by: (a.upstream_id, a.attempts),
                now: std::time::Instant::now(),
                unix: unix_now_u32(),
            })
        {
            let _ = TALLY.try_with(|t| {
                if let Ok(mut t) = t.try_borrow_mut() {
                    t.used.push((key, kept.id));
                }
            });
        }
        answered_by(a.upstream_id, a.attempts);
        if kind == QuestionKind::Question {
            // REQ: DNS-011, NFR-001 (ADR-230) — the validation's own question is answered: its plan
            // claims, before the library gets the answer, the questions the library asks next.
            crate::dnssec_prefetch::start(self, &a.bytes);
        }
        DnsResponse::from_buffer(a.bytes).map_err(|e| NetError::from(e.to_string()))
    }
}

/// REQ: DNS-011, NFR-001 (ADR-196) — the most record-set proofs the validation library keeps per
/// upstream group. Its own default is 1,048,576, and an entry leaves only when the cache is full
/// (an expired one is skipped, not removed), so without a bound the cache grows with every
/// distinct record set validated; since hickory-net 0.26.4 an entry also holds a copy of its
/// record set and signatures (about 1.6 KiB measured). 8,192 entries: about 13 MiB at most per
/// group; the least recently used go first.
const VALIDATION_CACHE_ENTRIES: usize = 8_192;

/// REQ: DNS-011, DNS-009 (T9.8) — one trust anchor: its owner (lowercase, with the trailing dot),
/// its DNSKEY algorithm number and its public key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AnchorKey {
    pub owner: String,
    pub algorithm: u8,
    pub key: Vec<u8>,
}

/// The root keys of `anchors`, as [`AnchorKey`]s.
fn root_keys(anchors: &TrustAnchors) -> Vec<AnchorKey> {
    use hickory_net::proto::dnssec::PublicKey as _;
    (0..anchors.len())
        .filter_map(|i| anchors.get(i))
        .map(|k| AnchorKey {
            owner: ".".to_owned(),
            algorithm: u8::from(k.algorithm()),
            key: k.public_bytes().to_vec(),
        })
        .collect()
}

/// REQ: DNS-011 (ADR-230) — the owners of `keys` that aren't the root (a trust anchors file may hold
/// the keys of other names): a zone whose keys are trust anchors has no DS question to ask ahead.
fn anchor_owners(keys: &[AnchorKey]) -> Arc<[NameBuf]> {
    keys.iter()
        .filter(|k| k.owner != ".")
        .filter_map(|k| NameBuf::from_presentation(&k.owner).ok())
        .collect()
}

/// The DNSKEY records of a trust anchors file's `text` (the root's and any other name's), as
/// [`AnchorKey`]s in order; none when it doesn't parse.
fn file_keys(text: &str) -> Vec<AnchorKey> {
    use hickory_net::proto::dnssec::PublicKey as _;
    use hickory_net::proto::serialize::txt::trust_anchor::{Entry, Parser};
    let Ok(entries) = Parser::new(text).parse() else {
        return Vec::new();
    };
    let mut keys: Vec<AnchorKey> = entries
        .iter()
        .filter_map(|e| {
            if let Entry::DNSKEY(r) = e {
                Some(AnchorKey {
                    owner: r.name().to_ascii().to_ascii_lowercase(),
                    algorithm: u8::from(r.data().public_key().algorithm()),
                    key: r.data().public_key().public_bytes().to_vec(),
                })
            } else {
                None
            }
        })
        .collect();
    keys.sort();
    keys
}

/// REQ: DNS-011 (T9.8) — what `wayline config check` says about the trust anchors file at `path`:
/// a warning when it holds keys of names other than the root, naming them (the file is for the
/// root's keys). Nothing for a file without such keys, or one that can't be read or doesn't parse
/// (the node logs those when it loads the file).
pub fn trust_anchors_file_warnings(path: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut others: Vec<String> = file_keys(&text)
        .into_iter()
        .filter(|k| k.owner != ".")
        .map(|k| k.owner)
        .collect();
    others.dedup();
    if others.is_empty() {
        return Vec::new();
    }
    let names: Vec<String> = others.iter().map(|o| format!("`{o}`")).collect();
    vec![format!(
        "`{path}` holds keys of names other than the root ({}); it is for the root's keys only",
        names.join(", ")
    )]
}

/// Validates forwarded answers (one per pipeline state).
pub struct Validator {
    anchors: Arc<TrustAnchors>,
    /// REQ: DNS-011, DNS-009 (T9.8) — the trust anchors in use ([`AnchorKey`]), to tell a reload
    /// that changes them.
    anchor_keys: Vec<AnchorKey>,
    /// REQ: DNS-011 — negative trust anchors, as names (matched by label).
    nta: Vec<NameBuf>,
    /// One validating handle (and validation cache) per upstream group, by its address.
    handles: Mutex<HashMap<usize, DnssecDnsHandle<GroupHandle>>>,
    /// REQ: DNS-011, UPS-006 (ADR-201) — the handles bogus answers are validated again through,
    /// by upstream group (its address) and the member they leave out, each with a validation
    /// cache of its own: the group's keeps a bogus answer's failed proofs for up to a minute.
    retry_handles: Mutex<HashMap<(usize, u16), DnssecDnsHandle<GroupHandle>>>,
    /// REQ: DNS-011 (T9.16) — validated NSEC ranges per upstream group, by its address.
    nsec: Mutex<HashMap<usize, crate::nsec::Ranges>>,
    /// Use them (RFC 8198; `[dnssec] aggressive_nsec`).
    aggressive: bool,
    /// REQ: DNS-011 (T10.9, ADR-098, ADR-184) — zones proven unsigned (a validated denial of
    /// their DS at the parent), by upstream group (its address) and zone (lowercase, without
    /// the trailing dot), until when the proof is trusted: the smallest TTL of the records that
    /// proved it, at most `INSECURE_FOR`.
    insecure: Mutex<HashMap<(usize, String), std::time::Instant>>,
    /// REQ: DNS-011, NFR-004 (ADR-203) — the zones a denial's proof is walking now, by
    /// upstream group (its address): one walk per zone at once ([`Walking`]).
    walking: Mutex<HashSet<(usize, String)>>,
    /// REQ: DNS-011, NFR-004 (review 03-05) — bounds on the unsigned-zone proof.
    proofs: ProofGate,
    /// REQ: DNS-011, NFR-004 (ADR-188) — bounds on link-by-link validation, apart from `proofs`
    /// (which the proofs its links need take from).
    links: ProofGate,
    /// REQ: DNS-011, NFR-004 (ADR-201) — bounds on asking bogus answers again: a handful at once,
    /// and a minute's memory of questions that were bogus at the other member too.
    retries: ProofGate,
    /// REQ: DNS-011, NFR-001 (ADR-196) — entries of each group's validation cache.
    cache_entries: usize,
    /// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — a validation asks the questions that don't depend
    /// on each other together (`[dnssec] prefetch`, on by default): [`PREFETCH_POOL`] of them at
    /// once for this validator, in the pool.
    prefetch: bool,
    prefetch_pool: Arc<tokio::sync::Semaphore>,
    anchor_owners: Arc<[NameBuf]>,
    /// Test support: the keys a plan claims in place of the validation's own.
    prefetch_keys: Arc<[Candidate]>,
    pub stats: Arc<Stats>,
}

impl std::fmt::Debug for Validator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Validator")
            .field("nta", &self.nta)
            .finish_non_exhaustive()
    }
}

impl Validator {
    /// `nta`: domains never validated. One that isn't a domain name, and the root, are left out
    /// (logged): the names they were meant for are validated. `stats` survive configuration
    /// reloads.
    pub fn new(nta: &[String], stats: Arc<Stats>) -> Self {
        let anchors = TrustAnchors::default();
        Self {
            anchor_keys: root_keys(&anchors),
            anchors: Arc::new(anchors),
            nta: nta
                .iter()
                .filter_map(|s| match NameBuf::from_presentation(s) {
                    Ok(n) if !n.is_root() => Some(n),
                    Ok(_) => None,
                    Err(e) => {
                        tracing::warn!(anchor = %s, error = %e, "DNSSEC: a negative trust anchor that isn't a domain name is left out");
                        None
                    }
                })
                .collect(),
            handles: Mutex::new(HashMap::new()),
            retry_handles: Mutex::new(HashMap::new()),
            nsec: Mutex::new(HashMap::new()),
            aggressive: true,
            insecure: Mutex::new(HashMap::new()),
            walking: Mutex::new(HashSet::new()),
            proofs: ProofGate::default(),
            links: ProofGate::with_slots(MAX_LINK_WALKS),
            retries: ProofGate::with_slots(MAX_RETRIES),
            cache_entries: VALIDATION_CACHE_ENTRIES,
            prefetch: true,
            prefetch_pool: Arc::new(tokio::sync::Semaphore::new(PREFETCH_POOL)),
            anchor_owners: Arc::from(Vec::new()),
            prefetch_keys: Arc::from(Vec::new()),
            stats,
        }
    }

    /// REQ: DNS-011 (T9.16) — RFC 8198 on (the default) or off.
    #[must_use]
    pub fn with_aggressive_nsec(mut self, on: bool) -> Self {
        self.aggressive = on;
        self
    }

    /// REQ: DNS-011, NFR-001 (ADR-230) — a validation asks the questions that don't depend on each
    /// other's answers together (the default), or one after another as the validation library
    /// asks them. Validations that start after it is set use it; the verdicts are the same.
    #[must_use]
    pub fn with_prefetch(mut self, on: bool) -> Self {
        self.prefetch = on;
        self
    }

    /// REQ: DNS-011 (T9.8) — root trust anchors from `path` (DNSKEY records in zone-file
    /// form) instead of the built-in ones. A file that can't be read or holds no key keeps the
    /// built-in anchors (and says so).
    #[must_use]
    pub fn with_anchors_file(mut self, path: Option<&str>) -> Self {
        let Some(path) = path else {
            return self;
        };
        let read = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|text| {
                text.parse::<TrustAnchors>()
                    .map(|a| (a, text))
                    .map_err(|e| e.to_string())
            });
        match read {
            Ok((a, text)) if !a.is_empty() => {
                tracing::info!(path, keys = a.len(), "DNSSEC: trust anchors from file");
                self.anchors = Arc::new(a);
                self.anchor_keys = file_keys(&text);
                self.anchor_owners = anchor_owners(&self.anchor_keys);
            }
            Ok(_) => {
                tracing::warn!(
                    path,
                    "DNSSEC: no keys in the trust anchors file; using the built-in anchors"
                );
            }
            Err(e) => {
                tracing::warn!(path, error = %e, "DNSSEC: can't read the trust anchors file; using the built-in anchors");
            }
        }
        self
    }

    /// Root trust anchors in use (tests, metrics).
    pub fn anchor_count(&self) -> usize {
        self.anchors.len()
    }

    /// REQ: DNS-011, DNS-009 (T9.8) — the trust anchors in use: the built-in root keys, or every key
    /// of the trust anchors file that replaced them, in order.
    pub fn trust_anchor_keys(&self) -> &[AnchorKey] {
        &self.anchor_keys
    }

    /// Test support (`tests/`): takes every free slot of the unsigned-zone proofs but `leave`,
    /// until the permits are dropped.
    #[doc(hidden)]
    #[must_use]
    pub fn hold_proof_slots(&self, leave: usize) -> Vec<tokio::sync::SemaphorePermit<'_>> {
        self.proofs.hold(leave)
    }

    /// Test support (`tests/`): the same for the slots of link-by-link validation.
    #[doc(hidden)]
    #[must_use]
    pub fn hold_link_slots(&self, leave: usize) -> Vec<tokio::sync::SemaphorePermit<'_>> {
        self.links.hold(leave)
    }

    /// REQ: DNS-011 (ADR-230) — whether a validation that starts now asks the questions that don't
    /// depend on each other together (tests, the pipeline's reload test).
    #[doc(hidden)]
    pub fn prefetching(&self) -> bool {
        self.prefetch
    }

    /// Test support (`tests/`): takes every free permit of the prefetch's pool but `leave`, until the
    /// permits are dropped (ADR-230).
    #[doc(hidden)]
    #[must_use]
    pub fn hold_prefetch_slots(&self, leave: usize) -> Vec<tokio::sync::OwnedSemaphorePermit> {
        let n = self.prefetch_pool.available_permits().saturating_sub(leave);
        u32::try_from(n)
            .ok()
            .and_then(|n| {
                Arc::clone(&self.prefetch_pool)
                    .try_acquire_many_owned(n)
                    .ok()
            })
            .into_iter()
            .collect()
    }

    /// Test support (`tests/`): the permits of the prefetch's pool that are free now (ADR-230).
    #[doc(hidden)]
    pub fn prefetch_slots_free(&self) -> usize {
        self.prefetch_pool.available_permits()
    }

    /// Test support (`tests/`): waits until none of the prefetch's questions is in flight, at most
    /// `timeout` (a validation's leftover questions end within their budgets, detached from it);
    /// whether none is.
    #[doc(hidden)]
    pub async fn wait_prefetch_idle(&self, timeout: Duration) -> bool {
        let until = std::time::Instant::now() + timeout;
        loop {
            if self.stats.prefetch_in_flight.load(Ordering::Relaxed) == 0 {
                return true;
            }
            if std::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Test support (`tests/`): a validation's plan claims these keys (name, type: NS, DS or SOA, of
    /// class IN) in place of the questions it would work out from the answer.
    #[doc(hidden)]
    #[must_use]
    pub fn with_prefetch_keys_for_tests(mut self, keys: &[(&str, u16)]) -> Self {
        self.prefetch_keys = keys
            .iter()
            .filter_map(|(name, qtype)| {
                Candidate::of(NameBuf::from_presentation(name).ok()?, *qtype)
            })
            .collect();
        self
    }

    /// Test support, for tests only (the pipeline's tests): remembers `zone` (lowercase, without
    /// the trailing dot) as proven unsigned through `group`, for 15 minutes, as a proof does, so
    /// names under it skip validation meanwhile.
    #[doc(hidden)]
    pub fn remember_unsigned_zone_for_tests(&self, group: &Arc<Group>, zone: &str) {
        self.remember_insecure(Arc::as_ptr(group) as usize, zone.to_owned(), INSECURE_FOR);
    }

    /// Test support, for tests only: keeps `answer` in `group`'s question cache as the group's answer
    /// to the validator's question `name` `qtype` (class IN), as a question of a validation would
    /// (when it may be kept: ADR-217's rules); whether it was kept.
    #[doc(hidden)]
    pub fn remember_question_for_tests(
        &self,
        group: &Arc<Group>,
        name: &str,
        qtype: u16,
        answer: &[u8],
    ) -> bool {
        let Ok(name) = NameBuf::from_presentation(name) else {
            return false;
        };
        self.handle(group, crate::DEFAULT_BUDGET)
            .inner()
            .cache
            .store(
                &Key::new(name, qtype, 1),
                &Fetched {
                    bytes: answer,
                    by: (0, 0),
                    now: std::time::Instant::now(),
                    unix: unix_now_u32(),
                },
            )
            .is_some()
    }

    /// REQ: NFR-001 (ADR-217) — the answers kept in this validator's question caches: its groups'
    /// and its retries' (tests).
    #[doc(hidden)]
    pub fn question_cache_entries(&self) -> usize {
        let groups: usize = self
            .handles
            .lock()
            .values()
            .map(|h| h.inner().cache.size().0)
            .sum();
        let retries: usize = self
            .retry_handles
            .lock()
            .values()
            .map(|h| h.inner().cache.size().0)
            .sum();
        groups + retries
    }

    /// Test support (`tests/`): each group's validation cache keeps at most `entries` record-set
    /// proofs, in place of `VALIDATION_CACHE_ENTRIES` (ADR-196). Set before the first question.
    #[doc(hidden)]
    #[must_use]
    pub fn with_validation_cache_entries(mut self, entries: usize) -> Self {
        self.cache_entries = entries;
        self
    }

    /// Test support (`tests/`): the memory of questions that were bogus at another member too
    /// (ADR-201), as it will be `by` from now.
    #[doc(hidden)]
    pub fn age_retry_memory(&self, by: Duration) {
        self.retries.age(by);
    }

    /// Test support (`tests/`): the answers kept in the question caches (ADR-217) and the zones
    /// proven unsigned (ADR-184), as they will be `by` from now: a test's clock for both, so a test
    /// needn't sleep. (The validation library's own cache keeps the real clock.)
    #[doc(hidden)]
    pub fn age_kept_answers_and_zones(&self, by: Duration) {
        for h in self.handles.lock().values() {
            h.inner().cache.age(by);
        }
        for h in self.retry_handles.lock().values() {
            h.inner().cache.age(by);
        }
        self.insecure
            .lock()
            .retain(|_, until| match until.checked_sub(by) {
                Some(earlier) => {
                    *until = earlier;
                    true
                }
                None => false,
            });
    }

    /// Whether `name` is validated: not at or under a negative trust anchor, compared label by
    /// label (as routes are matched).
    pub fn covers(&self, name: &NameBuf) -> bool {
        !self.nta.iter().any(|a| name.is_subdomain_of(a))
    }

    /// The negative trust anchors in use (those that are domain names).
    pub fn negative_trust_anchors(&self) -> &[NameBuf] {
        &self.nta
    }

    fn handle(&self, group: &Arc<Group>, budget: Duration) -> DnssecDnsHandle<GroupHandle> {
        let key = Arc::as_ptr(group) as usize;
        let mut h = self.handles.lock();
        if h.len() > 64 {
            h.clear(); // groups of past configurations
        }
        h.entry(key)
            .or_insert_with(|| {
                let inner = GroupHandle {
                    group: Arc::clone(group),
                    budget,
                    without: None,
                    stats: Arc::clone(&self.stats),
                    // REQ: DNS-011, NFR-001 (ADR-217) — a bounded question cache of its own.
                    cache: Arc::new(QuestionCache::new(
                        GROUP_ENTRIES,
                        GROUP_BYTES,
                        Arc::clone(&self.stats),
                    )),
                };
                // REQ: DNS-011, NFR-001 (ADR-196) — a bounded validation cache.
                DnssecDnsHandle::with_trust_anchor(inner, Arc::clone(&self.anchors))
                    .validation_cache_size(self.cache_entries)
            })
            .clone()
    }

    /// REQ: DNS-011, UPS-006, NFR-001 (ADR-201) — the handle that validates a bogus answer again
    /// through `group` without the member `without`: every lookup it makes leaves that member out,
    /// and its validation cache is its own (the group's keeps the bogus answer's failed proofs),
    /// with a share of the group's bound ([`RETRY_CACHE_SHARE`]).
    fn retry_handle(
        &self,
        group: &Arc<Group>,
        budget: Duration,
        without: u16,
    ) -> DnssecDnsHandle<GroupHandle> {
        let key = (Arc::as_ptr(group) as usize, without);
        let mut h = self.retry_handles.lock();
        if h.len() > 64 {
            h.clear(); // groups of past configurations
        }
        h.entry(key)
            .or_insert_with(|| {
                let inner = GroupHandle {
                    group: Arc::clone(group),
                    budget,
                    without: Some(without),
                    stats: Arc::clone(&self.stats),
                    // REQ: DNS-011, UPS-006 (ADR-217, ADR-201) — a question cache of its own, with
                    // a share of the group's bounds: it never reads what the group's handle kept.
                    cache: Arc::new(QuestionCache::new(
                        GROUP_ENTRIES / RETRY_SHARE,
                        GROUP_BYTES / RETRY_SHARE,
                        Arc::clone(&self.stats),
                    )),
                };
                DnssecDnsHandle::with_trust_anchor(inner, Arc::clone(&self.anchors))
                    .validation_cache_size((self.cache_entries / RETRY_CACHE_SHARE).max(1))
            })
            .clone()
    }

    /// Resolves `q` through `group` and validates it. `client_do`/`client_ad`: what the
    /// client asked for (DNSSEC records kept, AD reported). The pipeline asks for AD on every
    /// answer it validates and clears it per client when it serves one (ADR-222).
    pub async fn resolve(
        &self,
        group: &Arc<Group>,
        q: Question,
        budget: Duration,
        client_do: bool,
        client_ad: bool,
    ) -> Result<Validated, ResolveError> {
        self.resolve_timed(group, q, budget, client_do, client_ad)
            .await
            .0
    }

    /// [`Self::resolve`], and when the question's own answer arrived: the validation's own time
    /// runs from there to the return (REQ: OBS-001, ADR-202). `None` when the
    /// validator asked nothing (a zone proven unsigned, an answer from validated NSEC ranges) or
    /// got no answer. A bogus answer validated again (ADR-201) keeps the time of the first.
    pub async fn resolve_timed(
        &self,
        group: &Arc<Group>,
        q: Question,
        budget: Duration,
        client_do: bool,
        client_ad: bool,
    ) -> (Result<Validated, ResolveError>, Option<std::time::Instant>) {
        // REQ: DNS-011, NFR-004 (review 03-05) — the whole validation (the lookup and any proof
        // that the zone is unsigned) ends within two query budgets: it holds one of the
        // pipeline's in-flight permits, and a name that can't be validated must not hold it
        // for tens of seconds.
        let deadline = std::time::Instant::now() + budget * VALIDATION_BUDGETS;
        // REQ: DNS-011 — the question's name label by label, byte for byte, and fully qualified
        // (the validator compares it with the records' owner names): not through presentation
        // text, whose escapes the library reads otherwise, and which it refuses for some labels.
        let Ok(name) = Name::from_labels(q.name.labels()) else {
            return (Err(ResolveError::Empty), None);
        };
        let group_key = Arc::as_ptr(group) as usize;
        if let Some(v) = self.nsec_answer(group_key, &name, &q, client_do, client_ad) {
            return (Ok(v), None);
        }
        // REQ: DNS-011 (T10.9) — a name in a zone already proven unsigned isn't validated again
        // (hickory can loop on some of them); the pipeline fetches it unvalidated.
        let qkey = zone_key(&name);
        if self.known_insecure(group_key, &qkey) {
            self.stats.count(Verdict::Insecure);
            return (Ok(insecure_unfetched()), None);
        }
        let client = (client_do, client_ad);
        let handle = self.handle(group, budget);
        let ask = Ask {
            group,
            name: &name,
            qkey: &qkey,
            q: &q,
            budget,
            deadline,
            client,
        };
        let (first, answered_at) = self.validate(&ask, &handle).await;
        let result = match first {
            // REQ: DNS-011, UPS-006 (ADR-201) — a bogus answer is validated once more, through
            // another member of the group.
            Ok(first) if first.verdict == Verdict::Bogus => Ok(self.ask_again(&ask, first).await),
            other => other,
        };
        // One count per question, with the verdict it ends with (a retry's included).
        if let Ok(v) = &result {
            self.stats.count(v.verdict);
        }
        (result, answered_at)
    }

    /// REQ: DNS-011 — one validation of the question through `handle`: the lookup, and what
    /// corrects a bogus verdict (the unsigned-zone proof, link-by-link validation), with when its
    /// question was answered (OBS-001, ADR-202). The verdict isn't counted here; [`ANSWERED`]
    /// names the member that answered the question.
    ///
    /// REQ: OBS-001 (ADR-216) — its questions are tallied ([`TALLY`]), and it ends with one debug
    /// line, `DNSSEC: questions`: the name and type, the verdict, whether it is a bogus answer's
    /// second validation (`retry`), its questions by kind with the milliseconds each kind waited (and
    /// the answers the question cache gave, `kept`, ADR-217), and the validation's own time after
    /// its question's answer arrived (`own_ms`, ADR-202).
    async fn validate(
        &self,
        ask: &Ask<'_>,
        handle: &DnssecDnsHandle<GroupHandle>,
    ) -> (Result<Validated, ResolveError>, Option<std::time::Instant>) {
        let scoped = TALLY.scope(
            RefCell::new(Tally::of(ask.q)),
            ANSWERED.scope(Cell::new(None), async {
                let result = self.validate_once(ask, handle).await;
                let tally = TALLY
                    .try_with(|t| t.try_borrow_mut().map(|mut t| std::mem::take(&mut *t)))
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
                // REQ: DNS-011, NFR-001 (ADR-230) — its plan, if it made one.
                let plan = PLAN.try_with(PlanSlot::take).ok().flatten();
                (result, answered_at(), tally, plan)
            }),
        );
        let (result, at, tally, plan) = match self.plan_slot(ask) {
            Some(slot) => PLAN.scope(slot, scoped).await,
            None => scoped.await,
        };
        // REQ: DNS-011 (ADR-217) — drop on doubt: a validation that ends bogus, indeterminate or
        // without an answer drops the kept answers it used from its handle's question cache, before
        // a bogus answer is asked again (ADR-201, through a cache of its own), so that the next
        // validation asks them again.
        //
        // REQ: DNS-011, NFR-004 (ADR-230) — also the answers its plan's questions kept, used or not:
        // the plan ends first, so that a question of it still out when the validation ended in doubt
        // drops its answer instead of keeping it. The plan's lock is not held while the cache's is
        // taken here.
        let doubtful =
            !matches!(&result, Ok(v) if matches!(v.verdict, Verdict::Secure | Verdict::Insecure));
        let ended = plan.map(|p| p.end(doubtful)).unwrap_or_default();
        if doubtful {
            handle.inner().cache.forget(&tally.used);
            handle.inner().cache.forget(&ended.kept);
        }
        let own_ms = at.map_or(0, |at| {
            u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        tracing::debug!(
            name = %ask.qkey,
            qtype = ask.q.qtype,
            verdict = result.as_ref().map_or("no answer", |v| v.verdict.label()),
            retry = handle.inner().without.is_some(),
            questions = tally.total(),
            kept = tally.kept(),
            by_kind = %tally,
            prefetch = %ended.summary(),
            own_ms,
            "DNSSEC: questions"
        );
        (result, at)
    }

    /// REQ: DNS-011, NFR-001 (ADR-230) — what the plan of `ask`'s validation works from, when the
    /// switch is on: plain values, so that a validation that claims nothing makes no task and no plan.
    fn plan_slot(&self, ask: &Ask<'_>) -> Option<PlanSlot> {
        self.prefetch.then(|| {
            PlanSlot::new(PlanInputs {
                env: Env {
                    pool: Arc::clone(&self.prefetch_pool),
                    stats: Arc::clone(&self.stats),
                    deadline: ask.deadline,
                },
                own: (ask.q.name, ask.q.qtype),
                anchors: Arc::clone(&self.anchor_owners),
                proof_free: self.proofs.slots.available_permits(),
                test_keys: Arc::clone(&self.prefetch_keys),
            })
        })
    }

    /// [`Self::validate`], inside the scope of its [`ANSWERED`].
    async fn validate_once(
        &self,
        ask: &Ask<'_>,
        handle: &DnssecDnsHandle<GroupHandle>,
    ) -> Result<Validated, ResolveError> {
        let Ask {
            group,
            name,
            qkey,
            q,
            budget,
            deadline,
            client,
        } = *ask;
        let mut query = Query::query(name.clone(), RecordType::from(q.qtype));
        query.set_query_class(q.qclass.into());
        let mut opts = DnsRequestOptions::default();
        opts.use_edns = true;
        let request = DnsRequest::from_query(query, opts);
        let mut stream = handle.send(request);
        // A cold chain (root, TLD, zone keys) takes several sequential lookups: allow more than
        // one query budget, but leave the rest of the deadline to the proof that rescues a
        // lookup that loops. If the client gives up first, the result still lands in the cache.
        // A retry (ADR-201) gets what the deadline leaves, at most the same.
        let lookup = (budget * LOOKUP_SHARE.0 / LOOKUP_SHARE.1).min(left(deadline));
        let result = tokio::time::timeout(lookup, stream.next()).await;
        // REQ: DNS-011, NFR-004 (ADR-217) — the lookup is over: a lookup that ran out of time stops
        // here, with the questions it was asking. A question of the question cache it was leading
        // would otherwise stay in flight, unasked, while the proof below runs, and the proof (or
        // another validation) asking the same question would wait for it in vain.
        drop(stream);
        // REQ: OBS-019 (ADR-201) — the member that answered this question, not another
        // validation's last lookup.
        let (upstream_id, attempts) = answered();
        let rtype = RecordType::from(q.qtype);
        let mut response = match result.map(|r| r.map(|r| or_wildcard(r, name, rtype))) {
            Ok(Some(Ok(r))) => r,
            // An upstream failure is an upstream failure (stale or SERVFAIL as usual).
            Ok(Some(Err(e))) if is_transport(&e) => return Err(ResolveError::Empty),
            Ok(Some(Err(e))) => {
                let mut verdict = error_verdict(&e);
                tracing::debug!(name = %q.name.display().to_string(), ?verdict, "DNSSEC: {e}");
                if self
                    .proven_insecure(group, handle, qkey, budget, deadline)
                    .await
                {
                    verdict = Verdict::Insecure;
                } else if denied_through_cname(&e, name, q)
                    && let Some((verdict, message)) = self
                        .validate_links(group, handle, name, q, budget, deadline)
                        .await
                {
                    tracing::debug!(name = %qkey, ?verdict, "DNSSEC: validated link by link");
                    return finish(message, verdict, q, name, client, (upstream_id, attempts));
                }
                return Ok(Validated {
                    bytes: Vec::new(),
                    verdict,
                    ede: wayline_proto::ede::DNSSEC_BOGUS,
                    upstream_id,
                    attempts,
                    retried_from: 0,
                });
            }
            // Validation took too long (hickory can loop): unsigned after all?
            Err(_)
                if self
                    .proven_insecure(group, handle, qkey, budget, deadline)
                    .await =>
            {
                return Ok(insecure_unfetched());
            }
            Ok(None) | Err(_) => return Err(ResolveError::Empty),
        };
        // REQ: DNS-011 (ADR-195) — an answer is secure only when it reaches the question.
        let library = verdict(&response);
        // REQ: DNS-011 (ADR-203) — a denial the validation library judged insecure: the zone it is
        // in is proven unsigned by our own proof, and remembered, so that the names under it aren't
        // validated again (each costs the library a walk of its own). The answer's SOA only says
        // where to start; the proof decides.
        if library == Verdict::Insecure
            && let Some(hint) = denial_zone_hint(&response, name)
        {
            let proven = self
                .denial_proof(group, handle, &hint, budget, deadline)
                .await;
            tracing::debug!(name = %qkey, zone = %hint, ?proven, "DNSSEC: insecure denial: its zone's proof");
        }
        let mut verdict = reached_verdict(library, &mut response, name, q);
        if verdict == Verdict::Bogus
            && self
                .all_unsigned(group, handle, &response, qkey, budget, deadline)
                .await
        {
            tracing::debug!(name = %qkey, "DNSSEC: bogus verdict corrected: the zone is unsigned");
            verdict = Verdict::Insecure;
        }
        let mut message = response.into_message();
        // A chain from a signed zone into an unsigned one the library misjudges (as above).
        if verdict == Verdict::Bogus
            && follows_cname(q)
            && starts_with_cname(&message, name)
            && let Some(found) = self
                .validate_links(group, handle, name, q, budget, deadline)
                .await
        {
            tracing::debug!(name = %qkey, verdict = ?found.0, "DNSSEC: validated link by link");
            (verdict, message) = found;
        }
        // REQ: DNS-011 (T9.16) — a secure denial's NSEC ranges, for later questions.
        if self.aggressive && verdict == Verdict::Secure {
            let mut all = self.nsec.lock();
            if all.len() > 64 {
                all.clear(); // groups of past configurations
            }
            all.entry(Arc::as_ptr(group) as usize)
                .or_default()
                .learn(&message, std::time::Instant::now());
        }
        finish(message, verdict, q, name, client, (upstream_id, attempts))
    }

    /// REQ: DNS-011, UPS-006, OBS-019, NFR-004 (ADR-201) — `first`, a bogus verdict, validated
    /// once more through another member of the group: when the member that answered its question
    /// is known, another member's breaker is closed, the deadline leaves [`MIN_RETRY`], the
    /// question wasn't bogus within the last minute through the members but this one, and one of
    /// [`MAX_RETRIES`] slots is free. Every lookup of the retry leaves out the member that answered
    /// `first`'s question ([`Self::retry_handle`]), within the same deadline. Its answer replaces
    /// `first` only when it is secure or insecure (an indeterminate one, with or without
    /// an answer, is nothing to serve); otherwise `first` stands. A retry that is bogus too is
    /// remembered per member left out: that question isn't asked again without that member for a
    /// minute (a proof or link walk of the retry that found its slots busy counts as bogus too, and
    /// is remembered the same way: fail-conservative). So validation isn't weakened, a question
    /// costs at most one validation more, and a name at most one more per member left out a minute.
    async fn ask_again(&self, ask: &Ask<'_>, first: Validated) -> Validated {
        let bad = first.upstream_id;
        if bad == 0 || !ask.group.another_closed(bad) || left(ask.deadline) < MIN_RETRY {
            return first;
        }
        let key = format!(
            "{} {} {} without {bad}",
            Arc::as_ptr(ask.group) as usize,
            ask.q.qtype,
            ask.qkey
        );
        let Some(_slot) = self.retries.enter(&key) else {
            return first;
        };
        let handle = self.retry_handle(ask.group, ask.budget, bad);
        let (again, _) = self.validate(ask, &handle).await;
        match again {
            Ok(mut v) if matches!(v.verdict, Verdict::Secure | Verdict::Insecure) => {
                tracing::debug!(name = %ask.qkey, qtype = ask.q.qtype, from = bad, by = v.upstream_id, verdict = ?v.verdict, "DNSSEC: bogus answer asked again at another member: served");
                self.stats.retry_served.fetch_add(1, Ordering::Relaxed);
                v.retried_from = bad;
                v
            }
            Ok(v) if v.verdict == Verdict::Bogus => {
                tracing::debug!(name = %ask.qkey, qtype = ask.q.qtype, from = bad, by = v.upstream_id, "DNSSEC: bogus answer asked again at another member: bogus there too");
                self.stats.retry_bogus.fetch_add(1, Ordering::Relaxed);
                self.retries.failed(&key);
                first
            }
            other => {
                tracing::debug!(name = %ask.qkey, qtype = ask.q.qtype, from = bad, verdict = ?other.as_ref().ok().map(|v| v.verdict), "DNSSEC: bogus answer asked again at another member: nothing to serve");
                self.stats.retry_failed.fetch_add(1, Ordering::Relaxed);
                first
            }
        }
    }
}

/// REQ: DNS-011 — what one question's validation works with: the group, the question (and its
/// name, fully qualified, and as a zone key), the query budget, the validation's deadline, and
/// whether the client set DO and AD.
#[derive(Clone, Copy)]
struct Ask<'a> {
    group: &'a Arc<Group>,
    name: &'a Name,
    /// `name` lowercase, without the trailing dot ([`zone_key`]), made once per question.
    qkey: &'a str,
    q: &'a Question,
    budget: Duration,
    deadline: std::time::Instant,
    client: (bool, bool),
}

/// The validated answer to cache and serve, with its verdict. `client`: whether it set DO and
/// AD; `by`: the upstream that answered, and after how many attempts.
fn finish(
    mut message: Message,
    verdict: Verdict,
    q: &Question,
    name: &Name,
    client: (bool, bool),
    by: (u16, u8),
) -> Result<Validated, ResolveError> {
    let (client_do, client_ad) = client;
    // Before DNSSEC records are stripped: why a bogus answer failed.
    let ede = if verdict == Verdict::Bogus {
        message
            .to_vec()
            .map_or(wayline_proto::ede::DNSSEC_BOGUS, |b| {
                bogus_reason(&b, unix_now_u32())
            })
    } else {
        0
    };
    tidy(&mut message, q.qtype, client_do, name);
    message.metadata.authentic_data = verdict == Verdict::Secure && (client_do || client_ad);
    message.metadata.checking_disabled = false;
    let bytes = message.to_vec().map_err(|_| ResolveError::Empty)?;
    Ok(Validated {
        bytes,
        verdict,
        ede,
        upstream_id: by.0,
        attempts: by.1,
        retried_from: 0,
    })
}

pub(crate) fn unix_now_u32() -> u32 {
    let s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // RRSIG times are 32-bit serial numbers (RFC 4034 §3.1.5): the low 32 bits.
    #[allow(clippy::cast_possible_truncation)]
    let t = s as u32;
    t
}

/// REQ: DNS-013 (T9.8) — RFC 8914's code for why a bogus response failed, from its RRSIGs:
/// none for the records that answer (10), all expired (7), all not yet valid (8), else 6.
/// Times compare as serial numbers (RFC 1982), so they work across the 2106 wrap.
pub fn bogus_reason(msg: &[u8], now: u32) -> u16 {
    use wayline_proto::{Section, ede, records, rtype};
    let Ok(it) = records(msg) else {
        return ede::DNSSEC_BOGUS;
    };
    let all: Vec<_> = it.flatten().collect();
    let has_answer = all.iter().any(|r| r.section == Section::Answer);
    let section = if has_answer {
        Section::Answer
    } else {
        Section::Authority
    };
    let sigs: Vec<(u32, u32)> = all
        .iter()
        .filter(|r| r.section == section && r.rtype == rtype::RRSIG && r.rdlen >= 16)
        .map(|r| {
            let d = r.rdata(msg);
            let expiration = u32::from_be_bytes([d[8], d[9], d[10], d[11]]);
            let inception = u32::from_be_bytes([d[12], d[13], d[14], d[15]]);
            (expiration, inception)
        })
        .collect();
    // `a` is before `b` in serial-number order.
    let before = |a: u32, b: u32| a != b && b.wrapping_sub(a) < 0x8000_0000;
    if sigs.is_empty() {
        ede::RRSIGS_MISSING
    } else if sigs.iter().all(|&(exp, _)| before(exp, now)) {
        ede::SIGNATURE_EXPIRED
    } else if sigs.iter().all(|&(_, inc)| before(now, inc)) {
        ede::SIGNATURE_NOT_YET_VALID
    } else {
        ede::DNSSEC_BOGUS
    }
}

/// The most CNAMEs followed when an answer is validated link by link.
const MAX_LINKS: usize = 8;
/// How many zone levels the unsigned-zone check looks at below the top-level domain.
const MAX_ZONE_LEVELS: usize = 6;
/// How long a proof that a zone is unsigned is trusted at most (less when the TTLs of the
/// records that proved it are shorter).
const INSECURE_FOR: Duration = Duration::from_mins(15);
/// Zones remembered as unsigned (the map is cleared beyond this).
const MAX_INSECURE_ZONES: usize = 4096;

/// The whole validation (lookup and proof) may take this many query budgets.
const VALIDATION_BUDGETS: u32 = 2;
/// The share of that the lookup itself may use (3/4): a lookup that loops (hickory repeating
/// NS and DS queries) is cut off in time for the proof to rescue it.
const LOOKUP_SHARE: (u32, u32) = (3 * VALIDATION_BUDGETS, 4);
/// Unsigned-zone proofs running at once; a burst of names that can't be validated must not
/// take every in-flight permit (`spec/02` §8.4). A proof that finds no slot is "not proven".
const MAX_PROOFS: usize = 8;
/// REQ: DNS-011, NFR-004 (ADR-203) — the unsigned-zone proof slots a denial's proof
/// leaves free once it has its own: half of them, for the proofs that rescue an answer. So it
/// starts only while more than half are free.
pub(crate) const DENIAL_PROOF_LEAVES: usize = MAX_PROOFS / 2;
/// Test support (`tests/`): the keys a validation's plan claims for `answer`, an answer to `qname`
/// `qtype`, in order (ADR-230), with every slot of the unsigned-zone proof free.
#[doc(hidden)]
pub fn prefetch_keys_for_tests(answer: &[u8], qname: &str, qtype: u16) -> Vec<(NameBuf, u16)> {
    prefetch_keys_gated_for_tests(answer, qname, qtype, MAX_PROOFS)
}

/// [`prefetch_keys_for_tests`] with `free` slots of the unsigned-zone proof free.
#[doc(hidden)]
pub fn prefetch_keys_gated_for_tests(
    answer: &[u8],
    qname: &str,
    qtype: u16,
    free: usize,
) -> Vec<(NameBuf, u16)> {
    let Ok(name) = NameBuf::from_presentation(qname) else {
        return Vec::new();
    };
    crate::dnssec_prefetch::plan_keys(answer, &(name, qtype), free)
        .into_iter()
        .map(|c| (*c.key.name(), c.key.qtype()))
        .collect()
}

/// REQ: DNS-011, NFR-004 (ADR-188) — link-by-link validations running at once, on slots of their
/// own: the unsigned-zone proofs their links need take one of `MAX_PROOFS`. One that finds no slot
/// is "not proven".
const MAX_LINK_WALKS: usize = 4;
/// How long a name whose zone couldn't be proven unsigned isn't walked again.
const UNPROVEN_FOR: Duration = Duration::from_mins(1);
/// Names remembered as unproven (the map is cleared beyond this).
const MAX_UNPROVEN: usize = 4096;
/// REQ: DNS-011, NFR-004 (ADR-201) — bogus answers validated again at once; one that finds no slot
/// isn't asked again (it stays bogus, and nothing is remembered). A question that was bogus
/// without a member too isn't asked again without that member for `UNPROVEN_FOR`.
const MAX_RETRIES: usize = 8;
/// REQ: DNS-011 (ADR-201) — the least time the validation's deadline must leave for a retry: the
/// least time for a try of ADR-197.
pub(crate) const MIN_RETRY: Duration = Duration::from_millis(100);
/// REQ: DNS-011, NFR-001 (ADR-201, ADR-196) — a retry handle's validation cache holds this share of
/// a group's: 1,024 record-set proofs, about 1.6 MiB at most per member a retry leaves out.
const RETRY_CACHE_SHARE: usize = 8;

/// Limits for the unsigned-zone proof: how many run at once, and which names recently failed
/// to be proven (the failure cost is per name: names that can't be proven aren't cached as
/// zones). Both only ever make the answer more conservative (bogus stays bogus). Link-by-link
/// validation has a gate of its own (ADR-188).
#[derive(Debug)]
struct ProofGate {
    slots: tokio::sync::Semaphore,
    unproven: Mutex<HashMap<String, std::time::Instant>>,
}

impl Default for ProofGate {
    fn default() -> Self {
        Self::with_slots(MAX_PROOFS)
    }
}

/// Why [`ProofGate::try_enter`] gave no slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Skipped {
    /// The name failed within the last minute.
    Failed,
    /// Every slot is busy.
    Busy,
}

impl ProofGate {
    /// A gate with `slots` slots.
    fn with_slots(slots: usize) -> Self {
        Self {
            slots: tokio::sync::Semaphore::new(slots),
            unproven: Mutex::new(HashMap::new()),
        }
    }

    /// A slot to run a proof for `name`, or `None` when it failed within the last minute or
    /// every slot is busy.
    fn enter(&self, name: &str) -> Option<tokio::sync::SemaphorePermit<'_>> {
        self.try_enter(name, 0).ok()
    }

    /// [`Self::enter`], saying why there is no slot. `leave`: the slots that must still be free
    /// once this one is taken; when fewer would be, there is no slot ([`Skipped::Busy`]). Checked
    /// before taking one, so it never holds one of the last `leave` even for an instant, and again
    /// after, so that proofs entering at once never leave fewer.
    fn try_enter(
        &self,
        name: &str,
        leave: usize,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, Skipped> {
        let now = std::time::Instant::now();
        if self
            .unproven
            .lock()
            .get(name)
            .is_some_and(|until| *until > now)
        {
            return Err(Skipped::Failed);
        }
        if self.slots.available_permits() <= leave {
            return Err(Skipped::Busy);
        }
        let slot = self.slots.try_acquire().map_err(|_| Skipped::Busy)?;
        if self.slots.available_permits() < leave {
            return Err(Skipped::Busy);
        }
        Ok(slot)
    }

    /// `name` couldn't be proven unsigned.
    fn failed(&self, name: &str) {
        let now = std::time::Instant::now();
        let mut m = self.unproven.lock();
        if m.len() >= MAX_UNPROVEN {
            // REQ: NFR-001 (ADR-203) — the failures whose minute is over make room
            // first; the memory is cleared only when every one still holds.
            m.retain(|_, until| *until > now);
            if m.len() >= MAX_UNPROVEN {
                m.clear();
            }
        }
        m.insert(name.to_owned(), now + UNPROVEN_FOR);
    }

    /// Takes every free slot but `leave`, until the permits are dropped (tests).
    fn hold(&self, leave: usize) -> Vec<tokio::sync::SemaphorePermit<'_>> {
        let n = self.slots.available_permits().saturating_sub(leave);
        (0..n)
            .filter_map(|_| self.slots.try_acquire().ok())
            .collect()
    }

    /// The memory of failures as it will be `by` from now (tests): what would have expired by
    /// then is gone.
    fn age(&self, by: Duration) {
        self.unproven
            .lock()
            .retain(|_, until| match until.checked_sub(by) {
                Some(earlier) => {
                    *until = earlier;
                    true
                }
                None => false,
            });
    }
}

/// REQ: NFR-004 (ADR-201) — `key` in a proof gate's memory of failures, for the lookups of
/// `handle`: as it is for a group's own handle, and apart for a retry's, whose lookups leave out
/// the member that gave the bogus answer (what failed through that member says nothing of them).
fn gate_key<'a>(handle: &DnssecDnsHandle<GroupHandle>, key: &'a str) -> Cow<'a, str> {
    match handle.inner().without {
        None => Cow::Borrowed(key),
        Some(id) => Cow::Owned(format!("{key} without {id}")),
    }
}

/// REQ: DNS-011, NFR-004 (ADR-203) — a zone a denial's proof is walking, for an
/// upstream group (its address): while it is, another denial in that zone doesn't walk it too. It
/// leaves the set when dropped: the walk ended, or the validation was dropped with it.
struct Walking<'a> {
    set: &'a Mutex<HashSet<(usize, String)>>,
    zone: (usize, String),
}

impl<'a> Walking<'a> {
    /// `zone` is walked for `group` from now on; `None` when it already is.
    fn start(set: &'a Mutex<HashSet<(usize, String)>>, group: usize, zone: &str) -> Option<Self> {
        let zone = (group, zone.to_owned());
        if !set.lock().insert(zone.clone()) {
            return None;
        }
        Some(Self { set, zone })
    }
}

impl Drop for Walking<'_> {
    fn drop(&mut self) {
        self.set.lock().remove(&self.zone);
    }
}

/// REQ: DNS-011 (ADR-098, ADR-188) — what an unsigned-zone proof came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unsigned {
    /// The zone is proven unsigned.
    Proven,
    /// It isn't: the proof failed, ran out of time, or failed within the last minute.
    NotProven,
    /// It wasn't tried: every slot was busy (nothing is remembered).
    Busy,
}

impl Unsigned {
    fn is_proven(self) -> bool {
        self == Self::Proven
    }
}

/// REQ: DNS-011, NFR-004 (ADR-188) — why link-by-link validation gave no verdict; either way the
/// answer stays bogus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoVerdict {
    /// A link doesn't hold, or couldn't be checked in time: the question isn't validated link by
    /// link again for a minute.
    Fails,
    /// A proof a link needed found every slot busy: the next question tries again.
    Busy,
}

/// What is left of `deadline`.
pub(crate) fn left(deadline: std::time::Instant) -> Duration {
    deadline.saturating_duration_since(std::time::Instant::now())
}

/// `name` lowercase, without the root's dot (the dot a fully qualified name ends with); an
/// escaped dot at the end of its last label stays.
fn zone_key(name: &Name) -> String {
    let mut key = name.to_ascii();
    if name.is_fqdn() || name.is_root() {
        key.pop();
    }
    key.to_ascii_lowercase()
}

/// The ancestors of `name` (a zone key, [`zone_key`]) with at least two labels, every label
/// counted (a leading `*` too), shortest first, as zone keys: at most `MAX_ZONE_LEVELS` of them
/// (the proof walks no more, so no zone in the memory has more labels), ending with `name` when
/// it has no more labels than that.
///
/// REQ: DNS-011 (ADR-184) — made from the name's labels, not by splitting its text: a dot inside
/// a label (escaped in the key) is no zone cut. Nothing for a key that isn't a name: one that
/// doesn't parse, or ends with a backslash that escapes nothing ([`zone_key`] never writes one;
/// the parser would drop it).
fn zone_candidates(name: &str) -> Vec<String> {
    let dangling = name.bytes().rev().take_while(|&b| b == b'\\').count();
    if !dangling.is_multiple_of(2) {
        return Vec::new();
    }
    let Ok(name) = Name::from_ascii(name) else {
        return Vec::new();
    };
    let labels = name.iter().count();
    (2..=labels)
        .take(MAX_ZONE_LEVELS)
        .map(|n| zone_key(&name.trim_to(n)))
        .collect()
}

/// REQ: DNS-011 — `name` as a [`NameBuf`], from its wire form label by label (not through
/// presentation text, whose escapes differ between the two), lowercased as every `NameBuf` is;
/// `None` when it can't be one.
fn name_buf_of(name: &Name) -> Option<NameBuf> {
    let wire = name.to_bytes().ok()?;
    let mut out = NameBuf::default();
    read_name_uncompressed(&wire, 0, &mut out).ok()?;
    Some(out)
}

/// REQ: DNS-011 (ADR-203) — where to start proving a denial's zone unsigned: the owner of the
/// closest SOA in its authority section that the question's name is at or below, with at least
/// two labels (the proof's walk starts there, and an unsigned top-level domain is never proven,
/// ADR-098). An SOA of another zone is no hint. Only a hint: the proof walks the hinted name's
/// ancestors from the top and trusts only a validated DS denial. `m` must be a denial: NOERROR or
/// NXDOMAIN with no answer records (a SERVFAIL or REFUSED a group passes on as the last answer it
/// has is none); otherwise there is no hint.
fn denial_zone_hint(m: &Message, name: &Name) -> Option<String> {
    let denial = m.answers.is_empty()
        && matches!(
            m.metadata.response_code,
            ResponseCode::NoError | ResponseCode::NXDomain
        );
    if !denial {
        return None;
    }
    m.authorities
        .iter()
        .filter(|r| r.record_type() == RecordType::SOA && r.name.zone_of(name))
        .max_by_key(|r| r.name.num_labels())
        .filter(|r| r.name.num_labels() >= 2)
        .map(|r| zone_key(&r.name))
}

/// A verdict without bytes: the caller fetches the answer unvalidated.
fn insecure_unfetched() -> Validated {
    Validated {
        bytes: Vec::new(),
        verdict: Verdict::Insecure,
        ede: 0,
        upstream_id: 0,
        attempts: 0,
        retried_from: 0,
    }
}

impl Validator {
    /// REQ: DNS-011 (T9.16) — a denial the cached NSEC ranges already prove (RFC 8198).
    fn nsec_answer(
        &self,
        group_key: usize,
        name: &Name,
        q: &Question,
        client_do: bool,
        client_ad: bool,
    ) -> Option<Validated> {
        if !self.aggressive || q.qclass != 1 {
            return None;
        }
        let synth = self.nsec.lock().get(&group_key).and_then(|r| {
            r.synthesize(name, RecordType::from(q.qtype), std::time::Instant::now())
        })?;
        let bytes = synthesized(name, q.qtype, synth, client_do, client_ad)?;
        self.stats.synthesized.fetch_add(1, Ordering::Relaxed);
        Some(Validated {
            bytes,
            verdict: Verdict::Secure,
            ede: 0,
            upstream_id: 0,
            attempts: 0,
            retried_from: 0,
        })
    }

    /// REQ: DNS-011 (T10.9, ADR-098) — hickory judges some answers in unsigned zones bogus
    /// (CNAME chains such as www.netflix.com): whether every owner in the answer, and the
    /// question, is in a zone proven unsigned.
    async fn all_unsigned(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        response: &Message,
        qkey: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> bool {
        self.owners_unsigned(group, handle, response, qkey, budget, deadline)
            .await
            .is_proven()
    }

    /// [`Self::all_unsigned`], and when not, what the first owner not proven came to (ADR-188).
    async fn owners_unsigned(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        response: &Message,
        qkey: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Unsigned {
        let mut owners: Vec<String> = response
            .answers
            .iter()
            .filter(|r| r.record_type() != RecordType::RRSIG)
            .map(|r| zone_key(&r.name))
            .collect();
        owners.push(qkey.to_owned());
        owners.sort();
        owners.dedup();
        for o in &owners {
            match self
                .unsigned_proof(group, handle, o, budget, deadline)
                .await
            {
                Unsigned::Proven => {}
                other => return other,
            }
        }
        Unsigned::Proven
    }

    /// REQ: DNS-011 (RFC 4035 §5.4, RFC 5155 §8) — the validation library proves a denial for
    /// the name that was asked, but after a CNAME the answer's NSEC or NSEC3 records are about
    /// the last name of the chain (a missing type or name there, or a wildcard's expansion), so
    /// it calls a signed answer bogus. This validates such an answer one link at a time, each
    /// as a question of its own: the CNAME at a name, then the question at its target, until
    /// the target answers it. The verdict is the weakest of them, and the answer is made of
    /// their validated records only: nothing of the answer that failed is used, it is just the
    /// reason to look. `None`: not every link holds, or one couldn't be checked in time (the
    /// answer stays bogus).
    ///
    /// NFR-004 — bounded like the unsigned-zone proof: by `deadline`, by a handful at once (on
    /// slots of their own, ADR-188), and by a minute's memory of questions that failed; and by
    /// [`MAX_LINKS`].
    async fn validate_links(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &Name,
        q: &Question,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Option<(Verdict, Message)> {
        // One entry per question, its type and name, in this gate's own memory of failures (a
        // retry's apart, ADR-201).
        let question = format!("{} {}", q.qtype, zone_key(name));
        let key = gate_key(handle, &question);
        // No slot, or it failed within the last minute: not proven.
        let _slot = self.links.enter(&key)?;
        match self
            .follow_links(group, handle, name, q, budget, deadline)
            .await
        {
            Ok(found) => Some(found),
            // REQ: NFR-004 (ADR-188) — a proof skipped only for want of a slot: not remembered.
            Err(NoVerdict::Busy) => None,
            Err(NoVerdict::Fails) => {
                self.links.failed(&key);
                None
            }
        }
    }

    /// [`Self::validate_links`], without its limits on how often and how many.
    async fn follow_links(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &Name,
        q: &Question,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Result<(Verdict, Message), NoVerdict> {
        let qtype = RecordType::from(q.qtype);
        let mut worst = Verdict::Secure;
        let mut chain: Vec<Record> = Vec::new();
        // The proofs of wildcard-expanded links.
        let mut proofs: Vec<Record> = Vec::new();
        let mut seen = vec![name.clone()];
        let mut at = name.clone();
        for _ in 0..MAX_LINKS {
            // REQ: DNS-011 (ADR-188) — a link without an answer in time (a timeout, an upstream
            // failure) proves nothing: the answer stays bogus.
            let Some(Ok(link)) = ask(handle, &at, RecordType::CNAME, deadline).await else {
                return Err(NoVerdict::Fails);
            };
            let Some(target) = link.answers.iter().find_map(|r| match &r.data {
                RData::CNAME(c) if r.name == at => Some(c.0.clone()),
                _ => None,
            }) else {
                return Err(NoVerdict::Fails);
            };
            let v = self
                .link_verdict(group, handle, &link, &at, budget, deadline)
                .await?;
            worst = worst.weakest(v);
            let link = link.into_message();
            chain.extend(link.answers.into_iter().filter(|r| {
                r.name == at
                    && (r.record_type() == RecordType::CNAME || rrsig_covers(r, RecordType::CNAME))
            }));
            proofs.extend(link.authorities.into_iter().filter(is_denial));
            if seen.contains(&target) {
                return Err(NoVerdict::Fails);
            }
            seen.push(target.clone());
            at = target;
            let end = match ask(handle, &at, qtype, deadline).await {
                // Another link: what follows it is judged by the questions of its own, not by
                // this answer (which may end at a CNAME without a proof of what's missing).
                Some(Ok(end)) if starts_with_cname(&end, &at) => continue,
                Some(Ok(end)) => end,
                Some(Err(e)) if denied_through_cname(&e, &at, q) => continue,
                Some(Err(e)) => {
                    tracing::debug!(name = %zone_key(&at), "DNSSEC: link by link: {e}");
                    return Err(NoVerdict::Fails);
                }
                // REQ: DNS-011 (ADR-188) — no answer in time: as above.
                None => return Err(NoVerdict::Fails),
            };
            // REQ: DNS-011 (ADR-195) — the last answer holds the asked type at its name, or is a
            // denial of it there; one that is neither proves nothing.
            if !reaches(&end, &at, qtype) {
                return Err(NoVerdict::Fails);
            }
            let v = self
                .link_verdict(group, handle, &end, &at, budget, deadline)
                .await?;
            let mut m = end.into_message();
            m.queries = vec![Query::query(name.clone(), qtype)];
            // REQ: DNS-011 (ADR-188) — of the last answer, the records of the name it answers and
            // their signatures: the chain's, nothing of other names.
            m.answers.retain(|r| r.name == at);
            chain.append(&mut m.answers);
            m.answers = chain;
            for r in proofs {
                if !m.authorities.contains(&r) {
                    m.authorities.push(r);
                }
            }
            return Ok((worst.weakest(v), m));
        }
        Err(NoVerdict::Fails)
    }

    /// What one link's answer is worth: secure, or insecure (also when its zone is proven
    /// unsigned); for anything else, why not.
    async fn link_verdict(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        answer: &Message,
        owner: &Name,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Result<Verdict, NoVerdict> {
        match verdict(answer) {
            v @ (Verdict::Secure | Verdict::Insecure) => Ok(v),
            Verdict::Bogus => match self
                .owners_unsigned(group, handle, answer, &zone_key(owner), budget, deadline)
                .await
            {
                Unsigned::Proven => Ok(Verdict::Insecure),
                Unsigned::NotProven => Err(NoVerdict::Fails),
                Unsigned::Busy => Err(NoVerdict::Busy),
            },
            Verdict::Indeterminate => Err(NoVerdict::Fails),
        }
    }

    /// REQ: DNS-011 (T10.9, ADR-184) — `name` is in a zone already proven unsigned through the
    /// upstream group at address `group`.
    fn known_insecure(&self, group: usize, name: &str) -> bool {
        self.known_insecure_at(group, name, std::time::Instant::now())
    }

    /// [`Self::known_insecure`] at `now`.
    fn known_insecure_at(&self, group: usize, name: &str, now: std::time::Instant) -> bool {
        // REQ: NFR-001 — the candidates are made before the memory is locked.
        let candidates = zone_candidates(name);
        let zones = self.insecure.lock();
        candidates
            .into_iter()
            .any(|z| zones.get(&(group, z)).is_some_and(|until| *until > now))
    }

    /// REQ: DNS-011 (T10.9, ADR-184) — `zone` was proven unsigned through the upstream group at
    /// address `group`, by records that hold for `ttl`: names under it, through that group,
    /// aren't validated again until then (`INSECURE_FOR` at most).
    fn remember_insecure(&self, group: usize, zone: String, ttl: Duration) {
        self.remember_insecure_at(group, zone, ttl, std::time::Instant::now());
    }

    /// [`Self::remember_insecure`] at `now`.
    fn remember_insecure_at(
        &self,
        group: usize,
        zone: String,
        ttl: Duration,
        now: std::time::Instant,
    ) {
        let mut zones = self.insecure.lock();
        if zones.len() >= MAX_INSECURE_ZONES {
            // REQ: NFR-001 (ADR-203) — the zones whose proof expired make room first
            // (denials fill the memory far more often than rescues did).
            zones.retain(|_, until| *until > now);
            if zones.len() >= MAX_INSECURE_ZONES {
                // REQ: NFR-001 (ADR-203) — every zone still holds: the half that
                // expires soonest goes (O(n), only then), so the zones proven to hold longest
                // stay, rescue-proven ones among them.
                let mut all: Vec<_> = zones.drain().collect();
                let half = all.len() / 2;
                all.select_nth_unstable_by_key(half, |(_, until)| *until);
                zones.extend(all.drain(half..));
            }
        }
        zones.insert((group, zone), now + ttl.min(INSECURE_FOR));
    }

    /// REQ: DNS-011 (T10.9, ADR-098, ADR-184) — whether `name` is in an unsigned zone, proven
    /// the way a resolver proves it: walking down from the top, the first zone apex whose DS
    /// the parent validly denies, with records of the parent zone that show a delegation there
    /// ([`ds_denial_verdict`]: its NSEC or NSEC3 at the name, or an NSEC3 Opt-Out span below
    /// a closest encloser that isn't a delegation), is unsigned, and so is everything below
    /// it. Whether a name is an apex (it has its own SOA) comes from an ordinary query, only
    /// to skip names that aren't: the DS denial is what's trusted. Anything that can't be
    /// proven: `false`.
    ///
    /// REQ: NFR-004 (review 03-05) — bounded by `deadline` (what is left of the validation's
    /// two query budgets, not a fresh budget per step), by a handful of concurrent proofs,
    /// and by a minute's memory of names that couldn't be proven.
    async fn proven_insecure(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> bool {
        self.unsigned_proof(group, handle, name, budget, deadline)
            .await
            .is_proven()
    }

    /// [`Self::proven_insecure`], saying why not (ADR-188): a proof skipped because every slot
    /// was busy is [`Unsigned::Busy`], apart from one that failed, so that link-by-link
    /// validation doesn't remember it as a failure.
    async fn unsigned_proof(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Unsigned {
        if self.known_insecure(Arc::as_ptr(group) as usize, name) {
            return Unsigned::Proven;
        }
        // REQ: NFR-004 (ADR-201) — a retry's failures are remembered apart.
        let key = gate_key(handle, name);
        self.gated_walk(group, handle, name, (&key, 0), budget, deadline)
            .await
    }

    /// REQ: DNS-011, NFR-004 (ADR-203) — the proof a denial the validation library
    /// judged insecure starts for the zone `hint` names ([`denial_zone_hint`]). It shares the
    /// unsigned-zone proofs' slots and memory with the proofs that rescue an answer, and is kept
    /// from crowding them out:
    /// - it starts only while more than half of the slots are free ([`DENIAL_PROOF_LEAVES`]);
    /// - a zone already being walked for another denial isn't walked again meanwhile, and the
    ///   denial that skips remembers nothing ([`Walking`]);
    /// - a walk that fails, by running out of time say, is remembered for a minute apart from the
    ///   rescues' failures, so it doesn't keep a rescue of the zone's apex from running.
    ///
    /// Its outcome never changes the denial's verdict.
    async fn denial_proof(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        hint: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Unsigned {
        let group_key = Arc::as_ptr(group) as usize;
        let Some(_walking) = Walking::start(&self.walking, group_key, hint) else {
            tracing::debug!(zone = %hint, "DNSSEC: insecure denial: its zone is being proven already");
            return Unsigned::Busy;
        };
        if self.known_insecure(group_key, hint) {
            return Unsigned::Proven;
        }
        let key = format!("{} after a denial", gate_key(handle, hint));
        self.gated_walk(
            group,
            handle,
            hint,
            (&key, DENIAL_PROOF_LEAVES),
            budget,
            deadline,
        )
        .await
    }

    /// [`Self::walk_zones`] for `name`, on a slot of the unsigned-zone proofs: `gate` is the key
    /// its failure is remembered under for a minute, and the slots that must still be free once it
    /// has its own ([`ProofGate::try_enter`]).
    async fn gated_walk(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &str,
        gate: (&str, usize),
        budget: Duration,
        deadline: std::time::Instant,
    ) -> Unsigned {
        let (key, leave) = gate;
        let _slot = match self.proofs.try_enter(key, leave) {
            Ok(slot) => slot,
            Err(skipped) => {
                tracing::debug!(%name, ?skipped, "DNSSEC: unsigned-zone proof skipped: recently failed, or too many running");
                return match skipped {
                    Skipped::Failed => Unsigned::NotProven,
                    Skipped::Busy => Unsigned::Busy,
                };
            }
        };
        let proven = tokio::time::timeout(
            left(deadline),
            self.walk_zones(group, handle, name, budget, deadline),
        )
        .await
        .unwrap_or(false);
        if !proven {
            self.proofs.failed(key);
            return Unsigned::NotProven;
        }
        Unsigned::Proven
    }

    /// The proof itself: the zone candidates from the top, each step limited to what the
    /// deadline leaves.
    async fn walk_zones(
        &self,
        group: &Arc<Group>,
        handle: &DnssecDnsHandle<GroupHandle>,
        name: &str,
        budget: Duration,
        deadline: std::time::Instant,
    ) -> bool {
        // REQ: UPS-006 (ADR-201) — the SOA questions leave out the member `handle` leaves out.
        let plain = GroupHandle {
            group: Arc::clone(group),
            budget,
            without: handle.inner().without,
            stats: Arc::clone(&handle.inner().stats),
            // REQ: DNS-011 (ADR-217) — the validating handle's question cache.
            cache: Arc::clone(&handle.inner().cache),
        };
        for zone in zone_candidates(name).into_iter().take(MAX_ZONE_LEVELS) {
            let Ok(apex) = Name::from_ascii(format!("{zone}.")) else {
                return false;
            };
            let step = budget.min(left(deadline));
            if step.is_zero() {
                return false;
            }
            if !is_apex(&plain, &apex, step).await {
                tracing::debug!(%zone, "DNSSEC: unsigned-zone proof: not an apex");
                continue;
            }
            let ds = ds_signed(handle, &apex, budget.min(left(deadline))).await;
            tracing::debug!(%zone, ?ds, "DNSSEC: unsigned-zone proof: DS");
            match ds {
                Some((true, _)) => {}
                Some((false, ttl)) => {
                    let ttl = ds_kept_for(handle, &apex, ttl);
                    self.remember_insecure(Arc::as_ptr(group) as usize, zone, ttl);
                    return true;
                }
                None => return false,
            }
        }
        false
    }
}

fn request(name: &Name, rtype: RecordType) -> DnsRequest {
    let mut opts = DnsRequestOptions::default();
    opts.use_edns = true;
    DnsRequest::from_query(Query::query(name.clone(), rtype), opts)
}

/// The validating handle's answer to a question of its own, within `deadline`: the answer, or
/// what the validator found wrong with it. `None`: no answer in time (a timeout, or the upstream
/// failed), which proves nothing.
async fn ask(
    handle: &DnssecDnsHandle<GroupHandle>,
    name: &Name,
    rtype: RecordType,
    deadline: std::time::Instant,
) -> Option<Result<DnsResponse, NetError>> {
    // REQ: DNS-011 (ADR-217) — a link's question is the validation's own: its answer becomes part of
    // the served answer, so it is never answered from the question cache.
    if let Some(n) = name_buf_of(name) {
        let _ = TALLY.try_with(|t| {
            if let Ok(mut t) = t.try_borrow_mut() {
                t.own.push((n, u16::from(rtype)));
            }
        });
    }
    let mut s = handle.send(request(name, rtype));
    match tokio::time::timeout(left(deadline), s.next()).await {
        Ok(Some(Err(e))) if is_transport(&e) => None,
        Ok(Some(r)) => Some(or_wildcard(r, name, rtype)),
        Ok(None) | Err(_) => None,
    }
}

/// REQ: DNS-011 — the validator refused the denial in an answer for `name` that starts with a
/// CNAME at `name`: a reason to validate it link by link.
fn denied_through_cname(e: &NetError, name: &Name, q: &Question) -> bool {
    let NetError::Dns(hickory_net::DnsError::Nsec { response, .. }) = e else {
        return false;
    };
    follows_cname(q) && starts_with_cname(response, name)
}

/// Whether a CNAME is followed for this question (not for CNAME itself, DS, RRSIG or ANY; nor
/// for NSEC: a CNAME's owner has an NSEC of its own, RFC 4035 §2.3, §2.5).
fn follows_cname(q: &Question) -> bool {
    use RecordType::{ANY, CNAME, DS, RRSIG};
    q.qclass == 1
        && !matches!(
            RecordType::from(q.qtype),
            ANY | CNAME | DS | RecordType::NSEC | RRSIG
        )
}

/// `name` has a CNAME in the answer.
fn starts_with_cname(m: &Message, name: &Name) -> bool {
    m.answers
        .iter()
        .any(|r| r.record_type() == RecordType::CNAME && r.name == *name)
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, ADR-188) — what the validator returned, with every wildcard
/// answer in a zone signed with NSEC checked against the rule itself ([`wildcard_proven`]) before
/// it is served: one the rule proves is accepted, also when its NSEC proof was refused, and one it
/// doesn't prove is bogus (its records' proofs say so, so it is handled as any bogus answer). An
/// answer that wasn't refused and starts with a wildcard CNAME at `name` may instead meet the rule
/// with the CNAME's record set ([`wildcard_cname_proven`]). An answer with a record of another name
/// made from a wildcard is bogus in the same way, whatever the zone's denial records (ADR-195):
/// handled as any bogus answer, it is validated link by link, each name for its own question. So
/// is one whose record set at `name` made from a wildcard, in a zone signed with NSEC3, comes
/// without the cover of its own next closer name ([`nsec3_wildcard_covered`]).
fn or_wildcard(
    r: Result<DnsResponse, NetError>,
    name: &Name,
    rtype: RecordType,
) -> Result<DnsResponse, NetError> {
    match r {
        Err(NetError::Dns(hickory_net::DnsError::Nsec { response, .. }))
            if wildcard_proven(&response, name, rtype) =>
        {
            tracing::debug!(name = %zone_key(name), "DNSSEC: wildcard expansion proven");
            Ok(*response)
        }
        Ok(mut response)
            if nsec_wildcard_answer(&response)
                && !wildcard_proven(&response, name, rtype)
                && !wildcard_cname_proven(&response, name, rtype) =>
        {
            tracing::debug!(name = %zone_key(name), "DNSSEC: wildcard expansion without its proof");
            for record in &mut response.answers {
                record.proof = Proof::Bogus;
            }
            Ok(response)
        }
        // REQ: DNS-011 (ADR-188, ADR-195) — in a zone signed with NSEC3 too.
        Ok(mut response) if another_name_from_a_wildcard(&response, name) => {
            tracing::debug!(name = %zone_key(name), "DNSSEC: another name made from a wildcard: validated for its own name");
            for record in &mut response.answers {
                record.proof = Proof::Bogus;
            }
            Ok(response)
        }
        // REQ: DNS-011 (RFC 5155 §8.8; ADR-195) — a record set at the name made from a wildcard, in a
        // zone signed with NSEC3, comes with the cover of its own next closer name.
        Ok(mut response) if !nsec3_wildcard_covered(&response, name) => {
            tracing::debug!(name = %zone_key(name), "DNSSEC: a wildcard's record set without the cover of its next closer name");
            for record in &mut response.answers {
                record.proof = Proof::Bogus;
            }
            Ok(response)
        }
        r => r,
    }
}

/// REQ: DNS-011 (RFC 5155 §7.2.6, §8.8; ADR-195) — every record set at `name` made from a wildcard
/// (a signature of it, [`expansion_signer`]) whose signer has a verified NSEC3 record in the
/// authority section ([`has_nsec3_of`]) comes with a verified NSEC3 record of that zone whose range
/// covers the hash of the next closer name for that signature's label count (`name` cut to one
/// label more). A signer without such a record is left to the rule for zones signed with NSEC
/// ([`nsec_wildcard_answer`]), and an NSEC3 record of that zone with more than
/// [`MAX_NSEC3_ITERATIONS`] leaves the record set as it is: true for both.
fn nsec3_wildcard_covered(m: &Message, name: &Name) -> bool {
    m.answers.iter().filter(|r| r.name == *name).all(|r| {
        let (RData::DNSSEC(DNSSECRData::RRSIG(s)), Some(zone)) = (&r.data, expansion_signer(r))
        else {
            return true;
        };
        if !has_nsec3_of(m, zone) {
            return true;
        }
        let next_closer = name.trim_to(usize::from(s.input().num_labels) + 1);
        let mut covered = false;
        for a in &m.authorities {
            let RData::DNSSEC(DNSSECRData::NSEC3(n)) = &a.data else {
                continue;
            };
            if a.proof != Proof::Secure || a.name.base_name() != *zone {
                continue;
            }
            if n.iterations() > MAX_NSEC3_ITERATIONS {
                return true;
            }
            let owner = a.name.iter().next().and_then(base32hex_decode);
            if let (Some(owner), Some(hash)) = (owner, nsec3_hash(n, &next_closer)) {
                covered |= hash_range_covers(&owner, n.next_hashed_owner_name(), &hash);
            }
        }
        covered
    })
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 5155 §8.8; ADR-188, ADR-195) — `m`'s answer section has a
/// record owned by another name than `name` made from a wildcard ([`expansion_signer`]).
fn another_name_from_a_wildcard(m: &Message, name: &Name) -> bool {
    m.answers
        .iter()
        .any(|r| r.name != *name && expansion_signer(r).is_some())
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 5155 §8.8; ADR-188) — `m` answers from a wildcard (a secure
/// signature covering fewer labels than its owner has), and the wildcard rule of zones signed with
/// NSEC applies to it. Zones signed with NSEC3 are left to the library: the rule is left out only
/// when, for every zone that signed such a signature, the authority section has a verified NSEC3
/// record of that zone (owned directly below it).
fn nsec_wildcard_answer(m: &Message) -> bool {
    let mut signers = m.answers.iter().filter_map(expansion_signer).peekable();
    signers.peek().is_some() && !signers.all(|zone| has_nsec3_of(m, zone))
}

/// The signer of `r` when it is a secure signature over fewer labels than its owner has: that of a
/// record made from a wildcard (RFC 4035 §5.3.4).
fn expansion_signer(r: &Record) -> Option<&Name> {
    match &r.data {
        RData::DNSSEC(DNSSECRData::RRSIG(s))
            if r.proof == Proof::Secure && s.input().num_labels < r.name.num_labels() =>
        {
            Some(&s.input().signer_name)
        }
        _ => None,
    }
}

/// The authority section of `m` has a verified NSEC3 record of `zone`: owned directly below it.
fn has_nsec3_of(m: &Message, zone: &Name) -> bool {
    m.authorities.iter().any(|r| {
        r.proof == Proof::Secure
            && r.record_type() == RecordType::NSEC3
            && r.name.base_name() == *zone
    })
}

/// REQ: DNS-011 (RFC 4035 §5.3.4) — a wildcard's answer is authenticated by its signature and
/// an NSEC record showing that no closer name exists. The validation library also wants an NSEC
/// covering the wildcard, which can't be there when that wildcard gave the answer, so it calls
/// the answer bogus wherever the wildcard stands right above the name. This checks the rule
/// itself, over records the library validated. True only when:
/// - the answer is one record set, the question's, secure, with its signatures: at least one of
///   them verified, and a signature of it that isn't verified (a second key or algorithm during a
///   rollover, RFC 6840 §5.4) left out;
/// - every verified signature covers fewer labels than `name` has, all the same number of them, by
///   one signer, a zone `name` is in: the wildcard one label above that many;
/// - a secure NSEC signed by that zone covers the next closer name (`name`, cut to one label
///   more): it doesn't exist, nor does anything below it;
/// - and there is no NSEC3 beside it.
fn wildcard_proven(m: &Message, name: &Name, rtype: RecordType) -> bool {
    record_set_proven(m, &m.answers, name, rtype)
}

/// [`wildcard_proven`] with `answers` as the answer: records of `m`'s answer section, all of them
/// or those of one name ([`wildcard_cname_proven`]).
fn record_set_proven<'a>(
    m: &Message,
    answers: impl IntoIterator<Item = &'a Record>,
    name: &Name,
    rtype: RecordType,
) -> bool {
    if m.metadata.response_code != ResponseCode::NoError || name.is_wildcard() {
        return false;
    }
    let (mut sigs, mut answered) = (Vec::new(), false);
    for r in answers {
        if r.name != *name {
            return false;
        }
        match &r.data {
            // REQ: DNS-011 (RFC 6840 §5.4, ADR-188) — one verified signature proves the record set;
            // another one that isn't verified says nothing either way.
            RData::DNSSEC(DNSSECRData::RRSIG(s)) if s.input().type_covered == rtype => {
                if r.proof == Proof::Secure {
                    sigs.push((s.input().num_labels, &s.input().signer_name));
                }
            }
            _ if r.proof == Proof::Secure && r.record_type() == rtype => answered = true,
            _ => return false,
        }
    }
    let Some(&(labels, zone)) = sigs.first() else {
        return false;
    };
    if sigs.iter().any(|s| *s != (labels, zone))
        || !answered
        || labels >= name.num_labels()
        || zone.num_labels() > labels
        || !zone.zone_of(name)
    {
        return false;
    }
    let next_closer = name.trim_to(usize::from(labels) + 1);
    if m.authorities
        .iter()
        .any(|r| r.record_type() == RecordType::NSEC3)
    {
        return false;
    }
    m.authorities.iter().any(|r| {
        let RData::DNSSEC(DNSSECRData::NSEC(nsec)) = &r.data else {
            return false;
        };
        r.proof == Proof::Secure
            && nsec_signed_by(m, &r.name, zone)
            && nsec_covers(&r.name, nsec, zone, &next_closer)
    })
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, ADR-188) — `m` answers a question for another type than CNAME
/// with a CNAME at `name` made from a wildcard, and no record of another name in it is made from a
/// wildcard: the CNAME's record set at `name`, with its signatures, meets the rule as for a question
/// for the CNAME ([`record_set_proven`] over the answer's records owned by `name`). The rest of the
/// chain are records of names that exist, each validated by its own signature, and the chain ends
/// in a record of the question's type ([`chain_ends_in`]).
fn wildcard_cname_proven(m: &Message, name: &Name, rtype: RecordType) -> bool {
    rtype != RecordType::CNAME
        && !another_name_from_a_wildcard(m, name)
        && record_set_proven(
            m,
            m.answers.iter().filter(|r| r.name == *name),
            name,
            RecordType::CNAME,
        )
        && chain_ends_in(m, name, rtype)
}

/// REQ: DNS-011 (ADR-188) — the CNAMEs of `m`'s answer section, followed from `name`, end in a
/// record of `rtype`: not at a name without one, and not in a loop. At most one step per answer
/// record.
fn chain_ends_in(m: &Message, name: &Name, rtype: RecordType) -> bool {
    chain_end(m, name).is_some_and(|owner| {
        m.answers
            .iter()
            .any(|r| r.name == *owner && r.record_type() == rtype)
    })
}

/// REQ: DNS-011 (ADR-188, ADR-195) — the last name of the CNAME chain in `m`'s answer section,
/// followed from `name` (`name` itself when it has no CNAME there); `None` for a loop. At most one
/// step per answer record.
fn chain_end<'a>(m: &'a Message, name: &'a Name) -> Option<&'a Name> {
    let mut seen = vec![name];
    let mut owner = name;
    for _ in 0..m.answers.len() {
        let Some(target) = m.answers.iter().find_map(|r| match &r.data {
            RData::CNAME(c) if r.name == *owner => Some(&c.0),
            _ => None,
        }) else {
            break;
        };
        if seen.contains(&target) {
            return None;
        }
        seen.push(target);
        owner = target;
    }
    Some(owner)
}

/// REQ: DNS-011 (ADR-195) — the longest TTL, in seconds, of the answer records of an answer made
/// indeterminate because it doesn't reach its question: the cache keeps an answer for its shortest
/// TTL, so it is kept no longer than this.
const UNREACHED_TTL: u32 = 300;

/// REQ: DNS-011 (ADR-195) — the verdict for `m`, an answer to `q` at `name`, whose records' weakest
/// proof is `verdict`: a secure one is indeterminate when the answer doesn't reach the question
/// ([`reaches_question`]), and then each record of its answer section keeps a TTL of
/// [`UNREACHED_TTL`] at most (a shorter one, and the other sections, as they are). Any other verdict,
/// and its answer, are left as they are.
fn reached_verdict(verdict: Verdict, m: &mut Message, name: &Name, q: &Question) -> Verdict {
    if verdict == Verdict::Secure && !reaches_question(m, name, q) {
        tracing::debug!(name = %zone_key(name), "DNSSEC: the answer doesn't reach the question: indeterminate");
        for r in &mut m.answers {
            r.ttl = r.ttl.min(UNREACHED_TTL);
        }
        return Verdict::Indeterminate;
    }
    verdict
}

/// REQ: DNS-011 (ADR-195) — `m`, an answer to `q` at `name`, reaches the question ([`reaches`]);
/// a question of another class than IN: true (nothing to check).
fn reaches_question(m: &Message, name: &Name, q: &Question) -> bool {
    q.qclass != 1 || reaches(m, name, RecordType::from(q.qtype))
}

/// REQ: DNS-011 (ADR-195) — `m`, an answer for `name` and `rtype` (class IN), holds what was asked,
/// or is a denial:
/// - an empty answer section is a denial, judged by its own proof: true;
/// - a question for CNAME: a CNAME owned by `name`; for DS: a DS or a CNAME owned by `name`; for
///   ANY: a record owned by `name` other than a signature;
/// - NSEC or RRSIG, which don't follow a CNAME: a record of that type owned by `name`;
/// - any other type: the CNAME chain from `name` ([`chain_end`]; `name` itself when it has none)
///   ends, without a loop, at a name with a record of the type ([`chain_ends_in`]), or, in a NOERROR
///   answer, at a name whose own NSEC or NSEC3 record proves it has none ([`nodata_proven`]).
///
/// Reads only the records already in the answer: no lookup.
fn reaches(m: &Message, name: &Name, rtype: RecordType) -> bool {
    use RecordType::{ANY, CNAME, DS, RRSIG};
    if m.answers.is_empty() {
        return true;
    }
    let at_name = |wanted: &dyn Fn(RecordType) -> bool| {
        m.answers
            .iter()
            .any(|r| r.name == *name && wanted(r.record_type()))
    };
    match rtype {
        CNAME => return at_name(&|t| t == CNAME),
        DS => return at_name(&|t| matches!(t, DS | CNAME)),
        ANY => return at_name(&|t| t != RRSIG),
        RecordType::NSEC | RRSIG => return at_name(&|t| t == rtype),
        _ => {}
    }
    let Some(last) = chain_end(m, name) else {
        return false;
    };
    m.answers
        .iter()
        .any(|r| r.name == *last && r.record_type() == rtype)
        || (m.metadata.response_code == ResponseCode::NoError && nodata_proven(m, last, rtype))
}

/// REQ: DNS-011 (RFC 4035 §5.4, RFC 5155 §8.5, RFC 6840 §4.1; ADR-195) — `m`'s authority section
/// proves that `name` has no record of `rtype`: a verified NSEC owned by `name`, or a verified NSEC3
/// of a zone `name` is in whose owner is `name`'s hash (with at most [`MAX_NSEC3_ITERATIONS`]),
/// whose types include neither `rtype` nor CNAME, and which isn't a delegation's or a DNAME's (NS
/// without SOA, or DNAME: such a record says nothing of the other types at its owner).
fn nodata_proven(m: &Message, name: &Name, rtype: RecordType) -> bool {
    let denies =
        |types: &RecordTypeSet| !types.contains(rtype) && !types.contains(RecordType::CNAME);
    m.authorities.iter().any(|r| {
        r.proof == Proof::Secure
            && match &r.data {
                RData::DNSSEC(DNSSECRData::NSEC(n)) => {
                    r.name == *name && denies(n.type_set()) && !n.is_ancestor_delegation()
                }
                RData::DNSSEC(DNSSECRData::NSEC3(n)) => {
                    n.iterations() <= MAX_NSEC3_ITERATIONS
                        && r.name.base_name().zone_of(name)
                        && denies(n.type_set())
                        && !n.is_ancestor_delegation()
                        && r.name
                            .iter()
                            .next()
                            .and_then(base32hex_decode)
                            .is_some_and(|owner| {
                                nsec3_hash(n, name).is_some_and(|hash| hash == owner)
                            })
                }
                _ => false,
            }
    })
}

/// The NSEC owned by `owner` has a secure signature, in the authority section, by `zone`.
fn nsec_signed_by(m: &Message, owner: &Name, zone: &Name) -> bool {
    m.authorities.iter().any(|r| {
        matches!(&r.data, RData::DNSSEC(DNSSECRData::RRSIG(s))
            if r.proof == Proof::Secure
                && r.name == *owner
                && s.input().type_covered == RecordType::NSEC
                && s.input().signer_name == *zone)
    })
}

/// `zone`'s NSEC at `owner` shows that neither `name` nor anything below it exists: `name` lies
/// strictly between the owner and the next name (the zone's last NSEC points to its apex), it
/// isn't an ancestor of the next name (an empty non-terminal), and it isn't below a delegation
/// or a DNAME at the owner (RFC 6840 §4.1).
fn nsec_covers(owner: &Name, nsec: &NSEC, zone: &Name, name: &Name) -> bool {
    let next = nsec.next_domain_name();
    let types = nsec.type_set();
    let cut = types.contains(RecordType::NS) && !types.contains(RecordType::SOA);
    zone.zone_of(owner)
        && zone.zone_of(next)
        && zone.zone_of(name)
        && owner < name
        && (name < next || next == zone)
        && !name.zone_of(next)
        && !((cut || types.contains(RecordType::DNAME)) && owner.zone_of(name))
}

/// An NSEC or NSEC3 record, or the signature of one.
fn is_denial(r: &Record) -> bool {
    matches!(r.record_type(), RecordType::NSEC | RecordType::NSEC3)
        || rrsig_covers(r, RecordType::NSEC)
        || rrsig_covers(r, RecordType::NSEC3)
}

/// `apex` has its own SOA (an unvalidated query).
async fn is_apex(plain: &GroupHandle, apex: &Name, budget: Duration) -> bool {
    let mut s = plain.send(request(apex, RecordType::SOA));
    match tokio::time::timeout(budget, s.next()).await {
        Ok(Some(Ok(r))) => {
            tracing::debug!(%apex, answers = ?r.answers.iter().map(|a| (a.name.to_ascii(), a.record_type())).collect::<Vec<_>>(), rcode = ?r.metadata.response_code, "DNSSEC: unsigned-zone proof: SOA response");
            r.answers
                .iter()
                .any(|a| a.record_type() == RecordType::SOA && a.name == *apex)
        }
        other => {
            tracing::debug!(%apex, ?other, "DNSSEC: unsigned-zone proof: no SOA answer");
            false
        }
    }
}

/// The validated DS answer for `apex`: `Some(true)` signed, `Some(false)` validly denied
/// (unsigned), `None` unknown; with how long the answer's records hold ([`proof_ttl`]).
async fn ds_signed(
    handle: &DnssecDnsHandle<GroupHandle>,
    apex: &Name,
    budget: Duration,
) -> Option<(bool, Duration)> {
    let mut s = handle.send(request(apex, RecordType::DS));
    match tokio::time::timeout(budget, s.next()).await {
        Ok(Some(Ok(r))) => {
            tracing::debug!(%apex, verdict = ?verdict(&r), answers = r.answers.len(), "DNSSEC: unsigned-zone proof: DS response");
            ds_denial_verdict(DsAnswer::Response(&r), apex).map(|signed| (signed, proof_ttl(&r)))
        }
        Ok(Some(Err(NetError::Dns(hickory_net::DnsError::Nsec {
            proof, response, ..
        })))) => {
            tracing::debug!(%apex, ?proof, "DNSSEC: unsigned-zone proof: DS denial");
            ds_denial_verdict(
                DsAnswer::Denial {
                    proof,
                    response: &response,
                },
                apex,
            )
            .map(|signed| (signed, proof_ttl(&response)))
        }
        other => {
            tracing::debug!(%apex, ?other, "DNSSEC: unsigned-zone proof: no DS answer");
            None
        }
    }
}

/// REQ: DNS-011 (ADR-217, ADR-184) — `ttl`, how long a DS denial for `apex` holds as the validation
/// library gives it, no longer than the question cache of `handle` still keeps that answer. The
/// library gives a record set it has validated before the TTL of that first validation, so a DS
/// answer kept for a while would otherwise make a zone proven from it trusted beyond its records'
/// TTL. Without a kept answer (one fetched now, or one that isn't kept), `ttl` as it is.
fn ds_kept_for(handle: &DnssecDnsHandle<GroupHandle>, apex: &Name, ttl: Duration) -> Duration {
    let Some(name) = name_buf_of(apex) else {
        return ttl;
    };
    let key = Key::new(name, wayline_proto::rtype::DS, 1);
    handle
        .inner()
        .cache
        .remaining(&key, std::time::Instant::now())
        .map_or(ttl, |left| ttl.min(left))
}

/// REQ: DNS-011 (ADR-184) — how long the records of a DS answer hold: the smallest TTL in its
/// authority section (hickory sets a validated record's TTL to what its signature allowed when it
/// first validated that record set; [`ds_kept_for`] bounds a reused one).
fn proof_ttl(m: &Message) -> Duration {
    Duration::from_secs(u64::from(
        m.authorities.iter().map(|r| r.ttl).min().unwrap_or(0),
    ))
}

/// What the validating handle returned for a DS question, as the unsigned-zone proof reads it.
#[derive(Debug, Clone, Copy)]
enum DsAnswer<'a> {
    /// A response hickory accepted; each record carries its proof.
    Response(&'a Message),
    /// A negative answer whose proof isn't secure, which hickory returns as an error carrying
    /// that proof (`DnsError::Nsec`).
    Denial { proof: Proof, response: &'a Message },
}

/// REQ: DNS-011 (ADR-098, ADR-184) — what a DS answer for `apex` proves: `Some(true)` signed (a
/// secure DS), `Some(false)` an unsigned delegation, `None` nothing. The decision part of
/// [`ds_signed`], apart from the network so that answers can be built by hand in tests.
fn ds_denial_verdict(answer: DsAnswer<'_>, apex: &Name) -> Option<bool> {
    let r = match answer {
        DsAnswer::Response(r) => r,
        // REQ: DNS-011 (ADR-184) — hickory returns a negative answer whose proof isn't secure
        // as an error carrying that proof; such an answer is no proof of an unsigned zone. An
        // Opt-Out denial comes back as an ordinary response, above.
        DsAnswer::Denial { proof, response } => {
            tracing::debug!(%apex, ?proof, authorities = response.authorities.len(), "DNSSEC: unsigned-zone proof: a DS denial without a secure proof proves nothing");
            return None;
        }
    };
    let has_ds = r.answers.iter().any(|a| a.record_type() == RecordType::DS);
    let other = r
        .answers
        .iter()
        .any(|a| !matches!(a.record_type(), RecordType::DS | RecordType::RRSIG));
    // REQ: DNS-011 (ADR-098, ADR-184) — a secure denial of DS proves an unsigned delegation
    // only when its records, the parent zone's, also show that `apex` is a delegation: every
    // name inside a signed zone has a secure DS denial too, and whether `apex` has an SOA came
    // from an unvalidated answer.
    let cut = denies_ds_at_cut(&r.authorities, apex) || denies_ds_by_opt_out(&r.authorities, apex);
    match (has_ds, other, verdict(r)) {
        (true, _, Verdict::Secure) => Some(true),
        (false, false, Verdict::Secure) if cut => Some(false),
        (false, false, Verdict::Insecure) if insecure_tld(&r.authorities, apex) => Some(false),
        _ => None,
    }
}

/// REQ: DNS-011 (ADR-184) — an answer the validating handle found insecure proves that `apex`
/// is unsigned only through an insecure record owned by an unsigned top-level domain: a
/// one-label name that is `apex` itself or its top-level domain, whose status the root's
/// signed chain decides. A zone with two or more labels above `apex` is a candidate the walk
/// decides with the rest of this proof first. Every label counts, a leading `*` too (which
/// `Name::num_labels` leaves out).
fn insecure_tld(authorities: &[Record], apex: &Name) -> bool {
    authorities
        .iter()
        .any(|a| a.proof == Proof::Insecure && a.name.iter().count() == 1 && a.name.zone_of(apex))
}

/// The type set of a delegation without a DS, as its parent's NSEC or NSEC3 lists it: NS, and
/// neither SOA nor DS (RFC 4035 §5.2, RFC 5155 §8.9).
fn shows_unsigned_cut(types: &RecordTypeSet) -> bool {
    types.contains(RecordType::NS)
        && !types.contains(RecordType::SOA)
        && !types.contains(RecordType::DS)
}

/// REQ: DNS-011 (ADR-098, ADR-184) — the denial shows a delegation without a DS at `apex`: the
/// secure NSEC owned by `apex`, or the NSEC3 matching `apex`'s hash among the parent zone's
/// ([`parent_zone_nsec3s`]), lists NS and neither SOA nor DS.
fn denies_ds_at_cut(authorities: &[Record], apex: &Name) -> bool {
    let nsec = authorities.iter().any(|a| {
        a.proof == Proof::Secure
            && a.name == *apex
            && matches!(&a.data, RData::DNSSEC(DNSSECRData::NSEC(n)) if shows_unsigned_cut(n.type_set()))
    });
    nsec || parent_zone_nsec3s(authorities, apex).is_some_and(|set| {
        set.hash(apex).is_some_and(|target| {
            set.records
                .iter()
                .any(|(owner, n)| *owner == target && shows_unsigned_cut(n.type_set()))
        })
    })
}

/// REQ: DNS-011 (ADR-098, ADR-184) — an unsigned delegation in an NSEC3 Opt-Out zone (most of
/// `.com`, `.org`, ...) has no NSEC3 of its own: it lies inside an Opt-Out span. RFC 5155 §8.6:
/// a DS NODATA with no NSEC3 matching `apex` proves it unsigned through the closest-encloser
/// proof, here with records of the parent zone only ([`parent_zone_nsec3s`]):
/// - no NSEC3 there matches `apex` (one that does decides on its own, in [`denies_ds_at_cut`]);
/// - the NSEC3 matching the closest encloser, `apex`'s parent name, isn't a delegation's (not
///   NS without SOA, not DNAME: such a record says nothing about the names below it, RFC 6840
///   §4.1);
/// - an Opt-Out NSEC3 covers `apex`'s hash (the next closer name).
///
/// A closest encloser further up (an Opt-Out empty non-terminal between them) isn't accepted:
/// not proven. Seen with names below parked domains (`www.smithsonianmag.org`), whose servers
/// answer an SOA for every name, which the validation library judged bogus up to hickory-net
/// 0.26.3.
fn denies_ds_by_opt_out(authorities: &[Record], apex: &Name) -> bool {
    if apex.is_root() {
        return false;
    }
    let Some(set) = parent_zone_nsec3s(authorities, apex) else {
        return false;
    };
    let (Some(target), Some(encloser)) = (set.hash(apex), set.hash(&apex.base_name())) else {
        return false;
    };
    if set.records.iter().any(|(owner, _)| *owner == target) {
        return false;
    }
    let enclosers: Vec<&NSEC3> = set
        .records
        .iter()
        .filter(|(owner, _)| *owner == encloser)
        .map(|(_, n)| *n)
        .collect();
    !enclosers.is_empty()
        && enclosers.iter().all(|n| !n.is_ancestor_delegation())
        && set.records.iter().any(|(owner, n)| {
            n.opt_out() && hash_range_covers(owner, n.next_hashed_owner_name(), &target)
        })
}

/// REQ: DNS-011 (ADR-184) — the most NSEC3 iterations the proof hashes with (RFC 9276 §3.2): a
/// parent zone whose NSEC3 records use more proves nothing here.
const MAX_NSEC3_ITERATIONS: u16 = 100;

/// The NSEC3 records of a DS denial that can speak for the delegation's parent
/// ([`parent_zone_nsec3s`]), each with the hash its owner name encodes. They share one set of
/// hash parameters, so a name is hashed once per proof.
struct ParentNsec3s<'a> {
    records: Vec<(Vec<u8>, &'a NSEC3)>,
}

impl ParentNsec3s<'_> {
    /// `name` hashed with the set's parameters.
    fn hash(&self, name: &Name) -> Option<Vec<u8>> {
        self.records.first().and_then(|(_, n)| nsec3_hash(n, name))
    }
}

/// REQ: DNS-011 (ADR-184) — the NSEC3 records of a DS denial for `apex`, when they can speak for
/// `apex`'s parent: all owned under one zone, a proper ancestor of `apex` (the delegation's
/// parent zone, or a zone above it), all validated, with one hash algorithm, salt and iteration
/// count (at most [`MAX_NSEC3_ITERATIONS`]), and with no NSEC and no SOA of another zone beside
/// them. `None` otherwise: the proof is made of one parent zone's records.
fn parent_zone_nsec3s<'a>(authorities: &'a [Record], apex: &Name) -> Option<ParentNsec3s<'a>> {
    let mut zone: Option<Name> = None;
    let mut set = Vec::new();
    for r in authorities {
        match &r.data {
            RData::DNSSEC(DNSSECRData::NSEC3(n)) => {
                if r.proof != Proof::Secure {
                    return None;
                }
                let owner_zone = r.name.base_name();
                if *zone.get_or_insert_with(|| owner_zone.clone()) != owner_zone {
                    return None;
                }
                set.push((r.name.iter().next().and_then(base32hex_decode)?, n));
            }
            RData::DNSSEC(DNSSECRData::NSEC(_)) => return None,
            _ => {}
        }
    }
    let zone = zone?;
    if zone == *apex || !zone.zone_of(apex) {
        return None;
    }
    if authorities
        .iter()
        .any(|r| r.record_type() == RecordType::SOA && r.name != zone)
    {
        return None;
    }
    let (_, first) = set.first()?;
    let one_set = first.iterations() <= MAX_NSEC3_ITERATIONS
        && set.iter().all(|(_, n)| {
            n.hash_algorithm() == first.hash_algorithm()
                && n.iterations() == first.iterations()
                && n.salt() == first.salt()
        });
    one_set.then_some(ParentNsec3s { records: set })
}

#[cfg(test)]
thread_local! {
    /// Test-only: how many names [`nsec3_hash`] has hashed on this thread.
    static NSEC3_HASHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// `name` hashed with an NSEC3's parameters.
fn nsec3_hash(n: &NSEC3, name: &Name) -> Option<Vec<u8>> {
    #[cfg(test)]
    NSEC3_HASHES.with(|c| c.set(c.get() + 1));
    n.hash_algorithm()
        .hash(n.salt(), name, n.iterations())
        .ok()
        .map(|h| h.as_ref().to_vec())
}

/// `h` lies strictly between an NSEC3's owner hash and its next hashed owner, compared as
/// bytes (hashes of one length; anything else covers nothing). The last NSEC3 of a chain wraps
/// around to the first, so a chain of one record covers every hash but its own.
fn hash_range_covers(owner: &[u8], next: &[u8], h: &[u8]) -> bool {
    if owner.len() != h.len() || next.len() != h.len() {
        return false;
    }
    if owner < next {
        owner < h && h < next
    } else {
        h > owner || h < next
    }
}

/// Base32 with the extended hex alphabet, no padding (RFC 4648 §7): NSEC3 owner labels (the
/// tests build them; the proof decodes them, [`base32hex_decode`]).
#[cfg(test)]
fn base32hex(data: &[u8]) -> String {
    const T: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    let mut out = String::with_capacity(data.len().div_ceil(5) * 8);
    for chunk in data.chunks(5) {
        let mut block = [0u8; 8];
        block[3..3 + chunk.len()].copy_from_slice(chunk);
        let v = u64::from_be_bytes(block);
        for i in 0..(chunk.len() * 8).div_ceil(5) {
            let idx = usize::try_from((v >> (35 - 5 * i)) & 31).unwrap_or(0);
            out.push(char::from(T[idx]));
        }
    }
    out
}

/// REQ: DNS-011 (ADR-184) — the bytes a base32hex label encodes (RFC 4648 §7, either case, no
/// padding, unused trailing bits zero): an NSEC3 owner's hash, compared as bytes. `None` for
/// anything else.
fn base32hex_decode(label: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(label.len() * 5 / 8);
    let (mut acc, mut bits) = (0u16, 0u8);
    for &c in label {
        let v = match c.to_ascii_lowercase() {
            d @ b'0'..=b'9' => d - b'0',
            l @ b'a'..=b'v' => l - b'a' + 10,
            _ => return None,
        };
        acc = (acc << 5) | u16::from(v);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from(acc >> bits).ok()?);
            acc &= (1 << bits) - 1;
        }
    }
    (acc == 0).then_some(out)
}

/// REQ: DNS-011 (ADR-098) — what a validation error says about the answer. Hitting the
/// validator's depth limit (hickory's default 26; raising it overflowed a runtime thread's
/// stack in testing) means the proof couldn't be finished, not that a signature failed:
/// indeterminate, served without AD in both modes. Seen with `prod.ftl.netflix.com`, where
/// hickory 0.26 repeats NS and DS lookups for the same name until the limit. Anything else
/// is bogus.
pub(crate) fn error_verdict(e: &NetError) -> Verdict {
    match e {
        NetError::Message(m) if m.contains("max validation depth") => Verdict::Indeterminate,
        _ => Verdict::Bogus,
    }
}

/// REQ: DNS-011, DNS-013 (review 03-06) — the upstream group gave no answer (as opposed to
/// something the validator found wrong with the answers it got). Carried inside an I/O error so
/// the validator's `NetError` can be told apart by type, not by what its message happens to
/// start with.
#[derive(Debug)]
struct UpstreamFailure(String);

impl std::fmt::Display for UpstreamFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "upstream: {}", self.0)
    }
}

impl std::error::Error for UpstreamFailure {}

pub(crate) fn upstream_failure(e: impl std::fmt::Display) -> NetError {
    NetError::Io(Arc::new(std::io::Error::other(UpstreamFailure(
        e.to_string(),
    ))))
}

fn is_transport(e: &NetError) -> bool {
    match e {
        NetError::Timeout => true,
        NetError::Io(io) => matches!(io.get_ref(), Some(inner) if inner.is::<UpstreamFailure>()),
        _ => false,
    }
}

/// The weakest proof among the records that answer the question.
fn verdict(m: &Message) -> Verdict {
    let records: Vec<_> = if m.answers.is_empty() {
        m.authorities.iter().collect()
    } else {
        m.answers.iter().collect()
    };
    if records.is_empty() {
        // An empty NOERROR/NXDOMAIN with nothing to prove anything: can't be secure.
        return if m.metadata.response_code == ResponseCode::ServFail {
            Verdict::Indeterminate
        } else {
            Verdict::Insecure
        };
    }
    let mut worst = Verdict::Secure;
    for r in records {
        let v = match r.proof {
            Proof::Secure => Verdict::Secure,
            Proof::Insecure => Verdict::Insecure,
            Proof::Bogus => Verdict::Bogus,
            Proof::Indeterminate => Verdict::Indeterminate,
        };
        worst = worst.weakest(v);
    }
    worst
}

/// REQ: DNS-011 (T9.16) — the response for a denial proven by cached ranges: NXDOMAIN or
/// NODATA, the SOA and NSEC records (with signatures for DO clients), AD as for any secure
/// answer.
fn synthesized(
    name: &Name,
    qtype: u16,
    s: crate::nsec::Synth,
    client_do: bool,
    client_ad: bool,
) -> Option<Vec<u8>> {
    let mut m = Message::response(0, OpCode::Query);
    m.metadata.recursion_desired = true;
    m.metadata.recursion_available = true;
    m.metadata.response_code = match s.denial {
        crate::nsec::Denial::NxDomain => ResponseCode::NXDomain,
        crate::nsec::Denial::NoData => ResponseCode::NoError,
    };
    m.add_query(Query::query(name.clone(), RecordType::from(qtype)));
    m.add_authorities(s.authorities);
    if !client_do {
        strip_dnssec(&mut m, qtype);
    }
    m.metadata.authentic_data = client_do || client_ad;
    let mut edns = Edns::new();
    edns.set_max_payload(1232);
    edns.set_dnssec_ok(client_do);
    m.set_edns(edns);
    m.to_vec().ok()
}

/// The validated answer as it is served: DNSSEC records only for clients that asked (DO),
/// records in resolution order.
fn tidy(m: &mut Message, qtype: u16, client_do: bool, qname: &Name) {
    if !client_do {
        strip_dnssec(m, qtype);
    }
    chain_order(&mut m.answers, qname);
}

/// Removes RRSIG, NSEC, and NSEC3 records a client didn't ask for (it sent no DO bit).
fn strip_dnssec(m: &mut Message, qtype: u16) {
    let dnssec = |t: RecordType| {
        matches!(t, RecordType::RRSIG | RecordType::NSEC | RecordType::NSEC3)
            && u16::from(t) != qtype
    };
    m.answers.retain(|r| !dnssec(r.record_type()));
    m.authorities.retain(|r| !dnssec(r.record_type()));
    m.additionals.retain(|r| !dnssec(r.record_type()));
}

/// REQ: DNS-011 — puts the answer section back in resolution order. hickory's validating
/// handle returns the validated record sets in no particular order, so an address could come
/// before the CNAME that leads to it. Stub resolvers such as glibc's read a chain top-down and
/// drop records whose owner isn't the current name yet, so those answers had no address at
/// all for them.
///
/// The order is the one a server builds its answer in (RFC 6672 §3.2): from the question name,
/// each owner's CNAME, its other data and its signatures, following CNAME targets (step 3.A);
/// a DNAME owned by an ancestor of the current name (a DNAME doesn't redirect its own owner,
/// §2.3), with its signatures, just before the CNAME synthesized from it (step 3.C). Records
/// off the chain keep their order, at the end. An answer without a CNAME or a DNAME has no
/// chain and is left as it is.
///
/// Cost: one pass over the record types when there is nothing to order. Otherwise one vector
/// the size of the answer and a name copy per link (on the stack for names of up to 32 bytes);
/// owners are compared as names, case-insensitively, without making strings.
fn chain_order(answers: &mut Vec<Record>, qname: &Name) {
    if answers.len() < 2
        || !answers
            .iter()
            .any(|r| matches!(r.record_type(), RecordType::CNAME | RecordType::DNAME))
    {
        return;
    }
    let rank = |r: &Record| match r.record_type() {
        RecordType::CNAME => 0,
        RecordType::RRSIG => 2,
        _ => 1,
    };
    let mut rest = std::mem::take(answers);
    answers.reserve_exact(rest.len());
    let mut owner = qname.clone();
    // Every link moves at least the CNAME it follows out of `rest`, so the walk ends within the
    // answer's length, a CNAME loop included; the bound only says so.
    for _ in 0..=rest.len() {
        let apex = rest
            .iter()
            .find(|r| {
                r.record_type() == RecordType::DNAME
                    && r.name.zone_of(&owner)
                    && !r.name.eq_ignore_root(&owner)
            })
            .map(|r| r.name.clone());
        if let Some(apex) = apex {
            let start = answers.len();
            answers.extend(rest.extract_if(.., |r| {
                r.name.eq_ignore_root(&apex)
                    && (r.record_type() == RecordType::DNAME || rrsig_covers(r, RecordType::DNAME))
            }));
            answers[start..].sort_by_key(rank);
        }
        let start = answers.len();
        answers.extend(rest.extract_if(.., |r| r.name.eq_ignore_root(&owner)));
        answers[start..].sort_by_key(rank);
        let next = answers[start..].iter().find_map(|r| match &r.data {
            RData::CNAME(c) => Some(c.0.clone()),
            _ => None,
        });
        match next {
            Some(n) if !n.eq_ignore_root(&owner) => owner = n,
            _ => break,
        }
    }
    answers.append(&mut rest);
}

/// Whether `r` is a signature over records of type `t`.
fn rrsig_covers(r: &Record, t: RecordType) -> bool {
    matches!(&r.data, RData::DNSSEC(DNSSECRData::RRSIG(s)) if s.input().type_covered == t)
}

/// The answer an upstream group gave, before validation existed (for callers that need the
/// unvalidated path's shape).
pub fn unvalidated(a: Answer) -> Validated {
    Validated {
        bytes: a.bytes,
        verdict: Verdict::Indeterminate,
        ede: 0,
        upstream_id: a.upstream_id,
        attempts: a.attempts,
        retried_from: 0,
    }
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    /// REQ: DNS-011, DNS-013 (review 03-06) — an error is an upstream failure by its type: the
    /// marker the handle puts on it (also through a clone), a timeout; not a validation error
    /// whose message begins `upstream:`, and not some other I/O error.
    #[test]
    fn dns_011_transport_errors_are_told_apart_by_type() {
        let marked = upstream_failure("all upstreams failed");
        assert!(is_transport(&marked));
        assert!(is_transport(&marked.clone()), "clones keep the marker");
        assert!(is_transport(&NetError::Timeout));
        assert!(
            marked
                .to_string()
                .contains("upstream: all upstreams failed")
        );
        let lookalike = NetError::from("upstream: but this is a validation message".to_owned());
        assert!(!is_transport(&lookalike), "a message is not a marker");
        let other_io = NetError::Io(Arc::new(std::io::Error::other("connection reset")));
        assert!(!is_transport(&other_io));
    }

    /// REQ: DNS-011 (T10.9) — the zones an unsigned-zone proof walks, top down.
    #[test]
    fn dns_011_zone_candidates() {
        assert_eq!(
            zone_candidates("www.netflix.com"),
            vec!["netflix.com".to_owned(), "www.netflix.com".to_owned()]
        );
        assert_eq!(zone_candidates("com"), Vec::<String>::new());
        assert_eq!(zone_candidates("a.b.c.d"), vec!["c.d", "b.c.d", "a.b.c.d"]);
        assert_eq!(
            zone_candidates("*.a.b.c"),
            vec!["b.c", "a.b.c", "*.a.b.c"],
            "a wildcard label is a label"
        );
    }

    /// REQ: DNS-011, NFR-001 — a name of many labels gets at most `MAX_ZONE_LEVELS`
    /// candidates, the shortest ones, as before (the proof's walk takes no more, so no zone in the
    /// memory has more labels than the last of them).
    #[test]
    fn dns_011_a_long_name_has_at_most_max_zone_levels_candidates() {
        let key = vec!["a"; 127].join(".");
        let first: Vec<String> = (2..=MAX_ZONE_LEVELS + 1)
            .map(|n| vec!["a"; n].join("."))
            .collect();
        assert_eq!(zone_candidates(&key), first);
    }

    /// REQ: DNS-011 — both conversions of a question's name, to the validation library's name (from
    /// its labels) and back (from the library's wire form), keep every byte: a name of 255 bytes,
    /// and labels that hold 0x00, 0x2E (a dot), 0x5C (a backslash) and 0xFF.
    #[test]
    fn dns_011_question_names_convert_byte_for_byte() {
        let wire_of = |labels: &[&[u8]]| {
            let mut w = Vec::new();
            for l in labels {
                w.push(u8::try_from(l.len()).unwrap());
                w.extend_from_slice(l);
            }
            w.push(0);
            w
        };
        let long = [
            vec![b'x'; 63],
            vec![b'y'; 63],
            vec![b'z'; 63],
            vec![b'w'; 61],
        ];
        let long: Vec<&[u8]> = long.iter().map(Vec::as_slice).collect();
        let odd: [&[u8]; 3] = [b"a\x00b", b"c.d\\e", b"\xff"];
        for labels in [long.as_slice(), odd.as_slice()] {
            let wire = wire_of(labels);
            let mut asked = NameBuf::default();
            read_name_uncompressed(&wire, 0, &mut asked).unwrap();
            assert_eq!(asked.wire_len(), wire.len());
            let name = Name::from_labels(asked.labels()).unwrap();
            assert!(name.is_fqdn());
            assert_eq!(
                name.iter().collect::<Vec<_>>(),
                labels.to_vec(),
                "to the library, label by label"
            );
            assert_eq!(name_buf_of(&name), Some(asked), "and back, byte for byte");
        }
        assert_eq!(wire_of(&long).len(), 255, "the longest name there is");
    }

    /// REQ: DNS-011, NFR-004 (review 03-05) — only `MAX_PROOFS` unsigned-zone proofs run at
    /// once (the next finds no slot), and a name that failed isn't walked again for a minute
    /// (other names are).
    #[test]
    fn dns_011_proofs_are_limited_and_failures_remembered() {
        let gate = ProofGate::default();
        let slots: Vec<_> = (0..MAX_PROOFS)
            .map(|i| gate.enter(&format!("n{i}.example")).expect("a free slot"))
            .collect();
        assert!(gate.enter("late.example").is_none(), "every slot is busy");
        drop(slots);
        assert!(gate.enter("late.example").is_some(), "slots come back");
        gate.failed("broken.example");
        assert!(gate.enter("broken.example").is_none(), "remembered");
        assert!(gate.enter("fine.example").is_some(), "other names are not");
        // Past its minute it may be tried again.
        gate.unproven
            .lock()
            .insert("broken.example".into(), std::time::Instant::now());
        assert!(gate.enter("broken.example").is_some());
    }

    /// REQ: DNS-011, NFR-001 (ADR-203) — when the memory of failures is full, the
    /// failures whose minute is over make room first; it is cleared only when every one still
    /// holds.
    #[test]
    fn dns_011_expired_failures_make_room_first() {
        let gate = ProofGate::default();
        for i in 0..MAX_UNPROVEN / 2 {
            gate.failed(&format!("old{i}.example"));
        }
        // Those failures' minute is over.
        gate.age(Duration::from_mins(2));
        for i in 0..MAX_UNPROVEN / 2 {
            gate.failed(&format!("new{i}.example"));
        }
        gate.failed("last.example");
        assert!(
            gate.enter("new0.example").is_none(),
            "a failure that still holds is kept"
        );
        assert!(gate.enter("last.example").is_none(), "the new failure");
        assert_eq!(
            gate.unproven.lock().len(),
            MAX_UNPROVEN / 2 + 1,
            "the failures whose minute was over made room"
        );
    }

    /// REQ: DNS-011, NFR-004 (ADR-203) — a proof that must leave half the slots free
    /// (a denial's) enters only while more than half are: with 5 of 8 free it enters, with 4 it
    /// doesn't; a proof that needn't leave any (a rescue) enters while one is free.
    #[test]
    fn dns_011_a_denial_proof_needs_more_than_half_the_slots_free() {
        let gate = ProofGate::default();
        let held = gate.hold(5);
        assert!(
            gate.try_enter("five.example", DENIAL_PROOF_LEAVES).is_ok(),
            "5 free: it enters"
        );
        drop(held);
        let held = gate.hold(4);
        assert_eq!(
            gate.try_enter("four.example", DENIAL_PROOF_LEAVES).err(),
            Some(Skipped::Busy),
            "4 free: it doesn't"
        );
        assert!(
            gate.try_enter("rescue.example", 0).is_ok(),
            "a rescue still enters"
        );
        drop(held);
        let held = gate.hold(0);
        assert_eq!(
            gate.try_enter("none.example", 0).err(),
            Some(Skipped::Busy),
            "none free"
        );
        drop(held);
    }

    /// REQ: DNS-011 (ADR-098) — base32hex (RFC 4648 §10 vectors, lowercase, unpadded).
    #[test]
    fn dns_011_base32hex() {
        assert_eq!(base32hex(b""), "");
        assert_eq!(base32hex(b"f"), "co");
        assert_eq!(base32hex(b"fo"), "cpng");
        assert_eq!(base32hex(b"foo"), "cpnmu");
        assert_eq!(base32hex(b"foob"), "cpnmuog");
        assert_eq!(base32hex(b"fooba"), "cpnmuoj1");
        assert_eq!(base32hex(b"foobar"), "cpnmuoj1e8");
    }

    /// REQ: DNS-011 (RFC 4035 §5.3.4) — a wildcard's answer, built by hand: accepted with the
    /// signed zone's NSEC for the next closer name, and not when any part of that is missing.
    // One case per condition.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn dns_011_wildcard_answer_needs_its_proof() {
        use RecordType::{A, AAAA, NSEC as T_NSEC, RRSIG as T_RRSIG};
        use hickory_net::proto::dnssec::Algorithm;
        use hickory_net::proto::dnssec::Nsec3HashAlgorithm;
        use hickory_net::proto::dnssec::rdata::{RRSIG, SigInput};
        use hickory_net::proto::rr::SerialNumber;
        let n = |s: &str| Name::from_ascii(s).unwrap();
        let secure = |name: &str, data: RData| {
            let mut r = Record::from_rdata(n(name), 300, data);
            r.proof = Proof::Secure;
            r
        };
        let sig = |name: &str, covered: RecordType, labels: u8, signer: &str| {
            let input = SigInput {
                type_covered: covered,
                algorithm: Algorithm::ED25519,
                num_labels: labels,
                original_ttl: 300,
                sig_expiration: SerialNumber::new(2),
                sig_inception: SerialNumber::new(1),
                key_tag: 1,
                signer_name: n(signer),
            };
            secure(
                name,
                RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(input, vec![0]))),
            )
        };
        let address = || RData::A(hickory_net::proto::rr::rdata::A::new(192, 0, 2, 1));
        let nsec = |owner: &str, next: &str| {
            let data = NSEC::new(n(next), [A, T_RRSIG, T_NSEC]);
            secure(owner, RData::DNSSEC(DNSSECRData::NSEC(data)))
        };
        // `m.z.test.`, from `*.z.test.` (two labels), with `k`'s NSEC up to `p`.
        let good = || {
            let mut m = Message::response(0, OpCode::Query);
            m.answers = vec![
                secure("m.z.test.", address()),
                sig("m.z.test.", A, 2, "z.test."),
            ];
            m.authorities = vec![
                nsec("k.z.test.", "p.z.test."),
                sig("k.z.test.", T_NSEC, 3, "z.test."),
            ];
            m
        };
        let name = n("m.z.test.");
        assert!(wildcard_proven(&good(), &name, A));
        assert!(!wildcard_proven(&good(), &name, AAAA), "another type");
        assert!(
            !wildcard_proven(&good(), &n("l.z.test."), A),
            "another name"
        );
        let refused = |what: &str, change: &dyn Fn(&mut Message)| {
            let mut m = good();
            change(&mut m);
            assert!(!wildcard_proven(&m, &name, A), "{what}");
        };
        refused("NXDOMAIN", &|m| {
            m.metadata.response_code = ResponseCode::NXDomain;
        });
        refused("the address isn't secure", &|m| {
            m.answers[0].proof = Proof::Bogus;
        });
        refused("the signature isn't secure", &|m| {
            m.answers[1].proof = Proof::Indeterminate;
        });
        refused("no signature", &|m| {
            m.answers.pop();
        });
        refused("no address", &|m| {
            m.answers.remove(0);
        });
        refused("not a wildcard's signature", &|m| {
            m.answers[1] = sig("m.z.test.", A, 3, "z.test.");
        });
        refused("signatures of two wildcards", &|m| {
            m.answers.push(sig("m.z.test.", A, 1, "z.test."));
        });
        refused("signers of two zones", &|m| {
            m.answers.push(sig("m.z.test.", A, 2, "test."));
        });
        refused("a signer below the wildcard", &|m| {
            m.answers[1] = sig("m.z.test.", A, 1, "z.test.");
        });
        refused("a signer elsewhere", &|m| {
            m.answers[1] = sig("m.z.test.", A, 2, "y.test.");
        });
        refused("another record in the answer", &|m| {
            m.answers.push(secure("o.z.test.", address()));
        });
        refused("no NSEC", &|m| m.authorities.clear());
        refused("the NSEC isn't secure", &|m| {
            m.authorities[0].proof = Proof::Bogus;
        });
        refused("the NSEC isn't signed", &|m| {
            m.authorities.pop();
        });
        refused("the NSEC is another zone's", &|m| {
            m.authorities[1] = sig("k.z.test.", T_NSEC, 3, "test.");
        });
        refused("the NSEC doesn't cover the name", &|m| {
            m.authorities[0] = nsec("k.z.test.", "l.z.test.");
        });
        refused("an NSEC3 beside it", &|m| {
            let n3 = NSEC3::try_new(
                Nsec3HashAlgorithm::SHA1,
                false,
                0,
                Vec::new(),
                vec![0; 20],
                [A],
            )
            .unwrap();
            m.authorities
                .push(secure("x.z.test.", RData::DNSSEC(DNSSECRData::NSEC3(n3))));
        });
        refused("a signature of another type that isn't verified", &|m| {
            let mut extra = sig("m.z.test.", AAAA, 2, "z.test.");
            extra.proof = Proof::Indeterminate;
            m.answers.push(extra);
        });
        // RFC 6840 §5.4 — a second signature that isn't verified (a key or algorithm rollover) is
        // left out: neither its label count nor its signer counts, and it is no reason to refuse.
        // Without a verified one there is no proof ("the signature isn't secure", above).
        let unverified = |labels: u8, signer: &str, proof: Proof| {
            let mut m = good();
            let mut extra = sig("m.z.test.", A, labels, signer);
            extra.proof = proof;
            m.answers.push(extra);
            (labels, wildcard_proven(&m, &name, A))
        };
        assert_eq!(
            [
                unverified(2, "z.test.", Proof::Indeterminate),
                unverified(1, "test.", Proof::Indeterminate),
                unverified(3, "y.test.", Proof::Bogus),
            ],
            [(2, true), (1, true), (3, true)],
            "a second signature that isn't verified"
        );
        // Two labels below the wildcard: the NSEC must deny the one right below it.
        let deep = n("a.m.z.test.");
        let mut m = good();
        m.answers = vec![
            secure("a.m.z.test.", address()),
            sig("a.m.z.test.", A, 2, "z.test."),
        ];
        assert!(wildcard_proven(&m, &deep, A));
        m.authorities = vec![
            nsec("m.z.test.", "p.z.test."),
            sig("m.z.test.", T_NSEC, 3, "z.test."),
        ];
        assert!(
            !wildcard_proven(&m, &deep, A),
            "the name right below the wildcard exists"
        );
    }

    /// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 6840 §4.1) — what an NSEC proves about the next closer
    /// name of a wildcard's answer.
    #[test]
    fn dns_011_nsec_covers_the_next_closer_name() {
        use RecordType::{A, DNAME, NS, NSEC as T_NSEC, RRSIG, SOA};
        let n = |s: &str| Name::from_ascii(s).unwrap();
        let zone = n("z.test.");
        let covers = |owner: &str, next: &str, types: &[RecordType], name: &str| {
            let nsec = NSEC::new(n(next), types.iter().copied());
            nsec_covers(&n(owner), &nsec, &zone, &n(name))
        };
        let plain = &[A, RRSIG, T_NSEC];
        assert!(covers("b.z.test.", "d.z.test.", plain, "c.z.test."));
        assert!(
            covers("B.z.test.", "D.z.test.", plain, "c.z.TEST."),
            "case doesn't matter"
        );
        // The zone's last NSEC points to the apex; another one doesn't wrap.
        assert!(covers("x.z.test.", "z.test.", plain, "y.z.test."));
        assert!(!covers("x.z.test.", "a.z.test.", plain, "y.z.test."));
        // The name itself exists, or is outside the span.
        assert!(!covers("c.z.test.", "d.z.test.", plain, "c.z.test."));
        assert!(!covers("b.z.test.", "c.z.test.", plain, "c.z.test."));
        assert!(!covers("b.z.test.", "d.z.test.", plain, "e.z.test."));
        assert!(!covers("x.z.test.", "z.test.", plain, "a.z.test."));
        // It exists as an empty non-terminal.
        assert!(!covers("b.z.test.", "x.c.z.test.", plain, "c.z.test."));
        // Another zone's records.
        assert!(!covers("b.y.test.", "d.y.test.", plain, "c.y.test."));
        assert!(!covers("y.test.", "zz.test.", plain, "c.z.test."));
        // Below a delegation or a DNAME the owner's zone says nothing; beside them it does.
        let cut = &[NS, RRSIG, T_NSEC];
        assert!(!covers("b.z.test.", "d.z.test.", cut, "a.b.z.test."));
        assert!(covers("b.z.test.", "d.z.test.", cut, "c.z.test."));
        assert!(!covers(
            "b.z.test.",
            "d.z.test.",
            &[DNAME, RRSIG, T_NSEC],
            "a.b.z.test."
        ));
        // The apex has NS and SOA: not a delegation.
        assert!(covers(
            "z.test.",
            "d.z.test.",
            &[NS, SOA, RRSIG, T_NSEC],
            "c.z.test."
        ));
    }

    /// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 5155 §8.8; ADR-188) — the wildcard rule of zones signed
    /// with NSEC applies to an answer made from a wildcard (a secure signature over fewer labels
    /// than its owner has) unless a secure NSEC3 record of the zone that signed it, owned directly
    /// below that zone, is beside it: an NSEC3 record that isn't verified, or that is another
    /// zone's, doesn't switch the rule off.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn dns_011_wildcard_rule_is_left_to_nsec3_only_beside_the_signers_verified_nsec3() {
        use RecordType::A;
        use hickory_net::proto::dnssec::Algorithm;
        use hickory_net::proto::dnssec::Nsec3HashAlgorithm;
        use hickory_net::proto::dnssec::rdata::{RRSIG, SigInput};
        use hickory_net::proto::rr::SerialNumber;
        let owned = |owner: &str, data: RData, proof: Proof| {
            let mut r = Record::from_rdata(Name::from_ascii(owner).unwrap(), 300, data);
            r.proof = proof;
            r
        };
        let sig = |labels: u8, signer: &str, proof: Proof| {
            let input = SigInput {
                type_covered: A,
                algorithm: Algorithm::ED25519,
                num_labels: labels,
                original_ttl: 300,
                sig_expiration: SerialNumber::new(2),
                sig_inception: SerialNumber::new(1),
                key_tag: 1,
                signer_name: Name::from_ascii(signer).unwrap(),
            };
            let data = RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(input, vec![0])));
            owned("m.z.test.", data, proof)
        };
        let nsec3 = |owner: &str, proof: Proof| {
            let data = NSEC3::try_new(
                Nsec3HashAlgorithm::SHA1,
                false,
                0,
                Vec::new(),
                vec![0; 20],
                [A],
            )
            .unwrap();
            owned(owner, RData::DNSSEC(DNSSECRData::NSEC3(data)), proof)
        };
        // `m.z.test. A` with the given signatures, and the authority section.
        let answer = |sigs: Vec<Record>, authorities: Vec<Record>| {
            let address = RData::A(hickory_net::proto::rr::rdata::A::new(192, 0, 2, 1));
            let mut msg = Message::response(0, OpCode::Query);
            msg.answers = vec![owned("m.z.test.", address, Proof::Secure)];
            msg.answers.extend(sigs);
            msg.authorities = authorities;
            msg
        };
        let wildcard = || vec![sig(2, "z.test.", Proof::Secure)];
        let beside = |owner: &str, proof: Proof| answer(wildcard(), vec![nsec3(owner, proof)]);
        let cases = [
            ("no NSEC3", answer(wildcard(), Vec::new()), true),
            (
                "a verified NSEC3 of the signer's zone",
                beside("h.z.test.", Proof::Secure),
                false,
            ),
            (
                "the same, in capitals",
                beside("H.Z.TEST.", Proof::Secure),
                false,
            ),
            (
                "an NSEC3 that isn't verified",
                beside("h.z.test.", Proof::Indeterminate),
                true,
            ),
            ("a bogus NSEC3", beside("h.z.test.", Proof::Bogus), true),
            (
                "an insecure NSEC3",
                beside("h.z.test.", Proof::Insecure),
                true,
            ),
            (
                "a verified NSEC3 of the parent zone",
                beside("h.test.", Proof::Secure),
                true,
            ),
            (
                "a verified NSEC3 of another zone",
                beside("h.y.test.", Proof::Secure),
                true,
            ),
            (
                "a verified NSEC3 further below the signer",
                beside("h.k.z.test.", Proof::Secure),
                true,
            ),
            (
                "two signers, a verified NSEC3 of one",
                answer(
                    vec![
                        sig(2, "z.test.", Proof::Secure),
                        sig(1, "test.", Proof::Secure),
                    ],
                    vec![nsec3("h.z.test.", Proof::Secure)],
                ),
                true,
            ),
            (
                "not a wildcard's signature",
                answer(vec![sig(3, "z.test.", Proof::Secure)], Vec::new()),
                false,
            ),
            (
                "a wildcard's signature that isn't verified",
                answer(vec![sig(2, "z.test.", Proof::Indeterminate)], Vec::new()),
                false,
            ),
        ];
        let got: Vec<(&str, bool)> = cases
            .iter()
            .map(|(what, msg, _)| (*what, nsec_wildcard_answer(msg)))
            .collect();
        let want: Vec<(&str, bool)> = cases
            .iter()
            .map(|(what, _, applies)| (*what, *applies))
            .collect();
        assert_eq!(got, want);
    }

    /// REQ: DNS-011 (RFC 4035 §5.3.4; ADR-188) — a wildcard CNAME at the question name, for a
    /// question of another type, is checked as the CNAME's own record set when no record of another
    /// name in the answer is made from a wildcard: its verified signatures, and the zone's NSEC for
    /// its next closer name. The rest of the chain are records of names that exist, and the chain
    /// ends in a record of the question's type (a chain that stops short, or loops, doesn't).
    #[test]
    #[allow(clippy::too_many_lines)]
    fn dns_011_wildcard_cname_is_checked_as_its_own_record_set() {
        use RecordType::{A, AAAA, CNAME as T_CNAME, NSEC as T_NSEC, RRSIG as T_RRSIG};
        use hickory_net::proto::dnssec::Algorithm;
        use hickory_net::proto::dnssec::rdata::{RRSIG, SigInput};
        use hickory_net::proto::rr::SerialNumber;
        use hickory_net::proto::rr::rdata::CNAME;
        let n = |s: &str| Name::from_ascii(s).unwrap();
        let secure = |name: &str, data: RData| {
            let mut r = Record::from_rdata(n(name), 300, data);
            r.proof = Proof::Secure;
            r
        };
        let sig = |name: &str, covered: RecordType, labels: u8, signer: &str| {
            let input = SigInput {
                type_covered: covered,
                algorithm: Algorithm::ED25519,
                num_labels: labels,
                original_ttl: 300,
                sig_expiration: SerialNumber::new(2),
                sig_inception: SerialNumber::new(1),
                key_tag: 1,
                signer_name: n(signer),
            };
            secure(
                name,
                RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(input, vec![0]))),
            )
        };
        let address = || RData::A(hickory_net::proto::rr::rdata::A::new(192, 0, 2, 1));
        let alias = |owner: &str, target: &str| secure(owner, RData::CNAME(CNAME(n(target))));
        let nsec = |owner: &str, next: &str| {
            let data = NSEC::new(n(next), [T_CNAME, T_RRSIG, T_NSEC]);
            secure(owner, RData::DNSSEC(DNSSECRData::NSEC(data)))
        };
        // `m.z.test. CNAME t.z.test.` from `*.z.test.` (two labels), then `t.z.test. A`, with `k`'s
        // NSEC up to `p`.
        let good = || {
            let mut msg = Message::response(0, OpCode::Query);
            msg.answers = vec![
                secure("m.z.test.", RData::CNAME(CNAME(n("t.z.test.")))),
                sig("m.z.test.", T_CNAME, 2, "z.test."),
                secure("t.z.test.", address()),
                sig("t.z.test.", A, 3, "z.test."),
            ];
            msg.authorities = vec![
                nsec("k.z.test.", "p.z.test."),
                sig("k.z.test.", T_NSEC, 3, "z.test."),
            ];
            msg
        };
        let name = n("m.z.test.");
        assert!(
            !wildcard_proven(&good(), &name, A),
            "not the question's one record set"
        );
        let checked = |what: &'static str, rtype: RecordType, change: &dyn Fn(&mut Message)| {
            let mut msg = good();
            change(&mut msg);
            (what, wildcard_cname_proven(&msg, &name, rtype))
        };
        let got = [
            checked("the CNAME with its proof", A, &|_| {}),
            checked("for another type", AAAA, &|msg| {
                let aaaa =
                    hickory_net::proto::rr::rdata::AAAA::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1);
                msg.answers[2] = secure("t.z.test.", RData::AAAA(aaaa));
                msg.answers[3] = sig("t.z.test.", AAAA, 3, "z.test.");
            }),
            checked("a type the chain doesn't end in", AAAA, &|_| {}),
            checked("the target's records left out", A, &|msg| {
                msg.answers.truncate(2);
            }),
            checked("a chain that stops after its second link", A, &|msg| {
                msg.answers.truncate(2);
                msg.answers[0] = alias("m.z.test.", "t1.z.test.");
                msg.answers.push(alias("t1.z.test.", "t2.z.test."));
                msg.answers.push(sig("t1.z.test.", T_CNAME, 3, "z.test."));
            }),
            checked("a chain of two links that ends in the type", A, &|msg| {
                msg.answers.truncate(2);
                msg.answers[0] = alias("m.z.test.", "t1.z.test.");
                msg.answers.push(alias("t1.z.test.", "t2.z.test."));
                msg.answers.push(sig("t1.z.test.", T_CNAME, 3, "z.test."));
                msg.answers.push(secure("t2.z.test.", address()));
                msg.answers.push(sig("t2.z.test.", A, 3, "z.test."));
            }),
            checked("a CNAME loop", A, &|msg| {
                msg.answers.truncate(2);
                msg.answers.push(alias("t.z.test.", "m.z.test."));
                msg.answers.push(sig("t.z.test.", T_CNAME, 3, "z.test."));
            }),
            checked("a CNAME loop with an address beside it", A, &|msg| {
                msg.answers.push(alias("t.z.test.", "m.z.test."));
                msg.answers.push(sig("t.z.test.", T_CNAME, 3, "z.test."));
            }),
            checked("a second signature that isn't verified", A, &|msg| {
                let mut extra = sig("m.z.test.", T_CNAME, 1, "test.");
                extra.proof = Proof::Indeterminate;
                msg.answers.push(extra);
            }),
            checked("a question for the CNAME itself", T_CNAME, &|_| {}),
            checked("the target made from a wildcard", A, &|msg| {
                msg.answers[3] = sig("t.z.test.", A, 2, "z.test.");
            }),
            checked("no NSEC", A, &|msg| msg.authorities.clear()),
            checked("the NSEC doesn't cover the next closer name", A, &|msg| {
                msg.authorities[0] = nsec("k.z.test.", "l.z.test.");
            }),
            checked("another record at the name", A, &|msg| {
                msg.answers.push(secure("m.z.test.", address()));
            }),
            checked("the CNAME isn't verified", A, &|msg| {
                msg.answers[0].proof = Proof::Bogus;
            }),
            checked("its signature isn't verified", A, &|msg| {
                msg.answers[1].proof = Proof::Indeterminate;
            }),
            checked("not a wildcard's CNAME", A, &|msg| {
                msg.answers[1] = sig("m.z.test.", T_CNAME, 3, "z.test.");
            }),
        ];
        let want = [
            ("the CNAME with its proof", true),
            ("for another type", true),
            ("a type the chain doesn't end in", false),
            ("the target's records left out", false),
            ("a chain that stops after its second link", false),
            ("a chain of two links that ends in the type", true),
            ("a CNAME loop", false),
            ("a CNAME loop with an address beside it", false),
            ("a second signature that isn't verified", true),
            ("a question for the CNAME itself", false),
            ("the target made from a wildcard", false),
            ("no NSEC", false),
            ("the NSEC doesn't cover the next closer name", false),
            ("another record at the name", false),
            ("the CNAME isn't verified", false),
            ("its signature isn't verified", false),
            ("not a wildcard's CNAME", false),
        ];
        assert_eq!(got, want);
    }

    /// REQ: DNS-011 (ADR-098) — only a delegation's NSEC or NSEC3 (NS without SOA or DS)
    /// proves a zone unsigned: not the NSEC of an ordinary name inside a signed zone, nor
    /// another name's.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn dns_011_ds_denial_must_show_a_cut() {
        use RecordType::{A, DS, NS, NSEC as T_NSEC, NSEC3 as T_NSEC3, RRSIG, SOA};
        use hickory_net::proto::dnssec::Nsec3HashAlgorithm;
        use hickory_net::proto::dnssec::rdata::{NSEC, NSEC3};
        let apex = Name::from_ascii("child.example.").unwrap();
        let nsec = |owner: &str, types: &[RecordType]| {
            let next = Name::from_ascii("z.example.").unwrap();
            let data = RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(next, types.iter().copied())));
            let mut r = Record::from_rdata(Name::from_ascii(owner).unwrap(), 300, data);
            r.proof = Proof::Secure;
            r
        };
        assert!(denies_ds_at_cut(
            &[nsec("child.example.", &[NS, RRSIG, T_NSEC])],
            &apex
        ));
        assert!(
            !denies_ds_at_cut(&[nsec("child.example.", &[A, RRSIG, T_NSEC])], &apex),
            "a name inside the zone, not a cut"
        );
        assert!(
            !denies_ds_at_cut(&[nsec("child.example.", &[NS, SOA, T_NSEC])], &apex),
            "the child's own NSEC"
        );
        assert!(
            !denies_ds_at_cut(&[nsec("child.example.", &[NS, DS, T_NSEC])], &apex),
            "a signed delegation"
        );
        assert!(
            !denies_ds_at_cut(&[nsec("other.example.", &[NS, T_NSEC])], &apex),
            "another owner"
        );
        // NSEC3: the owner is the hash of the apex.
        let salt = b"\xab\xcd";
        let hash = Nsec3HashAlgorithm::SHA1.hash(salt, &apex, 5).unwrap();
        let owner = Name::from_ascii(format!("{}.example.", base32hex(hash.as_ref()))).unwrap();
        let nsec3 = |owner: &Name, types: &[RecordType]| {
            let n = NSEC3::try_new(
                Nsec3HashAlgorithm::SHA1,
                false,
                5,
                salt.to_vec(),
                vec![0; 20],
                types.iter().copied(),
            )
            .unwrap();
            let mut r =
                Record::from_rdata(owner.clone(), 300, RData::DNSSEC(DNSSECRData::NSEC3(n)));
            r.proof = Proof::Secure;
            r
        };
        assert!(denies_ds_at_cut(
            &[nsec3(&owner, &[NS, RRSIG, T_NSEC3])],
            &apex
        ));
        assert!(!denies_ds_at_cut(
            &[nsec3(&owner, &[A, RRSIG, T_NSEC3])],
            &apex
        ));
        let wrong = Name::from_ascii("0123456789abcdefghijklmnopqrstuv.example.").unwrap();
        assert!(
            !denies_ds_at_cut(&[nsec3(&wrong, &[NS, T_NSEC3])], &apex),
            "another name's hash"
        );
    }

    /// REQ: DNS-011 (ADR-098) — RFC 5155 §8.6: in an Opt-Out zone, a DS NODATA with the
    /// closest-encloser proof (parent matched) and an Opt-Out NSEC3 covering the apex proves an
    /// unsigned delegation; every part of that proof is required.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn dns_011_ds_denial_by_nsec3_opt_out() {
        use RecordType::{NS, NSEC3 as T_NSEC3, RRSIG, SOA};
        use hickory_net::proto::dnssec::Nsec3HashAlgorithm;
        use hickory_net::proto::dnssec::rdata::NSEC3;
        let salt: &[u8] = b"";
        let apex = Name::from_ascii("smithsonianmag.org.").unwrap();
        let parent = Name::from_ascii("org.").unwrap();
        let h = |n: &Name| Nsec3HashAlgorithm::SHA1.hash(salt, n, 0).unwrap();
        let (apex_h, parent_h) = (h(&apex), h(&parent));
        // A raw hash next to `apex`'s, one step either way (the span that covers it).
        let step = |d: &[u8], up: bool| {
            let mut v = d.to_vec();
            for b in v.iter_mut().rev() {
                if up {
                    *b = b.wrapping_add(1);
                    if *b != 0 {
                        break;
                    }
                } else {
                    *b = b.wrapping_sub(1);
                    if *b != 0xff {
                        break;
                    }
                }
            }
            v
        };
        let rec = |owner_hash: &[u8], next: Vec<u8>, opt_out: bool, types: &[RecordType], proof| {
            let n = NSEC3::try_new(
                Nsec3HashAlgorithm::SHA1,
                opt_out,
                0,
                salt.to_vec(),
                next,
                types.iter().copied(),
            )
            .unwrap();
            let owner = Name::from_ascii(format!("{}.org.", base32hex(owner_hash))).unwrap();
            let mut r = Record::from_rdata(owner, 300, RData::DNSSEC(DNSSECRData::NSEC3(n)));
            r.proof = proof;
            r
        };
        let below = step(apex_h.as_ref(), false);
        let above = step(apex_h.as_ref(), true);
        // The parent's own NSEC3 (the closest encloser): without Opt-Out, and with a span that
        // ends at the next hash, so that it covers neither name here whatever their hashes are.
        let encloser_next = step(parent_h.as_ref(), true);
        let encloser = rec(
            parent_h.as_ref(),
            encloser_next.clone(),
            false,
            &[NS, SOA, RRSIG, T_NSEC3],
            Proof::Secure,
        );
        for name in [&apex, &Name::from_ascii("other.org.").unwrap()] {
            assert!(
                !hash_range_covers(parent_h.as_ref(), &encloser_next, h(name).as_ref()),
                "the encloser alone covers {name}"
            );
        }
        assert!(
            !denies_ds_by_opt_out(std::slice::from_ref(&encloser), &apex),
            "the encloser alone is no proof"
        );
        let covering = |opt_out, proof| rec(&below, above.clone(), opt_out, &[NS], proof);

        assert!(
            denies_ds_by_opt_out(&[encloser.clone(), covering(true, Proof::Secure)], &apex),
            "closest encloser + opt-out span: an unsigned delegation"
        );
        assert!(
            !denies_ds_by_opt_out(&[encloser.clone(), covering(false, Proof::Secure)], &apex),
            "a covering NSEC3 without Opt-Out proves the name doesn't exist, not an unsigned cut"
        );
        assert!(
            !denies_ds_by_opt_out(&[covering(true, Proof::Secure)], &apex),
            "no closest-encloser proof"
        );
        assert!(
            !denies_ds_by_opt_out(&[encloser.clone(), covering(true, Proof::Bogus)], &apex),
            "the span must validate"
        );
        let elsewhere = rec(&above, step(&above, true), true, &[NS], Proof::Secure);
        assert!(
            !denies_ds_by_opt_out(&[encloser.clone(), elsewhere], &apex),
            "an opt-out span that doesn't cover the apex"
        );
        assert!(
            !denies_ds_by_opt_out(
                &[encloser, covering(true, Proof::Secure)],
                &Name::from_ascii("other.org.").unwrap()
            ),
            "another name's span"
        );
    }

    /// REQ: DNS-011 (ADR-098, ADR-184) — a span covers the hashes strictly between its owner's
    /// and the next owner's, compared as bytes; the chain's last NSEC3 wraps around to the
    /// first.
    #[test]
    fn dns_011_hash_range_covers() {
        assert!(hash_range_covers(&[0xf0], &[0x10], &[0xf5]));
        assert!(hash_range_covers(&[0xf0], &[0x10], &[0x05]));
        assert!(!hash_range_covers(&[0xf0], &[0x10], &[0x50]));
        assert!(hash_range_covers(&[0x10], &[0xf0], &[0x50]));
        assert!(
            !hash_range_covers(&[0x10], &[0xf0], &[0x10]),
            "the owner itself isn't covered"
        );
        assert!(
            !hash_range_covers(&[0x10], &[0xf0], &[0xf0]),
            "nor the next owner"
        );
        // A chain of one record covers every hash but its own.
        assert!(hash_range_covers(&[0x10], &[0x10], &[0x50]));
        assert!(!hash_range_covers(&[0x10], &[0x10], &[0x10]));
        assert!(
            !hash_range_covers(&[0x10], &[0xf0], &[0x50, 0]),
            "hashes of another length"
        );
    }

    /// REQ: DNS-011 (ADR-098) — the depth limit is indeterminate; other errors stay bogus.
    #[test]
    fn dns_011_depth_limit_is_indeterminate() {
        assert_eq!(
            error_verdict(&NetError::from("exceeded max validation depth")),
            Verdict::Indeterminate
        );
        assert_eq!(
            error_verdict(&NetError::from("rrsig validation failed")),
            Verdict::Bogus
        );
    }
}

/// REQ: DNS-011 (ADR-195) — when an answer reaches its question ([`reaches`], [`nodata_proven`]),
/// on records built by hand, each with the proof the validating handle would have given it.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod chain_tests {
    use super::*;
    use RecordType::{A, AAAA, ANY, CNAME as T_CNAME, DS as T_DS, NS, NSEC as T_NSEC, RRSIG};
    use hickory_net::proto::dnssec::rdata::DS;
    use hickory_net::proto::dnssec::{Algorithm, DigestType, Nsec3HashAlgorithm};
    use hickory_net::proto::rr::rdata;

    fn n(s: &str) -> Name {
        Name::from_ascii(s).unwrap()
    }

    fn secure(owner: &str, data: RData) -> Record {
        let mut r = Record::from_rdata(n(owner), 300, data);
        r.proof = Proof::Secure;
        r
    }

    fn alias(owner: &str, target: &str) -> Record {
        secure(owner, RData::CNAME(rdata::CNAME(n(target))))
    }

    fn address(owner: &str) -> Record {
        secure(owner, RData::A(rdata::A::new(192, 0, 2, 1)))
    }

    /// A DNAME as hickory reads one from the wire (it has no type of its own for it).
    fn dname(owner: &str, target: &str) -> Record {
        let mut wire = Vec::new();
        for label in target.split('.').filter(|l| !l.is_empty()) {
            wire.push(u8::try_from(label.len()).unwrap());
            wire.extend_from_slice(label.as_bytes());
        }
        wire.push(0);
        let data = RData::Unknown {
            code: RecordType::DNAME,
            rdata: rdata::NULL::with(wire),
        };
        secure(owner, data)
    }

    /// A verified NSEC owned by `owner` listing `types`.
    fn nsec(owner: &str, types: &[RecordType]) -> Record {
        let data = NSEC::new(n("zz.example.net."), types.iter().copied());
        secure(owner, RData::DNSSEC(DNSSECRData::NSEC(data)))
    }

    /// A verified NSEC3 under `zone` owned by `hashed`'s hash (SHA-1, no salt, `iterations`),
    /// listing `types`.
    fn nsec3(zone: &str, hashed: &str, types: &[RecordType], iterations: u16) -> Record {
        let hash = Nsec3HashAlgorithm::SHA1
            .hash(&[], &n(hashed), iterations)
            .unwrap()
            .as_ref()
            .to_vec();
        let data = NSEC3::try_new(
            Nsec3HashAlgorithm::SHA1,
            false,
            iterations,
            Vec::new(),
            vec![0xff; 20],
            types.iter().copied(),
        )
        .unwrap();
        let owner = format!("{}.{zone}", base32hex(&hash));
        secure(&owner, RData::DNSSEC(DNSSECRData::NSEC3(data)))
    }

    fn question(name: &str, qtype: RecordType) -> Question {
        Question {
            name: NameBuf::from_presentation(name).unwrap(),
            qtype: u16::from(qtype),
            qclass: 1,
            dnssec_ok: true,
            checking_disabled: true,
            client_subnet: 0,
        }
    }

    /// `www.example.test.` to `cdn.example.test.` to `lb.example.net.`, which has an address. The
    /// signatures aren't looked at (each record carries its proof), so there are none.
    fn chain() -> Message {
        let mut m = Message::response(0, OpCode::Query);
        m.answers = vec![
            alias("www.example.test.", "cdn.example.test."),
            alias("cdn.example.test.", "lb.example.net."),
            address("lb.example.net."),
        ];
        m
    }

    /// REQ: DNS-011 (ADR-195) — an answer reaches its question when the CNAME chain from the name
    /// (the name itself without one) ends, without a loop, in a record of the asked type, or
    /// (NOERROR) at a name whose own verified NSEC or NSEC3 record lists neither the type nor CNAME
    /// and isn't a delegation's; a question for NSEC needs that type at the name, one for CNAME a
    /// CNAME there, one for DS a DS or a CNAME there, and one for ANY a record there other than a
    /// signature; an empty answer section (a denial) has nothing to check.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn dns_011_cname_answer_reaches_the_question() {
        let www = n("www.example.test.");
        let checked = |what: &'static str, qtype: RecordType, change: &dyn Fn(&mut Message)| {
            let mut m = chain();
            change(&mut m);
            let q = question("www.example.test.", qtype);
            (what, reaches_question(&m, &www, &q))
        };
        // The chain without the address at its end: it stops at `lb.example.net.`.
        let ends_at_lb = |m: &mut Message| {
            m.answers.truncate(2);
        };
        let got = [
            checked("a chain to an address", A, &|_| {}),
            checked("the first CNAME alone", A, &|m| m.answers.truncate(1)),
            checked("without the second link", A, &|m| {
                m.answers.remove(1);
            }),
            checked("without the last name's address", A, &ends_at_lb),
            checked("another type at the last name", AAAA, &|_| {}),
            checked("a loop", A, &|m| {
                m.answers[2] = alias("lb.example.net.", "www.example.test.");
            }),
            checked("a loop with an address beside it", A, &|m| {
                m.answers
                    .push(alias("lb.example.net.", "www.example.test."));
            }),
            checked("a question for the CNAME", T_CNAME, &|m| {
                m.answers.truncate(1);
            }),
            checked("a question for DS", T_DS, &|m| m.answers.truncate(1)),
            checked("a question for ANY", ANY, &|m| m.answers.truncate(1)),
            checked("no CNAME at the question name", A, &|m| {
                m.answers = vec![alias("other.example.test.", "lb.example.net.")];
            }),
            checked("an address at the question name", A, &|m| {
                m.answers = vec![address("www.example.test.")];
            }),
            checked(
                "a DNAME and the CNAME made from it, to an address",
                A,
                &|m| {
                    m.answers = vec![
                        dname("example.test.", "example.org."),
                        alias("www.example.test.", "www.example.org."),
                        address("www.example.org."),
                    ];
                },
            ),
            checked("a DNAME and the CNAME made from it alone", A, &|m| {
                m.answers = vec![
                    dname("example.test.", "example.org."),
                    alias("www.example.test.", "www.example.org."),
                ];
            }),
            checked("the last name's NSEC without the type", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec("lb.example.net.", &[AAAA, RRSIG, T_NSEC])];
            }),
            checked("the last name's NSEC, not verified", A, &|m| {
                ends_at_lb(m);
                let mut r = nsec("lb.example.net.", &[AAAA, RRSIG, T_NSEC]);
                r.proof = Proof::Indeterminate;
                m.authorities = vec![r];
            }),
            checked("the last name's NSEC with the type", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec("lb.example.net.", &[A, RRSIG, T_NSEC])];
            }),
            checked("the last name's NSEC with a CNAME", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec("lb.example.net.", &[T_CNAME, RRSIG, T_NSEC])];
            }),
            checked("the last name's NSEC is a delegation's", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec("lb.example.net.", &[NS, RRSIG, T_NSEC])];
            }),
            checked("another name's NSEC", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec("cdn.example.test.", &[AAAA, RRSIG, T_NSEC])];
            }),
            checked("the last name's NSEC in an NXDOMAIN", A, &|m| {
                ends_at_lb(m);
                m.metadata.response_code = ResponseCode::NXDomain;
                m.authorities = vec![nsec("lb.example.net.", &[AAAA, RRSIG, T_NSEC])];
            }),
            checked("the last name's NSEC3 without the type", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec3("example.net.", "lb.example.net.", &[AAAA, RRSIG], 0)];
            }),
            checked("another name's NSEC3", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec3("example.net.", "cdn.example.net.", &[AAAA, RRSIG], 0)];
            }),
            checked("the last name's hash under another zone", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec3("example.test.", "lb.example.net.", &[AAAA, RRSIG], 0)];
            }),
            checked("the last name's NSEC3 with the type", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec3("example.net.", "lb.example.net.", &[A, RRSIG], 0)];
            }),
            checked("the last name's NSEC3 with 101 iterations", A, &|m| {
                ends_at_lb(m);
                m.authorities = vec![nsec3(
                    "example.net.",
                    "lb.example.net.",
                    &[AAAA, RRSIG],
                    101,
                )];
            }),
            checked("an unsigned SOA only", A, &|m| {
                ends_at_lb(m);
                let soa = rdata::SOA::new(
                    n("ns.example.net."),
                    n("admin.example.net."),
                    1,
                    1800,
                    900,
                    604_800,
                    300,
                );
                let mut r = secure("example.net.", RData::SOA(soa));
                r.proof = Proof::Insecure;
                m.authorities = vec![r];
            }),
            checked("an empty answer section", A, &|m| m.answers.clear()),
            checked("an empty answer section, an NXDOMAIN", A, &|m| {
                m.answers.clear();
                m.metadata.response_code = ResponseCode::NXDomain;
            }),
            checked("the zone's SOA alone in the answer section", A, &|m| {
                let soa = rdata::SOA::new(
                    n("ns.example.test."),
                    n("admin.example.test."),
                    1,
                    1800,
                    900,
                    604_800,
                    300,
                );
                m.answers = vec![secure("example.test.", RData::SOA(soa))];
                m.authorities = vec![nsec3("example.test.", "a.example.test.", &[A, RRSIG], 0)];
            }),
            checked("a DNAME alone", A, &|m| {
                m.answers = vec![dname("example.test.", "example.org.")];
            }),
            checked(
                "the name's NSEC without the type, another name beside it",
                A,
                &|m| {
                    m.answers = vec![address("other.example.test.")];
                    m.authorities = vec![nsec("www.example.test.", &[AAAA, RRSIG, T_NSEC])];
                },
            ),
            checked("a question for NSEC with the name's NSEC", T_NSEC, &|m| {
                m.answers = vec![nsec("www.example.test.", &[T_CNAME, RRSIG, T_NSEC])];
            }),
            checked("a question for NSEC with the CNAME alone", T_NSEC, &|m| {
                m.answers.truncate(1);
            }),
            checked(
                "a question for the CNAME, another name's address alone",
                T_CNAME,
                &|m| {
                    m.answers = vec![address("lb.example.net.")];
                },
            ),
            checked("a question for DS with its DS", T_DS, &|m| {
                let ds = DS::new(1, Algorithm::ED25519, DigestType::SHA256, vec![0; 32]);
                m.answers = vec![secure(
                    "www.example.test.",
                    RData::DNSSEC(DNSSECRData::DS(ds)),
                )];
            }),
            checked(
                "a question for DS, another name's address alone",
                T_DS,
                &|m| {
                    m.answers = vec![address("lb.example.net.")];
                },
            ),
            checked(
                "a question for ANY with an address at the name",
                ANY,
                &|m| {
                    m.answers = vec![address("www.example.test.")];
                },
            ),
            checked(
                "a question for ANY, signatures alone at the name",
                ANY,
                &|m| {
                    let sig = RData::Unknown {
                        code: RRSIG,
                        rdata: rdata::NULL::with(vec![0; 4]),
                    };
                    m.answers = vec![secure("www.example.test.", sig)];
                },
            ),
            checked(
                "a question for ANY, another name's address alone",
                ANY,
                &|m| {
                    m.answers = vec![address("lb.example.net.")];
                },
            ),
            checked("the address before the CNAMEs", A, &|m| m.answers.reverse()),
            checked("names in another case", A, &|m| {
                m.answers = vec![
                    alias("WWW.Example.Test.", "CDN.example.test."),
                    alias("cdn.EXAMPLE.test.", "lb.example.net."),
                    address("LB.Example.Net."),
                ];
            }),
        ];
        let want = [
            ("a chain to an address", true),
            ("the first CNAME alone", false),
            ("without the second link", false),
            ("without the last name's address", false),
            ("another type at the last name", false),
            ("a loop", false),
            ("a loop with an address beside it", false),
            ("a question for the CNAME", true),
            ("a question for DS", true),
            ("a question for ANY", true),
            ("no CNAME at the question name", false),
            ("an address at the question name", true),
            ("a DNAME and the CNAME made from it, to an address", true),
            ("a DNAME and the CNAME made from it alone", false),
            ("the last name's NSEC without the type", true),
            ("the last name's NSEC, not verified", false),
            ("the last name's NSEC with the type", false),
            ("the last name's NSEC with a CNAME", false),
            ("the last name's NSEC is a delegation's", false),
            ("another name's NSEC", false),
            ("the last name's NSEC in an NXDOMAIN", false),
            ("the last name's NSEC3 without the type", true),
            ("another name's NSEC3", false),
            ("the last name's hash under another zone", false),
            ("the last name's NSEC3 with the type", false),
            ("the last name's NSEC3 with 101 iterations", false),
            ("an unsigned SOA only", false),
            ("an empty answer section", true),
            ("an empty answer section, an NXDOMAIN", true),
            ("the zone's SOA alone in the answer section", false),
            ("a DNAME alone", false),
            (
                "the name's NSEC without the type, another name beside it",
                true,
            ),
            ("a question for NSEC with the name's NSEC", true),
            ("a question for NSEC with the CNAME alone", false),
            (
                "a question for the CNAME, another name's address alone",
                false,
            ),
            ("a question for DS with its DS", true),
            ("a question for DS, another name's address alone", false),
            ("a question for ANY with an address at the name", true),
            ("a question for ANY, signatures alone at the name", false),
            ("a question for ANY, another name's address alone", false),
            ("the address before the CNAMEs", true),
            ("names in another case", true),
        ];
        assert_eq!(got, want);
    }

    /// REQ: DNS-011 (ADR-195) — only a secure verdict changes: an answer whose chain doesn't reach
    /// the question is indeterminate when its records are all secure; an insecure, bogus or
    /// indeterminate verdict stays as it is, and so does any verdict of an answer whose chain
    /// reaches the question.
    #[test]
    fn dns_011_only_a_secure_verdict_of_a_chain_that_stops_short_changes() {
        use Verdict::{Bogus, Indeterminate, Insecure, Secure};
        let www = n("www.example.test.");
        let q = question("www.example.test.", A);
        let mut short = chain();
        short.answers.truncate(1);
        let got: Vec<_> = [Secure, Insecure, Bogus, Indeterminate]
            .into_iter()
            .map(|v| {
                (
                    v,
                    reached_verdict(v, &mut short.clone(), &www, &q),
                    reached_verdict(v, &mut chain(), &www, &q),
                )
            })
            .collect();
        let want = vec![
            (Secure, Indeterminate, Secure),
            (Insecure, Insecure, Insecure),
            (Bogus, Bogus, Bogus),
            (Indeterminate, Indeterminate, Indeterminate),
        ];
        assert_eq!(got, want);
    }

    /// REQ: DNS-011 (ADR-195) — an answer made indeterminate here keeps each record of its answer
    /// section at 300 s at most: longer TTLs are lowered to 300 s, a shorter one and the authority
    /// section are left as they are. Every other verdict, and an answer that reaches its question,
    /// leave the message as it was, byte for byte.
    #[test]
    fn dns_011_an_answer_that_does_not_reach_its_question_is_kept_300_s_at_most() {
        use Verdict::{Bogus, Indeterminate, Insecure, Secure};
        let www = n("www.example.test.");
        let q = question("www.example.test.", A);
        // `m`, each answer record with TTL `answer`, and an SOA in the authority section with 3600.
        let with_ttls = |mut m: Message, answer: u32| {
            for r in &mut m.answers {
                r.ttl = answer;
            }
            let soa = rdata::SOA::new(
                n("ns.example.net."),
                n("admin.example.net."),
                1,
                1800,
                900,
                604_800,
                300,
            );
            let mut r = Record::from_rdata(n("example.net."), 3600, RData::SOA(soa));
            r.proof = Proof::Insecure;
            m.authorities = vec![r];
            m
        };
        let short = |answer: u32| {
            let mut m = chain();
            m.answers.truncate(1);
            with_ttls(m, answer)
        };
        let ttls = |records: &[Record]| records.iter().map(|r| r.ttl).collect::<Vec<_>>();
        let capped = |mut m: Message| {
            let v = reached_verdict(Secure, &mut m, &www, &q);
            (v, ttls(&m.answers), ttls(&m.authorities))
        };
        assert_eq!(
            capped(short(3600)),
            (Indeterminate, vec![300], vec![3600]),
            "a longer TTL is lowered"
        );
        assert_eq!(
            capped(short(120)),
            (Indeterminate, vec![120], vec![3600]),
            "a shorter one is left as it is"
        );
        // Byte for byte unchanged: any other verdict, and a secure answer that reaches its question.
        let cases = [
            (Insecure, short(3600)),
            (Bogus, short(3600)),
            (Indeterminate, short(3600)),
            (Secure, with_ttls(chain(), 3600)),
        ];
        for (v, before) in cases {
            let mut m = before.clone();
            assert_eq!(reached_verdict(v, &mut m, &www, &q), v);
            assert_eq!(m.to_vec().unwrap(), before.to_vec().unwrap(), "{v:?}");
        }
    }
}

/// REQ: DNS-011 (ADR-098, ADR-184) — what a DS answer proves ([`ds_denial_verdict`]), on
/// records built by hand. NSEC3 records use SHA-1 with no salt and no extra iterations (as
/// `.com` and `.org` do) unless a test says otherwise; each carries the proof the validating
/// handle would have given it.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "dnssec_ds_proof_tests.rs"]
mod ds_proof_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: DNS-011 (T9.8) — both root KSKs are trusted: KSK-2017 (20326) and KSK-2024
    /// (38696), so the root's key rollover doesn't break validation.
    #[test]
    fn dns_011_root_trust_anchors() {
        use hickory_net::proto::dnssec::PublicKey as _;
        let anchors = TrustAnchors::default();
        let mut tags = Vec::new();
        for i in 0..anchors.len() {
            let key = anchors.get(i).unwrap();
            // DNSKEY RDATA: flags 257 (KSK), protocol 3, algorithm 8, the key.
            let mut rdata = vec![1, 1, 3, 8];
            rdata.extend_from_slice(key.public_bytes());
            // RFC 4034 Appendix B.
            let mut ac: u32 = 0;
            for (i, b) in rdata.iter().enumerate() {
                ac += if i % 2 == 0 {
                    u32::from(*b) << 8
                } else {
                    u32::from(*b)
                };
            }
            ac += (ac >> 16) & 0xFFFF;
            tags.push(ac & 0xFFFF);
        }
        tags.sort_unstable();
        assert_eq!(tags, vec![20326, 38696]);
    }

    /// REQ: DNS-011 (T9.8) — anchors from a file replace the built-in ones; a bad file
    /// doesn't.
    #[test]
    fn dns_011_trust_anchors_file() {
        use hickory_net::proto::dnssec::PublicKey as _;
        fn b64(data: &[u8]) -> String {
            const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut s = String::new();
            for c in data.chunks(3) {
                let n = (u32::from(c[0]) << 16)
                    | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                    | u32::from(*c.get(2).unwrap_or(&0));
                for i in 0..4 {
                    if i <= c.len() {
                        s.push(char::from(T[((n >> (18 - 6 * i)) & 63) as usize]));
                    } else {
                        s.push('=');
                    }
                }
            }
            s
        }
        let ksk2024 = TrustAnchors::default()
            .get(1)
            .unwrap()
            .public_bytes()
            .to_vec();
        let dir = std::env::temp_dir().join(format!("tt-anchors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("root.key");
        std::fs::write(
            &good,
            format!(". 172800 IN DNSKEY 257 3 8 {}\n", b64(&ksk2024)),
        )
        .unwrap();
        let stats = Arc::new(Stats::default());
        let built_in = Validator::new(&[], Arc::clone(&stats));
        let v = Validator::new(&[], Arc::clone(&stats)).with_anchors_file(good.to_str());
        assert_eq!(v.anchor_count(), 1);
        // REQ: DNS-011, DNS-009 — the anchors in use, as a reload compares them.
        assert_eq!(
            v.trust_anchor_keys(),
            [AnchorKey {
                owner: ".".to_owned(),
                algorithm: 8,
                key: ksk2024.clone(),
            }]
        );
        assert_eq!(built_in.trust_anchor_keys().len(), 2);
        let bad = dir.join("bad.key");
        std::fs::write(&bad, "not a zone file").unwrap();
        let v = Validator::new(&[], Arc::clone(&stats)).with_anchors_file(bad.to_str());
        assert_eq!(v.anchor_count(), 2, "the built-in anchors stay");
        assert_eq!(v.trust_anchor_keys(), built_in.trust_anchor_keys());
        let v = Validator::new(&[], stats).with_anchors_file(Some("/nonexistent/root.key"));
        assert_eq!(v.anchor_count(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// REQ: DNS-011 (T9.8) — `config check` warns when the trust anchors file holds keys of names
    /// other than the root, and names them once each; a file of root keys only, one that doesn't
    /// parse and one that can't be read get no warning.
    #[test]
    fn dns_011_config_check_warns_of_trust_anchors_of_other_names() {
        // An Ed25519 key (algorithm 15) of 32 bytes of 0x11: it parses.
        let line = |owner: &str| {
            format!(
                "{owner} 3600 IN DNSKEY 257 3 15 {}ERE=\n",
                "ERER".repeat(10)
            )
        };
        let dir = std::env::temp_dir().join(format!("tt-anchor-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: String| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p.to_str().unwrap().to_owned()
        };
        let root = file("root.key", line("."));
        let mixed = file(
            "mixed.key",
            format!("{}{}{}", line("."), line("Example."), line("example.")),
        );
        let other = file("other.key", line("b.example."));
        let junk = file("junk.key", "not a zone file".to_owned());
        assert_eq!(trust_anchors_file_warnings(&root), Vec::<String>::new());
        let w = trust_anchors_file_warnings(&mixed);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains(&format!("`{mixed}`"))
                && w[0].contains("(`example.`)")
                && w[0].contains("names other than the root"),
            "{w:?}"
        );
        let w = trust_anchors_file_warnings(&other);
        assert!(w.len() == 1 && w[0].contains("`b.example.`"), "{w:?}");
        assert_eq!(trust_anchors_file_warnings(&junk), Vec::<String>::new());
        assert_eq!(
            trust_anchors_file_warnings("/nonexistent/root.key"),
            Vec::<String>::new()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// REQ: DNS-011 (ADR-217) — every question a group handle sends sets DO and CD and carries no
    /// client subnet, so the question cache's key (name, type, class) leaves out nothing that
    /// changes the answer; and only NS, DS, DNSKEY and SOA questions of class IN are kept.
    #[test]
    fn dns_011_validator_questions_set_do_and_cd_without_a_client_subnet() {
        use wayline_proto::rtype;
        let name = NameBuf::from_presentation("example.com").unwrap();
        for qtype in [rtype::NS, rtype::DS, rtype::DNSKEY, rtype::SOA, rtype::A] {
            let q = validator_question(name, qtype, 1);
            assert!(
                q.name == name
                    && (q.qtype, q.qclass) == (qtype, 1)
                    && q.dnssec_ok
                    && q.checking_disabled
                    && q.client_subnet == 0,
                "{qtype}: {q:?}"
            );
        }
        let kept: Vec<bool> = [
            (rtype::NS, 1),
            (rtype::DS, 1),
            (rtype::DNSKEY, 1),
            (rtype::SOA, 1),
            (rtype::A, 1),
            (rtype::CNAME, 1),
            (rtype::DS, 3),
        ]
        .into_iter()
        .map(|(t, c)| keeps(t, c))
        .collect();
        assert_eq!(kept, [true, true, true, true, false, false, false]);
    }

    /// REQ: DNS-013 (T9.8) — why a bogus answer failed, from its signatures.
    #[test]
    fn dns_013_bogus_reasons() {
        // A response for example.com A: one A record and, optionally, an RRSIG with the given
        // expiration and inception.
        let msg = |sig: Option<(u32, u32)>| {
            let mut m = vec![
                0,
                1,
                0x81,
                0x80,
                0,
                1,
                0,
                if sig.is_some() { 2 } else { 1 },
                0,
                0,
                0,
                0,
            ];
            let name = [
                7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0,
            ];
            m.extend(name);
            m.extend([0, 1, 0, 1]);
            m.extend([0xC0, 12, 0, 1, 0, 1, 0, 0, 1, 0, 0, 4, 10, 0, 0, 1]);
            if let Some((exp, inc)) = sig {
                let mut rd = vec![0, 1, 8, 2, 0, 0, 1, 0];
                rd.extend(exp.to_be_bytes());
                rd.extend(inc.to_be_bytes());
                rd.extend([0x12, 0x34]);
                rd.extend(name);
                rd.extend([0xAA; 8]);
                m.extend([0xC0, 12, 0, 46, 0, 1, 0, 0, 1, 0]);
                m.extend(u16::try_from(rd.len()).unwrap().to_be_bytes());
                m.extend(rd);
            }
            m
        };
        let now = 1_791_300_000u32;
        assert_eq!(
            bogus_reason(&msg(None), now),
            wayline_proto::ede::RRSIGS_MISSING
        );
        assert_eq!(
            bogus_reason(&msg(Some((now - 10, now - 1000))), now),
            wayline_proto::ede::SIGNATURE_EXPIRED
        );
        assert_eq!(
            bogus_reason(&msg(Some((now + 1000, now + 10))), now),
            wayline_proto::ede::SIGNATURE_NOT_YET_VALID
        );
        assert_eq!(
            bogus_reason(&msg(Some((now + 1000, now - 1000))), now),
            wayline_proto::ede::DNSSEC_BOGUS
        );
        // Serial arithmetic: an expiration just past the 32-bit wrap is still in the future.
        assert_eq!(
            bogus_reason(&msg(Some((5, u32::MAX - 100))), u32::MAX - 10),
            wayline_proto::ede::DNSSEC_BOGUS
        );
        assert_eq!(
            bogus_reason(b"junk", now),
            wayline_proto::ede::DNSSEC_BOGUS
        );
    }
    use hickory_net::proto::rr::{RData, Record, rdata};

    fn rec(name: &str, data: RData, proof: Proof) -> Record {
        let mut r = Record::from_rdata(Name::from_ascii(name).unwrap(), 300, data);
        r.proof = proof;
        r
    }

    fn a(proof: Proof) -> Record {
        rec("example.com.", RData::A(rdata::A::new(192, 0, 2, 1)), proof)
    }

    // REQ: DNS-011 — the verdict is the weakest proof among the answers.
    #[test]
    fn dns_011_the_weakest_answer_decides() {
        let mut m = Message::response(1, hickory_net::proto::op::OpCode::Query);
        m.answers = vec![a(Proof::Secure), a(Proof::Secure)];
        assert_eq!(verdict(&m), Verdict::Secure);
        m.answers.push(a(Proof::Insecure));
        assert_eq!(verdict(&m), Verdict::Insecure);
        m.answers.push(a(Proof::Bogus));
        assert_eq!(verdict(&m), Verdict::Bogus);
        // Negative answers are judged by their proofs in the authority section.
        let mut n = Message::response(2, hickory_net::proto::op::OpCode::Query);
        n.authorities = vec![a(Proof::Secure)];
        assert_eq!(verdict(&n), Verdict::Secure);
        let empty = Message::response(3, hickory_net::proto::op::OpCode::Query);
        assert_eq!(
            verdict(&empty),
            Verdict::Insecure,
            "nothing to prove anything with"
        );
    }

    // REQ: DNS-011 — the validator's record sets come back in any order; the answer is
    // served in resolution order (glibc drops addresses that come before their CNAME).
    #[test]
    fn dns_011_answers_follow_the_cname_chain() {
        let cname = |from: &str, to: &str| {
            rec(
                from,
                RData::CNAME(rdata::CNAME(Name::from_ascii(to).unwrap())),
                Proof::Insecure,
            )
        };
        let addr = |owner: &str, last: u8| {
            rec(
                owner,
                RData::A(rdata::A::new(192, 0, 2, last)),
                Proof::Insecure,
            )
        };
        let order = |v: &[Record]| -> Vec<(String, RecordType)> {
            v.iter()
                .map(|r| (r.name.to_ascii().to_ascii_lowercase(), r.record_type()))
                .collect()
        };
        // Addresses first, chain links backwards, mixed case: put in order.
        let mut v = vec![
            addr("lb.example.net.", 1),
            cname("cdn.example.com.", "LB.example.net."),
            addr("lb.example.net.", 2),
            cname("WWW.example.com.", "cdn.example.com."),
        ];
        chain_order(&mut v, &Name::from_ascii("www.example.com").unwrap());
        assert_eq!(
            order(&v),
            vec![
                ("www.example.com.".into(), RecordType::CNAME),
                ("cdn.example.com.".into(), RecordType::CNAME),
                ("lb.example.net.".into(), RecordType::A),
                ("lb.example.net.".into(), RecordType::A),
            ]
        );
        // The addresses keep their own order.
        assert_eq!(v[2].data, RData::A(rdata::A::new(192, 0, 2, 1)));
        // Records off the chain stay, at the end; a CNAME loop ends.
        let mut v = vec![
            addr("other.example.", 9),
            cname("b.example.", "a.example."),
            cname("a.example.", "b.example."),
        ];
        chain_order(&mut v, &Name::from_ascii("a.example").unwrap());
        assert_eq!(
            order(&v),
            vec![
                ("a.example.".into(), RecordType::CNAME),
                ("b.example.".into(), RecordType::CNAME),
                ("other.example.".into(), RecordType::A),
            ]
        );
        // An answer already in order is unchanged.
        let mut v = vec![cname("x.example.", "y.example."), addr("y.example.", 3)];
        let before = v.clone();
        chain_order(&mut v, &Name::from_ascii("x.example").unwrap());
        assert_eq!(v, before);
    }

    /// REQ: DNS-011 — a negative trust anchor covers its name and the names below it, label by
    /// label; one that isn't a domain name, and the root, cover nothing (the names are validated).
    #[test]
    fn dns_011_negative_trust_anchors_cover_their_subtree() {
        let v = Validator::new(
            &[
                "corp.example.".into(),
                "Home.Arpa".into(),
                "bad..anchor".into(),
                ".".into(),
            ],
            Arc::default(),
        );
        let n = |s: &str| NameBuf::from_presentation(s).unwrap();
        assert!(!v.covers(&n("corp.example")));
        assert!(!v.covers(&n("nas.corp.example.")));
        assert!(!v.covers(&n("printer.home.arpa")));
        assert!(
            v.covers(&n("notcorp.example")),
            "a suffix match is by label"
        );
        assert!(v.covers(&n("example.com")));
        assert!(
            v.covers(&n(r"x\.corp.example")),
            "a dot inside a label is no cut"
        );
        assert_eq!(
            v.negative_trust_anchors(),
            [n("corp.example"), n("home.arpa")],
            "the anchor that isn't a name and the root are left out"
        );
    }

    #[test]
    fn dns_011_dnssec_records_are_stripped_for_clients_without_do() {
        let sig = rec(
            "example.com.",
            RData::Unknown {
                code: RecordType::RRSIG,
                rdata: hickory_net::proto::rr::rdata::NULL::with(vec![0; 4]),
            },
            Proof::Secure,
        );
        let mut m = Message::response(1, hickory_net::proto::op::OpCode::Query);
        m.answers = vec![a(Proof::Secure), sig];
        strip_dnssec(&mut m, u16::from(RecordType::A));
        assert_eq!(m.answers.len(), 1);
        assert_eq!(m.answers[0].record_type(), RecordType::A);
    }
}

/// REQ: DNS-011 (issue #78) — the order of a validated answer, case by case. hickory returns the
/// record sets in any order; the answer is served in the order a server builds it.
#[cfg(test)]
mod order_tests {
    use super::*;
    use hickory_net::proto::dnssec::Algorithm;
    use hickory_net::proto::dnssec::rdata::RRSIG;
    use hickory_net::proto::dnssec::rdata::sig::SigInput;
    use hickory_net::proto::rr::{SerialNumber, rdata};

    fn n(s: &str) -> Name {
        Name::from_ascii(s).unwrap()
    }

    fn record(owner: &str, data: RData) -> Record {
        let mut r = Record::from_rdata(n(owner), 300, data);
        r.proof = Proof::Secure;
        r
    }

    fn cname(owner: &str, target: &str) -> Record {
        record(owner, RData::CNAME(rdata::CNAME(n(target))))
    }

    fn addr(owner: &str, last: u8) -> Record {
        record(owner, RData::A(rdata::A::new(192, 0, 2, last)))
    }

    fn aaaa(owner: &str) -> Record {
        record(
            owner,
            RData::AAAA(rdata::AAAA(std::net::Ipv6Addr::LOCALHOST)),
        )
    }

    /// A DNAME as hickory reads one from the wire (it has no type of its own for it).
    fn dname(owner: &str, target: &str) -> Record {
        let mut wire = Vec::new();
        for label in target.split('.').filter(|l| !l.is_empty()) {
            wire.push(u8::try_from(label.len()).unwrap());
            wire.extend_from_slice(label.as_bytes());
        }
        wire.push(0);
        record(
            owner,
            RData::Unknown {
                code: RecordType::DNAME,
                rdata: rdata::NULL::with(wire),
            },
        )
    }

    /// An RRSIG owned by `owner` covering `covered` (the signature itself isn't looked at).
    fn sig(owner: &str, covered: RecordType) -> Record {
        let input = SigInput {
            type_covered: covered,
            algorithm: Algorithm::ED25519,
            num_labels: 2,
            original_ttl: 300,
            sig_expiration: SerialNumber::new(u32::MAX),
            sig_inception: SerialNumber::new(0),
            key_tag: 1,
            signer_name: n("example."),
        };
        record(
            owner,
            RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(input, vec![0; 64]))),
        )
    }

    /// Each record as `owner TYPE`: `owner A address` for an address, `owner RRSIG(TYPE)` for
    /// a signature; owners lowercase.
    fn shape(v: &[Record]) -> Vec<String> {
        v.iter()
            .map(|r| {
                let owner = r.name.to_ascii().to_ascii_lowercase();
                match &r.data {
                    RData::DNSSEC(DNSSECRData::RRSIG(s)) => {
                        format!("{owner} RRSIG({})", s.input().type_covered)
                    }
                    RData::A(a) => format!("{owner} A {}", a.0),
                    _ => format!("{owner} {}", r.record_type()),
                }
            })
            .collect()
    }

    /// Whether `before` and `after` hold the same records, each as many times.
    fn same_records(before: &[Record], after: &[Record]) -> bool {
        let count = |records: &[Record], record: &Record| {
            records.iter().filter(|other| *other == record).count()
        };
        before.len() == after.len()
            && before
                .iter()
                .all(|record| count(before, record) == count(after, record))
    }

    /// `v` in chain order for the question `qname`, checked to hold the same records as before.
    fn ordered(mut v: Vec<Record>, qname: &str) -> Vec<String> {
        let before = v.clone();
        chain_order(&mut v, &n(qname));
        assert!(
            same_records(&before, &v),
            "nothing lost, added or duplicated: {:?}",
            shape(&v)
        );
        shape(&v)
    }

    /// `tidy` for an A question for `qname`.
    fn tidied(m: &mut Message, client_do: bool, qname: &str) {
        tidy(m, u16::from(RecordType::A), client_do, &n(qname));
    }

    /// A DO answer: each owner's signatures stay with it, after its data; the addresses keep
    /// their own order (a round-robin set isn't reshuffled).
    #[test]
    fn dns_011_order_signed_chain_keeps_each_signature_with_its_owner() {
        let v = vec![
            sig("lb.example.net.", RecordType::A),
            addr("lb.example.net.", 2),
            sig("www.example.com.", RecordType::CNAME),
            addr("lb.example.net.", 1),
            cname("www.example.com.", "lb.example.net."),
        ];
        assert_eq!(
            ordered(v, "www.example.com."),
            [
                "www.example.com. CNAME",
                "www.example.com. RRSIG(CNAME)",
                "lb.example.net. A 192.0.2.2",
                "lb.example.net. A 192.0.2.1",
                "lb.example.net. RRSIG(A)",
            ]
        );
    }

    /// A chain of four links is followed to its end.
    #[test]
    fn dns_011_order_long_chain_is_followed_to_its_end() {
        let v = vec![
            addr("e.example.", 5),
            cname("c.example.", "d.example."),
            cname("a.example.", "b.example."),
            cname("d.example.", "e.example."),
            cname("b.example.", "c.example."),
        ];
        assert_eq!(
            ordered(v, "a.example."),
            [
                "a.example. CNAME",
                "b.example. CNAME",
                "c.example. CNAME",
                "d.example. CNAME",
                "e.example. A 192.0.2.5",
            ]
        );
    }

    /// RFC 6672 §3.2 step 3.C: a DNAME above the question name comes before the CNAME
    /// synthesized from it, here at the start of the chain.
    #[test]
    fn dns_011_order_dname_at_the_start_comes_first() {
        let v = vec![
            addr("x.t.example.", 1),
            cname("x.d.example.", "x.t.example."),
            dname("d.example.", "t.example."),
        ];
        assert_eq!(
            ordered(v, "x.d.example."),
            [
                "d.example. DNAME",
                "x.d.example. CNAME",
                "x.t.example. A 192.0.2.1",
            ]
        );
    }

    /// Loops end; a name with two CNAMEs and a repeated record lose nothing.
    #[test]
    fn dns_011_order_loops_and_repeated_names_end_without_losing_records() {
        // A CNAME to itself (in another case).
        let v = vec![addr("other.example.", 9), cname("a.example.", "A.Example.")];
        assert_eq!(
            ordered(v, "a.example."),
            ["a.example. CNAME", "other.example. A 192.0.2.9"]
        );
        // A loop of three, entered at its second name.
        let v = vec![
            cname("c.example.", "a.example."),
            cname("a.example.", "b.example."),
            cname("b.example.", "c.example."),
        ];
        assert_eq!(
            ordered(v, "b.example."),
            ["b.example. CNAME", "c.example. CNAME", "a.example. CNAME"]
        );
        // Two CNAMEs at one name (not valid DNS, but nothing may be lost): the first is followed.
        let v = vec![
            addr("y.example.", 2),
            cname("a.example.", "x.example."),
            addr("x.example.", 1),
            cname("a.example.", "y.example."),
        ];
        assert_eq!(
            ordered(v, "a.example."),
            [
                "a.example. CNAME",
                "a.example. CNAME",
                "x.example. A 192.0.2.1",
                "y.example. A 192.0.2.2",
            ]
        );
        // The same record twice stays twice.
        let v = vec![
            addr("b.example.", 1),
            cname("a.example.", "b.example."),
            addr("b.example.", 1),
        ];
        assert_eq!(
            ordered(v, "a.example."),
            [
                "a.example. CNAME",
                "b.example. A 192.0.2.1",
                "b.example. A 192.0.2.1",
            ]
        );
    }

    /// Records that aren't on the chain are kept after it, in their own order.
    #[test]
    fn dns_011_order_records_off_the_chain_keep_their_order_at_the_end() {
        let v = vec![
            addr("z.example.", 26),
            addr("t.example.", 1),
            sig("z.example.", RecordType::A),
            cname("q.example.", "t.example."),
            addr("y.example.", 25),
        ];
        assert_eq!(
            ordered(v, "q.example."),
            [
                "q.example. CNAME",
                "t.example. A 192.0.2.1",
                "z.example. A 192.0.2.26",
                "z.example. RRSIG(A)",
                "y.example. A 192.0.2.25",
            ]
        );
    }

    /// Several types at the end of a chain (an ANY answer): the data in its own order, then
    /// the signatures.
    #[test]
    fn dns_011_order_several_types_at_the_end_of_a_chain() {
        let txt = record(
            "x.example.",
            RData::TXT(rdata::TXT::try_new(["v=1"].iter().map(|t| t.as_bytes())).unwrap()),
        );
        let v = vec![
            sig("x.example.", RecordType::AAAA),
            aaaa("x.example."),
            cname("q.example.", "x.example."),
            sig("x.example.", RecordType::A),
            addr("x.example.", 1),
            txt,
            sig("q.example.", RecordType::CNAME),
        ];
        assert_eq!(
            ordered(v, "q.example."),
            [
                "q.example. CNAME",
                "q.example. RRSIG(CNAME)",
                "x.example. AAAA",
                "x.example. A 192.0.2.1",
                "x.example. TXT",
                "x.example. RRSIG(AAAA)",
                "x.example. RRSIG(A)",
            ]
        );
    }

    /// Each of the 720 orders a signed two-link chain can come back in gives the same answer.
    #[test]
    fn dns_011_order_any_input_order_gives_the_same_chain() {
        let chain = vec![
            cname("www.example.com.", "cdn.example.net."),
            sig("www.example.com.", RecordType::CNAME),
            cname("cdn.example.net.", "lb.example.org."),
            sig("cdn.example.net.", RecordType::CNAME),
            addr("lb.example.org.", 1),
            sig("lb.example.org.", RecordType::A),
        ];
        let expected = shape(&chain);
        // Heap's algorithm: every permutation exactly once.
        let mut v = chain;
        assert_eq!(ordered(v.clone(), "www.example.com."), expected);
        let mut seen = 1;
        let mut c = vec![0usize; v.len()];
        let mut i = 1;
        while i < v.len() {
            if c[i] < i {
                if i % 2 == 0 {
                    v.swap(0, i);
                } else {
                    v.swap(c[i], i);
                }
                assert_eq!(
                    ordered(v.clone(), "WWW.Example.COM."),
                    expected,
                    "from {:?}",
                    shape(&v)
                );
                seen += 1;
                c[i] += 1;
                i = 1;
            } else {
                c[i] = 0;
                i += 1;
            }
        }
        assert_eq!(seen, 720);
    }

    /// `resolve`'s last step: DNSSEC records are stripped for a client without DO, then the
    /// chain is put in order; the other sections keep their order.
    #[test]
    fn dns_011_order_tidy_strips_then_orders() {
        let scrambled = vec![
            addr("lb.example.net.", 1),
            sig("lb.example.net.", RecordType::A),
            cname("www.example.com.", "lb.example.net."),
            sig("www.example.com.", RecordType::CNAME),
        ];
        let mut m = Message::response(1, OpCode::Query);
        m.answers = scrambled.clone();
        m.additionals = vec![addr("ns2.example.", 2), addr("ns1.example.", 1)];
        tidied(&mut m, false, "www.example.com.");
        assert_eq!(
            shape(&m.answers),
            ["www.example.com. CNAME", "lb.example.net. A 192.0.2.1"]
        );
        assert_eq!(
            shape(&m.additionals),
            ["ns2.example. A 192.0.2.2", "ns1.example. A 192.0.2.1"]
        );
        let mut m = Message::response(1, OpCode::Query);
        m.answers = scrambled;
        tidied(&mut m, true, "www.example.com.");
        assert_eq!(
            shape(&m.answers),
            [
                "www.example.com. CNAME",
                "www.example.com. RRSIG(CNAME)",
                "lb.example.net. A 192.0.2.1",
                "lb.example.net. RRSIG(A)",
            ]
        );
    }

    /// RFC 6672 §3.2 step 3.C: a DNAME met in the middle of a chain comes just before the CNAME
    /// synthesized from it, not at the top.
    #[test]
    fn dns_011_order_dname_goes_just_before_the_cname_it_synthesizes() {
        let v = vec![
            addr("x.t.example.", 1),
            dname("d.example.", "t.example."),
            cname("x.d.example.", "x.t.example."),
            cname("www.a.example.", "x.d.example."),
        ];
        assert_eq!(
            ordered(v, "www.a.example."),
            [
                "www.a.example. CNAME",
                "d.example. DNAME",
                "x.d.example. CNAME",
                "x.t.example. A 192.0.2.1",
            ]
        );
    }

    /// A DNAME's signatures go with it, before the synthesized CNAME (which is never signed,
    /// RFC 6672 §5.3.1). A signature of another type at the DNAME's owner isn't on the chain.
    #[test]
    fn dns_011_order_dname_signature_stays_with_the_dname() {
        let v = vec![
            sig("x.t.example.", RecordType::A),
            addr("x.t.example.", 1),
            sig("d.example.", RecordType::NS),
            cname("x.d.example.", "x.t.example."),
            sig("d.example.", RecordType::DNAME),
            dname("d.example.", "t.example."),
        ];
        assert_eq!(
            ordered(v, "x.d.example."),
            [
                "d.example. DNAME",
                "d.example. RRSIG(DNAME)",
                "x.d.example. CNAME",
                "x.t.example. A 192.0.2.1",
                "x.t.example. RRSIG(A)",
                "d.example. RRSIG(NS)",
            ]
        );
    }

    /// Nothing to order without a CNAME or a DNAME: the answer is left exactly as it is.
    #[test]
    fn dns_011_order_answer_without_an_alias_is_left_as_it_is() {
        for v in [
            // A signed address set, its signature first.
            vec![
                sig("q.example.", RecordType::A),
                addr("q.example.", 1),
                addr("q.example.", 2),
            ],
            // Another name's record before the question's.
            vec![addr("other.example.", 9), addr("q.example.", 1)],
            // Several types (ANY), each set followed by its signature.
            vec![
                addr("q.example.", 1),
                sig("q.example.", RecordType::A),
                aaaa("q.example."),
                sig("q.example.", RecordType::AAAA),
            ],
            // A single record.
            vec![cname("q.example.", "x.example.")],
        ] {
            let before = shape(&v);
            assert_eq!(ordered(v, "q.example."), before);
        }
    }
}
