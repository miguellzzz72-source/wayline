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

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use wayline_telemetry::prom::PromWriter;

/// Maximum distinct peer labels tracked individually in `wayline_peer_client_set_invalid_total`
/// before folding additional names into `"other"` (bounded cardinality).
const MAX_INVALID_PEER_NODES: usize = 64;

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
    /// REQ: OBS-041 — reads of damaged rows skipped when reading `client_set`.
    damaged_sets: AtomicU64,
    /// REQ: OBS-041 — closed-slot sets refused by the store when writing `client_set`.
    refused_sets: AtomicU64,
    /// Unix seconds of the last warning logged for damaged sets (0: never).
    last_damaged_log_s: AtomicU64,
    /// Unix seconds of the last warning logged for refused sets (0: never).
    last_refused_log_s: AtomicU64,
    /// REQ: OBS-041, CLU-004 — peer client sets that failed validation, counted by peer node
    /// label (bounded to [`MAX_INVALID_PEER_NODES`] keys; logged once per peer).
    invalid_peer_sets: Mutex<BTreeMap<String, u64>>,
}

impl RollupErrors {
    pub(crate) const fn new() -> Self {
        Self {
            counts: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            failed_flushes: AtomicU32::new(0),
            last_read: AtomicU64::new(0),
            off: AtomicBool::new(false),
            damaged_sets: AtomicU64::new(0),
            refused_sets: AtomicU64::new(0),
            last_damaged_log_s: AtomicU64::new(0),
            last_refused_log_s: AtomicU64::new(0),
            invalid_peer_sets: Mutex::new(BTreeMap::new()),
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

    /// REQ: OBS-041 — records `n` damaged rows skipped while reading `client_set` (counted, and
    /// logged at most once every 60 seconds; never makes history unavailable).
    pub(crate) fn record_damaged_sets(&self, n: u64, now_s: u64) {
        if n == 0 {
            return;
        }
        self.damaged_sets.fetch_add(n, Ordering::Relaxed);
        self.sets_not_read(n);
        if rate_limit_minute(&self.last_damaged_log_s, now_s) {
            tracing::warn!(
                rows = n,
                total = self.damaged_sets(),
                "rollups: skipped damaged client-set row(s) while reading"
            );
        }
    }

    /// REQ: OBS-041 — records `n` sets refused by the store while writing `client_set` (counted as
    /// write errors and as refused sets, and logged at most once every 60 seconds).
    pub(crate) fn record_refused_sets(&self, n: u64, now_s: u64) {
        if n == 0 {
            return;
        }
        self.refused_sets.fetch_add(n, Ordering::Relaxed);
        self.sets_not_written(n);
        if rate_limit_minute(&self.last_refused_log_s, now_s) {
            tracing::warn!(
                sets = n,
                total = self.refused_sets(),
                "rollups: the store refused a closed slot's set of clients; it is dropped"
            );
        }
    }

    /// REQ: OBS-041, CLU-004 — records `n` peer client sets from `node` that failed validation
    /// (counted by peer label and logged once per peer; never affects DNS or history availability).
    pub(crate) fn record_invalid_peer_sets(&self, node: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut map = self
            .invalid_peer_sets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = if map.contains_key(node) || map.len() < MAX_INVALID_PEER_NODES {
            node
        } else {
            "other"
        };
        let first = !map.contains_key(key);
        let entry = map.entry(key.to_owned()).or_insert(0);
        *entry = entry.saturating_add(n);
        let total = *entry;
        drop(map);
        if first {
            tracing::warn!(
                node = key,
                invalid = n,
                total,
                "health overview: peer sent client-set sketch(es) that failed validation; treating as lower bound"
            );
        }
    }

    /// Peer client sets that failed validation for `node` since start.
    #[cfg(test)]
    pub(crate) fn invalid_peer_sets_for(&self, node: &str) -> u64 {
        self.invalid_peer_sets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(node)
            .copied()
            .unwrap_or(0)
    }

    /// Reads of damaged client-set rows seen since start.
    pub(crate) fn damaged_sets(&self) -> u64 {
        self.damaged_sets.load(Ordering::Relaxed)
    }

    /// Refused client-set writes since start.
    pub(crate) fn refused_sets(&self) -> u64 {
        self.refused_sets.load(Ordering::Relaxed)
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
        // REQ: OBS-041 — reads of damaged client-set rows on read or sets refused on write.
        let cs_name = "wayline_client_set_errors_total";
        let cs = w.family(
            cs_name,
            "counter",
            "Distinct-clients set errors since start, by kind: damaged (reads of damaged rows \
             skipped as unreadable when reading client_set) or refused (closed-slot sets rejected \
             by the store on write). DNS doesn't depend on it.",
        );
        cs.sample(cs_name, &[("kind", "damaged")], self.damaged_sets());
        cs.sample(cs_name, &[("kind", "refused")], self.refused_sets());
        // REQ: OBS-041, CLU-004 — peer client sets that failed validation, by peer node.
        let peer_invalid: Vec<(String, u64)> = self
            .invalid_peer_sets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        if !peer_invalid.is_empty() {
            let p_name = "wayline_peer_client_set_invalid_total";
            let pf = w.family(
                p_name,
                "counter",
                "Distinct-clients sets received from cluster peers in overview parts that failed \
                 validation since start, by peer node. Treated as lower bounds; DNS doesn't depend \
                 on it.",
            );
            for (node, count) in &peer_invalid {
                pf.sample(p_name, &[("node", node.as_str())], *count);
            }
        }
    }
}

/// Returns `true` at most once every 60 seconds for a given atomic timestamp slot.
fn rate_limit_minute(slot: &AtomicU64, now_s: u64) -> bool {
    let stamp = now_s.max(1);
    let mut prev = slot.load(Ordering::Relaxed);
    loop {
        if prev != 0 && stamp.saturating_sub(prev) < 60 {
            return false;
        }
        match slot.compare_exchange_weak(prev, stamp, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(cur) => prev = cur,
        }
    }
}

/// This process's store errors.
static GLOBAL: RollupErrors = RollupErrors::new();

pub(crate) fn global() -> &'static RollupErrors {
    &GLOBAL
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

static LAST_SET_READ_ERR_LOG_S: AtomicU64 = AtomicU64::new(0);

/// REQ: OBS-041 — reads of damaged rows seen while reading `client_set`: counted and logged at
/// most once a minute, without marking history unavailable.
pub(crate) fn damaged_sets(n: u64) {
    GLOBAL.record_damaged_sets(n, now_s());
}

/// REQ: OBS-041, CLU-004 — peer client sets that failed validation in an overview part: counted
/// by peer node and logged once per peer, without affecting DNS or history availability.
pub(crate) fn invalid_peer_client_sets(node: &str, n: u64) {
    GLOBAL.record_invalid_peer_sets(node, n);
}

/// REQ: OBS-041 — a read of `client_set` (or hour client counts) failed for the API: counted as a
/// read error without marking history unavailable, and logged at most once a minute.
pub(crate) fn client_set_read_failed(e: &dyn std::fmt::Display) {
    GLOBAL.sets_not_read(1);
    if rate_limit_minute(&LAST_SET_READ_ERR_LOG_S, now_s()) {
        tracing::warn!("rollups: client_set read failed (counts omitted): {e}");
    }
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
