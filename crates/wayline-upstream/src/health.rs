//! Per-upstream health: EWMA latency, rolling outcome window, and a circuit breaker.
//!
//! REQ: UPS-006, `spec/04` §5 — rolling window of the last 50 outcomes; > 50% errors with
//! ≥ 10 samples opens the breaker for 10 s (doubling to 5 min), then half-open (one probe).
//! Addition (ADR-013): 3 consecutive failures also open it, so a dead upstream stops costing
//! client latency after 3 queries instead of 10.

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

/// Circuit breaker state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Breaker {
    Closed,
    Open,
    /// One probe allowed; its outcome closes or re-opens the breaker.
    HalfOpen,
}

/// REQ: UPS-006, OBS-011 — what an attempt came to. NOERROR and NXDOMAIN are successes;
/// everything else is a failure, counted by kind so that a failure rate can be read.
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
    /// Any other RCODE (FORMERR, NOTIMP, ...).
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

    /// REQ: UPS-006 — SERVFAIL and REFUSED are answers: the upstream is up and said no, which
    /// is often the domain's doing (a lame or DNSSEC-broken name that a browser retries). They
    /// still count in the rolling error window (an upstream that SERVFAILs half of everything
    /// is unhealthy) and still send the query to the next member, but they are not the
    /// upstream being *down*: they don't count toward the consecutive failures that open the
    /// breaker, and their latency is the real one, not the attempt's timeout.
    pub fn is_answer(self) -> bool {
        matches!(self, Self::ServFail | Self::Refused)
    }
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
    requests: u64,
    failures: u64,
    by_kind: [u64; FAILURE_KINDS],
}

/// Thread-safe health tracker for one upstream.
#[derive(Debug)]
pub struct Health(Mutex<Inner>);

impl Default for Health {
    fn default() -> Self {
        Self(Mutex::new(Inner {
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
            requests: 0,
            failures: 0,
            by_kind: [0; FAILURE_KINDS],
        }))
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
    pub fn admit(&self, now: Instant) -> Admission {
        let mut h = self.0.lock();
        match h.breaker {
            Breaker::Closed => Admission::Yes,
            Breaker::Open if h.open_until.is_some_and(|t| now >= t) => {
                h.breaker = Breaker::HalfOpen;
                h.probe_in_flight = true;
                Admission::Probe
            }
            Breaker::HalfOpen if !h.probe_in_flight => {
                h.probe_in_flight = true;
                Admission::Probe
            }
            Breaker::Open | Breaker::HalfOpen => Admission::No,
        }
    }

    /// REQ: UPS-006, OBS-011 — records an attempt with what went wrong, so that failures can
    /// be told apart (`wayline_upstream_failures_total{kind}`); then as [`Self::record`].
    pub fn record_outcome(&self, outcome: Outcome, latency: Duration, now: Instant) {
        let mut h = self.0.lock();
        if let Some(i) = outcome.index() {
            h.by_kind[i] += 1;
        }
        let ok = outcome == Outcome::Ok;
        h.observe(ok, !ok && !outcome.is_answer(), latency, now);
    }

    /// Records an attempt's outcome. Failures count as `latency` toward the EWMA too, so a
    /// slow or dead upstream sorts behind healthy ones under `fastest`.
    pub fn record(&self, ok: bool, latency: Duration, now: Instant) {
        self.0.lock().observe(ok, !ok, latency, now);
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — records an attempt made for a question asked ahead of the
    /// one that needs it (a validation's plan), by what it came to: an answer counts as any
    /// other. A failure is counted (`requests`, `failures` and its kind, so that the metrics
    /// show it) but doesn't enter the rolling window, the consecutive failures or the EWMA: a
    /// breaker opens on the member's failures of the questions clients asked, not on how many
    /// questions one client's query makes a plan ask at once. It frees a half-open probe the
    /// attempt held (the next query takes it).
    pub fn record_speculative(&self, outcome: Outcome, latency: Duration, now: Instant) {
        if outcome == Outcome::Ok {
            self.record_outcome(outcome, latency, now);
            return;
        }
        let mut h = self.0.lock();
        h.requests += 1;
        h.failures += 1;
        h.last_used = Some(now);
        h.speculative_failure = Some(now);
        if let Some(i) = outcome.index() {
            h.by_kind[i] += 1;
        }
        if h.breaker == Breaker::HalfOpen {
            h.probe_in_flight = false;
        }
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
    /// One attempt. `ok` goes into the rolling window; `down` (a failure that isn't an answer,
    /// see [`Outcome::is_answer`]) is what counts toward the consecutive failures that open the
    /// breaker, and an attempt that was answered ends the streak.
    fn observe(&mut self, ok: bool, down: bool, latency: Duration, now: Instant) {
        self.requests += 1;
        self.last_used = Some(now);
        if ok {
            self.speculative_failure = None;
        }
        let us = latency.as_secs_f64() * 1e6;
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
            self.consecutive_failures += 1;
            self.last_failure = Some(now);
        } else {
            self.consecutive_failures = 0;
        }

        match self.breaker {
            Breaker::HalfOpen => {
                self.probe_in_flight = false;
                if ok {
                    self.breaker = Breaker::Closed;
                    self.backoff = BASE_BACKOFF;
                    self.reset_window();
                } else {
                    let next = (self.backoff * 2).min(MAX_BACKOFF);
                    self.backoff = next;
                    self.breaker = Breaker::Open;
                    self.open_until = Some(now + next);
                }
            }
            Breaker::Closed => {
                let too_many = self.filled >= MIN_SAMPLES && self.errors * 2 > self.filled;
                if too_many || self.consecutive_failures >= CONSECUTIVE_TO_OPEN {
                    self.breaker = Breaker::Open;
                    self.open_until = Some(now + self.backoff);
                    self.reset_window();
                }
            }
            Breaker::Open => {}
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
}
