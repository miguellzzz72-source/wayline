//! Per-upstream health: EWMA latency, rolling outcome window, and a circuit breaker.
//!
//! REQ: UPS-006, `spec/04` §5 — rolling window of the last 50 outcomes; > 50% errors with
//! ≥ 10 samples opens the breaker for 10 s (doubling to 5 min), then half-open (one probe).
//! Addition (ADR-013): 3 consecutive failures also open it, so a dead upstream stops costing
//! client latency after 3 queries instead of 10.
//!
//! REQ: UPS-006 (ADR-232) — what counts toward those 3 is evidence that the upstream is down,
//! not the number of attempts that ended: a timeout during which the upstream answered
//! something else is explained by the name it was asked, and attempts that ran at the same
//! time count once. A benched upstream whose active check is running is probed by that check
//! (a fixed question it answers when it is up), not by whichever query comes first.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

const WINDOW: usize = 50;
const WINDOW_U32: u32 = 50;
const MIN_SAMPLES: u32 = 10;
const CONSECUTIVE_TO_OPEN: u32 = 3;
const BASE_BACKOFF: Duration = Duration::from_secs(10);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// REQ: UPS-006, DNS-011 (ADR-230) — how long a failure of a question asked ahead makes the next attempt
/// on the member hand over to the next member at once ([`Health::hedges_now`]), unless an answer of the
/// member clears it first.
const SPECULATIVE_HEDGE_FOR: Duration = Duration::from_secs(10);
/// EWMA smoothing factor α (`spec/04` §4).
const ALPHA: f64 = 0.2;
/// REQ: UPS-006 (ADR-232) — how long after its backoff has run out an upstream that an active
/// check loop looks after is left to that check: the loop looks every
/// [`crate::BENCH_CHECK_TICK`], so this is many ticks. Only if the check hasn't started by
/// then, because the loop is stuck, may a query take the half-open probe.
const CHECK_GRACE: Duration = Duration::from_secs(3);
/// REQ: UPS-006 (ADR-232) — how long a check may hold the half-open probe. A check ends within
/// its attempt's timeout (a stub zone's within its servers' timeouts, under 5 s); one that has
/// not recorded an outcome by then is lost, and the next outcome settles the breaker as it does
/// without a check.
const CHECK_HOLD: Duration = Duration::from_secs(10);

/// Circuit breaker state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Breaker {
    Closed,
    Open,
    /// One probe allowed; its outcome closes or re-opens the breaker.
    HalfOpen,
}

/// REQ: UPS-006, OBS-011 — what an attempt came to. NOERROR and NXDOMAIN are successes;
/// everything else is a failure, counted by kind so that a failure rate can be read. A failure
/// that is an error code from the upstream is an answer ([`Outcome::is_answer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// No answer within the attempt's timeout.
    Timeout,
    /// A connection, TLS, or socket error.
    Network,
    /// An answer that didn't match the query or didn't parse.
    BadResponse,
    /// The upstream's hostname couldn't be resolved.
    Unresolved,
    ServFail,
    Refused,
    /// Any other RCODE (FORMERR, NOTIMP, ...): an answer, as SERVFAIL and REFUSED are (ADR-266).
    OtherRcode,
}

/// How many failure kinds [`Outcome`] has.
pub const FAILURE_KINDS: usize = 7;

impl Outcome {
    /// The failure kinds, in the order of [`HealthSnapshot::failures_by_kind`].
    pub const FAILURES: [Self; FAILURE_KINDS] = [
        Self::Timeout,
        Self::Network,
        Self::BadResponse,
        Self::Unresolved,
        Self::ServFail,
        Self::Refused,
        Self::OtherRcode,
    ];

    /// The metrics label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::BadResponse => "bad_response",
            Self::Unresolved => "unresolved",
            Self::ServFail => "servfail",
            Self::Refused => "refused",
            Self::OtherRcode => "other_rcode",
        }
    }

    fn index(self) -> Option<usize> {
        Self::FAILURES.iter().position(|k| *k == self)
    }

    /// REQ: UPS-006 (ADR-266) — SERVFAIL, REFUSED and any other error code (FORMERR, NOTIMP, ...)
    /// are answers: the upstream is up and said no, which is often the question's doing (a lame
    /// or DNSSEC-broken name that a browser retries; a name or a record type that a forwarder
    /// such as a router doesn't take). They still count in the rolling error window (an upstream
    /// that SERVFAILs or FORMERRs half of everything is unhealthy) and still send the query to
    /// the next member, but they are not the upstream being *down*: they don't count toward the
    /// consecutive failures that open the breaker, and their latency is the real one, not the
    /// attempt's timeout.
    pub fn is_answer(self) -> bool {
        matches!(self, Self::ServFail | Self::Refused | Self::OtherRcode)
    }
}

/// How many causes [`OpenCause`] has.
pub const OPEN_CAUSES: usize = 2;

/// REQ: UPS-006, OBS-011 (ADR-232) — why a closed breaker opened
/// (`wayline_upstream_breaker_opens_total{cause}`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenCause {
    /// Three failures in a row that its answers don't explain.
    Consecutive,
    /// More than half of the last 50 outcomes (at least 10) were not successes.
    Rate,
}

impl OpenCause {
    /// The causes, in the order of [`HealthSnapshot::opens`].
    pub const ALL: [Self; OPEN_CAUSES] = [Self::Consecutive, Self::Rate];

    /// The metrics label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Consecutive => "consecutive",
            Self::Rate => "rate",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Consecutive => 0,
            Self::Rate => 1,
        }
    }
}

/// REQ: OBS-011 (ADR-232) — a closed breaker that has just opened: what the caller logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    pub cause: OpenCause,
    /// How long it stays open before it is probed.
    pub backoff: Duration,
}

/// A point-in-time view for metrics and the API (OBS-011).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HealthSnapshot {
    pub breaker: Breaker,
    pub ewma: Option<Duration>,
    /// Error share over the rolling window (0.0–1.0).
    pub error_rate: f64,
    pub requests: u64,
    pub failures: u64,
    /// `failures` by kind, in the order of [`Outcome::FAILURES`].
    pub failures_by_kind: [u64; FAILURE_KINDS],
    /// How often the breaker went from closed to open, by cause, in the order of
    /// [`OpenCause::ALL`].
    pub opens: [u64; OPEN_CAUSES],
    /// REQ: OBS-011 (ADR-244) — queries whose winning answer came from this upstream (excluding
    /// lost hedged or raced attempts).
    pub won: u64,
}

/// REQ: UPS-006 (ADR-232) — an attempt that has ended, and when it ran.
#[derive(Clone, Copy, Debug)]
pub struct Finished {
    pub outcome: Outcome,
    /// When the attempt was sent.
    pub started: Instant,
    /// When it ended.
    pub ended: Instant,
    /// What it counts as toward the latency average: a failure that is no answer counts as the
    /// whole timeout.
    pub latency: Duration,
    /// The attempt is an active check that took the half-open probe ([`Health::begin_check`]).
    pub probe: bool,
}

#[derive(Debug)]
struct Inner {
    window: [bool; WINDOW],
    pos: usize,
    filled: u32,
    errors: u32,
    consecutive_failures: u32,
    breaker: Breaker,
    open_until: Option<Instant>,
    backoff: Duration,
    probe_in_flight: bool,
    ewma_us: Option<f64>,
    /// When a question asked ahead last failed here (it counts for nothing else).
    speculative_failure: Option<Instant>,
    last_failure: Option<Instant>,
    last_used: Option<Instant>,
    /// When an answer from this upstream last arrived (an active check's too).
    last_answer: Option<Instant>,
    /// When the last failure that counted toward `consecutive_failures` ended.
    counted_until: Option<Instant>,
    /// An active check holds the half-open probe until then: its outcome alone settles it.
    check_until: Option<Instant>,
    /// The last check that held the probe failed with an answer (REFUSED, FORMERR, SERVFAIL): the
    /// upstream is up and fails the check's question, so a query is its next probe.
    check_declined: bool,
    /// How many active check loops look after this upstream (a loop replaced on a reload
    /// overlaps with the one it replaces for a moment).
    watchers: u32,
    requests: u64,
    failures: u64,
    by_kind: [u64; FAILURE_KINDS],
    opens: [u64; OPEN_CAUSES],
}

/// Thread-safe health tracker for one upstream.
#[derive(Debug)]
pub struct Health(Mutex<Inner>, AtomicU64);

impl Default for Health {
    fn default() -> Self {
        Self(
            Mutex::new(Inner {
                window: [true; WINDOW],
                pos: 0,
                filled: 0,
                errors: 0,
                consecutive_failures: 0,
                breaker: Breaker::Closed,
                open_until: None,
                backoff: BASE_BACKOFF,
                probe_in_flight: false,
                ewma_us: None,
                speculative_failure: None,
                last_failure: None,
                last_used: None,
                last_answer: None,
                counted_until: None,
                check_until: None,
                check_declined: false,
                watchers: 0,
                requests: 0,
                failures: 0,
                by_kind: [0; FAILURE_KINDS],
                opens: [0; OPEN_CAUSES],
            }),
            AtomicU64::new(0),
        )
    }
}

/// Whether an upstream may be used for a query right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Healthy.
    Yes,
    /// Breaker half-open: this query is the probe (callers hedge it).
    Probe,
    No,
}

impl Health {
    /// Decides admission; transitions `Open` → `HalfOpen` when the backoff has elapsed.
    ///
    /// REQ: UPS-006 (ADR-232) — except that an upstream an active check loop looks after
    /// ([`Self::watch`]) is left to that loop's check for [`CHECK_GRACE`] after the backoff has
    /// run out: a query isn't admitted to it as the probe, so the probe is the check's fixed
    /// question and not the first question of any name that comes. It is still tried as a last
    /// resort, as any benched upstream is. An upstream no loop looks after (no active checks,
    /// a draft upstream) is probed by its first query, as before; so is one whose last check
    /// that held the probe was answered with a refusal (see `check_declined`: it is up, and the
    /// check's question is not one it passes), so that it recovers on a node with queries.
    pub fn admit(&self, now: Instant) -> Admission {
        let mut h = self.0.lock();
        match h.breaker {
            Breaker::Closed => Admission::Yes,
            Breaker::Open => match h.open_until {
                Some(t)
                    if now >= t
                        && !(h.watchers > 0 && !h.check_declined && now < t + CHECK_GRACE) =>
                {
                    h.breaker = Breaker::HalfOpen;
                    h.probe_in_flight = true;
                    Admission::Probe
                }
                _ => Admission::No,
            },
            Breaker::HalfOpen if !h.probe_in_flight => {
                h.probe_in_flight = true;
                Admission::Probe
            }
            Breaker::HalfOpen => Admission::No,
        }
    }

    /// REQ: UPS-006 (ADR-198, ADR-232) — an active check starts: takes the half-open probe when
    /// the breaker is open and its backoff has run out (or half-open with no probe out, or
    /// with a check that was lost, see [`CHECK_HOLD`]). Then the check's outcome, recorded with
    /// [`Finished::probe`], settles the breaker, and no other attempt's does. `false`: the
    /// check takes no probe (the breaker is closed, or still open, or a query's probe is out)
    /// and its outcome counts as any attempt's.
    pub fn begin_check(&self, now: Instant) -> bool {
        let mut h = self.0.lock();
        if !h.probe_due(now) {
            return false;
        }
        h.breaker = Breaker::HalfOpen;
        h.probe_in_flight = true;
        h.check_until = Some(now + CHECK_HOLD);
        true
    }

    /// REQ: UPS-006 (ADR-232) — whether a check would take the half-open probe now: what the
    /// check loop asks of an upstream that isn't closed, on its short tick.
    pub fn check_due(&self, now: Instant) -> bool {
        self.0.lock().probe_due(now)
    }

    /// REQ: UPS-006 (ADR-232) — an active check loop starts to look after this upstream
    /// ([`Self::admit`]); each call is ended by one [`Self::unwatch`].
    pub fn watch(&self) {
        let mut h = self.0.lock();
        h.watchers = h.watchers.saturating_add(1);
    }

    /// The end of one [`Self::watch`].
    pub fn unwatch(&self) {
        let mut h = self.0.lock();
        h.watchers = h.watchers.saturating_sub(1);
    }

    /// REQ: UPS-006, OBS-011 — records an attempt with what went wrong, so that failures can
    /// be told apart (`wayline_upstream_failures_total{kind}`); then as [`Self::record`].
    /// The attempt is taken as instantaneous (it started when it ended): see
    /// [`Self::record_attempt`] for one that ran for a time.
    pub fn record_outcome(&self, outcome: Outcome, latency: Duration, now: Instant) {
        let _ = self.record_attempt(Finished {
            outcome,
            started: now,
            ended: now,
            latency,
            probe: false,
        });
    }

    /// REQ: UPS-006, OBS-011 (ADR-232) — records an attempt that ran from `started` to `ended`.
    /// `Some` when it opened the breaker.
    ///
    /// Three failures in a row open the breaker only when they are evidence that the upstream
    /// is down, not merely that it was asked: a timeout during which the upstream answered
    /// something (NOERROR, NXDOMAIN or an error code of its own, a check's too) is explained by the
    /// name it was asked, and does not count; and a failure counts only if it started after
    /// the previous counted failure ended, so attempts that ran at the same time count once.
    /// Every failure still goes into the rolling window as an error, so an upstream that fails
    /// more than half of everything still opens, and a failure still shows in the counters.
    pub fn record_attempt(&self, a: Finished) -> Option<Opened> {
        let mut h = self.0.lock();
        if let Some(i) = a.outcome.index() {
            h.by_kind[i] += 1;
        }
        h.observe(&a)
    }

    /// Records an attempt's outcome. Failures count as `latency` toward the EWMA too, so a
    /// slow or dead upstream sorts behind healthy ones under `fastest`. A failure is one of no
    /// particular kind (counted by none): not an answer, and not a timeout.
    pub fn record(&self, ok: bool, latency: Duration, now: Instant) {
        let _ = self.0.lock().observe(&Finished {
            outcome: if ok { Outcome::Ok } else { Outcome::Network },
            started: now,
            ended: now,
            latency,
            probe: false,
        });
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — [`Self::record_speculative_attempt`] for an attempt taken
    /// as instantaneous (it started when it ended), as [`Self::record_outcome`] is for
    /// [`Self::record_attempt`].
    pub fn record_speculative(&self, outcome: Outcome, latency: Duration, now: Instant) {
        let _ = self.record_speculative_attempt(Finished {
            outcome,
            started: now,
            ended: now,
            latency,
            probe: false,
        });
    }

    /// REQ: UPS-006, DNS-011 (ADR-230, ADR-232) — records an attempt made for a question asked
    /// ahead of the one that needs it (a validation's plan), by what it came to: an answer counts
    /// as any other ([`Self::record_attempt`]). A failure is counted (`requests`, `failures` and
    /// its kind, so that the metrics show it) but doesn't enter the rolling window, the
    /// consecutive failures or the EWMA: a breaker opens on the member's failures of the
    /// questions clients asked, not on how many questions one client's query makes a plan ask at
    /// once, so it never opens one. Two things of the evidence rules still hold for it: a
    /// SERVFAIL, REFUSED or other error code is an answer (the upstream is up, so it explains a timeout of a
    /// question that was out meanwhile), and a failure frees a half-open probe that a query held
    /// (the next query takes it) but never one an active check holds (that check's outcome alone
    /// settles it). `Some` when it opened the breaker: only an answer can, as for any attempt.
    pub fn record_speculative_attempt(&self, a: Finished) -> Option<Opened> {
        if a.outcome == Outcome::Ok {
            return self.record_attempt(a);
        }
        let now = a.ended;
        let mut h = self.0.lock();
        h.requests += 1;
        h.failures += 1;
        h.last_used = Some(now);
        h.speculative_failure = Some(now);
        if let Some(i) = a.outcome.index() {
            h.by_kind[i] += 1;
        }
        if a.outcome.is_answer() {
            h.note_answer(now);
        }
        if h.breaker == Breaker::HalfOpen && !h.check_holds(now) {
            h.probe_in_flight = false;
        }
        None
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — notes at once that a question asked ahead ran out of its budget
    /// with an attempt of this member still out: the hint of [`Self::hedges_now`], without waiting for the
    /// attempt's own timeout to fire (it records its failure, counted as always, a moment before or after).
    pub fn note_speculative_failure(&self, now: Instant) {
        self.0.lock().speculative_failure = Some(now);
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — whether an attempt on this member hands over to the next member
    /// at once, without waiting for its hedge delay: its last attempt failed (the consecutive failures),
    /// or a question asked ahead failed within [`SPECULATIVE_HEDGE_FOR`] of `now` and no answer has come
    /// since. The latter is only a hint for the order of attempts: it opens no breaker and enters
    /// neither the rolling window nor the latency average.
    pub fn hedges_now(&self, now: Instant) -> bool {
        let h = self.0.lock();
        h.consecutive_failures > 0
            || h.speculative_failure
                .is_some_and(|t| now.saturating_duration_since(t) < SPECULATIVE_HEDGE_FOR)
    }
}

impl Inner {
    /// REQ: UPS-006 (ADR-232) — an answer from this upstream arrived at `now` (whatever it said).
    /// The latest answer stays the latest when one that ended earlier is recorded later (records
    /// arrive in about end order).
    fn note_answer(&mut self, now: Instant) {
        self.last_answer = Some(self.last_answer.map_or(now, |t| t.max(now)));
    }

    /// REQ: UPS-006 (ADR-232) — an active check holds the half-open probe at `now`: its outcome
    /// alone settles it, until [`CHECK_HOLD`] has run out.
    fn check_holds(&self, now: Instant) -> bool {
        self.check_until.is_some_and(|t| now < t)
    }

    /// Whether an active check would take the half-open probe now.
    fn probe_due(&self, now: Instant) -> bool {
        match self.breaker {
            Breaker::Closed => false,
            Breaker::Open => self.open_until.is_some_and(|t| now >= t),
            Breaker::HalfOpen => {
                !self.probe_in_flight || self.check_until.is_some_and(|t| now >= t)
            }
        }
    }

    /// The outcome of the half-open probe: a success closes the breaker, anything else opens it
    /// again with the backoff doubled.
    ///
    /// REQ: UPS-006 (ADR-232) — an active check that fails with an answer (REFUSED, FORMERR or
    /// SERVFAIL for its question) found the upstream up: the next probe is a query's, as it was
    /// before checks took the probe, so that an upstream that fails the check's question still
    /// recovers on a node with queries. A check that gets no answer keeps the check as the probe.
    fn settle_probe(&mut self, a: &Finished) {
        let now = a.ended;
        self.probe_in_flight = false;
        self.check_until = None;
        if a.outcome == Outcome::Ok {
            self.breaker = Breaker::Closed;
            self.backoff = BASE_BACKOFF;
            self.check_declined = false;
            self.reset_window();
        } else {
            let next = (self.backoff * 2).min(MAX_BACKOFF);
            self.backoff = next;
            self.breaker = Breaker::Open;
            self.open_until = Some(now + next);
            if a.probe {
                self.check_declined = a.outcome.is_answer();
            }
        }
    }

    /// One attempt. `ok` goes into the rolling window; `down` (a failure that isn't an answer,
    /// see [`Outcome::is_answer`]) is what counts toward the consecutive failures that open the
    /// breaker, and an attempt that was answered ends the streak.
    fn observe(&mut self, a: &Finished) -> Option<Opened> {
        let now = a.ended;
        let ok = a.outcome == Outcome::Ok;
        let down = !ok && !a.outcome.is_answer();
        self.requests += 1;
        self.last_used = Some(now);
        if ok {
            self.speculative_failure = None;
        }
        let us = a.latency.as_secs_f64() * 1e6;
        self.ewma_us = Some(self.ewma_us.map_or(us, |e| ALPHA * us + (1.0 - ALPHA) * e));

        let pos = self.pos;
        if self.filled == WINDOW_U32 && !self.window[pos] {
            self.errors -= 1;
        }
        self.window[pos] = ok;
        self.pos = (pos + 1) % WINDOW;
        self.filled = (self.filled + 1).min(WINDOW_U32);
        if !ok {
            self.errors += 1;
            self.failures += 1;
        }
        if down {
            self.last_failure = Some(now);
            // REQ: UPS-006 (ADR-232) — (a) a timeout that the upstream's own answer during the
            // attempt explains doesn't count; (b) a failure that started before the previous
            // counted one ended ran at the same time, and counts with it.
            let explained =
                a.outcome == Outcome::Timeout && self.last_answer.is_some_and(|t| t > a.started);
            let overlaps = self.counted_until.is_some_and(|end| a.started < end);
            if !explained && !overlaps {
                self.consecutive_failures += 1;
                self.counted_until = Some(now);
            }
        } else {
            self.consecutive_failures = 0;
        }
        // Whatever it said, an upstream that answered is up. The latest answer stays the latest
        // when one that ended earlier is recorded later (records arrive in about end order).
        if ok || a.outcome.is_answer() {
            self.note_answer(now);
        }
        // A query's outcome doesn't settle a half-open breaker whose probe is an active check's.
        let held = !a.probe && self.check_holds(now);
        if a.probe {
            self.check_until = None;
        }

        match self.breaker {
            Breaker::HalfOpen if held => None,
            Breaker::HalfOpen => {
                self.settle_probe(a);
                None
            }
            Breaker::Closed => {
                let too_many = self.filled >= MIN_SAMPLES && self.errors * 2 > self.filled;
                let in_a_row = self.consecutive_failures >= CONSECUTIVE_TO_OPEN;
                if !(too_many || in_a_row) {
                    return None;
                }
                let cause = if in_a_row {
                    OpenCause::Consecutive
                } else {
                    OpenCause::Rate
                };
                self.breaker = Breaker::Open;
                self.open_until = Some(now + self.backoff);
                self.reset_window();
                self.opens[cause.index()] += 1;
                Some(Opened {
                    cause,
                    backoff: self.backoff,
                })
            }
            Breaker::Open => None,
        }
    }
}

impl Health {
    /// Marks the upstream used (for active-check scheduling) without recording an outcome.
    pub fn touch(&self, now: Instant) {
        self.0.lock().last_used = Some(now);
    }

    pub fn ewma(&self) -> Option<Duration> {
        self.0
            .lock()
            .ewma_us
            .map(|us| Duration::from_secs_f64(us / 1e6))
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.0.lock().consecutive_failures
    }

    pub fn last_failure(&self) -> Option<Instant> {
        self.0.lock().last_failure
    }

    pub fn last_used(&self) -> Option<Instant> {
        self.0.lock().last_used
    }

    /// REQ: OBS-011 (ADR-244) — records that this upstream's answer won a resolution (excluding
    /// lost hedged or raced attempts). Lock-free.
    pub fn record_win(&self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HealthSnapshot {
        let h = self.0.lock();
        HealthSnapshot {
            breaker: h.breaker,
            ewma: h.ewma_us.map(|us| Duration::from_secs_f64(us / 1e6)),
            error_rate: if h.filled == 0 {
                0.0
            } else {
                f64::from(h.errors) / f64::from(h.filled)
            },
            requests: h.requests,
            failures: h.failures,
            failures_by_kind: h.by_kind,
            opens: h.opens,
            won: self.1.load(Ordering::Relaxed),
        }
    }
}

impl Inner {
    fn reset_window(&mut self) {
        self.window = [true; WINDOW];
        self.pos = 0;
        self.filled = 0;
        self.errors = 0;
        self.consecutive_failures = 0;
        self.counted_until = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn ups_006_three_consecutive_failures_open_then_half_open_probe_closes() {
        let h = Health::default();
        let t = Instant::now();
        for _ in 0..3 {
            assert_eq!(h.admit(t), Admission::Yes);
            h.record(false, 400 * MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(h.admit(t + Duration::from_secs(5)), Admission::No);
        // After the 10 s backoff: exactly one probe.
        let later = t + Duration::from_secs(11);
        assert_eq!(h.admit(later), Admission::Probe);
        assert_eq!(h.admit(later), Admission::No);
        h.record(true, MS, later);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.admit(later), Admission::Yes);
    }

    #[test]
    fn ups_006_failed_probe_doubles_backoff() {
        let h = Health::default();
        let t = Instant::now();
        for _ in 0..3 {
            h.record(false, MS, t);
        }
        let p1 = t + Duration::from_secs(10);
        assert_eq!(h.admit(p1), Admission::Probe);
        h.record(false, MS, p1);
        assert_eq!(
            h.admit(p1 + Duration::from_secs(15)),
            Admission::No,
            "backoff now 20 s"
        );
        assert_eq!(h.admit(p1 + Duration::from_secs(21)), Admission::Probe);
    }

    /// REQ: UPS-006 (ADR-198) — each failed probe doubles the backoff, and it stops at 5 minutes:
    /// 20, 40, 80, 160, 300, 300 s. A probe that succeeds closes the breaker and resets it, so
    /// the next opening is 10 s again. Since ADR-198 the probe can be an active check, so on a
    /// node without queries the doubling runs as far as the cap.
    #[test]
    fn ups_006_failed_probes_double_the_backoff_up_to_five_minutes() {
        let h = Health::default();
        let t = Instant::now();
        for _ in 0..3 {
            h.record(false, MS, t);
        }
        let mut probe = t + BASE_BACKOFF;
        for secs in [20, 40, 80, 160, 300, 300] {
            assert_eq!(h.admit(probe), Admission::Probe);
            h.record(false, MS, probe);
            let backoff = Duration::from_secs(secs);
            assert_eq!(
                h.admit(probe + backoff.saturating_sub(MS)),
                Admission::No,
                "backoff {secs} s"
            );
            probe += backoff;
        }
        assert_eq!(h.admit(probe), Admission::Probe);
        h.record(true, MS, probe);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        for _ in 0..3 {
            h.record(false, MS, probe);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(
            h.admit(probe + BASE_BACKOFF.saturating_sub(MS)),
            Admission::No
        );
        assert_eq!(h.admit(probe + BASE_BACKOFF), Admission::Probe);
    }

    #[test]
    fn ups_006_error_rate_over_window_opens() {
        let h = Health::default();
        let t = Instant::now();
        // Alternate ok/fail (never 3 in a row) until > 50% with >= 10 samples.
        for i in 0..20 {
            h.record(i % 3 != 0, MS, t);
        }
        assert_eq!(
            h.snapshot().breaker,
            Breaker::Closed,
            "33% errors stays closed"
        );
        let h = Health::default();
        for i in 0..12 {
            h.record(i % 3 == 0, MS, t); // 2 of 3 fail, never 3 in a row
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// REQ: UPS-006, OBS-011 — failures are counted by kind, and the total still matches.
    #[test]
    fn ups_006_failures_are_counted_by_kind() {
        let h = Health::default();
        let t = Instant::now();
        h.record_outcome(Outcome::Ok, MS, t);
        h.record_outcome(Outcome::ServFail, MS, t);
        h.record_outcome(Outcome::ServFail, MS, t);
        h.record_outcome(Outcome::Timeout, 400 * MS, t);
        let s = h.snapshot();
        assert_eq!((s.requests, s.failures), (4, 3));
        let by: Vec<(&str, u64)> = Outcome::FAILURES
            .iter()
            .zip(s.failures_by_kind)
            .filter(|(_, n)| *n > 0)
            .map(|(k, n)| (k.label(), n))
            .collect();
        assert_eq!(by, vec![("timeout", 1), ("servfail", 2)]);
    }

    /// REQ: UPS-006 (review 03-04) — SERVFAIL and REFUSED are answers: three in a row leave the
    /// breaker closed and end a streak of timeouts, but a resolver that answers them to more
    /// than half of everything still opens, and three timeouts open it.
    #[test]
    fn ups_006_servfail_does_not_open_the_breaker_by_itself() {
        let t = Instant::now();
        let h = Health::default();
        for _ in 0..3 {
            h.record_outcome(Outcome::ServFail, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 0);
        assert_eq!(
            h.snapshot().failures,
            3,
            "still failures, and counted by kind"
        );
        for _ in 0..3 {
            h.record_outcome(Outcome::Refused, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);

        let h = Health::default();
        for _ in 0..3 {
            h.record_outcome(Outcome::Timeout, 400 * MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);

        // An answer between two timeouts ends the streak.
        let h = Health::default();
        for o in [
            Outcome::Timeout,
            Outcome::ServFail,
            Outcome::Timeout,
            Outcome::Timeout,
        ] {
            h.record_outcome(o, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 2);

        // Half of everything SERVFAILing is unhealthy: the rolling window still counts it.
        let h = Health::default();
        for i in 0..40 {
            let o = if i % 3 == 0 {
                Outcome::Ok
            } else {
                Outcome::ServFail
            };
            h.record_outcome(o, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// An attempt that ran from `from` to `to` milliseconds after `t`.
    fn ran(h: &Health, outcome: Outcome, t: Instant, from: u64, to: u64) -> Option<Opened> {
        let started = t + Duration::from_millis(from);
        let ended = t + Duration::from_millis(to);
        h.record_attempt(Finished {
            outcome,
            started,
            ended,
            latency: ended - started,
            probe: false,
        })
    }

    /// Opens `h` with three failures at `t`, so that its 10 s backoff runs out at `t + 10 s`.
    fn open_at(h: &Health, t: Instant) {
        for _ in 0..3 {
            h.record(false, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// REQ: UPS-006 (ADR-232) — three attempts for names the upstream is slow to resolve end in
    /// timeouts together while it answers another query: it is up, and its breaker stays closed.
    /// Before, the three timeouts were three failures in a row and opened it.
    #[test]
    fn ups_006_concurrent_timeouts_with_an_answer_inside_do_not_open_the_breaker() {
        let t = Instant::now();
        let h = Health::default();
        assert_eq!(ran(&h, Outcome::Ok, t, 10, 12), None);
        for i in 0..3 {
            assert_eq!(ran(&h, Outcome::Timeout, t, i, 2000 + i), None);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 0);
        assert_eq!(
            h.snapshot().failures_by_kind[0],
            3,
            "still counted as timeouts"
        );
    }

    /// REQ: UPS-006 (ADR-232) — a timeout during which the upstream answered something is not a
    /// failure in a row, whatever it answered (NOERROR, NXDOMAIN, SERVFAIL, REFUSED, and since
    /// ADR-266 FORMERR, NOTIMP or any other code); one during which it answered nothing is, and
    /// so is one that started after the answer.
    #[test]
    fn ups_006_a_timeout_during_which_the_upstream_answered_does_not_count() {
        for answer in [
            Outcome::Ok,
            Outcome::ServFail,
            Outcome::Refused,
            Outcome::OtherRcode,
        ] {
            let t = Instant::now();
            let h = Health::default();
            ran(&h, answer, t, 50, 100);
            ran(&h, Outcome::Timeout, t, 0, 2000);
            assert_eq!(h.consecutive_failures(), 0, "{answer:?} explains it");
            // The answer is over, and the next timeout started after it: nothing explains this one.
            ran(&h, Outcome::Timeout, t, 2000, 4000);
            assert_eq!(h.consecutive_failures(), 1, "{answer:?}: no answer inside");
        }
        // Only a timeout can be explained: a refused connection is not a name's doing.
        let t = Instant::now();
        let h = Health::default();
        ran(&h, Outcome::Ok, t, 50, 100);
        ran(&h, Outcome::Network, t, 0, 2000);
        assert_eq!(h.consecutive_failures(), 1);
    }

    /// REQ: UPS-006 (ADR-232) — an upstream that answers nothing is still benched: three
    /// timeouts one after another open it, as before, with the opening reported once.
    #[test]
    fn ups_006_three_timeouts_one_after_another_with_no_answer_open_the_breaker() {
        let t = Instant::now();
        let h = Health::default();
        assert_eq!(ran(&h, Outcome::Timeout, t, 0, 2000), None);
        assert_eq!(ran(&h, Outcome::Timeout, t, 2000, 4000), None);
        assert_eq!(h.consecutive_failures(), 2);
        assert_eq!(
            ran(&h, Outcome::Timeout, t, 4000, 6000),
            Some(Opened {
                cause: OpenCause::Consecutive,
                backoff: BASE_BACKOFF,
            })
        );
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        // Further failures of attempts that were already running don't report a second opening.
        assert_eq!(ran(&h, Outcome::Timeout, t, 4100, 6100), None);
    }

    /// REQ: UPS-006 (ADR-232) — failures whose attempts ran at the same time count once, so
    /// three queries that wait together for a silent upstream are one window, not three
    /// failures; three windows one after another open it. This is also what a busy node's
    /// dead sole upstream costs: its breaker opens after three windows (about 6 s for an
    /// attempt that uses the whole budget) instead of after three queries.
    #[test]
    fn ups_006_timeouts_that_ran_together_count_once() {
        let t = Instant::now();
        let h = Health::default();
        for i in 0..3 {
            assert_eq!(ran(&h, Outcome::Timeout, t, 100 * i, 2000 + 100 * i), None);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 1);
        // A second window, with attempts inside it that don't count, and a third.
        assert_eq!(ran(&h, Outcome::Timeout, t, 2200, 4200), None);
        assert_eq!(ran(&h, Outcome::Timeout, t, 2300, 4300), None);
        assert_eq!(h.consecutive_failures(), 2);
        assert!(ran(&h, Outcome::Timeout, t, 4300, 6300).is_some());
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// REQ: UPS-006 (ADR-232) — failures that overlap count once whatever their kind, but an
    /// answer between failures still ends the streak.
    #[test]
    fn ups_006_overlapping_failures_of_any_kind_count_once_and_an_answer_ends_the_streak() {
        let t = Instant::now();
        let h = Health::default();
        ran(&h, Outcome::Network, t, 0, 100);
        ran(&h, Outcome::BadResponse, t, 50, 120);
        ran(&h, Outcome::Unresolved, t, 60, 130);
        assert_eq!(h.consecutive_failures(), 1);
        ran(&h, Outcome::Network, t, 200, 300);
        assert_eq!(h.consecutive_failures(), 2);
        ran(&h, Outcome::ServFail, t, 310, 320);
        assert_eq!(h.consecutive_failures(), 0);
    }

    /// REQ: UPS-006 (ADR-232) — a timeout the upstream's answers explain still goes into the
    /// rolling window as an error, so an upstream that fails more than half of its attempts
    /// opens by the rate, whatever it answers in between: the opening says `rate`.
    #[test]
    fn ups_006_explained_timeouts_still_open_the_breaker_by_the_rate() {
        let t = Instant::now();
        let h = Health::default();
        ran(&h, Outcome::Ok, t, 5, 10);
        let mut opened = Vec::new();
        for i in 0..12 {
            opened.extend(ran(&h, Outcome::Timeout, t, 0, 2000 + i));
        }
        assert_eq!(
            opened,
            vec![Opened {
                cause: OpenCause::Rate,
                backoff: BASE_BACKOFF,
            }],
            "once, by the rate, after the ninth: ten samples and more than half errors"
        );
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// REQ: UPS-006, OBS-011 (ADR-232) — openings are counted by cause: three in a row, or the
    /// rate. A failed probe that opens the breaker again, and an outcome that arrives while
    /// it is open, are not openings.
    #[test]
    fn ups_006_openings_are_counted_by_cause() {
        let t = Instant::now();
        let h = Health::default();
        assert_eq!(h.snapshot().opens, [0, 0]);
        open_at(&h, t);
        assert_eq!(h.snapshot().opens, [1, 0]);
        h.record(false, MS, t);
        let p = t + BASE_BACKOFF;
        assert_eq!(h.admit(p), Admission::Probe);
        h.record(false, MS, p);
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(
            h.snapshot().opens,
            [1, 0],
            "the failed probe is no new opening"
        );
        let p = p + Duration::from_secs(20);
        assert_eq!(h.admit(p), Admission::Probe);
        h.record(true, MS, p);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        for i in 0..12 {
            h.record(i % 3 == 0, MS, p);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(h.snapshot().opens, [1, 1]);
        assert_eq!(
            OpenCause::ALL.map(OpenCause::label),
            ["consecutive", "rate"]
        );
    }

    /// REQ: UPS-006 (ADR-198, ADR-232) — a check that took the half-open probe settles it
    /// alone: failures of queries that end meanwhile (a last resort's attempt for a name the
    /// upstream is slow to resolve) don't double the backoff, and answers to them don't close
    /// it; the check's own outcome does either.
    #[test]
    fn ups_006_a_check_that_took_the_probe_settles_it_alone() {
        let t = Instant::now();
        let h = Health::default();
        open_at(&h, t);
        let p = t + Duration::from_secs(11);
        assert!(
            !h.check_due(t + Duration::from_secs(5)),
            "backoff not run out"
        );
        assert!(!h.begin_check(t + Duration::from_secs(5)));
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert!(h.check_due(p));
        assert!(h.begin_check(p));
        assert_eq!(h.snapshot().breaker, Breaker::HalfOpen);
        assert!(!h.check_due(p), "one check at a time");
        assert!(!h.begin_check(p));
        assert_eq!(h.admit(p), Admission::No, "a query isn't the probe");

        // Queries end meanwhile.
        assert_eq!(ran(&h, Outcome::Timeout, p, 0, 400), None);
        assert_eq!(ran(&h, Outcome::Network, p, 0, 20), None);
        assert_eq!(
            h.snapshot().breaker,
            Breaker::HalfOpen,
            "failures settle nothing"
        );
        assert_eq!(ran(&h, Outcome::Ok, p, 0, 30), None);
        assert_eq!(h.snapshot().breaker, Breaker::HalfOpen, "nor do answers");
        assert_eq!(h.admit(p), Admission::No);

        // The check ends.
        let end = p + Duration::from_millis(40);
        h.record_attempt(Finished {
            outcome: Outcome::Ok,
            started: p,
            ended: end,
            latency: end - p,
            probe: true,
        });
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.admit(end), Admission::Yes);

        // A check that fails opens it again with the backoff doubled: 20 s.
        let h = Health::default();
        open_at(&h, t);
        assert!(h.begin_check(p));
        ran(&h, Outcome::Ok, p, 0, 30);
        let end = p + Duration::from_millis(400);
        h.record_attempt(Finished {
            outcome: Outcome::Timeout,
            started: p,
            ended: end,
            latency: end - p,
            probe: true,
        });
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(h.admit(end + Duration::from_secs(15)), Admission::No);
        assert_eq!(h.admit(end + Duration::from_secs(21)), Admission::Probe);
    }

    /// REQ: UPS-006 (ADR-232) — a check that never records an outcome doesn't hold the probe for
    /// ever: after [`CHECK_HOLD`] another check may take it, and any outcome settles the breaker
    /// as it does when no check is running.
    #[test]
    fn ups_006_a_lost_check_does_not_hold_the_probe_for_ever() {
        let t = Instant::now();
        let h = Health::default();
        open_at(&h, t);
        let p = t + Duration::from_secs(11);
        assert!(h.begin_check(p));
        let later = p + CHECK_HOLD;
        assert!(h.check_due(later));
        assert_eq!(ran(&h, Outcome::Ok, later, 0, 30), None);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);

        let h = Health::default();
        open_at(&h, t);
        assert!(h.begin_check(p));
        assert!(h.begin_check(later), "a second check takes it");
    }

    /// REQ: UPS-006 (ADR-198) — a check that finds a query's probe out takes no second probe,
    /// and whichever of the two is recorded first settles the breaker, as before.
    #[test]
    fn ups_006_a_check_does_not_take_a_probe_a_query_holds() {
        let t = Instant::now();
        let h = Health::default();
        open_at(&h, t);
        let p = t + Duration::from_secs(11);
        assert_eq!(h.admit(p), Admission::Probe);
        assert!(!h.check_due(p));
        assert!(!h.begin_check(p));
        // The check's outcome is recorded as any attempt's: its answer closes the breaker.
        assert_eq!(ran(&h, Outcome::Ok, p, 0, 30), None);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
    }

    /// REQ: UPS-006 (ADR-232) — an upstream an active check loop looks after is not probed by a
    /// query at the end of its backoff: the check takes the probe, so a query for a name the
    /// upstream is slow to resolve can't fail it and double the backoff. Only if the check
    /// hasn't started within [`CHECK_GRACE`] may a query take the probe; with no loop (no active
    /// checks, a draft upstream) the first query takes it at once, as before.
    #[test]
    fn ups_006_a_watched_upstream_is_probed_by_its_check_not_by_a_query() {
        let t = Instant::now();
        let h = Health::default();
        h.watch();
        open_at(&h, t);
        let due = t + BASE_BACKOFF;
        assert_eq!(h.admit(t + BASE_BACKOFF.saturating_sub(MS)), Admission::No);
        assert_eq!(h.admit(due), Admission::No, "left to the check");
        assert_eq!(h.admit(due + Duration::from_secs(1)), Admission::No);
        assert!(h.check_due(due));
        assert_eq!(
            h.admit(due + CHECK_GRACE),
            Admission::Probe,
            "the check didn't come: a query may"
        );

        let h = Health::default();
        h.watch();
        open_at(&h, t);
        assert!(h.begin_check(due));
        assert_eq!(
            h.admit(due + CHECK_GRACE),
            Admission::No,
            "the check holds it"
        );

        // Two loops for a moment (a reload), and then one: still looked after.
        let h = Health::default();
        h.watch();
        h.watch();
        h.unwatch();
        open_at(&h, t);
        assert_eq!(h.admit(due), Admission::No);
        h.unwatch();
        assert_eq!(h.admit(due), Admission::Probe, "nobody looks after it now");
    }

    /// Ends a check that took the probe at `at` with `outcome`, 5 ms later.
    fn check_ends(h: &Health, at: Instant, outcome: Outcome) -> Instant {
        let ended = at + 5 * MS;
        h.record_attempt(Finished {
            outcome,
            started: at,
            ended,
            latency: 5 * MS,
            probe: true,
        });
        ended
    }

    /// REQ: UPS-006 (ADR-198, ADR-232) — an upstream whose check is answered but fails (REFUSED,
    /// FORMERR or SERVFAIL for `. NS`: it is up, and a stub zone is what fits it) is probed by a
    /// query at the end of its next backoff, as it was before checks took the probe, so it
    /// recovers on a node with queries. A check that gets no answer keeps the check as the probe,
    /// and the last check decides.
    #[test]
    fn ups_006_a_check_answered_with_a_refusal_releases_the_next_probe_to_a_query() {
        let t = Instant::now();
        let first = t + Duration::from_secs(11);
        for refusal in [Outcome::Refused, Outcome::OtherRcode, Outcome::ServFail] {
            let h = Health::default();
            h.watch();
            open_at(&h, t);
            assert!(h.begin_check(first));
            let end = check_ends(&h, first, refusal);
            assert_eq!(h.snapshot().breaker, Breaker::Open);
            let due = end + 2 * BASE_BACKOFF;
            let early = end + (2 * BASE_BACKOFF).saturating_sub(2 * MS);
            assert_eq!(h.admit(early), Admission::No, "{refusal:?}: not yet");
            assert_eq!(
                h.admit(due),
                Admission::Probe,
                "{refusal:?}: a query is the probe"
            );
        }

        // No answer at all (silence, an error, a malformed answer): the check keeps the probe.
        for silence in [Outcome::Timeout, Outcome::Network, Outcome::BadResponse] {
            let h = Health::default();
            h.watch();
            open_at(&h, t);
            assert!(h.begin_check(first));
            let due = check_ends(&h, first, silence) + 2 * BASE_BACKOFF;
            assert_eq!(
                h.admit(due),
                Admission::No,
                "{silence:?}: left to the check"
            );
            assert!(h.check_due(due));
        }

        // The last check decides: a refusal, then silence, hands the probe back to the check.
        let h = Health::default();
        h.watch();
        open_at(&h, t);
        assert!(h.begin_check(first));
        let due = check_ends(&h, first, Outcome::Refused) + 2 * BASE_BACKOFF;
        assert!(h.begin_check(due), "a check may still take the probe first");
        let due = check_ends(&h, due, Outcome::Timeout) + 4 * BASE_BACKOFF;
        assert_eq!(h.admit(due), Admission::No);

        // A success clears it: the next opening is the check's again.
        let h = Health::default();
        h.watch();
        open_at(&h, t);
        assert!(h.begin_check(first));
        let due = check_ends(&h, first, Outcome::Refused) + 2 * BASE_BACKOFF;
        assert_eq!(h.admit(due), Admission::Probe);
        assert_eq!(ran(&h, Outcome::Ok, due, 0, 5), None);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        open_at(&h, due);
        let again = due + BASE_BACKOFF;
        assert_eq!(h.admit(again), Admission::No, "the check's again");
    }

    /// REQ: UPS-006 (ADR-232) — the latest answer explains a timeout whatever order answers are
    /// recorded in: one that ended earlier but is recorded later doesn't move it back, and one
    /// stamped just after the timeout's end but recorded before it explains it too. Both only
    /// add to what is explained, the direction in which a mistake costs nothing.
    #[test]
    fn ups_006_the_latest_answer_explains_a_timeout_in_whatever_order_answers_are_recorded() {
        let t = Instant::now();
        let h = Health::default();
        ran(&h, Outcome::Ok, t, 480, 500);
        ran(&h, Outcome::Ok, t, 90, 100);
        ran(&h, Outcome::Timeout, t, 400, 2000);
        assert_eq!(
            h.consecutive_failures(),
            0,
            "the answer at 500 ms is still the latest"
        );

        let h = Health::default();
        ran(&h, Outcome::Ok, t, 2000, 2005);
        ran(&h, Outcome::Timeout, t, 100, 2000);
        assert_eq!(
            h.consecutive_failures(),
            0,
            "an answer stamped after its end explains it"
        );

        // An answer from before the attempt started explains nothing.
        let h = Health::default();
        ran(&h, Outcome::Ok, t, 0, 50);
        ran(&h, Outcome::Timeout, t, 50, 2050);
        assert_eq!(h.consecutive_failures(), 1);
    }

    /// Runs `pattern` (true: a timeout that an answer inside its window explains, false: an
    /// answer) over 100 attempts, one ending every 100 ms, and returns the openings.
    fn explained_stream(h: &Health, t: Instant, pattern: &[bool]) -> Vec<Opened> {
        let mut opened = Vec::new();
        let mut last_answer_end = 0;
        for (i, &timeout) in (0u64..100).zip(pattern.iter().cycle()) {
            let end = 100 * i + 100;
            if timeout {
                // Started before the latest answer ended: that answer is inside its window.
                opened.extend(ran(h, Outcome::Timeout, t, last_answer_end - 5, end));
            } else {
                opened.extend(ran(h, Outcome::Ok, t, end - 10, end));
                last_answer_end = end;
            }
        }
        opened
    }

    /// REQ: UPS-006 (ADR-232) — what the rate rule still decides: an upstream whose timeouts are
    /// all explained by its answers stays closed while it fails 40 % of what it is asked (it
    /// answers the rest), and opens, by the rate, when it fails 60 %.
    #[test]
    fn ups_006_forty_percent_explained_timeouts_stay_closed_and_sixty_open_by_the_rate() {
        let t = Instant::now();
        let h = Health::default();
        let opened = explained_stream(&h, t, &[false, true, false, true, false]);
        assert!(
            opened.is_empty(),
            "40 %: never more than half of the window"
        );
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 0, "every timeout is explained");
        assert_eq!(h.snapshot().opens, [0, 0]);

        let h = Health::default();
        let opened = explained_stream(&h, t, &[false, true, false, true, true]);
        assert_eq!(
            opened,
            vec![Opened {
                cause: OpenCause::Rate,
                backoff: BASE_BACKOFF,
            }]
        );
        assert_eq!(h.snapshot().opens, [0, 1]);
    }

    /// REQ: UPS-006, OBS-011 (ADR-266) — which outcomes are answers, and that no outcome or
    /// metric label was added or renamed to say so: the seven failure kinds are the ones that were.
    #[test]
    fn ups_006_the_outcomes_that_are_answers_and_the_labels_they_keep() {
        let answers: Vec<&str> = [
            Outcome::Ok,
            Outcome::Timeout,
            Outcome::Network,
            Outcome::BadResponse,
            Outcome::Unresolved,
            Outcome::ServFail,
            Outcome::Refused,
            Outcome::OtherRcode,
        ]
        .into_iter()
        .filter(|o| o.is_answer())
        .map(Outcome::label)
        .collect();
        assert_eq!(
            answers,
            ["servfail", "refused", "other_rcode"],
            "an error code from an upstream that is up says no to the question and is no outage"
        );
        assert_eq!(
            Outcome::FAILURES.map(Outcome::label),
            [
                "timeout",
                "network",
                "bad_response",
                "unresolved",
                "servfail",
                "refused",
                "other_rcode"
            ]
        );
        assert_eq!(FAILURE_KINDS, 7);
    }

    /// REQ: UPS-006 (ADR-266) — FORMERR, NOTIMP and any other error code are answers, as SERVFAIL
    /// and REFUSED are: three in a row leave the breaker closed with no failure in a row, and they
    /// end a streak of timeouts, but they are still errors in the window and by kind.
    #[test]
    fn ups_006_other_rcode_is_an_answer_not_a_dead_upstream() {
        let t = Instant::now();
        let h = Health::default();
        for i in 0..3 {
            assert_eq!(ran(&h, Outcome::OtherRcode, t, 10 * i, 10 * i + 5), None);
        }
        let s = h.snapshot();
        assert_eq!(s.breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 0);
        assert_eq!(s.opens, [0, 0]);
        assert_eq!((s.requests, s.failures), (3, 3), "still errors");
        let kind = Outcome::FAILURES
            .iter()
            .position(|k| *k == Outcome::OtherRcode)
            .unwrap();
        assert_eq!(s.failures_by_kind[kind], 3, "and counted by kind");
        assert!(
            (s.error_rate - 1.0).abs() < f64::EPSILON,
            "{}",
            s.error_rate
        );

        // An answer between two timeouts ends the streak.
        let h = Health::default();
        for (at, o) in (0u64..).step_by(100).zip([
            Outcome::Timeout,
            Outcome::OtherRcode,
            Outcome::Timeout,
            Outcome::Timeout,
        ]) {
            ran(&h, o, t, at, at + 5);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 2);

        // A question asked ahead (a validation's plan) never touches the streak, whatever it came
        // to, so nothing here tells the old classification from the new one. Where its error code
        // does matter, that it is an answer which explains a timeout that ran meanwhile, is
        // `ups_006_an_answer_to_a_question_asked_ahead_explains_a_timeout_that_ran_meanwhile`,
        // which runs `OtherRcode` with the other answers and fails if it stops being one.
    }

    /// REQ: UPS-006 (ADR-266) — the rolling window still decides for an upstream that answers
    /// FORMERR to most of what it is asked: ten of them in a row open it, by the rate, after the
    /// tenth and not before, when the window holds no earlier successes, and 26 of them in a row
    /// open it when the window of 50 is full of successes (25 of 50 are not more than half); a
    /// pattern below the rate never does, however many of them come one after another (three,
    /// then seven good ones: 30 %).
    #[test]
    fn ups_006_other_rcode_answers_open_by_the_rate_only() {
        let t = Instant::now();
        let h = Health::default();
        let mut opened = Vec::new();
        for i in 0..9 {
            opened.extend(ran(&h, Outcome::OtherRcode, t, 10 * i, 10 * i + 5));
        }
        assert!(opened.is_empty(), "nine samples are too few for the rate");
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        opened.extend(ran(&h, Outcome::OtherRcode, t, 90, 95));
        assert_eq!(
            opened,
            vec![Opened {
                cause: OpenCause::Rate,
                backoff: BASE_BACKOFF,
            }],
            "the tenth: ten samples and more than half errors"
        );
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        assert_eq!(h.snapshot().opens, [0, 1]);

        // After a full window of successes it takes 26 in a row: more than half of the 50 slots.
        let h = Health::default();
        for i in 0..50u64 {
            assert_eq!(ran(&h, Outcome::Ok, t, 10 * i, 10 * i + 5), None);
        }
        let mut opened = Vec::new();
        for i in 50..75u64 {
            opened.extend(ran(&h, Outcome::OtherRcode, t, 10 * i, 10 * i + 5));
        }
        assert!(opened.is_empty(), "25 of 50 are not more than half");
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        opened.extend(ran(&h, Outcome::OtherRcode, t, 750, 755));
        assert_eq!(
            opened,
            vec![Opened {
                cause: OpenCause::Rate,
                backoff: BASE_BACKOFF,
            }],
            "the 26th"
        );
        assert_eq!(h.snapshot().opens, [0, 1]);

        // Three FORMERR one after another, seven good ones, again and again.
        let h = Health::default();
        for i in 0..60u64 {
            let o = if i % 10 < 3 {
                Outcome::OtherRcode
            } else {
                Outcome::Ok
            };
            assert_eq!(ran(&h, o, t, 10 * i, 10 * i + 5), None, "attempt {i}");
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(h.snapshot().opens, [0, 0]);
        assert_eq!(h.consecutive_failures(), 0);
    }

    #[test]
    fn ups_005_ewma_tracks_latency() {
        let h = Health::default();
        let t = Instant::now();
        h.record(true, 10 * MS, t);
        assert_eq!(h.ewma(), Some(10 * MS));
        h.record(true, 20 * MS, t);
        let e = h.ewma().unwrap().as_secs_f64() * 1000.0;
        assert!((e - 12.0).abs() < 0.01, "{e}");
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — the failures of questions asked ahead are counted (the
    /// requests, the failures and their kinds) but never open a breaker: not as consecutive failures
    /// (eight at once in one query would), not through the rolling window, and they don't move the
    /// EWMA. The member's failures of real questions count as they always did.
    #[test]
    fn ups_006_failures_of_questions_asked_ahead_do_not_open_the_breaker() {
        let h = Health::default();
        let t = Instant::now();
        h.record(true, 10 * MS, t);
        for _ in 0..40 {
            h.record_speculative(Outcome::Timeout, 400 * MS, t);
            h.record_speculative(Outcome::ServFail, MS, t);
        }
        let s = h.snapshot();
        assert_eq!(s.breaker, Breaker::Closed);
        assert_eq!(h.consecutive_failures(), 0);
        assert!(s.error_rate < f64::EPSILON, "{}", s.error_rate);
        assert_eq!(h.ewma(), Some(10 * MS));
        assert_eq!((s.requests, s.failures), (81, 80));
        let kind = |o: Outcome| Outcome::FAILURES.iter().position(|k| *k == o).unwrap();
        assert_eq!(s.failures_by_kind[kind(Outcome::Timeout)], 40);
        assert_eq!(s.failures_by_kind[kind(Outcome::ServFail)], 40);
        // A real question's three timeouts in a row open it, as before.
        for _ in 0..3 {
            h.record_outcome(Outcome::Timeout, 400 * MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — a failure of a question asked ahead hands the next attempt on
    /// the member over to the next member at once for a while, as a failure of a real question does, and
    /// an answer of the member ends that; it opens no breaker.
    #[test]
    fn ups_006_a_failure_of_a_question_asked_ahead_hands_the_next_attempt_over_at_once() {
        let h = Health::default();
        let t = Instant::now();
        assert!(!h.hedges_now(t));
        h.record_speculative(Outcome::Timeout, 400 * MS, t);
        assert!(h.hedges_now(t + Duration::from_secs(9)), "for 10 s");
        assert!(!h.hedges_now(t + Duration::from_secs(11)), "and no longer");
        assert_eq!(h.consecutive_failures(), 0);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        h.record_speculative(Outcome::Timeout, 400 * MS, t);
        h.record(true, MS, t);
        assert!(!h.hedges_now(t), "an answer of the member ends it");
        h.record(false, MS, t);
        assert!(
            h.hedges_now(t + Duration::from_secs(60)),
            "a real failure stays until an answer"
        );
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — an answer to a question asked ahead is an answer like any
    /// other: it ends a streak of failures, and a half-open probe that failed speculatively is
    /// freed for the next query, with the breaker neither closed nor opened again by it.
    #[test]
    fn ups_006_a_question_asked_ahead_answered_counts_and_its_failure_frees_the_probe() {
        let h = Health::default();
        let t = Instant::now();
        h.record(false, MS, t);
        h.record(false, MS, t);
        assert_eq!(h.consecutive_failures(), 2);
        h.record_speculative(Outcome::Ok, MS, t);
        assert_eq!(h.consecutive_failures(), 0);
        for _ in 0..3 {
            h.record(false, MS, t);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Open);
        let later = t + Duration::from_secs(11);
        assert_eq!(h.admit(later), Admission::Probe);
        assert_eq!(h.admit(later), Admission::No, "one probe at a time");
        h.record_speculative(Outcome::Timeout, 400 * MS, later);
        assert_eq!(h.snapshot().breaker, Breaker::HalfOpen);
        assert_eq!(
            h.admit(later),
            Admission::Probe,
            "the speculative failure freed the probe"
        );
        h.record(true, MS, later);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
    }

    /// REQ: UPS-006, DNS-011 (ADR-230, ADR-232, ADR-266) — a SERVFAIL, REFUSED or other error code
    /// that comes back for a question asked ahead is an answer like any other: the upstream is
    /// up, so it explains a timeout of a question that was out meanwhile. A timeout of a
    /// question asked ahead is no answer.
    #[test]
    fn ups_006_an_answer_to_a_question_asked_ahead_explains_a_timeout_that_ran_meanwhile() {
        for answer in [Outcome::ServFail, Outcome::Refused, Outcome::OtherRcode] {
            let t = Instant::now();
            let h = Health::default();
            h.record_speculative(answer, MS, t + 150 * MS);
            ran(&h, Outcome::Timeout, t, 0, 2000);
            assert_eq!(h.consecutive_failures(), 0, "{answer:?} explains it");
            assert_eq!(h.snapshot().breaker, Breaker::Closed, "{answer:?}");
        }
        let t = Instant::now();
        let h = Health::default();
        h.record_speculative(Outcome::Timeout, 400 * MS, t + 150 * MS);
        ran(&h, Outcome::Timeout, t, 0, 2000);
        assert_eq!(h.consecutive_failures(), 1, "a timeout is no answer");
    }

    /// REQ: UPS-006, DNS-011 (ADR-230, ADR-232) — a failure of a question asked ahead frees a
    /// half-open probe that a query held, but not one an active check holds: the check's outcome
    /// alone settles it. A check that was lost (its hold ran out) holds nothing.
    #[test]
    fn ups_006_a_failed_question_asked_ahead_does_not_free_the_probe_a_check_holds() {
        let t = Instant::now();
        let h = Health::default();
        open_at(&h, t);
        let p = t + Duration::from_secs(11);
        assert!(h.begin_check(p));
        h.record_speculative(Outcome::Timeout, 400 * MS, p + 100 * MS);
        assert_eq!(h.snapshot().breaker, Breaker::HalfOpen);
        assert!(
            !h.check_due(p + 100 * MS),
            "the check still holds the probe"
        );
        assert!(!h.begin_check(p + 100 * MS));
        assert_eq!(
            h.admit(p + 100 * MS),
            Admission::No,
            "a query isn't the probe"
        );
        check_ends(&h, p, Outcome::Ok);
        assert_eq!(h.snapshot().breaker, Breaker::Closed);

        // A check that never ended holds the probe for CHECK_HOLD only.
        let h = Health::default();
        open_at(&h, t);
        assert!(h.begin_check(p));
        h.record_speculative(Outcome::Timeout, 400 * MS, p + CHECK_HOLD);
        assert_eq!(
            h.admit(p + CHECK_HOLD),
            Admission::Probe,
            "the hold ran out"
        );
    }

    /// REQ: UPS-006, DNS-011 (ADR-230, ADR-232) — an attempt recorded with its start and end
    /// ([`Health::record_attempt`]: what every attempt of a query comes to) that is answered ends
    /// the mark of a failed question asked ahead, as the instantaneous record does.
    #[test]
    fn ups_006_an_attempt_recorded_with_its_times_ends_the_mark_of_a_failed_question_asked_ahead() {
        let t = Instant::now();
        let h = Health::default();
        h.record_speculative(Outcome::Timeout, 400 * MS, t);
        assert!(h.hedges_now(t + Duration::from_secs(1)));
        assert_eq!(ran(&h, Outcome::Ok, t, 10, 30), None);
        assert!(
            !h.hedges_now(t + Duration::from_secs(1)),
            "an answer ends it"
        );
    }

    /// REQ: UPS-006, DNS-011 (ADR-230, ADR-232) — a query that makes a plan ask eight questions
    /// ahead that all time out, and three attempts of real questions that fail together, are no
    /// evidence that the upstream is down: the breaker stays closed. Failures of real questions
    /// one after the other still open it exactly as without any question asked ahead, and the
    /// questions asked ahead that fail between them neither count nor end the streak.
    #[test]
    fn ups_006_eight_questions_asked_ahead_and_three_concurrent_failures_leave_the_breaker_closed()
    {
        let t = Instant::now();
        let h = Health::default();
        for _ in 0..8 {
            h.record_speculative(Outcome::Timeout, 400 * MS, t + 400 * MS);
        }
        for i in 0..3 {
            assert_eq!(ran(&h, Outcome::Timeout, t, i, 400 + i), None);
        }
        assert_eq!(h.snapshot().breaker, Breaker::Closed);
        assert_eq!(
            h.consecutive_failures(),
            1,
            "the three that ran together count once"
        );
        assert_eq!(h.snapshot().opens, [0, 0]);

        h.record_speculative(Outcome::Timeout, 400 * MS, t + 900 * MS);
        assert_eq!(ran(&h, Outcome::Timeout, t, 500, 900), None);
        assert_eq!(h.consecutive_failures(), 2);
        h.record_speculative(Outcome::Timeout, 400 * MS, t + 1400 * MS);
        assert_eq!(
            ran(&h, Outcome::Timeout, t, 1000, 1400),
            Some(Opened {
                cause: OpenCause::Consecutive,
                backoff: BASE_BACKOFF,
            })
        );
        let s = h.snapshot();
        assert_eq!(s.breaker, Breaker::Open);
        assert_eq!(s.opens, [1, 0]);
        assert_eq!((s.requests, s.failures), (15, 15), "all of them counted");
    }

    /// REQ: OBS-011 (ADR-244) — `won` counts winning answers independently of attempts.
    #[test]
    fn obs_011_health_tracks_winning_answers_independently_of_attempts() {
        let h = Health::default();
        let t = Instant::now();
        assert_eq!(h.snapshot().won, 0);
        h.record_outcome(Outcome::Ok, 10 * MS, t);
        h.record_outcome(Outcome::Ok, 12 * MS, t + MS);
        assert_eq!(h.snapshot().requests, 2);
        assert_eq!(h.snapshot().won, 0, "an attempt alone is not a win");
        h.record_win();
        assert_eq!(h.snapshot().won, 1);
    }
}
