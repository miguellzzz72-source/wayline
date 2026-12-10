//! Upstream groups: selection strategies, retries within a time budget, and hedging.
//!
//! REQ: UPS-005 (`failover`, `round_robin`, `weighted`, `fastest`, `parallel`), UPS-006 (failover within
//! one query, never SERVFAIL without at least one attempt). ADR-013 (hedged attempts).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use wayline_proto::{rcode, summarize};
use tokio::task::JoinSet;

use crate::health::Admission;
use crate::upstream::{ExchangeError, Question, Upstream};

/// Selection strategy (`spec/04` §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Failover,
    RoundRobin,
    Weighted,
    Fastest,
    Parallel { fanout: usize },
}

/// Probability that `fastest` explores another member (`spec/04` §4: ε = 5%).
const EPSILON: f64 = 0.05;

/// A successful resolution.
#[derive(Clone, Debug)]
pub struct Answer {
    pub bytes: Vec<u8>,
    /// Upstream that answered.
    pub upstream_id: u16,
    pub attempts: u8,
}

/// Why resolution failed entirely.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("all upstreams failed ({attempts} attempts); last error: {last}")]
    AllFailed { attempts: u8, last: String },
    #[error("time budget exhausted after {attempts} attempts")]
    Budget { attempts: u8 },
    #[error("group has no members")]
    Empty,
}

/// One position of a query's attempt order.
#[derive(Clone, Debug)]
struct Attempt {
    up: Arc<Upstream>,
    /// Start the next attempt at once rather than after this one's hedge delay: a probe, an
    /// exploratory pick, a last resort, or a member whose last attempt failed.
    hedge_now: bool,
    /// REQ: UPS-006 (ADR-165) — no member to hand over to: the attempt may use the rest of the
    /// query's budget ([`Upstream::timeout_for`]).
    patient: bool,
}

/// A named set of upstreams with a strategy.
#[derive(Debug)]
pub struct Group {
    pub name: String,
    members: Vec<Arc<Upstream>>,
    /// REQ: UPS-013 (ADR-264) — upstreams asked only while no member has a closed breaker, in
    /// the order they are asked. Empty for almost every group.
    backups: Vec<Arc<Upstream>>,
    strategy: Strategy,
    rr: AtomicUsize,
    /// Smooth weighted round-robin state (current weights), one per member (never per backup).
    wrr: Mutex<Vec<i64>>,
    /// REQ: DNS-015 (T9.9) — a member sends clients' subnets, so answers are cached per subnet.
    ecs_client: bool,
    /// REQ: UPS-013, OBS-011 (ADR-264) — queries a backup of this group answered
    /// (`wayline_upstream_group_backup_answers_total`).
    backup_answers: AtomicU64,
}

/// A query's attempt order: the attempts, and how many of its first entries start together.
struct Order {
    attempts: Vec<Attempt>,
    /// REQ: UPS-005 — how many of the first attempts `parallel` starts at once (0 for the other
    /// strategies): its racing members. REQ: UPS-013 (ADR-264) — never a backup: a backup is
    /// started behind a probe (which is hedged at once) or by a member's hedge, one at a time.
    racing: usize,
}

impl Group {
    pub fn new(name: impl Into<String>, members: Vec<Arc<Upstream>>, strategy: Strategy) -> Self {
        let n = members.len();
        let ecs_client = members.iter().any(|u| u.ecs_client);
        Self {
            ecs_client,
            name: name.into(),
            members,
            backups: Vec::new(),
            strategy,
            rr: AtomicUsize::new(0),
            wrr: Mutex::new(vec![0; n]),
            backup_answers: AtomicU64::new(0),
        }
    }

    /// REQ: UPS-013 (ADR-264) — this group with `backups`, asked only while no member has a closed
    /// breaker. Configuration refuses `ecs = "client"` on a backup; if one sends clients' subnets
    /// all the same, the group's answers are cached per subnet, as they are for a member that does.
    #[must_use]
    pub fn with_backups(mut self, backups: Vec<Arc<Upstream>>) -> Self {
        self.ecs_client = self.ecs_client || backups.iter().any(|u| u.ecs_client);
        self.backups = backups;
        self
    }

    /// REQ: DNS-015 (T9.9) — true if answers depend on the client's subnet.
    pub fn ecs_client(&self) -> bool {
        self.ecs_client
    }

    pub fn members(&self) -> &[Arc<Upstream>] {
        &self.members
    }

    /// REQ: UPS-013 (ADR-264) — the backups, in the order they are asked.
    pub fn backups(&self) -> &[Arc<Upstream>] {
        &self.backups
    }

    /// REQ: UPS-013, OBS-011 (ADR-264) — whether the group has backups and runs on them: no member
    /// has a closed breaker (half-open counts as benched), so a query's order carries the backups.
    /// Reads breaker snapshots (one lock per member): for a scrape or a health read, never a query.
    pub fn on_backup(&self) -> bool {
        !self.backups.is_empty()
            && !self
                .members
                .iter()
                .any(|m| m.health.snapshot().breaker == crate::health::Breaker::Closed)
    }

    /// REQ: UPS-013, OBS-011 (ADR-264) — how many queries a backup of this group has answered.
    pub fn backup_answers(&self) -> u64 {
        self.backup_answers.load(Ordering::Relaxed)
    }

    /// REQ: UPS-013, OBS-011 (ADR-264) — a query's winning answer came from upstream `id`:
    /// counted when it is one of this group's backups. Lock-free, and one comparison per backup
    /// (none for a group without), so every caller that learns the winner may call it.
    pub fn note_answer(&self, id: u16) {
        if self.backups.iter().any(|b| b.id == id) {
            self.backup_answers.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn strategy(&self) -> Strategy {
        self.strategy
    }

    /// REQ: UPS-005 — how many members `parallel` starts at once; none for the strategies that
    /// try one member at a time.
    fn racing(&self) -> usize {
        match self.strategy {
            Strategy::Parallel { fanout } => fanout.max(1),
            _ => 0,
        }
    }

    /// The upstream at `i` of the order's index space: the members, then the backups.
    fn at(&self, i: usize) -> &Arc<Upstream> {
        match self.members.get(i) {
            Some(m) => m,
            None => &self.backups[i - self.members.len()],
        }
    }

    /// REQ: UPS-013 (ADR-264) — whether the member `without`, which the query leaves out (a
    /// bogus answer's retry), has a closed breaker: it counts by its own breaker, read without
    /// asking it for admission. It just answered, so it is closed unless something opened its
    /// breaker since, and then the query may use the backups. Read only when a backup is in
    /// question (a member the query asks isn't closed).
    fn left_out_closed(&self, without: Option<u16>) -> bool {
        without.is_some_and(|id| {
            self.members.iter().any(|m| {
                m.id == id && m.health.snapshot().breaker == crate::health::Breaker::Closed
            })
        })
    }

    /// Attempt order: admitted members in strategy order (probes marked), then the rest
    /// least-recently-failed first as a last resort. An attempt is patient
    /// ([`Upstream::timeout_for`], ADR-165) when its member's breaker is closed and it has no
    /// member to hand over to: the last such member, and for `parallel` each one among the
    /// first `fanout`, which start together. None is patient when every breaker is open or
    /// probing.
    ///
    /// REQ: UPS-006, DNS-011 (ADR-201) — the member `without` gets no attempt, not even as a last
    /// resort, and isn't asked for admission (a half-open breaker keeps its probe).
    ///
    /// REQ: UPS-013 (ADR-264) — the backups are in the order only when no member has a closed
    /// breaker (the member `without` counts by its own breaker): the admitted backups come after
    /// the admitted members, in their listed order (the strategy applies to the members only, and
    /// `parallel` never races a backup), and the benched ones join the last resorts. While a
    /// member has a closed breaker the backups are not asked for admission (it isn't read-only: it
    /// takes a half-open probe): the check is one `is_empty` on a local, and a group without
    /// backups does nothing more than before.
    fn attempt_order(&self, now: Instant, without: Option<u16>) -> Order {
        // Sized to the members only: the same allocations as for a group without backups.
        let mut ready = Vec::with_capacity(self.members.len());
        let mut rest = Vec::new();
        let mut closed = Vec::with_capacity(self.members.len());
        for (i, m) in self.members.iter().enumerate() {
            if Some(m.id) == without {
                continue;
            }
            match m.health.admit(now) {
                // Hedge right away behind a member whose last attempt failed.
                Admission::Yes => {
                    closed.push(i);
                    ready.push((i, m.health.hedges_now(now)));
                }
                Admission::Probe => ready.push((i, true)),
                Admission::No => rest.push(i),
            }
        }
        match self.strategy {
            Strategy::RoundRobin if !ready.is_empty() => {
                let k = self.rr.fetch_add(1, Ordering::Relaxed) % ready.len();
                ready.rotate_left(k);
            }
            Strategy::Weighted if !ready.is_empty() => {
                let first = self.pick_weighted(&ready);
                ready.retain(|&(i, _)| i != first.0);
                ready.sort_by_key(|&(i, _)| std::cmp::Reverse(self.members[i].weight));
                ready.insert(0, first);
            }
            Strategy::Fastest | Strategy::Parallel { .. } => {
                // Unknown latency sorts first so new members get measured (hedged anyway).
                ready
                    .sort_by_key(|&(i, _)| self.members[i].health.ewma().unwrap_or(Duration::ZERO));
                if ready.len() > 1 && rand::random::<f64>() < EPSILON {
                    let j = 1 + rand::random_range(0..ready.len() - 1);
                    ready.swap(0, j);
                    // An exploratory pick must not cost the client latency.
                    ready[0].1 = true;
                }
            }
            Strategy::Failover | Strategy::RoundRobin | Strategy::Weighted => {}
        }
        // REQ: UPS-005, UPS-006 (ADR-165) — the adaptive timeout is there to give up on one
        // member and hand over to the next. `parallel` starts its first `fanout` members at
        // once, so none of them has anyone to hand over to: cutting one off only throws away
        // its answer (a name it had to resolve itself) while the other is still waiting.
        let mut racing = self.racing();
        // REQ: UPS-013 (ADR-264) — the backups, only while no member has a closed breaker (no
        // backup gets a name while a regular member's breaker is closed), and the member the query
        // leaves out counts by its own breaker.
        let eligible =
            !self.backups.is_empty() && closed.is_empty() && !self.left_out_closed(without);
        if eligible {
            racing = racing.min(ready.len());
            let n = self.members.len();
            for (b, m) in self.backups.iter().enumerate() {
                if Some(m.id) == without {
                    continue;
                }
                match m.health.admit(now) {
                    Admission::Yes => {
                        closed.push(n + b);
                        ready.push((n + b, m.health.hedges_now(now)));
                    }
                    Admission::Probe => ready.push((n + b, true)),
                    Admission::No => rest.push(n + b),
                }
            }
        }
        rest.sort_by_key(|&i| self.at(i).health.last_failure());
        let last_closed = ready.iter().rposition(|(i, _)| closed.contains(i));
        let attempts = ready
            .into_iter()
            .enumerate()
            .map(|(pos, (i, hedge_now))| Attempt {
                up: Arc::clone(self.at(i)),
                hedge_now,
                patient: closed.contains(&i) && (pos < racing || Some(pos) == last_closed),
            })
            .chain(rest.into_iter().map(|i| Attempt {
                up: Arc::clone(self.at(i)),
                hedge_now: true,
                patient: false,
            }))
            .collect();
        Order { attempts, racing }
    }

    /// Smooth weighted round robin (nginx algorithm) over the admitted members.
    fn pick_weighted(&self, ready: &[(usize, bool)]) -> (usize, bool) {
        let mut cur = self.wrr.lock();
        let total: i64 = ready
            .iter()
            .map(|&(i, _)| i64::from(self.members[i].weight))
            .sum();
        let mut best = ready[0];
        let mut best_w = i64::MIN;
        for &(i, h) in ready {
            cur[i] += i64::from(self.members[i].weight);
            if cur[i] > best_w {
                best_w = cur[i];
                best = (i, h);
            }
        }
        cur[best.0] -= total;
        best
    }

    /// Resolves `q` within `budget`.
    ///
    /// Attempts run in strategy order. If an attempt hasn't answered within its upstream's
    /// hedge delay, the next one starts in parallel; the first good answer wins and the rest
    /// are cancelled. Probes and exploration are always hedged immediately behind a known-good
    /// member, so they never add client latency. SERVFAIL/REFUSED answers are kept as a
    /// fallback while other members are tried.
    pub async fn resolve(&self, q: Question, budget: Duration) -> Result<Answer, ResolveError> {
        self.resolve_without(q, budget, None, false).await
    }

    /// REQ: UPS-006, DNS-011 (ADR-201) — whether a member other than `id` has a closed breaker
    /// (one that a query would ask as a healthy member, not as a probe or a last resort).
    /// REQ: UPS-013 (ADR-264) — the members only: a bogus answer's retry never goes to a backup
    /// (and the order of that retry reads the breakers again, [`Self::left_out_closed`]).
    pub(crate) fn another_closed(&self, id: u16) -> bool {
        self.members
            .iter()
            .any(|m| m.id != id && m.health.snapshot().breaker == crate::health::Breaker::Closed)
    }

    /// REQ: UPS-006, DNS-011 (ADR-201) — [`Self::resolve`], leaving out the member `without`:
    /// it gets no attempt (a bogus answer's retry asks every lookup of the other members only).
    /// Without any other member: [`ResolveError::Empty`].
    ///
    /// REQ: NFR-001 — `q` by value, as `resolve` takes it, moved in from there:
    /// the path that doesn't validate copies the question no more than it did before.
    ///
    /// REQ: UPS-006, DNS-011 (ADR-230) — `speculative`: a question asked ahead of the one that needs
    /// it (a validation's plan): what its attempts come to is told to each member's health
    /// without their failures counting against the member (`Health::record_speculative`).
    #[allow(clippy::too_many_lines)] // the attempt loop of `resolve`, unchanged
    #[allow(clippy::large_types_passed_by_value)] // see above: a reference would add a copy
    pub(crate) async fn resolve_without(
        &self,
        q: Question,
        budget: Duration,
        without: Option<u16>,
        speculative: bool,
    ) -> Result<Answer, ResolveError> {
        let start = Instant::now();
        let Order {
            attempts: order,
            racing,
        } = self.attempt_order(start, without);
        if order.is_empty() {
            return Err(ResolveError::Empty);
        }
        let deadline = tokio::time::Instant::now() + budget;
        let mut set: JoinSet<(u16, Result<Vec<u8>, ExchangeError>)> = JoinSet::new();
        let mut next = 0usize;
        let mut attempts = 0u8;
        let mut fallback: Option<Answer> = None;
        let mut last_err = String::new();
        let mut next_hedge = tokio::time::Instant::now();

        let launch = |set: &mut JoinSet<_>,
                      next: &mut usize,
                      attempts: &mut u8|
         -> Option<(Duration, bool)> {
            let Attempt {
                up,
                hedge_now,
                patient,
            } = order.get(*next)?.clone();
            // REQ: UPS-006 (ADR-165) — the last healthy member, and `parallel`'s racing ones,
            // have nobody to hand over to.
            let timeout = up.timeout_for(patient);
            *next += 1;
            *attempts = attempts.saturating_add(1);
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let timeout = timeout.min(remaining);
            let delay = if hedge_now {
                Duration::ZERO
            } else {
                up.hedge_delay()
            };
            set.spawn(async move { (up.id, up.exchange_as(&q, timeout, speculative).await) });
            Some((delay, hedge_now))
        };

        // Initial launches: `parallel`'s racing members, else one (plus whatever follows a
        // must-hedge probe immediately).
        let initial = racing.max(1);
        for _ in 0..initial {
            if let Some((d, _)) = launch(&mut set, &mut next, &mut attempts) {
                next_hedge = tokio::time::Instant::now() + d;
            }
        }

        loop {
            // A zero hedge delay means "start the next one right away".
            while next_hedge <= tokio::time::Instant::now() && next < order.len() {
                match launch(&mut set, &mut next, &mut attempts) {
                    Some((d, _)) => next_hedge = tokio::time::Instant::now() + d,
                    None => break,
                }
            }
            if set.is_empty() {
                if next >= order.len() {
                    break;
                }
                next_hedge = tokio::time::Instant::now();
                continue;
            }
            let hedge_sleep = if next < order.len() {
                next_hedge
            } else {
                deadline
            };
            tokio::select! {
                joined = set.join_next() => {
                    let Some(Ok((upstream_id, res))) = joined else { continue };
                    match res {
                        Ok(bytes) => {
                            let rc = summarize(&bytes).map_or(rcode::SERVFAIL, |s| s.rcode);
                            let answer = Answer { bytes, upstream_id, attempts };
                            if rc == rcode::NOERROR || rc == rcode::NXDOMAIN {
                                // Let losing attempts finish in the background so their real
                                // outcome (often a timeout) reaches the health tracker. Aborting
                                // them would hide a dead upstream forever.
                                set.detach_all();
                                return Ok(answer);
                            }
                            fallback.get_or_insert(answer);
                            last_err = format!("rcode {rc}");
                        }
                        Err(e) => last_err = e.to_string(),
                    }
                    // A failure ends the wait for this attempt: start the next one now.
                    next_hedge = tokio::time::Instant::now();
                }
                () = tokio::time::sleep_until(hedge_sleep) => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
            }
        }
        // REQ: UPS-006 (ADR-165) — attempts still running when the query ends (at its deadline,
        // or with only a SERVFAIL, REFUSED or other error code in hand) finish in the background, as the losers
        // above do, so their outcome reaches the health tracker: dropping the set would abort
        // them, and a silent member would never be benched. Each still ends at its own timeout,
        // set from what was left of the budget when it started (a retry after a truncated
        // answer has some time of its own).
        set.detach_all();
        match fallback {
            Some(mut a) => {
                a.attempts = attempts;
                Ok(a)
            }
            None if tokio::time::Instant::now() >= deadline => {
                // REQ: UPS-006, DNS-011 (ADR-230) — a question asked ahead that ran out of its budget
                // with attempts still out marks the members it asked as it returns, not when their
                // timeouts fire (the question's waiter goes on at once, and its next question orders
                // its attempts by the marks).
                if speculative {
                    let now = Instant::now();
                    for a in order.iter().take(next) {
                        a.up.health.note_speculative_failure(now);
                    }
                }
                Err(ResolveError::Budget { attempts })
            }
            None => Err(ResolveError::AllFailed {
                attempts,
                last: last_err,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::Endpoint;
    use crate::health::Breaker;

    const MS: Duration = Duration::from_millis(1);

    /// A member these tests never ask: they only compute the attempt order.
    fn member(id: u16) -> Arc<Upstream> {
        // TEST-NET-1 (RFC 5737): nothing is sent to it.
        let ep = Endpoint::parse("udp://192.0.2.1:53").unwrap();
        Arc::new(Upstream::new(id, format!("u{id}"), ep, 400 * MS, 1).unwrap())
    }

    /// Members 1..=n with measured latencies of 10, 20, 30 ms, so `fastest` and `parallel`
    /// sort them in that order (apart from the 5% exploration).
    fn members(n: u16, t: Instant) -> Vec<Arc<Upstream>> {
        (1..=n)
            .zip([10, 20, 30])
            .map(|(id, latency)| {
                let m = member(id);
                m.health.record(true, latency * MS, t);
                m
            })
            .collect()
    }

    /// Opens a member's breaker with three failures in a row, for 10 s from `t`.
    fn open(m: &Upstream, t: Instant) {
        for _ in 0..3 {
            m.health.record(false, MS, t);
        }
        assert_eq!(m.health.snapshot().breaker, Breaker::Open);
    }

    /// `(member id, patient)` at each position of the attempt order.
    fn patience(g: &Group, now: Instant) -> Vec<(u16, bool)> {
        patience_without(g, now, None)
    }

    /// [`patience`] with the member `without` left out.
    fn patience_without(g: &Group, now: Instant, without: Option<u16>) -> Vec<(u16, bool)> {
        g.attempt_order(now, without)
            .attempts
            .iter()
            .map(|a| (a.up.id, a.patient))
            .collect()
    }

    /// REQ: UPS-006, DNS-011 (ADR-230) — a question asked ahead that runs out of its budget with its
    /// attempt still out marks its member as it returns: the next attempt on the member hands over at
    /// once, before the attempt's own timeout has fired.
    #[tokio::test]
    async fn ups_006_a_question_asked_ahead_that_runs_out_of_budget_marks_its_member_as_it_returns()
    {
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let ep = Endpoint::parse(&format!("udp://{}", silent.local_addr().unwrap())).unwrap();
        let up = Arc::new(Upstream::new(1, "u1".to_owned(), ep, 400 * MS, 1).unwrap());
        let g = Group::new("g", vec![Arc::clone(&up)], Strategy::Failover);
        let q = Question {
            name: wayline_proto::NameBuf::from_presentation("x.example").unwrap(),
            qtype: 1,
            qclass: 1,
            dnssec_ok: true,
            checking_disabled: false,
            client_subnet: 0,
        };
        let r = g.resolve_without(q, 60 * MS, None, true).await;
        assert!(matches!(r, Err(ResolveError::Budget { .. })), "{r:?}");
        assert!(up.health.hedges_now(Instant::now()));
        assert_eq!(up.health.consecutive_failures(), 0);
        drop(silent);
    }

    /// REQ: UPS-005, UPS-006 (ADR-165) — `parallel` starts its first `parallel_fanout` members
    /// together, so none of them has another to hand over to: every racing member with a closed
    /// breaker is patient, in whatever order the EWMA (and its 5% exploration) put them. With
    /// three members and a fanout of 2, the third is patient too, as the last healthy member.
    #[test]
    fn ups_005_parallel_racing_members_are_patient() {
        let t = Instant::now();
        for n in [2, 3] {
            let g = Group::new("p", members(n, t), Strategy::Parallel { fanout: 2 });
            // 200 orders: the exploration swap (5% each) happens in almost every run.
            for _ in 0..200 {
                let p = patience(&g, t);
                assert_eq!(p.len(), usize::from(n));
                assert!(p.iter().all(|&(_, patient)| patient), "{n} members: {p:?}");
            }
        }
    }

    /// REQ: UPS-006 (ADR-165) — a member whose breaker is open (a last resort) or half-open
    /// (the probe) is never patient, also in one of `parallel`'s racing slots (with two members
    /// and a fanout of 2 both slots race, and the initial wave starts both); the members with a
    /// closed breaker are.
    #[test]
    fn ups_006_probe_and_last_resort_never_patient() {
        let t = Instant::now();
        for n in [2, 3] {
            let ups = members(n, t);
            open(&ups[0], t);
            let g = Group::new("p", ups, Strategy::Parallel { fanout: 2 });
            for _ in 0..50 {
                let p = patience(&g, t);
                assert_eq!(p.len(), usize::from(n));
                assert!(
                    p.iter().all(|&(id, patient)| patient == (id != 1)),
                    "{n} members, member 1 open: {p:?}"
                );
            }
            // After the 10 s backoff the breaker is half-open: member 1 is admitted once, as
            // the probe (its 1 ms failures sort it first), then is a last resort again while
            // that probe is out.
            let later = t + Duration::from_secs(11);
            for round in ["the probe", "probe in flight"] {
                let p = patience(&g, later);
                assert_eq!(p.len(), usize::from(n));
                assert!(
                    p.iter().all(|&(id, patient)| patient == (id != 1)),
                    "{n} members, member 1 {round}: {p:?}"
                );
            }
        }
    }

    /// REQ: UPS-006 (ADR-165) — the strategies that try one member at a time keep ADR-165 as it
    /// was: only the last member with a closed breaker is patient. `failover` exactly; `fastest`
    /// (which explores), `round_robin` and `weighted` reorder, so for them: exactly one patient
    /// member, and it is the last one whose breaker is closed.
    #[test]
    fn ups_006_one_at_a_time_strategies_patient_only_last_closed() {
        let t = Instant::now();
        let ups = members(3, t);
        let g = Group::new("f", ups.clone(), Strategy::Failover);
        assert_eq!(patience(&g, t), [(1, false), (2, false), (3, true)]);
        open(&ups[2], t);
        assert_eq!(patience(&g, t), [(1, false), (2, true), (3, false)]);

        for strategy in [Strategy::Fastest, Strategy::RoundRobin, Strategy::Weighted] {
            let ups = members(3, t);
            open(&ups[1], t);
            let g = Group::new("o", ups, strategy);
            for _ in 0..200 {
                let p = patience(&g, t);
                let patient: Vec<usize> = p
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| entry.1)
                    .map(|(pos, _)| pos)
                    .collect();
                let last_closed = p.iter().rposition(|&(id, _)| id != 2);
                assert_eq!(patient.len(), 1, "{strategy:?}: {p:?}");
                assert_eq!(patient.first().copied(), last_closed, "{strategy:?}: {p:?}");
            }
        }
    }

    /// REQ: UPS-006, DNS-011 (ADR-201) — a member left out of a query (a bogus answer's retry)
    /// gets no attempt in any strategy, not even as a last resort, and the others keep a patient
    /// attempt; `another_closed` tells whether a member other than one has a closed breaker.
    #[test]
    fn ups_006_a_member_left_out_gets_no_attempt() {
        let t = Instant::now();
        for strategy in [
            Strategy::Failover,
            Strategy::RoundRobin,
            Strategy::Weighted,
            Strategy::Fastest,
            Strategy::Parallel { fanout: 2 },
        ] {
            let g = Group::new("x", members(3, t), strategy);
            for _ in 0..50 {
                let p = patience_without(&g, t, Some(2));
                let mut ids: Vec<u16> = p.iter().map(|&(id, _)| id).collect();
                ids.sort_unstable();
                assert_eq!(ids, [1, 3], "{strategy:?}: {p:?}");
                assert!(p.iter().any(|&(_, patient)| patient), "{strategy:?}: {p:?}");
            }
        }
        // A benched member left out isn't a last resort either; the one left is then patient.
        let ups = members(2, t);
        open(&ups[1], t);
        let g = Group::new("f", ups, Strategy::Failover);
        assert_eq!(patience(&g, t), [(1, true), (2, false)]);
        assert_eq!(patience_without(&g, t, Some(2)), [(1, true)]);
        assert_eq!(patience_without(&g, t, Some(1)), [(2, false)]);
        assert!(!g.another_closed(1), "the other member is benched");
        assert!(g.another_closed(2));
        let single = Group::new("one", members(1, t), Strategy::Failover);
        assert!(
            !single.another_closed(1),
            "a group of one has no other member"
        );
        assert_eq!(
            patience_without(&single, t, Some(1)),
            Vec::<(u16, bool)>::new(),
            "no attempt at all"
        );
    }

    const ALL_STRATEGIES: [Strategy; 5] = [
        Strategy::Failover,
        Strategy::RoundRobin,
        Strategy::Weighted,
        Strategy::Fastest,
        Strategy::Parallel { fanout: 2 },
    ];

    /// Backups with ids 11, 12, ... (`n` of them), with no health record.
    fn backups(n: u16) -> Vec<Arc<Upstream>> {
        (11..11 + n).map(member).collect()
    }

    /// The member ids of `g`'s order at `now`, in order.
    fn ids(g: &Group, now: Instant, without: Option<u16>) -> Vec<u16> {
        g.attempt_order(now, without)
            .attempts
            .iter()
            .map(|a| a.up.id)
            .collect()
    }

    /// REQ: UPS-013 (ADR-264) — while a member has a closed breaker no backup is in a query's order,
    /// whatever the strategy: nothing a member does short of its breaker (a slow answer, an error
    /// that isn't enough to open it) puts one there. A half-open member beside a closed one, and
    /// an open one, change nothing.
    #[test]
    fn ups_013_backups_are_not_in_the_attempt_order_while_a_regular_member_is_closed() {
        let t = Instant::now();
        for strategy in ALL_STRATEGIES {
            // Every member closed.
            let g = Group::new("g", members(3, t), strategy).with_backups(backups(2));
            for _ in 0..200 {
                let order = ids(&g, t, None);
                assert!(order.iter().all(|id| *id < 11), "{strategy:?}: {order:?}");
                assert_eq!(order.len(), 3, "{strategy:?}: {order:?}");
            }
            // One benched, one half-open (the probe), one closed.
            let ups = members(3, t);
            open(&ups[0], t);
            open(&ups[1], t);
            let g = Group::new("g", ups, strategy).with_backups(backups(2));
            for round in 0..200 {
                let later = t + Duration::from_secs(11);
                let order = ids(&g, if round % 2 == 0 { t } else { later }, None);
                assert!(
                    order.iter().all(|id| *id < 11),
                    "{strategy:?} round {round}: {order:?}"
                );
            }
        }
    }

    /// REQ: UPS-013 (ADR-264) — a backup that is benched is not asked for admission while a member
    /// has a closed breaker: `admit` is not read-only (it turns an open breaker half-open and takes
    /// its probe), so no query may touch it. After its backoff it is still open.
    #[test]
    fn ups_013_a_backup_keeps_its_open_breaker_while_a_regular_member_is_closed() {
        let t = Instant::now();
        let bs = backups(1);
        open(&bs[0], t);
        let before = bs[0].health.snapshot();
        let g = Group::new("g", members(2, t), Strategy::Failover).with_backups(bs.clone());
        let later = t + Duration::from_secs(11);
        for _ in 0..10_000 {
            let _ = g.attempt_order(later, None);
        }
        let after = bs[0].health.snapshot();
        assert_eq!(after.breaker, Breaker::Open, "no query took its probe");
        assert_eq!(after.requests, before.requests);
        // Once every member is benched, the same call takes it: the probe goes to the backup.
        let benched = members(2, t);
        for m in &benched {
            open(m, t + Duration::from_secs(5));
        }
        let g = Group::new("g", benched, Strategy::Failover).with_backups(bs.clone());
        let order = g.attempt_order(later, None);
        assert_eq!(order.attempts[0].up.id, 11);
        assert!(order.attempts[0].hedge_now, "a probe is hedged at once");
        assert_eq!(bs[0].health.snapshot().breaker, Breaker::HalfOpen);
    }

    /// REQ: UPS-013 (ADR-264) — with no member closed, the backups come after the members' probes
    /// and before the benched members, in their listed order, whatever the strategy (and `wrr`'s
    /// state, sized to the members, is never indexed by a backup).
    #[test]
    fn ups_013_every_regular_member_benched_the_backups_come_next_in_listed_order() {
        let t = Instant::now();
        for strategy in ALL_STRATEGIES {
            // Every member open: the backups lead, then the members as last resorts.
            let ups = members(3, t);
            for m in &ups {
                open(m, t);
            }
            let g = Group::new("g", ups, strategy).with_backups(backups(2));
            for _ in 0..50 {
                assert_eq!(ids(&g, t, None), [11, 12, 1, 2, 3], "{strategy:?}");
            }
            // A probe leads, then the backups, then the benched member (member 2 is open longer).
            let ups = members(2, t);
            open(&ups[0], t);
            open(&ups[1], t + Duration::from_secs(5));
            let g = Group::new("g", ups, strategy).with_backups(backups(2));
            let later = t + Duration::from_secs(11);
            let order = g.attempt_order(later, None);
            let got: Vec<(u16, bool)> = order
                .attempts
                .iter()
                .map(|a| (a.up.id, a.hedge_now))
                .collect();
            assert_eq!(
                got,
                [(1, true), (11, false), (12, false), (2, true)],
                "{strategy:?}"
            );
        }
        // A benched backup is a last resort among the backups: the closed one leads.
        let ups = members(2, t);
        for m in &ups {
            open(m, t);
        }
        let bs = backups(2);
        open(&bs[0], t);
        let g = Group::new("g", ups, Strategy::Failover).with_backups(bs);
        let order = ids(&g, t, None);
        assert_eq!(order[0], 12, "{order:?}");
        assert_eq!(order.len(), 4);
    }

    /// REQ: UPS-013 (ADR-264) — the member a bogus answer's retry leaves out counts by its own
    /// breaker: it just answered, so it is closed, and the retry never reaches a backup, also when
    /// the other members' breakers opened between `another_closed` and the order. One whose breaker
    /// opened since is benched: the backups are eligible, and the left-out member is not asked.
    #[test]
    fn ups_013_a_left_out_member_is_never_replaced_by_a_backup() {
        let t = Instant::now();
        let make = || Group::new("g", members(2, t), Strategy::Failover).with_backups(backups(1));
        // The retry as `another_closed` saw it: member 2 is closed.
        let g = make();
        assert!(g.another_closed(1));
        assert_eq!(ids(&g, t, Some(1)), [2]);
        // The race: member 2's breaker opens before the order is built. Member 1, left out,
        // is closed: no backup, the benched member is the last resort, as before.
        let g = make();
        assert!(g.another_closed(1));
        open(&g.members()[1], t);
        assert_eq!(ids(&g, t, Some(1)), [2]);
        // The left-out member is itself benched now (and so is the other): the backup is eligible.
        let g = make();
        open(&g.members()[0], t);
        open(&g.members()[1], t);
        assert_eq!(ids(&g, t, Some(1)), [11, 2]);
        // The left-out member is benched and the other is closed: that member answers alone.
        let g = make();
        open(&g.members()[0], t);
        assert_eq!(ids(&g, t, Some(1)), [2]);
        // A backup left out is not asked, nor is it a reason to ask the others.
        let g = make();
        open(&g.members()[0], t);
        open(&g.members()[1], t);
        assert_eq!(ids(&g, t, Some(11)), [1, 2]);
    }

    /// REQ: UPS-013, UPS-006 (ADR-165, ADR-264) — the last member with a closed breaker of the whole
    /// order is patient: a regular one while a member is closed (a backup is not in the order),
    /// else the last closed backup; a benched backup, a probe and a last resort are never.
    #[test]
    fn ups_013_the_last_closed_member_of_the_whole_order_is_patient() {
        let t = Instant::now();
        let g = Group::new("f", members(3, t), Strategy::Failover).with_backups(backups(2));
        assert_eq!(patience(&g, t), [(1, false), (2, false), (3, true)]);
        let ups = members(3, t);
        for m in &ups {
            open(m, t);
        }
        let g = Group::new("f", ups.clone(), Strategy::Failover).with_backups(backups(2));
        assert_eq!(
            patience(&g, t),
            [(11, false), (12, true), (1, false), (2, false), (3, false)]
        );
        let bs = backups(2);
        open(&bs[1], t);
        let g = Group::new("f", ups, Strategy::Failover).with_backups(bs);
        let p = patience(&g, t);
        assert_eq!(p[0], (11, true), "{p:?}");
        assert!(p[1..].iter().all(|&(_, patient)| !patient), "{p:?}");
    }

    /// REQ: UPS-013, UPS-005 (ADR-264) — `parallel_fanout` counts members: backups never race. With
    /// a member closed the order has no backup and races its `fanout` members as before; with the
    /// members benched, a probe is raced alone, and the backups follow it one at a time.
    #[test]
    fn ups_013_parallel_fanout_counts_regular_members_only() {
        let t = Instant::now();
        let g = Group::new("p", members(3, t), Strategy::Parallel { fanout: 2 })
            .with_backups(backups(2));
        assert_eq!(g.attempt_order(t, None).racing, 2);
        // Members 1 and 2 are probes at t + 11 s (the first order takes the probes) and 3 is benched.
        let ups = members(3, t);
        open(&ups[0], t);
        open(&ups[1], t);
        open(&ups[2], t + Duration::from_secs(5));
        let g = Group::new("p", ups, Strategy::Parallel { fanout: 2 }).with_backups(backups(2));
        let later = t + Duration::from_secs(11);
        let order = g.attempt_order(later, None);
        let got: Vec<u16> = order.attempts.iter().map(|a| a.up.id).collect();
        assert_eq!(got.len(), 5, "{got:?}");
        assert_eq!(
            order.racing, 2,
            "the two probes race, not a backup: {got:?}"
        );
        assert!(got[..2].iter().all(|id| *id < 11), "{got:?}");
        // One probe only: it is raced alone, and the first backup is not part of the race.
        let ups = members(2, t);
        open(&ups[0], t);
        open(&ups[1], t + Duration::from_secs(5));
        let g = Group::new("p", ups, Strategy::Parallel { fanout: 2 }).with_backups(backups(2));
        let order = g.attempt_order(later, None);
        assert_eq!(order.racing, 1);
        assert_eq!(order.attempts[1].up.id, 11);
        // Nothing is ready: no race, the first backup starts alone.
        let ups = members(2, t);
        for m in &ups {
            open(m, t);
        }
        let g = Group::new("p", ups, Strategy::Parallel { fanout: 2 }).with_backups(backups(2));
        let order = g.attempt_order(t, None);
        assert_eq!(order.racing, 0);
        assert_eq!(order.attempts[0].up.id, 11);
    }

    /// REQ: UPS-013 (ADR-264) — with every member and every backup benched, all are asked at once
    /// (the last resort that `spec/04` §5 has for a group with no member left): a benched backup
    /// is asked too.
    #[test]
    fn ups_013_every_member_and_backup_benched_all_are_tried_at_once() {
        let t = Instant::now();
        let ups = members(2, t);
        let bs = backups(2);
        for m in ups.iter().chain(&bs) {
            open(m, t);
        }
        let g = Group::new("g", ups, Strategy::Failover).with_backups(bs);
        let order = g.attempt_order(t, None);
        assert_eq!(order.attempts.len(), 4);
        assert!(order.attempts.iter().all(|a| a.hedge_now && !a.patient));
    }

    /// REQ: UPS-013, DNS-015 (ADR-264) — a backup that sends clients' subnets makes the group's
    /// answers cached per subnet, as a member that does (configuration refuses it all the same).
    #[test]
    fn ups_013_ecs_client_covers_the_backups() {
        let ep = Endpoint::parse("udp://192.0.2.9:53").unwrap();
        let opts = crate::upstream::UpstreamOptions {
            ecs_client: true,
            ..crate::upstream::UpstreamOptions::default()
        };
        let sends = Arc::new(
            Upstream::build(20, "s", ep, &opts, &crate::tls::TlsOptions::default()).unwrap(),
        );
        let t = Instant::now();
        let g = Group::new("g", members(1, t), Strategy::Failover);
        assert!(!g.ecs_client());
        assert!(!g.with_backups(backups(1)).ecs_client());
        let g = Group::new("g", members(1, t), Strategy::Failover).with_backups(vec![sends]);
        assert!(g.ecs_client());
    }

    /// REQ: UPS-013, OBS-011 (ADR-264) — the gauge: a group runs on its backup while it has backups
    /// and no member has a closed breaker (half-open is benched); a group without backups never does.
    /// The counter: only a backup's win is counted, for this group.
    #[test]
    fn obs_011_a_group_is_on_its_backup_only_while_every_member_is_benched() {
        let t = Instant::now();
        let ups = members(2, t);
        let g = Group::new("g", ups.clone(), Strategy::Failover).with_backups(backups(1));
        assert!(!g.on_backup());
        open(&ups[0], t);
        assert!(!g.on_backup(), "one member is still closed");
        open(&ups[1], t);
        assert!(g.on_backup());
        // After the backoff the first order makes member 1's breaker half-open: still benched.
        let _ = g.attempt_order(t + Duration::from_secs(11), None);
        assert_eq!(ups[0].health.snapshot().breaker, Breaker::HalfOpen);
        assert!(g.on_backup());
        let none = Group::new("n", members(1, t), Strategy::Failover);
        open(&none.members()[0], t);
        assert!(!none.on_backup(), "no backups");

        assert_eq!(g.backup_answers(), 0);
        g.note_answer(1);
        g.note_answer(2);
        g.note_answer(0);
        assert_eq!(g.backup_answers(), 0, "a member's win is not a backup's");
        g.note_answer(11);
        g.note_answer(11);
        assert_eq!(g.backup_answers(), 2);
        none.note_answer(11);
        assert_eq!(none.backup_answers(), 0);
    }

    /// REQ: UPS-013, NFR-001 (ADR-264) — a group's attempt order costs the same number of
    /// allocations with a backup configured as without, while a member is closed (every query that
    /// matters): the backup is not looked at beyond an `is_empty` on a local.
    #[test]
    fn ups_013_attempt_order_allocates_no_more_with_a_backup_than_without() {
        let t = Instant::now();
        let plain = Group::new("a", members(3, t), Strategy::Failover);
        let with = Group::new("b", members(3, t), Strategy::Failover).with_backups(backups(2));
        // Warm up: the first call may set up thread-local state.
        for g in [&plain, &with] {
            let _ = g.attempt_order(t, None);
        }
        let count = |g: &Group| {
            allocation_counter::measure(|| {
                for _ in 0..1000 {
                    let order = g.attempt_order(t, None);
                    std::hint::black_box(&order);
                    drop(order);
                }
            })
        };
        let (a, b) = (count(&plain), count(&with));
        assert!(a.count_total > 0, "the counter works: {a:?}");
        assert_eq!(a.count_total, b.count_total, "{a:?} vs {b:?}");
        assert_eq!(a.bytes_total, b.bytes_total, "{a:?} vs {b:?}");
    }
}
