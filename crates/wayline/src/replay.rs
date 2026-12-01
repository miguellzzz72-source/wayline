//! REQ: OBS-004 (T6.16) — after a restart, the dashboard's top lists (domains, blocked names,
//! NXDOMAIN, clients, per group and per device) and latency for the current and previous hour
//! come back: this node's queries from those hours are read from its query log and folded into
//! the in-memory hours, oldest hours first, page by page, on a background thread. Counts that
//! survive restarts already live in the rollups, so the time windows, Prometheus counters, and
//! masked-client windows aren't touched.
//!
//! Only when the query log is on, kept locally (not shipped), and holds full names
//! (privacy level 0); otherwise the hours start empty as before.

use std::sync::Arc;
use std::time::{Duration, Instant};

use wayline_config::{Config, TelemetryMode};
use wayline_store::qlog::search::{Cursor, Filter, Row, search};
use wayline_telemetry::client_id::{self, Spans};
use wayline_telemetry::event::{Name, QueryEvent};
use tracing::{info, warn};

use crate::pipeline::Pipeline;

/// Rows per page (one aggregates lock per page).
const PAGE: usize = 2_000;
/// Stop after this many rows (a very busy node keeps the newest part of the two hours).
const MAX_ROWS: usize = 2_000_000;

/// Set once the startup replay is over (or wasn't needed): the in-memory hours are then as
/// complete as they'll get, and the rollup writer may store the previous hour's top lists
/// (review 04-11).
static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the startup replay is over (see [`DONE`]).
pub(crate) fn done() -> bool {
    DONE.load(std::sync::atomic::Ordering::Acquire)
}

fn finished() {
    DONE.store(true, std::sync::atomic::Ordering::Release);
}

pub(crate) fn spawn(cfg: &Config, pipeline: &Arc<Pipeline>) {
    let q = &cfg.telemetry.qlog;
    if !q.enabled || q.privacy_level != 0 || cfg.telemetry.mode == TelemetryMode::Ship {
        finished();
        return;
    }
    let dir = std::path::Path::new(cfg.node.data_dir.as_str()).join("qlog");
    if !dir.is_dir() {
        finished();
        return;
    }
    let started_us = now_us();
    let pipeline = Arc::clone(pipeline);
    // REQ: OBS-022 — queries logged before a name or device was excluded stay out too.
    let excluded = crate::server::exclusions(cfg);
    // REQ: FLT-017 — pods' queries come back under their workloads, as they were counted live.
    let workloads_dir = crate::kubernetes::wanted(cfg).then(|| cfg.node.data_dir.to_string());
    // REQ: OBS-004, OBS-001 (ADR-218) — devices recognized by client ID come back under their keys,
    // by the node's own history of which `client_ref` was which device when (never by today's
    // list: ADR-040); without a usable history their rows keep their addresses.
    let data_dir = std::path::PathBuf::from(cfg.node.data_dir.as_str());
    let spawned = std::thread::Builder::new()
        .name("qlog-replay".into())
        .spawn(move || {
            wayline_net::background_thread();
            let t = Instant::now();
            let workloads = workloads_dir
                .as_deref()
                .and_then(crate::kubernetes::persisted);
            let ids = crate::client_ids::load(&data_dir).filter(Spans::any);
            let fold = |events: &[(QueryEvent, Name)]| {
                let mut agg = pipeline.telemetry.aggregates();
                for (e, name) in events {
                    if excluded
                        .as_ref()
                        .is_some_and(|x| x.client(&e.client_ip) || x.name(name.as_wire()))
                    {
                        continue;
                    }
                    let mut keyed = *e;
                    // REQ: OBS-001 (ADR-218, condition 4) — as the drainer does: a transport
                    // address in a key prefix is the forged value, then the device's key.
                    keyed.client_ip = client_id::unforged(e.client_ip);
                    if let Some(key) = ids
                        .as_ref()
                        .and_then(|s| s.key_at(e.client_ref, e.ts_us))
                        .or_else(|| {
                            workloads.as_ref().and_then(|w| {
                                crate::kubernetes::key_at(w, e.client_ip, e.ts_us / 1_000_000)
                            })
                        })
                    {
                        keyed.client_ip = key;
                    }
                    agg.replay_hours(started_us / 1_000_000, &keyed, name);
                }
            };
            match replay(&dir, started_us, fold) {
                Ok(n) if n > 0 => info!(
                    queries = n,
                    ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "analytics: the last two hours' top lists restored from the query log"
                ),
                Ok(_) => {}
                Err(e) => {
                    warn!("analytics: couldn't restore the top lists from the query log: {e}");
                }
            }
            finished();
        });
    if let Err(e) = spawned {
        warn!("analytics: no replay thread ({e})");
        finished();
    }
}

/// Reads this node's queries from the previous hour's start up to `started_us` and hands
/// them to `fold` page by page (newest first; the aggregates take them in any order).
fn replay(
    dir: &std::path::Path,
    started_us: u64,
    mut fold: impl FnMut(&[(QueryEvent, Name)]),
) -> std::io::Result<usize> {
    let now_s = started_us / 1_000_000;
    let filter = Filter {
        // The previous hour's start, up to this process's start (later queries are live).
        from_us: (now_s / 3600).saturating_sub(1) * 3600 * 1_000_000,
        to_us: started_us,
        ..Filter::default()
    };
    let mut cursor: Option<Cursor> = None;
    let mut n = 0usize;
    loop {
        let page = search(dir, &filter, PAGE, cursor)?;
        let events: Vec<(QueryEvent, Name)> = page
            .rows
            .iter()
            // This node's own queries: shipped segments from other nodes share the directory.
            .filter(|r| r.node == 0)
            .filter_map(event)
            .collect();
        fold(&events);
        n += events.len();
        match page.next {
            Some(c) if n < MAX_ROWS && !page.rows.is_empty() => cursor = Some(c),
            _ => break,
        }
        // Let live traffic have the aggregates between pages.
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(n)
}

/// A logged query as the aggregator saw it.
fn event(r: &Row) -> Option<(QueryEvent, Name)> {
    let wire = wayline_proto::NameBuf::from_presentation(&r.name).ok()?;
    Some((
        QueryEvent {
            ts_us: r.ts_us,
            client_ip: r.client_ip,
            client_ref: r.client_ref,
            group: r.group,
            qtype: r.qtype,
            qclass: r.qclass,
            rcode: r.rcode,
            status: r.status,
            proto: r.proto,
            flags: r.flags,
            rule: r.rule,
            upstream: r.upstream,
            attempts: r.attempts,
            t_total_us: r.t_total_us,
            t_dnssec_us: 0,
            t_upstream_us: r.t_upstream_us,
            resp_size: r.resp_size,
            answers: r.answers,
        },
        Name::from_wire(wire.as_wire()),
    ))
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayline_store::qlog::{Builder, Settings};
    use wayline_telemetry::agg::{Aggregates, HourSel, TopKind};
    use wayline_telemetry::{Proto, Status};

    const HOUR_US: u64 = 3_600_000_000;

    fn ev(ts_us: u64) -> QueryEvent {
        QueryEvent {
            ts_us,
            client_ip: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 9],
            client_ref: 0,
            group: 0,
            qtype: 1,
            qclass: 1,
            rcode: Some(0),
            status: Status::Forwarded,
            proto: Proto::Udp,
            flags: 0x8180,
            rule: None,
            upstream: 1,
            attempts: 1,
            t_total_us: 900,
            t_dnssec_us: 0,
            t_upstream_us: 800,
            resp_size: 60,
            answers: 1,
        }
    }

    fn write(dir: &std::path::Path, node: u16, rows: &[(u64, &str)]) {
        let mut b = Builder::spawn(Settings {
            dir: dir.to_owned(),
            node,
            privacy: 0,
            flush_interval: Duration::from_secs(3600),
            fsync: false,
            retention_days: 30,
            retention_bytes: u64::MAX,
            rotate_after: None,
        })
        .unwrap();
        for (ts, name) in rows {
            let wire = wayline_proto::NameBuf::from_presentation(name).unwrap();
            b.push(&ev(*ts), wire.as_wire());
        }
    }

    /// REQ: OBS-004 (T6.16) — after a restart the current and previous hour's top lists come
    /// back from the query log: this node's queries only, nothing from before the previous
    /// hour or after the process started.
    #[test]
    fn obs_004_replay_restores_the_hours_top_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let h = now_us() / HOUR_US; // this hour (older ones would fall to retention)
        let started_us = (h * 3600 + 1800) * 1_000_000; // half past
        let mut local = Vec::new();
        for i in 0..30 {
            local.push((h * HOUR_US + i * 1_000_000, "now.example")); // this hour, before start
        }
        for i in 0..10 {
            local.push(((h - 1) * HOUR_US + i * 1_000_000, "before.example")); // previous hour
            local.push(((h - 2) * HOUR_US + i * 1_000_000, "old.example")); // too old
            local.push((started_us + i * 1_000_000, "live.example")); // after the start
        }
        write(tmp.path(), 0, &local);
        let shipped: Vec<(u64, &str)> = (0..50).map(|i| (h * HOUR_US + i, "pod.example")).collect();
        write(tmp.path(), 7, &shipped);

        let mut agg = Aggregates::new();
        let n = replay(tmp.path(), started_us, |events| {
            for (e, name) in events {
                agg.replay_hours(started_us / 1_000_000, e, name);
            }
        })
        .unwrap();
        assert_eq!(
            n, 40,
            "this hour and the previous one, this node, before the start"
        );
        let names = |sel| -> Vec<(String, u64)> {
            agg.top_names(TopKind::Domains, sel, 10)
                .into_iter()
                .map(|t| (t.key, t.count))
                .collect()
        };
        assert_eq!(names(HourSel::Current), [("now.example".to_owned(), 30)]);
        assert_eq!(
            names(HourSel::Previous),
            [("before.example".to_owned(), 10)]
        );
    }

    // ---- REQ: OBS-004, OBS-001 (ADR-218) — devices recognized by client ID after a restart ----

    const MIN_US: u64 = 60_000_000;
    /// The proxy the devices' queries came through (made up).
    const PROXY: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 1];

    /// The analytics key ADR-218 gives the device `name`, computed here on its own.
    fn device_key(name: &str) -> [u8; 16] {
        let h = blake3::hash(name.to_ascii_lowercase().as_bytes());
        let mut k = [0u8; 16];
        k[..8].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 1]);
        k[8..].copy_from_slice(&h.as_bytes()[..8]);
        k
    }

    /// This node's query log in `data/qlog`: `(time, transport address, client_ref, how many)`.
    fn log_rows(data: &std::path::Path, rows: &[(u64, [u8; 16], u32, u64)]) {
        let mut b = Builder::spawn(Settings {
            dir: data.join("qlog"),
            node: 0,
            privacy: 0,
            flush_interval: Duration::from_secs(3600),
            fsync: false,
            retention_days: 30,
            retention_bytes: u64::MAX,
            rotate_after: None,
        })
        .unwrap();
        let wire = wayline_proto::NameBuf::from_presentation("example.com").unwrap();
        for (ts, ip, client_ref, n) in rows {
            for i in 0..*n {
                let mut e = ev(ts + i);
                e.client_ip = *ip;
                e.client_ref = *client_ref;
                b.push(&e, wire.as_wire());
            }
        }
    }

    /// One saved span: from, to, and `(client_ref, key)` pairs.
    type SavedSpan = (u64, Option<u64>, Vec<(u32, [u8; 16])>);

    /// `client-refs.json` with these spans.
    fn snapshot(data: &std::path::Path, spans: &[SavedSpan]) {
        let spans: Vec<serde_json::Value> = spans
            .iter()
            .map(|(from, to, refs)| {
                let refs: Vec<serde_json::Value> = refs
                    .iter()
                    .map(|(r, k)| serde_json::json!([r, std::net::Ipv6Addr::from(*k).to_string()]))
                    .collect();
                serde_json::json!({"from_us": from, "to_us": to, "refs": refs})
            })
            .collect();
        std::fs::write(
            data.join("client-refs.json"),
            serde_json::json!({"version": 1, "spans": spans}).to_string(),
        )
        .unwrap();
    }

    /// The replaying node's device list today: both by client ID (the IDs are made up), in the
    /// other order than the logged hours had them, so a `client_ref` read through today's list
    /// would name the wrong device (ADR-040).
    const TODAY: &str = r#"
[[client]]
name = "phone-b"
match = ["id:fake-beta-2"]

[[client]]
name = "phone-a"
match = ["id:fake-alpha-1"]
"#;

    /// A node with today's device list ([`TODAY`]) whose query log is on, at privacy level 0, in
    /// `data`.
    fn qlog_config(data: &std::path::Path) -> Config {
        let mut cfg = wayline_config::Loader::new()
            .toml_str("t.toml", TODAY)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        cfg.node.data_dir = wayline_config::SafeString::new(data.to_str().unwrap()).unwrap();
        cfg.telemetry.qlog.enabled = true;
        cfg.telemetry.qlog.privacy_level = 0;
        cfg
    }

    /// The clients' counts over the current and previous hours, by key.
    fn clients(p: &Pipeline) -> std::collections::BTreeMap<String, u64> {
        let agg = p.telemetry.aggregates();
        let mut out = std::collections::BTreeMap::new();
        for sel in [HourSel::Current, HourSel::Previous] {
            for t in agg.top_names(TopKind::Clients, sel, 50) {
                *out.entry(t.key).or_default() += t.count;
            }
        }
        out
    }

    /// Replays `data`'s log into a fresh node running today's device list ([`TODAY`]) and waits (at
    /// most 10 s) until its clients are `want`.
    fn replayed(
        data: &std::path::Path,
        want: &std::collections::BTreeMap<String, u64>,
    ) -> std::collections::BTreeMap<String, u64> {
        let src = crate::http::tests::sources_in(data);
        let cfg = qlog_config(data);
        src.pipeline.reload(
            Arc::new(wayline_upstream::Router::default()),
            crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
        );
        assert_eq!(
            crate::client_ids::refs(&src.pipeline.current().policy.clients).len(),
            2,
            "today's list has devices by client ID at refs 1 and 2"
        );
        spawn(&cfg, &src.pipeline);
        let mut got = clients(&src.pipeline);
        for _ in 0..200 {
            if got == *want {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            got = clients(&src.pipeline);
        }
        got
    }

    fn text(k: [u8; 16]) -> String {
        wayline_telemetry::agg::client_text(k)
    }

    /// REQ: OBS-004, OBS-001 (ADR-218) — after a restart, the devices recognized by client ID come
    /// back under their own keys, as they were counted live: each logged row's `client_ref` is read
    /// through the span of `client-refs.json` that covers the row's time. A row whose device has no
    /// ID keeps its address.
    #[test]
    fn obs_004_replay_restores_client_id_devices_from_the_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let t0 = now_us() - 50 * MIN_US;
        log_rows(
            tmp.path(),
            &[
                (t0 + 5 * MIN_US, PROXY, 1, 3),
                (t0 + 6 * MIN_US, PROXY, 2, 2),
                (t0 + 7 * MIN_US, PROXY, 3, 4),
            ],
        );
        snapshot(
            tmp.path(),
            &[(
                t0,
                None,
                vec![(1, device_key("phone-a")), (2, device_key("phone-b"))],
            )],
        );
        let want = [
            (text(device_key("phone-a")), 3),
            (text(device_key("phone-b")), 2),
            (text(PROXY), 4),
        ]
        .into_iter()
        .collect();
        assert_eq!(replayed(tmp.path(), &want), want);
    }

    /// REQ: OBS-004 (ADR-218, ADR-040) — a device list that changed in the replayed hours doesn't
    /// mislabel: a `client_ref` means the device of the span that covers the row's time, never the
    /// one today's list gives it; a row no span covers keeps its address.
    #[test]
    fn obs_004_replay_after_a_device_list_change_does_not_mislabel() {
        let tmp = tempfile::tempdir().unwrap();
        let t0 = now_us() - 50 * MIN_US;
        let t1 = t0 + 20 * MIN_US;
        log_rows(
            tmp.path(),
            &[
                // Before any span: unknown, so the address.
                (t0 - 5 * MIN_US, PROXY, 1, 4),
                // phone-a was the first device, phone-b the second.
                (t0 + 5 * MIN_US, PROXY, 1, 3),
                (t0 + 6 * MIN_US, PROXY, 2, 1),
                // phone-a was removed: phone-b is the first now.
                (t1 + 5 * MIN_US, PROXY, 1, 2),
            ],
        );
        snapshot(
            tmp.path(),
            &[
                (
                    t0,
                    None,
                    vec![(1, device_key("phone-a")), (2, device_key("phone-b"))],
                ),
                (t1, None, vec![(1, device_key("phone-b"))]),
            ],
        );
        let want = [
            (text(device_key("phone-a")), 3),
            (text(device_key("phone-b")), 3),
            (text(PROXY), 4),
        ]
        .into_iter()
        .collect();
        assert_eq!(replayed(tmp.path(), &want), want);
    }

    /// REQ: OBS-004 (ADR-218, condition 7) — without the snapshot, or with one that doesn't parse,
    /// every row keeps its address: a `client_ref` is never read through today's device list, which
    /// here has devices by client ID at the logged refs 1 and 2.
    #[test]
    fn obs_004_replay_without_a_usable_snapshot_keeps_the_address() {
        for broken in [
            None,
            Some("{not json"),
            Some(r#"{"version": 9, "spans": []}"#),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let t0 = now_us() - 30 * MIN_US;
            log_rows(tmp.path(), &[(t0, PROXY, 1, 3), (t0 + MIN_US, PROXY, 2, 2)]);
            if let Some(b) = broken {
                std::fs::write(tmp.path().join("client-refs.json"), b).unwrap();
            }
            let want = [(text(PROXY), 5)].into_iter().collect();
            assert_eq!(replayed(tmp.path(), &want), want, "{broken:?}");
        }
    }
}
