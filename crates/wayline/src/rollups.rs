//! Feeds `<data_dir>/rollups.db` from the aggregator's in-memory windows (REQ: OBS-004,
//! `spec/06` §3, ADR-031). Once a minute: completed minute buckets (the last few again, to
//! pick up late events), the last complete hour's top-K lists and latency percentiles once
//! it closes, and retention once an hour. All SQLite work runs on a blocking thread;
//! failures are logged, counted (`wayline_rollup_errors_total`, ADR-225), and never touch DNS
//! (rule 5).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use wayline_config::Config;
use wayline_store::rollup::{LatencyRow, Rollups, TopRow};
use wayline_telemetry::agg::{HourSel, LatencyKey, Percentiles, Resolution, TopKind};
use wayline_telemetry::{Path as AnswerPath, Proto, QTYPES};
use tracing::{info, warn};

use crate::pipeline::Pipeline;

const TOP_KEPT: usize = 100;
/// Minutes re-written on every flush, for events that arrive after their minute closed.
const REFLUSH_S: u64 = 180;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Opens the rollup database, or logs why not (the API then serves memory only).
pub(crate) fn open(cfg: &Config) -> Option<Arc<Rollups>> {
    let dir = Path::new(cfg.node.data_dir.as_str());
    let path = dir.join("rollups.db");
    match std::fs::create_dir_all(dir)
        .map_err(|e| e.to_string())
        .and_then(|()| Rollups::open(&path).map_err(|e| e.to_string()))
    {
        Ok(r) => {
            crate::rollup_errors::global().opened(true);
            Some(Arc::new(r))
        }
        Err(e) => {
            warn!(path = %path.display(), "rollups off: {e}");
            // REQ: OBS-040 (ADR-225) — counted, and history is unavailable while it's off.
            crate::rollup_errors::global().opened(false);
            None
        }
    }
}

/// Opens the database and starts its writer (both `None` if it can't be opened).
pub(crate) fn start(
    cfg: &Config,
    pipeline: &Arc<Pipeline>,
) -> (Option<Arc<Rollups>>, Option<tokio::task::JoinHandle<()>>) {
    let db = open(cfg);
    let privacy = cfg.telemetry.qlog.privacy_level;
    let writer = db
        .as_ref()
        .map(|d| spawn(Arc::clone(d), Arc::clone(pipeline), privacy));
    (db, writer)
}
/// Starts the once-a-minute writer. `privacy` is the start-time query-log privacy level for
/// stored top lists ([`hour_tops`]); distinct-clients sets always read the live level from
/// `pipeline.telemetry.privacy()`.
pub(crate) fn spawn(
    db: Arc<Rollups>,
    pipeline: Arc<Pipeline>,
    privacy: u8,
) -> tokio::task::JoinHandle<()> {
    spawn_with_interval(db, pipeline, privacy, Duration::from_secs(60))
}

fn spawn_with_interval(
    db: Arc<Rollups>,
    pipeline: Arc<Pipeline>,
    privacy: u8,
    period: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Minutes before this process started are already on disk (or lost); never replace
        // them with this process's partial view.
        let started_minute = now() - now() % 60;
        let mut flushed_to = started_minute;
        // The hour that closed before this process started was saved by the one before it:
        // the startup replay (T6.16) refills it in memory, but never rewrites it on disk.
        let mut extras_for: Option<u64> = Some((started_minute / 3600).saturating_sub(1) * 3600);
        // REQ: OBS-004 (review 04-11) — unless the predecessor stopped before it got to it
        // (it writes an hour's lists a minute after the hour closes): then that hour is
        // written once the replay is over, if nothing is stored for it.
        let mut backfill_for = extras_for;
        let mut purged_at = 0u64;
        // REQ: OBS-041 — the newest 5-minute slot whose set of distinct clients the database has.
        let mut attached_to: Option<u64> = None;
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let t = now();
            let done_to = t - t % 60; // minutes before this one are complete
            let from = flushed_to.saturating_sub(REFLUSH_S).max(started_minute);
            let live_privacy = pipeline.telemetry.privacy();
            let (rows, extras, backfill, sets) = {
                let agg = pipeline.telemetry.aggregates();
                let mut rows = agg.series(Resolution::Minute, from, done_to);
                // REQ: OBS-004 (T6.16) — groups by name, so stored minutes keep their meaning
                // after a restart or a change to the group table.
                let names: Vec<String> = pipeline
                    .current()
                    .policy
                    .clients
                    .groups()
                    .iter()
                    .map(|g| g.name.to_string())
                    .collect();
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                // REQ: OBS-027 — the bad answers' upstreams by name, for the same reason.
                let ups = upstream_names(&pipeline);
                let ups: Vec<&str> = ups.iter().map(String::as_str).collect();
                for (_, c) in &mut rows {
                    c.name_groups(&names);
                    c.name_upstreams(&ups);
                    // REQ: OBS-032 — the flow joints by group and upstream name too.
                    c.name_flow(&names, &ups);
                }
                let extras = agg
                    .previous_hour_start()
                    .filter(|h| extras_for != Some(*h))
                    .map(|h| (h, hour_extras(&agg, &pipeline, privacy)));
                let replayed = crate::replay::done();
                let backfill = backfill_for
                    .filter(|h| replayed && agg.previous_hour_start() == Some(*h))
                    .map(|h| (h, hour_extras(&agg, &pipeline, privacy)));
                if replayed {
                    backfill_for = None;
                }
                // REQ: OBS-041 — the slots closed since the last flush (none at level 2+).
                let sets = if live_privacy >= 2 {
                    Vec::new()
                } else {
                    agg.client_slots_since(attached_to)
                };
                (rows, extras, backfill, sets)
            };
            let d = Arc::clone(&db);
            let purge = t.saturating_sub(purged_at) >= 3600;
            let purge_sets = live_privacy >= 2;
            let result = tokio::task::spawn_blocking(move || {
                flush(
                    &d,
                    &rows,
                    &sets,
                    backfill.as_ref(),
                    extras.as_ref(),
                    purge.then_some(t),
                    purge_sets,
                )
            })
            .await;
            // REQ: OBS-040 (ADR-225) — a failed flush is counted; three in a row make this node's
            // history unavailable until one works.
            crate::rollup_errors::global().flushed(matches!(result, Ok(Ok(_))));
            match result {
                Ok(Ok(done)) => {
                    flushed_to = done_to;
                    // REQ: OBS-041 — the sets are optional: what became of them is counted and said,
                    // and never fails the flush.
                    attached_to = note_sets(
                        &done.attached,
                        done.sets_unreadable,
                        done.sets_not_purged,
                        done.sets_damaged,
                        crate::rollup_errors::global(),
                        &SETS_LOGGED,
                    )
                    .or(attached_to);
                    if done.extras_hour.is_some() {
                        extras_for = done.extras_hour;
                    }
                    if purge {
                        purged_at = t;
                        if done.removed > 0 {
                            info!(rows = done.removed, "rollups: retention removed old rows");
                        }
                    }
                }
                Ok(Err(e)) => warn!("rollups: {e}"),
                Err(e) => warn!("rollups: {e}"),
            }
        }
    })
}

/// What one flush did.
struct Flushed {
    /// The hour whose lists were written.
    extras_hour: Option<u64>,
    /// Rows the retention removed.
    removed: u64,
    /// What came of the closed slots' sets (never an error of the flush itself).
    attached: Result<Attached, wayline_store::state::StateError>,
    /// Hours written without their count of distinct clients: the table of sets couldn't be read.
    sets_unreadable: u64,
    /// Times the retention couldn't remove old sets (the rest of it was applied).
    sets_not_purged: u64,
    /// Damaged rows in `client_set` skipped while recomputing hours.
    sets_damaged: u64,
}

/// One flush on the blocking thread: the minutes (and the hours and days they fall in), the
/// hour's lists, the retention (`purge_at` is the time to apply it at, when it is due), and the
/// closed slots' sets. The minutes and lists come first and a failure there fails the flush; the
/// sets are optional (REQ: OBS-041, AGENTS rule 5), so what goes wrong with them is returned, never
/// raised, and does not hold back anything else.
fn flush(
    d: &Rollups,
    rows: &[(u64, wayline_telemetry::agg::Counts)],
    sets: &[wayline_telemetry::client_slots::ClosedSlot],
    backfill: Option<&(u64, Extras)>,
    extras: Option<&(u64, Extras)>,
    purge_at: Option<u64>,
    purge_sets: bool,
) -> Result<Flushed, wayline_store::state::StateError> {
    // REQ: OBS-041 (ADR-227) — at privacy level 2 and above, remove stored sets (at most one
    // DELETE per minute tick; physically zeroed + WAL truncated when rows were deleted) before
    // writing minutes so the hour in progress (and, in the first 3 minutes of an hour when
    // `REFLUSH_S` re-flushes the previous hour's tail, that hour too) is recomputed without sets
    // while older hours' counts stay intact; fail-soft so a broken `client_set` table never stops
    // the flush.
    let mut extra_not_purged = 0u64;
    if purge_sets && d.purge_client_sets().is_err() {
        extra_not_purged = 1;
    }
    d.put_minutes(rows)?;
    // REQ: OBS-041 — right after the minutes: whatever goes wrong with a slot's set is returned
    // below, and holds nothing else back. Nothing is attached while live privacy is 2 or above.
    let attached = if purge_sets {
        Ok(Attached {
            newest: None,
            refused: 0,
        })
    } else {
        attach_client_sets(d, sets)
    };
    if let Some((h, (tops, lat))) = backfill
        && d.latency(*h)?.is_empty()
        && d.top(*h, "domains", 1)?.is_empty()
    {
        let tops: Vec<(&str, Vec<TopRow>)> = tops.iter().map(|(k, v)| (*k, v.clone())).collect();
        d.put_hour_extras(*h, &tops, lat)?;
    }
    if let Some((h, (tops, lat))) = extras {
        let tops: Vec<(&str, Vec<TopRow>)> = tops.iter().map(|(k, v)| (*k, v.clone())).collect();
        d.put_hour_extras(*h, &tops, lat)?;
    }
    let removed = match purge_at {
        Some(t) => d.purge(t)?,
        None => 0,
    };
    Ok(Flushed {
        extras_hour: extras.map(|(h, _)| *h),
        removed,
        attached,
        sets_unreadable: d.take_set_read_errors(),
        sets_not_purged: d.take_set_purge_errors() + extra_not_purged,
        sets_damaged: d.take_set_damaged(),
    })
}

/// What came of writing a batch of sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Attached {
    /// The newest slot of the batch: every slot of it is done with, a refused one included (it
    /// would be refused again).
    pub(crate) newest: Option<u64>,
    /// How many of the batch the store refused (not one valid set).
    pub(crate) refused: usize,
}

/// REQ: OBS-041 (ADR-225 decision 15) — writes the sets of the closed slots `sets` (oldest first)
/// to the database, each as its slot's row in `client_set`, whatever minutes this flush wrote, in
/// one transaction: all of them or, on an error, none (the caller asks again for the same slots: a
/// set is written in place).
pub(crate) fn attach_client_sets(
    db: &Rollups,
    sets: &[wayline_telemetry::client_slots::ClosedSlot],
) -> Result<Attached, wayline_store::state::StateError> {
    let batch: Vec<(u64, &[u8])> = sets
        .iter()
        .map(|s| {
            (
                s.slot * wayline_telemetry::last_hour::SLOT_S,
                &s.section[..],
            )
        })
        .collect();
    let refused = db.put_client_sets(&batch)?;
    Ok(Attached {
        newest: sets.last().map(|s| s.slot),
        refused,
    })
}

/// Which causes of a set not being kept were said in the log already: each is said once while it
/// lasts (the writer runs every minute) and again if it comes back after a flush without it.
#[derive(Debug)]
pub(crate) struct SetsLogged {
    unreadable: AtomicBool,
    failed: AtomicBool,
    not_purged: AtomicBool,
}

impl SetsLogged {
    pub(crate) const fn new() -> Self {
        Self {
            unreadable: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            not_purged: AtomicBool::new(false),
        }
    }
}

static SETS_LOGGED: SetsLogged = SetsLogged::new();

/// REQ: OBS-041 — counts, and says once per cause, what became of the sets of a flush: sets the
/// store refused and sets it could not store count as write errors, hours written without their
/// count because the table could not be read as read errors (`wayline_rollup_errors_total{op}`),
/// none of them as a failed flush (the minutes were written). Returns the newest slot the database
/// is done with, to ask for the ones after it next time.
fn note_sets(
    attached: &Result<Attached, wayline_store::state::StateError>,
    sets_unreadable: u64,
    sets_not_purged: u64,
    sets_damaged: u64,
    errors: &crate::rollup_errors::RollupErrors,
    logged: &SetsLogged,
) -> Option<u64> {
    let newest = match attached {
        Ok(a) => {
            logged.failed.store(false, Ordering::Relaxed);
            if a.refused > 0 {
                errors.record_refused_sets(u64::try_from(a.refused).unwrap_or(u64::MAX), now());
            }
            a.newest
        }
        Err(e) => {
            errors.sets_not_written(1);
            if !logged.failed.swap(true, Ordering::Relaxed) {
                warn!(
                    "rollups: the sets of distinct clients couldn't be stored, the minutes were: {e}"
                );
            }
            None
        }
    };
    if sets_unreadable > 0 {
        errors.sets_not_read(sets_unreadable);
        if !logged.unreadable.swap(true, Ordering::Relaxed) {
            warn!(
                hours = sets_unreadable,
                "rollups: the sets of distinct clients couldn't be read; the hours are stored without their count"
            );
        }
    } else {
        logged.unreadable.store(false, Ordering::Relaxed);
    }
    if sets_not_purged > 0 {
        errors.sets_not_written(sets_not_purged);
        if !logged.not_purged.swap(true, Ordering::Relaxed) {
            warn!(
                "rollups: the retention couldn't remove old sets of distinct clients; the rest of it was applied"
            );
        }
    } else {
        logged.not_purged.store(false, Ordering::Relaxed);
    }
    if sets_damaged > 0 {
        errors.record_damaged_sets(sets_damaged, now());
    }
    newest
}

/// REQ: OBS-027 — this process's upstream names by ID (index 0 is "no upstream").
pub(crate) fn upstream_names(pipeline: &Pipeline) -> Vec<String> {
    let router = std::sync::Arc::clone(&pipeline.current().router);
    let mut v = vec![String::new()];
    for u in router.upstreams() {
        let i = usize::from(u.id);
        if v.len() <= i {
            v.resize(i + 1, String::new());
        }
        v[i].clone_from(&u.name);
    }
    v
}

type Tops = Vec<(&'static str, Vec<TopRow>)>;
type Extras = (Tops, Vec<LatencyRow>);

/// REQ: OBS-003, OBS-004 (`spec/06` §4; review 04-04) — the last complete hour's top-K lists,
/// as the query log's privacy level lets them be kept for 400 days. The analytics already
/// hold names hashed as the query log stores them at 1 and above (`Hub::set_privacy`); at 2
/// and above there is no list of clients (they're all one).
fn hour_tops(agg: &wayline_telemetry::Aggregates, privacy: u8) -> Tops {
    [
        ("domains", TopKind::Domains),
        ("blocked", TopKind::Blocked),
        ("nxdomain", TopKind::Nxdomain),
        ("clients", TopKind::Clients),
        ("internal", TopKind::Internal),
    ]
    .into_iter()
    .filter(|(_, kind)| privacy < 2 || *kind != TopKind::Clients)
    .map(|(name, kind)| {
        let rows = agg
            .top_names(kind, HourSel::Previous, TOP_KEPT)
            .into_iter()
            .map(|t| TopRow {
                key: t.key,
                count: t.count,
                error: t.error,
            })
            .collect();
        (name, rows)
    })
    .chain(bad_tops(agg, HourSel::Previous, privacy))
    .chain(client_status_tops(agg, privacy))
    .collect()
}

/// REQ: OBS-004 (ADR-159) — the stored clients' split by status, as three lists
/// (`clients_blocked`, `clients_cached`, `clients_forwarded`) keyed like `clients`, so a read
/// over stored hours can sum them per client. Zero counts aren't stored; nothing at privacy
/// level 2 and above (no client list).
fn client_status_tops(
    agg: &wayline_telemetry::Aggregates,
    privacy: u8,
) -> Vec<(&'static str, Vec<TopRow>)> {
    if privacy >= 2 {
        return Vec::new();
    }
    let top = agg.top_clients(HourSel::Previous, None, TOP_KEPT);
    let list = |kind: &'static str, pick: fn(&wayline_telemetry::agg::ClientStatus) -> u64| {
        let rows = top
            .iter()
            .filter(|(_, s)| pick(s) > 0)
            .map(|(t, s)| TopRow {
                key: t.key.clone(),
                count: pick(s),
                error: 0,
            })
            .collect();
        (kind, rows)
    };
    vec![
        list("clients_blocked", |s| s.blocked),
        list("clients_cached", |s| s.cached),
        list("clients_forwarded", |s| s.forwarded),
    ]
}

/// REQ: OBS-027 (ADR-127) — the bad-answer lists of an hour, as the privacy level lets them be
/// kept (no client lists at 2 and above), 20 each.
pub(crate) fn bad_tops(
    agg: &wayline_telemetry::Aggregates,
    sel: HourSel,
    privacy: u8,
) -> Vec<(&'static str, Vec<TopRow>)> {
    wayline_telemetry::agg::BadTop::ALL
        .into_iter()
        .filter(|b| privacy < 2 || !b.is_client())
        .map(|b| {
            let rows = agg
                .bad_top(b, sel, BAD_KEPT)
                .into_iter()
                .map(|t| TopRow {
                    key: t.key,
                    count: t.count,
                    error: t.error,
                })
                .collect();
            (b.kind(), rows)
        })
        .collect()
}

/// Bad-answer entries stored per list and hour.
pub(crate) const BAD_KEPT: usize = 20;

/// The last complete hour's top-K lists and latency summaries.
fn hour_extras(agg: &wayline_telemetry::Aggregates, pipeline: &Pipeline, privacy: u8) -> Extras {
    let tops = hour_tops(agg, privacy);

    let row = |key: String, p: Percentiles| LatencyRow {
        key,
        count: p.count,
        p50: p.p50,
        p90: p.p90,
        p99: p.p99,
        p999: p.p999,
        max: p.max,
    };
    let mut lat = Vec::new();
    for path in AnswerPath::ALL {
        for proto in Proto::ALL {
            if let Some(p) = agg.latency(LatencyKey::Total(path, proto), HourSel::Previous) {
                lat.push(row(format!("{}/{}", path.label(), proto.label()), p));
            }
        }
    }
    for (i, (_, name)) in QTYPES.iter().enumerate() {
        if let Some(p) = agg.latency(LatencyKey::Qtype(i), HourSel::Previous) {
            lat.push(row(format!("qtype:{name}"), p));
        }
    }
    if let Some(p) = agg.latency(LatencyKey::StageUpstream, HourSel::Previous) {
        lat.push(row("stage:upstream".to_owned(), p));
    }
    for u in pipeline.current().router.upstreams() {
        if let Some(p) = agg.latency(LatencyKey::Upstream(u.id), HourSel::Previous) {
            lat.push(row(format!("upstream:{}", u.name), p));
        }
    }
    (tops, lat)
}

#[cfg(test)]
mod heatmap_bench {
    use wayline_store::rollup::{Level, Rollups};
    use wayline_telemetry::agg::Counts;

    /// REQ: OBS-029 (ADR-123's benchmark) — the network heatmap's biggest read: 7 days of
    /// minutes from the rollups, summed into 15-minute slots, in under 150 ms, and its answer
    /// under 200 KB. Release builds only (`cargo test --release`): debug builds are ~10× slower.
    #[test]
    #[cfg_attr(debug_assertions, ignore = "timing: run with --release")]
    fn obs_029_seven_days_of_minutes_read_fast() {
        let db = Rollups::in_memory().unwrap();
        let day0 = 1_791_072_000;
        let rows: Vec<(u64, Counts)> = (0..7 * 1440)
            .map(|m| {
                let mut c = Counts {
                    total: 25,
                    ..Counts::default()
                };
                c.status[0] = 25;
                c.rcode[0] = 25;
                (day0 + m * 60, c)
            })
            .collect();
        db.put_minutes(&rows).unwrap();
        let t = std::time::Instant::now();
        let read = db.range(Level::Minute, day0, day0 + 7 * 86_400).unwrap();
        let cells = wayline_api::heatmap::slots(
            read.iter().map(|(s, c)| (*s, u64::from(c.total))),
            day0,
            900,
            7 * 96,
        );
        let took = t.elapsed();
        assert_eq!(read.len(), 10_080);
        assert_eq!(cells.iter().sum::<u64>(), 25 * 10_080);
        let minute_answer = wayline_api::heatmap::Heatmap {
            starts: (0..10_080).map(|i| day0 + i * 60).collect(),
            values: vec![1402; 10_080],
            ..wayline_api::heatmap::Heatmap::default()
        };
        let bytes = serde_json::to_vec(&minute_answer).unwrap().len();
        eprintln!(
            "obs_029: 7 days of minutes read and summed in {took:?}; a minute-grain answer is {bytes} bytes"
        );
        assert!(took < std::time::Duration::from_millis(150), "{took:?}");
        assert!(bytes < 200_000, "{bytes}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayline_telemetry::event::{Name, Record};
    use wayline_telemetry::{Aggregates, Proto, QueryEvent, Status};

    const ADS: &[u8] = b"\x03ads\x07example\x00";

    fn query(ts_us: u64, status: Status) -> QueryEvent {
        let mut client_ip = [0u8; 16];
        client_ip[10..].copy_from_slice(&[0xff, 0xff, 192, 168, 1, 5]);
        QueryEvent {
            ts_us,
            client_ip,
            client_ref: 0,
            group: 0,
            qtype: 1,
            qclass: 1,
            rcode: Some(0),
            status,
            proto: Proto::Udp,
            flags: 0x8180,
            rule: None,
            upstream: 0,
            attempts: 0,
            t_total_us: 100,
            t_dnssec_us: 0,
            t_upstream_us: 0,
            resp_size: 64,
            answers: 1,
        }
    }

    /// An hour with one blocked query for `ads.example` from 192.168.1.5, then the next hour,
    /// as the analytics see them at privacy level `level`.
    fn closed_hour(level: u8) -> Aggregates {
        let mut agg = Aggregates::new();
        let hour = 1_700_000_000 / 3600 * 3600 * 1_000_000;
        let seen = |r: Record| wayline_telemetry::event::private(&r, level);
        agg.record(&seen(Record::Query(
            query(hour + 5, Status::Blocked),
            Name::from_wire(ADS),
        )));
        agg.record(&seen(Record::Query(
            query(hour + 3_600_000_000, Status::Cached),
            Name::from_wire(b"\x03new\x07example\x00"),
        )));
        agg
    }

    fn keys<'a>(tops: &'a Tops, kind: &str) -> Option<Vec<&'a str>> {
        tops.iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, rows)| rows.iter().map(|r| r.key.as_str()).collect())
    }

    /// REQ: OBS-003, OBS-004 (review 04-04) — the hourly top lists kept in rollups.db follow
    /// the query log's privacy level: names hashed the way the log stores them at 1, and no
    /// client list at 2 and above.
    #[test]
    fn obs_003_stored_top_lists_follow_the_privacy_level() {
        let _key = crate::privacy::TEST_KEY_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hashed = wayline_telemetry::event::dotted(&wayline_store::qlog::hidden_name(ADS));
        let plain = wayline_telemetry::event::dotted(ADS);
        assert_ne!(hashed, plain);

        let full = hour_tops(&closed_hour(0), 0);
        assert_eq!(keys(&full, "blocked"), Some(vec![plain.as_str()]));
        assert_eq!(keys(&full, "clients"), Some(vec!["192.168.1.5"]));
        // REQ: OBS-004 (ADR-159) — and its split: one blocked query, nothing else stored.
        assert_eq!(keys(&full, "clients_blocked"), Some(vec!["192.168.1.5"]));
        assert_eq!(keys(&full, "clients_cached"), Some(vec![]));

        let level1 = hour_tops(&closed_hour(1), 1);
        assert_eq!(keys(&level1, "domains"), Some(vec![hashed.as_str()]));
        assert_eq!(keys(&level1, "blocked"), Some(vec![hashed.as_str()]));
        assert_eq!(keys(&level1, "clients"), Some(vec!["192.168.1.5"]));

        for level in [2, 3] {
            let hidden = hour_tops(&closed_hour(level), level);
            assert_eq!(keys(&hidden, "blocked"), Some(vec![hashed.as_str()]));
            assert_eq!(keys(&hidden, "clients"), None, "level {level}");
            assert_eq!(keys(&hidden, "clients_blocked"), None, "level {level}");
        }
    }

    /// A query from the client numbered `n` at `ts_s`.
    fn query_from(ts_s: u64, n: u8) -> Record {
        let mut e = query(ts_s * 1_000_000, Status::Cached);
        e.client_ip[15] = n;
        Record::Query(e, Name::from_wire(ADS))
    }

    /// REQ: OBS-041 (ADR-225 decision 15) — the writer stores a closed slot's set as its row in
    /// `client_set`, also when the writer has long since moved on to later minutes: a quiet slot
    /// with rows only in its first two minutes, closed minutes after, ends with exactly one set
    /// readable, and no minute row changes. At privacy level 2 there is no set to store, and
    /// nothing is held.
    #[test]
    fn obs_041_the_writer_stores_the_set_of_the_slot() {
        use wayline_store::rollup::Level;
        use wayline_telemetry::client_key::ClientKey;
        const S0: u64 = 6_000_000;
        let at = |slot: u64, off: u64| (S0 + slot) * 300 + off;
        let key = ClientKey::derive(&[5u8; 32]);
        for level in [0u8, 2] {
            let mut agg = Aggregates::new();
            agg.set_client_slots_start(at(0, 0) - 100);
            // Seven clients, all inside the first two minutes of the slot.
            for n in 0..7u8 {
                agg.record_private(&query_from(at(0, 5 + u64::from(n) * 10), n), level);
            }
            let db = Rollups::in_memory().unwrap();
            let first = agg.series(Resolution::Minute, at(0, 0), at(1, 0));
            db.put_minutes(&first).unwrap();
            // The slot closes ten seconds after it ended, at the thread's tick.
            agg.close_client_slots_with(at(0, 100), level, || Some(key), || 0);
            agg.close_client_slots_with(at(1, 10), level, || Some(key), || 0);
            let sets = agg.client_slots_since(None);
            // Minutes later the writer is flushing other minutes: this slot is far outside its window.
            for n in 0..7u8 {
                agg.record_private(&query_from(at(5, u64::from(n)), n), level);
            }
            db.put_minutes(&agg.series(Resolution::Minute, at(5, 0), at(6, 0)))
                .unwrap();
            let attached = attach_client_sets(&db, &sets).unwrap();
            let held = db.client_sets(at(0, 0), at(1, 0)).unwrap();
            if level == 0 {
                assert_eq!(
                    attached,
                    Attached {
                        newest: Some(S0),
                        refused: 0
                    }
                );
                assert_eq!(
                    held.sets.len(),
                    1,
                    "exactly one set, under the slot's start"
                );
                assert_eq!(held.sets[0].0, at(0, 0), "the slot's start");
                assert_eq!(held.sets[0].1.kid, key.kid());
                assert!(
                    held.sets[0].1.estimate().abs_diff(7) <= 1,
                    "{}",
                    held.sets[0].1.estimate()
                );
                // The counts of the minutes are untouched, and the hour counts the set.
                let rows = db.range(Level::Minute, at(0, 0), at(1, 0)).unwrap();
                assert_eq!(rows.iter().map(|(_, c)| c.total).sum::<u32>(), 7);
                assert_eq!(
                    db.client_counts(Level::Hour, at(0, 0), at(1, 0) + 3600)
                        .unwrap()
                        .len(),
                    1
                );
            } else {
                assert!(
                    sets.is_empty() && attached.newest.is_none(),
                    "nothing is built at level 2"
                );
                assert!(
                    db.client_sets(0, u64::MAX / 2).unwrap().sets.is_empty(),
                    "no slot holds a set at level 2"
                );
                assert!(
                    db.client_counts(Level::Hour, 0, u64::MAX / 2)
                        .unwrap()
                        .is_empty(),
                    "no hour row holds a count at level 2"
                );
            }
        }
    }

    /// A closed slot of the clients `ids`, as the thread closes it.
    fn closed(
        slot: u64,
        ids: std::ops::Range<u32>,
    ) -> wayline_telemetry::client_slots::ClosedSlot {
        use wayline_telemetry::client_key::ClientKey;
        use wayline_telemetry::clients::{Sketch, encode_section};
        let key = ClientKey::derive(&[5u8; 32]);
        let mut sketch = Sketch::new();
        for i in ids {
            let mut a = [0u8; 16];
            a[12..].copy_from_slice(&i.to_be_bytes());
            sketch.insert_hash(key.hash(&a));
        }
        wayline_telemetry::client_slots::ClosedSlot {
            slot,
            n: sketch.estimate(),
            section: encode_section(key.kid(), 0, &sketch).into_boxed_slice(),
        }
    }

    /// How many warnings `f` logs.
    fn warnings_in(f: impl FnOnce()) -> u32 {
        use tracing_subscriber::layer::SubscriberExt as _;
        #[derive(Clone, Default)]
        struct Warnings(Arc<std::sync::Mutex<u32>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
            fn on_event(
                &self,
                e: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if *e.metadata().level() == tracing::Level::WARN
                    && let Ok(mut n) = self.0.lock()
                {
                    *n += 1;
                }
            }
        }
        let seen = Warnings::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(seen.clone()), f);
        seen.0.lock().map_or(0, |n| *n)
    }

    /// REQ: OBS-041 — a set the store refuses (it can only mean a bug in what the thread built) is
    /// dropped, not retried: it is counted as a write error every time one is met, said once in
    /// the log, the sets around it are stored, and the writer moves on past it.
    #[test]
    fn obs_041_a_refused_set_is_counted_and_said_once() {
        use crate::rollup_errors::{Op, RollupErrors};
        let db = Rollups::in_memory().unwrap();
        let errors = RollupErrors::new();
        let logged = SetsLogged::new();
        let bad = wayline_telemetry::client_slots::ClosedSlot {
            slot: 6_000_001,
            n: 1,
            section: vec![1u8, 2, 3].into_boxed_slice(),
        };
        let sets = [closed(6_000_000, 0..20), bad, closed(6_000_002, 0..25)];
        let said = warnings_in(|| {
            for _ in 0..3 {
                let attached = attach_client_sets(&db, &sets);
                assert_eq!(
                    attached.as_ref().ok().map(|a| a.refused),
                    Some(1),
                    "{attached:?}"
                );
                assert_eq!(
                    note_sets(&attached, 0, 0, 0, &errors, &logged),
                    Some(6_000_002),
                    "the writer moves past the refused set"
                );
            }
        });
        assert_eq!(
            said, 1,
            "the refusal is said once, however often it happens"
        );
        assert_eq!(errors.count(Op::Write), 3, "and counted every time");
        assert_eq!(errors.count(Op::Read), 0);
        assert!(
            errors.unavailable(0).is_none(),
            "history stays available: the flush worked"
        );
        let held = db.client_sets(0, u64::MAX / 2).unwrap();
        assert_eq!(
            held.sets.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            [6_000_000 * 300, 6_000_002 * 300],
            "the sets around it are stored"
        );
    }

    /// The start of an hour of the tests below (a UTC midnight).
    const H0: u64 = 1_791_072_000;

    /// A flush of a database whose table of sets is gone: one minute, the previous hour's lists, the
    /// retention (with a minute older than it to remove) and one closed slot's set.
    fn flush_without_the_table_of_sets() -> (tempfile::TempDir, Rollups, Flushed) {
        use wayline_telemetry::agg::Counts;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollups.db");
        let db = Rollups::open(&path).unwrap();
        let minute = |total| Counts {
            total,
            ..Counts::default()
        };
        db.put_minutes(&[(H0 - 9 * 86_400, minute(2))]).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE client_set")
            .unwrap();
        let extras = Some((
            H0,
            (
                vec![(
                    "domains",
                    vec![TopRow {
                        key: "a.example".into(),
                        count: 3,
                        error: 0,
                    }],
                )],
                Vec::new(),
            ),
        ));
        let done = flush(
            &db,
            &[(H0 + 60, minute(4))],
            &[closed(H0 / 300, 0..20)],
            None,
            extras.as_ref(),
            Some(H0 + 60),
            false,
        )
        .unwrap();
        (dir, db, done)
    }

    /// REQ: OBS-041 (AGENTS rule 5) — the table of sets fails: the flush writes its minutes, the
    /// hour's lists and the retention all the same, and says what it could not do with the sets.
    #[test]
    fn obs_041_a_failing_set_table_holds_nothing_else_back() {
        use wayline_store::rollup::Level;
        let (_dir, db, done) = flush_without_the_table_of_sets();
        let h0 = H0;
        assert_eq!(done.extras_hour, Some(h0));
        assert!(done.removed >= 1, "the retention ran: {}", done.removed);
        assert!(done.attached.is_err(), "the set could not be stored");
        assert_eq!(
            done.sets_unreadable, 1,
            "the hour was written without its count"
        );
        assert_eq!(
            done.sets_not_purged, 1,
            "the retention couldn't remove sets, and removed the rest"
        );
        assert_eq!(db.range(Level::Minute, h0, h0 + 3600).unwrap().len(), 1);
        assert_eq!(
            db.top(h0, "domains", 5).unwrap().len(),
            1,
            "the hour's lists"
        );
    }

    /// REQ: OBS-041 — what became of those sets is counted (a write error for each set that
    /// couldn't be stored or removed, a read error for each hour that lost its count), said once
    /// while it lasts and again if it comes back, and never makes history unavailable.
    #[test]
    fn obs_041_a_failing_set_table_is_counted_and_said_once() {
        use crate::rollup_errors::{Op, RollupErrors};
        let (_dir, _db, done) = flush_without_the_table_of_sets();
        let errors = RollupErrors::new();
        let logged = SetsLogged::new();
        let said = warnings_in(|| {
            for _ in 0..3 {
                assert_eq!(
                    note_sets(
                        &done.attached,
                        done.sets_unreadable,
                        done.sets_not_purged,
                        done.sets_damaged,
                        &errors,
                        &logged
                    ),
                    None,
                    "nothing is attached: the writer asks for the slots again"
                );
            }
        });
        assert_eq!(
            said, 3,
            "the set that failed, the hour that lost its count and the retention, once each"
        );
        assert_eq!(
            (errors.count(Op::Write), errors.count(Op::Read)),
            (6, 3),
            "a write error for each set that couldn't be stored or removed, a read error for each hour"
        );
        assert!(
            errors.unavailable(1_000).is_none(),
            "an optional table never makes history unavailable"
        );
        // A flush that works clears both, and the next failure is said again.
        let fine = Ok(Attached {
            newest: Some(1),
            refused: 0,
        });
        assert_eq!(note_sets(&fine, 0, 0, 0, &errors, &logged), Some(1));
        let again = warnings_in(|| {
            note_sets(
                &done.attached,
                done.sets_unreadable,
                done.sets_not_purged,
                done.sets_damaged,
                &errors,
                &logged,
            );
        });
        assert_eq!(again, 3);
    }

    /// REQ: OBS-041 (ADR-227) — raising privacy level to 2+ deletes all stored sets on the next
    /// flush tick while leaving earlier hour counts intact; lowering it again stores only new sets.
    #[test]
    fn obs_041_raising_privacy_purges_stored_sets_and_keeps_earlier_hour_counts() {
        use wayline_store::rollup::Level;
        use wayline_telemetry::agg::Counts;
        let db = Rollups::in_memory().unwrap();
        let minute = |total| Counts {
            total,
            ..Counts::default()
        };
        // Hour 0 and hour 1 at level 0: minutes + sets stored.
        flush(
            &db,
            &[(H0 + 60, minute(10)), (H0 + 3600 + 3540, minute(12))],
            &[
                closed(H0 / 300, 0..25),
                closed((H0 + 3600) / 300 + 11, 0..30),
            ],
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(db.client_sets(H0, H0 + 10_800).unwrap().sets.len(), 2);
        assert_eq!(
            db.client_counts(Level::Hour, H0, H0 + 10_800)
                .unwrap()
                .len(),
            2
        );

        // Privacy raised to 2 in the first 3 minutes of hour 2 (`REFLUSH_S` re-flushes minute
        // 59 of hour 1 together with minute 1 of hour 2): one flush tick purges `client_set` and
        // writes no sets; hour 0's count stays while hour 1 (recomputed by re-flush) and hour 2
        // (in progress) lose their counts.
        let done = flush(
            &db,
            &[(H0 + 3600 + 3540, minute(12)), (H0 + 7260, minute(8))],
            &[closed((H0 + 7200) / 300, 0..15)],
            None,
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(done.sets_not_purged, 0);
        assert!(
            db.client_sets(H0, H0 + 10_800).unwrap().sets.is_empty(),
            "all stored sets are gone after one tick at level >= 2"
        );
        let hours = db.client_counts(Level::Hour, H0, H0 + 10_800).unwrap();
        assert_eq!(
            hours.len(),
            1,
            "hour 0 stays; hour 1 (re-flushed within first 3 min) and hour 2 (in progress) lose counts"
        );
        assert_eq!(hours[0].0, H0);

        // Privacy lowered back to 0 in hour 3: only the new set is stored.
        flush(
            &db,
            &[(H0 + 10_860, minute(6))],
            &[closed((H0 + 10_800) / 300, 0..20)],
            None,
            None,
            None,
            false,
        )
        .unwrap();
        let held = db.client_sets(H0, H0 + 14_400).unwrap();
        assert_eq!(held.sets.len(), 1, "only the new set after lowering");
        assert_eq!(held.sets[0].0, H0 + 10_800);
    }

    /// REQ: OBS-041 (ADR-227) — `spawn` reads the live `pipeline.telemetry.privacy()` level (not
    /// its start-time `privacy` argument): raising privacy on a running writer purges stored sets
    /// and skips attaching new ones; lowering it later writes only newly closed sets.
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // tests both direct spawn and raise->lower cycle
    async fn obs_041_spawn_uses_live_privacy_for_purge_and_stops_writing_sets() {
        use wayline_telemetry::client_key::ClientKey;
        use wayline_telemetry::clients::{Sketch, encode_section};
        use wayline_telemetry::event::{Name, QueryEvent, Record};
        use wayline_telemetry::last_hour::SLOT_S;
        use wayline_telemetry::{Proto, Status};

        let src = crate::http::tests::sources();
        let db = Arc::new(Rollups::in_memory().unwrap());
        let k = ClientKey::derive(&[0x77u8; 32]);
        let make_sec = |r: std::ops::Range<u32>| {
            let mut s = Sketch::new();
            for i in r {
                let mut ip = [0u8; 16];
                ip[10] = 0xff;
                ip[11] = 0xff;
                ip[12..16].copy_from_slice(&i.to_be_bytes());
                s.insert_hash(k.hash(&ip));
            }
            encode_section(k.kid(), 0, &s)
        };
        let t_now = now();
        let first_slot = (t_now - 3600) - (t_now - 3600) % SLOT_S;
        let second_slot = first_slot + SLOT_S;
        assert!(db.put_client_set(first_slot, &make_sec(0..15)).unwrap());
        assert!(db.put_client_set(second_slot, &make_sec(0..25)).unwrap());
        assert_eq!(db.client_sets(0, u64::MAX / 2).unwrap().sets.len(), 2);

        // 1. Call `spawn` directly with start-time `privacy = 0`, while live hub privacy is 2:
        // the immediate tick must purge both stored sets.
        src.pipeline.telemetry.set_privacy(2);
        let h_prod = spawn(Arc::clone(&db), Arc::clone(&src.pipeline), 0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !db.client_sets(0, u64::MAX / 2).unwrap().sets.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "spawn must purge stored sets using live privacy (not start-time 0)"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        h_prod.abort();

        // 2. Live raise -> no attachment, then lower -> only newly closed slot appears.
        assert!(db.put_client_set(first_slot, &make_sec(0..15)).unwrap());
        let h = spawn_with_interval(
            Arc::clone(&db),
            Arc::clone(&src.pipeline),
            0,
            Duration::from_millis(40),
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !db.client_sets(0, u64::MAX / 2).unwrap().sets.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "live privacy 2 must purge stored sets"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Lower privacy back to 0 and close a new slot in the memory ring.
        src.pipeline.telemetry.set_privacy(0);
        let new_slot = (t_now - t_now % SLOT_S).saturating_sub(SLOT_S);
        {
            let mut agg = src.pipeline.telemetry.aggregates();
            agg.set_client_slots_start(new_slot.saturating_sub(SLOT_S * 2));
            let name = Name::from_wire(b"\x01a\x07example\x00");
            for i in 0..20u32 {
                let mut ip = [0u8; 16];
                ip[10] = 0xff;
                ip[11] = 0xff;
                ip[12..16].copy_from_slice(&i.to_be_bytes());
                let e = QueryEvent {
                    ts_us: (new_slot + 10) * 1_000_000,
                    client_ip: ip,
                    client_ref: 0,
                    group: 0,
                    qtype: 1,
                    qclass: 1,
                    rcode: Some(0),
                    status: Status::Cached,
                    proto: Proto::Udp,
                    flags: 0x8180,
                    rule: None,
                    upstream: 0,
                    attempts: 0,
                    t_total_us: 100,
                    t_dnssec_us: 0,
                    t_upstream_us: 0,
                    resp_size: 64,
                    answers: 1,
                };
                agg.record_private(&Record::Query(e, name), 0);
            }
            agg.close_client_slots_with(new_slot + SLOT_S + 15, 0, || Some(k), || 0);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let held = loop {
            let found = db.client_sets(0, u64::MAX / 2).unwrap().sets;
            if !found.is_empty() {
                break found;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "after lowering privacy to 0, newly closed set must be stored"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        h.abort();
        assert_eq!(held.len(), 1, "only the newly closed set appears");
        assert_eq!(held[0].0, new_slot);
    }

    /// REQ: OBS-041 (AGENTS rule 5) — when `client_set` is missing, a flush at level 2+ still
    /// writes minutes and counts the failed purge without failing the flush.
    #[test]
    fn obs_041_dropped_client_set_table_is_fail_soft_on_purge() {
        use wayline_store::rollup::Level;
        use wayline_telemetry::agg::Counts;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollups.db");
        let db = Rollups::open(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE client_set")
            .unwrap();
        let done = flush(
            &db,
            &[(
                H0 + 60,
                Counts {
                    total: 4,
                    ..Counts::default()
                },
            )],
            &[],
            None,
            None,
            None,
            true,
        )
        .unwrap();
        assert!(
            done.sets_not_purged >= 1,
            "failed purge counted: {}",
            done.sets_not_purged
        );
        assert_eq!(db.range(Level::Minute, H0, H0 + 3600).unwrap().len(), 1);
    }
}
