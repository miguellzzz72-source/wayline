//! REQ: OBS-040, OBS-015 (ADR-225) — errors of this node's history store (`rollups.db`), counted
//! by operation (`wayline_rollup_errors_total{op}`), and whether its history can be trusted now:
//! the OBS-015 reason `history_unavailable` (degraded, never severe: DNS doesn't depend on it).
//!
//! Before, a failed flush or read was only a log line (an issue showed that a read-only root made
//! every chart read fail for days with nothing but `warn!` lines). Three places count:
//! - `open`: the store couldn't be opened at start, so history beyond the 48 hours in memory isn't
//!   kept (the writer never runs);
//! - `write`: the once-a-minute flush failed (or, without failing it, a slot's set of distinct
//!   clients couldn't be stored);
//! - `read`: a read for the API failed (the charts lose those buckets), or an hour was stored
//!   without its count of distinct clients because the sets couldn't be read (nothing is lost but
//!   that count).
//!
//! History is unavailable while the store is off, after [`FAILED_FLUSHES`] flushes failed in a
//! row (until one works), or for [`READ_WINDOW_MS`] after a read failed. Atomics only, written by
//! the writer task and the API's blocking threads: nothing here is on the query path.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use wayline_telemetry::prom::PromWriter;

/// Flushes that fail in a row before history counts as unavailable (about 3 minutes: one flush a
/// minute).
pub(crate) const FAILED_FLUSHES: u32 = 3;
/// How long a failed read keeps history unavailable.
pub(crate) const READ_WINDOW_MS: u64 = 5 * 60_000;

/// A store operation that can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Open,
    Write,
    Read,
}

impl Op {
    pub(crate) const ALL: [Self; 3] = [Self::Open, Self::Write, Self::Read];

    /// The metric's label: a closed set.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Write => "write",
            Self::Read => "read",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Open => 0,
            Self::Write => 1,
            Self::Read => 2,
        }
    }
}

/// Why history is unavailable now: the operation, and how many times it failed (flushes in a
/// row for `write`, since start for the others).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unavailable {
    pub(crate) op: Op,
    pub(crate) failures: u64,
}

/// The store's errors since start.
#[derive(Debug)]
pub(crate) struct RollupErrors {
    /// By [`Op::index`].
    counts: [AtomicU64; 3],
    /// Flushes that failed in a row.
    failed_flushes: AtomicU32,
    /// When a read last failed, Unix ms plus one (0: never).
    last_read: AtomicU64,
    /// The store couldn't be opened.
    off: AtomicBool,
}

impl RollupErrors {
    pub(crate) const fn new() -> Self {
        Self {
            counts: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            failed_flushes: AtomicU32::new(0),
            last_read: AtomicU64::new(0),
            off: AtomicBool::new(false),
        }
    }

    /// The store was opened (`ok`), or couldn't be.
    pub(crate) fn opened(&self, ok: bool) {
        if !ok {
            self.counts[Op::Open.index()].fetch_add(1, Ordering::Relaxed);
        }
        self.off.store(!ok, Ordering::Relaxed);
    }

    /// A flush worked (`ok`), or failed.
    pub(crate) fn flushed(&self, ok: bool) {
        if ok {
            self.failed_flushes.store(0, Ordering::Relaxed);
        } else {
            self.counts[Op::Write.index()].fetch_add(1, Ordering::Relaxed);
            self.failed_flushes.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Minutes another node shipped here couldn't be stored: counted as a write, without
    /// touching this node's own run of failed flushes (the shipping node retries).
    pub(crate) fn shipped_write_failed(&self) {
        self.counts[Op::Write.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// REQ: OBS-041 — `n` sets of distinct clients were refused by the store or couldn't be written
    /// while the minutes were: counted as write errors, without touching this node's own run of
    /// failed flushes (the flush worked).
    pub(crate) fn sets_not_written(&self, n: u64) {
        self.counts[Op::Write.index()].fetch_add(n, Ordering::Relaxed);
    }

    /// REQ: OBS-041 — `n` hours were stored without their count of distinct clients because the
    /// table of sets couldn't be read: counted as read errors. History stays available: the minutes
    /// and every other row are kept, unlike after a read for the API fails.
    pub(crate) fn sets_not_read(&self, n: u64) {
        self.counts[Op::Read.index()].fetch_add(n, Ordering::Relaxed);
    }

    /// A read failed at `now_ms`.
    pub(crate) fn read_failed(&self, now_ms: u64) {
        self.counts[Op::Read.index()].fetch_add(1, Ordering::Relaxed);
        self.last_read
            .store(now_ms.saturating_add(1), Ordering::Relaxed);
    }

    /// Errors since start, by operation.
    pub(crate) fn count(&self, op: Op) -> u64 {
        self.counts[op.index()].load(Ordering::Relaxed)
    }

    /// Whether history is unavailable at `now_ms`, and why (the store off first, then failing
    /// flushes, then a recent read).
    pub(crate) fn unavailable(&self, now_ms: u64) -> Option<Unavailable> {
        if self.off.load(Ordering::Relaxed) {
            return Some(Unavailable {
                op: Op::Open,
                failures: self.count(Op::Open),
            });
        }
        let flushes = self.failed_flushes.load(Ordering::Relaxed);
        if flushes >= FAILED_FLUSHES {
            return Some(Unavailable {
                op: Op::Write,
                failures: u64::from(flushes),
            });
        }
        let last = self.last_read.load(Ordering::Relaxed);
        if last != 0 && now_ms.saturating_add(1).saturating_sub(last) < READ_WINDOW_MS {
            return Some(Unavailable {
                op: Op::Read,
                failures: self.count(Op::Read),
            });
        }
        None
    }

    /// `wayline_rollup_errors_total{op}`, every operation (0 included, so the series exist).
    pub(crate) fn render(&self, w: &mut PromWriter) {
        let name = "wayline_rollup_errors_total";
        let f = w.family(
            name,
            "counter",
            "Errors of this node's history store (rollups.db) since start, by operation: open (it \
             couldn't be opened, so history is kept in memory only), write (a minute flush \
             failed, or a slot's set of distinct clients couldn't be stored), read (a read for \
             the API failed, or an hour was stored without its count of distinct clients because \
             the sets couldn't be read). DNS doesn't depend on it.",
        );
        for op in Op::ALL {
            f.sample(name, &[("op", op.label())], self.count(op));
        }
    }
}

/// This process's store errors.
static GLOBAL: RollupErrors = RollupErrors::new();

pub(crate) fn global() -> &'static RollupErrors {
    &GLOBAL
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A read for the API failed: logged (as before) and counted.
pub(crate) fn read_failed(e: &dyn std::fmt::Display) {
    tracing::warn!("rollups: {e}");
    GLOBAL.read_failed(now_ms());
}

/// This process's history state now, for its health reasons.
pub(crate) fn unavailable_now() -> Option<Unavailable> {
    GLOBAL.unavailable(now_ms())
}

/// REQ: OBS-015, OBS-040 (ADR-225) — the reason `history_unavailable`: degraded, never severe
/// (DNS answers without its history), with what failed.
pub(crate) fn reason(u: &Unavailable) -> wayline_api::model::HealthReason {
    let summary = match u.op {
        Op::Open => "its history store (rollups.db) couldn't be opened: history past the last 48 hours isn't kept; DNS answers".to_owned(),
        Op::Write => format!(
            "its history store failed {} minute flushes in a row: new minutes aren't kept; DNS answers",
            u.failures
        ),
        Op::Read => "its history store couldn't be read in the last 5 minutes: charts may miss data; DNS answers".to_owned(),
    };
    let mut r = crate::health::reason(
        crate::health::DEGRADED,
        "history_unavailable",
        summary,
        "#/settings?tab=system",
    );
    r.params.insert("op".into(), u.op.label().into());
    r.params.insert("failures".into(), u.failures.into());
    r
}

#[cfg(test)]
#[path = "rollup_errors_tests.rs"]
mod tests;
