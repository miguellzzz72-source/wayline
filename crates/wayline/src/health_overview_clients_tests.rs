//! REQ: OBS-041 (ADR-225, ADR-227) — server tests for distinct-clients sets in overview parts,
//! standalone count-only mode, live serve gate across every read path (part, full, summary, MCP,
//! timeseries), fail-soft reads on a dropped table, damaged-row / `no_key` visibility, and
//! absence from existing cluster reads.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use wayline_api::Backend as _;
use wayline_api::health_overview::parts::{ClientSetsQuery, PartQuery};
use wayline_api::health_overview::{CodedParam, Detail, Plan, Range};
use wayline_api::model::Step;
use wayline_store::rollup::Rollups;
use wayline_telemetry::agg::Counts;
use wayline_telemetry::client_key::ClientKey;
use wayline_telemetry::clients::{Sketch, encode_section};
use wayline_telemetry::event::{Name, QueryEvent, Record};
use wayline_telemetry::last_hour::SLOT_S;
use wayline_telemetry::{Proto, Status};
use tower::ServiceExt as _;

fn client_ip(i: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[10] = 0xff;
    b[11] = 0xff;
    b[12..16].copy_from_slice(&i.to_be_bytes());
    b
}

fn make_section(k: &ClientKey, clients: std::ops::Range<u32>, fl: u8) -> Vec<u8> {
    let mut s = Sketch::new();
    for i in clients {
        s.insert_hash(k.hash(&client_ip(i)));
    }
    encode_section(k.kid(), fl, &s)
}

fn close_mem_slot(
    src: &crate::http::Sources,
    k: &ClientKey,
    slot_s: u64,
    clients: std::ops::Range<u32>,
) {
    let mut agg = src.pipeline.telemetry.aggregates();
    agg.set_client_slots_start(slot_s.saturating_sub(SLOT_S * 4));
    let name = Name::from_wire(b"\x01a\x07example\x00");
    for i in clients {
        let e = QueryEvent {
            ts_us: (slot_s + 30) * 1_000_000,
            client_ip: client_ip(i),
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
    // Close the slot by advancing past slot_s + 300 + 10.
    agg.close_client_slots_with(slot_s + SLOT_S + 15, 0, || Some(*k), || 0);
}

fn set_live_privacy(src: &crate::http::Sources, level: u8) {
    let mut cfg = (**src.config.load()).clone();
    cfg.telemetry.qlog.privacy_level = level;
    src.config.store(Arc::new(cfg));
    src.pipeline.telemetry.set_privacy(level);
}

fn setup_app(src: Arc<crate::http::Sources>) -> (axum::Router, String) {
    let state = Arc::new(wayline_store::state::State::in_memory().unwrap());
    let auth = Arc::new(wayline_api::auth::Auth::new(
        state,
        wayline_api::auth::Settings::default(),
    ));
    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let admin = auth
        .create_user(
            "root",
            "correct horse battery",
            wayline_api::auth::Role::Admin,
            false,
            now,
        )
        .unwrap();
    let (id, secret) = (
        wayline_api::auth::crypto::random_id(),
        wayline_api::auth::crypto::random_secret(),
    );
    auth.state()
        .create_token(
            &id,
            admin.id,
            "tests",
            &wayline_api::auth::crypto::secret_hash(&secret),
            "admin",
            None,
            now,
        )
        .unwrap();
    let bearer = format!("tt_{id}_{secret}");
    let backend: wayline_api::Shared = Arc::new(crate::api_backend::ApiBackend { src });
    (wayline_api::router(backend, auth), bearer)
}

async fn get_json(app: &axum::Router, bearer: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let req = Request::get(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, val)
}

async fn mcp_overview(app: &axum::Router, bearer: &str, range: &str) -> serde_json::Value {
    let req = Request::post("/mcp")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "health_overview",
                    "arguments": { "range": range }
                }
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

// REQ: OBS-041 (ADR-225, ADR-227) — a cluster node's part carries its client sets from memory
// (newer slots) overlaid on the database (older slots), sends hour counts without sketches for
// 7d, and omits per-slot sketches for `detail=summary`.
#[test]
fn obs_041_the_part_carries_the_sets_a_node_built() {
    let mut src = crate::http::tests::sources();
    let db = Arc::new(Rollups::in_memory().unwrap());
    src.rollups = Some(Arc::clone(&db));
    let dir = tempfile::tempdir().unwrap();
    let id = wayline_cluster::node::Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "alpha",
    )
    .unwrap();
    src.cluster = Some(wayline_cluster::net::Cluster::new(id, "0.10.0"));

    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let k = ClientKey::derive(&[0x42u8; 32]);
    // Older slot stored only in DB (3 hours ago).
    let old_slot = (now - 3 * 3600) - (now - 3 * 3600) % SLOT_S;
    let old_sec = make_section(&k, 0..40, 0);
    db.put_minutes(&[(
        old_slot + 60,
        Counts {
            total: 40,
            ..Counts::default()
        },
    )])
    .unwrap();
    assert!(db.put_client_set(old_slot, &old_sec).unwrap());

    // Newer slot closed in memory ring (2 slots ago).
    let mem_slot = (now - now % SLOT_S).saturating_sub(2 * SLOT_S);
    close_mem_slot(&src, &k, mem_slot, 0..65);

    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    // 6h full: carries both DB older slot and memory newer slot, WITH base64 sketches!
    let p6 = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::SixHours, now),
            series: true,
        })
        .unwrap();
    let c6 = p6.clients.as_ref().expect("part carries clients");
    assert_eq!(c6.step_s, 300);
    let idx_old = usize::try_from((old_slot - c6.first_slot_s) / 300).unwrap();
    let idx_mem = usize::try_from((mem_slot - c6.first_slot_s) / 300).unwrap();
    assert!(c6.st[idx_old] > 0 && (32..=48).contains(&c6.n[idx_old]));
    assert!(!c6.sets[idx_old].is_empty(), "DB slot has base64 sketch");
    assert!(c6.st[idx_mem] > 0 && (55..=75).contains(&c6.n[idx_mem]));
    assert!(
        !c6.sets[idx_mem].is_empty(),
        "memory slot has base64 sketch"
    );
    let last = c6.last.as_ref().expect("last slot present");
    assert_eq!(last.slot_s, mem_slot);
    assert!(!last.set.is_empty(), "cluster node carries last sketch");

    // 6h summary (`series: false`): counts present, NO per-slot sketches, `last` sketch kept.
    let ps = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::SixHours, now),
            series: false,
        })
        .unwrap();
    let cs = ps.clients.as_ref().expect("summary part carries clients");
    assert!(cs.sets.is_empty(), "summary sends no per-slot sketches");
    assert!(cs.n[idx_mem] > 0, "summary keeps counts for peak");
    assert!(
        cs.last.as_ref().is_some_and(|l| !l.set.is_empty()),
        "summary keeps last sketch for cluster merge"
    );

    // 7d full: hour counts only, NO sketches in `sets`, `last` present.
    let p7 = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::Week, now),
            series: true,
        })
        .unwrap();
    let c7 = p7.clients.as_ref().expect("7d part carries hour counts");
    assert_eq!(c7.step_s, 3600);
    assert!(c7.sets.is_empty(), "7d never sends per-hour sketches");
    let hour_old = old_slot - old_slot % 3600;
    let idx_h = usize::try_from((hour_old - c7.first_slot_s) / 3600).unwrap();
    assert!(
        c7.st[idx_h] > 0 && (32..=48).contains(&c7.n[idx_h]),
        "hour count from DB: st={} n={}",
        c7.st[idx_h],
        c7.n[idx_h]
    );
    assert_eq!(c7.last.as_ref().map(|l| l.slot_s), Some(mem_slot));
}

// REQ: OBS-041 — a standalone node (`cluster: None`) sends counts only (no base64 sketches) and
// its overview reports the counts directly.
#[test]
fn obs_041_a_standalone_node_sends_counts_only() {
    let mut src = crate::http::tests::sources();
    let db = Arc::new(Rollups::in_memory().unwrap());
    src.rollups = Some(Arc::clone(&db));
    assert!(src.cluster.is_none());

    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let k = ClientKey::derive(&[0x43u8; 32]);
    let mem_slot = (now - now % SLOT_S).saturating_sub(2 * SLOT_S);
    close_mem_slot(&src, &k, mem_slot, 0..35);

    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    let part = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::SixHours, now),
            series: true,
        })
        .unwrap();
    let c = part.clients.as_ref().expect("standalone has clients");
    assert!(c.sets.is_empty(), "standalone sends no per-slot sketches");
    let last = c.last.as_ref().expect("last present");
    assert!(last.set.is_empty(), "standalone sends no last sketch");
    assert!((28..=42).contains(&last.n));

    let o = api.health_overview(Range::SixHours, Detail::Full).unwrap();
    assert!(o.signals.clients.available);
    assert!(
        o.signals
            .clients
            .active
            .is_some_and(|v| (28..=42).contains(&v))
    );
    let s = o.series.unwrap();
    assert!(
        s.clients
            .iter()
            .any(|v| v.is_some_and(|x| (28..=42).contains(&x)))
    );
}

// REQ: OBS-041 (ADR-227) — live serve gate on every read path (part, full overview, summary,
// MCP `health_overview`, and timeseries): reads `src.config.load()` per request; at level 2+
// with stored sets still present in `rollups.db`, nothing is read from `client_set`, nothing
// leaks through the 10 s overview memo, and no client data appears in any answer.
#[tokio::test]
#[allow(clippy::too_many_lines)] // end-to-end serve-gate matrix across every read path
async fn obs_041_serve_gate_hides_stored_sets_at_privacy_2_on_every_path() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rollups.db");
    let db = Arc::new(Rollups::open(&db_path).unwrap());
    let mut src_raw = crate::http::tests::sources_in(dir.path());
    src_raw.rollups = Some(Arc::clone(&db));
    let src = Arc::new(src_raw);

    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let k = ClientKey::derive(&[0x44u8; 32]);
    let old_slot = (now - 3600) - (now - 3600) % SLOT_S;
    let sec = make_section(&k, 0..55, 0);
    db.put_minutes(&[(
        old_slot + 60,
        Counts {
            total: 55,
            ..Counts::default()
        },
    )])
    .unwrap();
    assert!(db.put_client_set(old_slot, &sec).unwrap());

    let (app, bearer) = setup_app(Arc::clone(&src));
    let api = crate::api_backend::ApiBackend {
        src: Arc::clone(&src),
    };

    // Level 0: sets are served (warming the 10 s overview Memo too!).
    let p0 = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::SixHours, now),
            series: true,
        })
        .unwrap();
    assert!(p0.clients.is_some());
    let (st, full0) = get_json(&app, &bearer, "/api/v1/health/overview?range=6h").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(full0["signals"]["clients"]["available"], true, "{full0}");
    let (st, sum0) = get_json(
        &app,
        &bearer,
        "/api/v1/health/overview?range=6h&detail=summary",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sum0["signals"]["clients"]["available"], true, "{sum0}");
    let mcp0 = mcp_overview(&app, &bearer, "6h").await;
    assert_eq!(
        mcp0["result"]["structuredContent"]["overview"]["signals"]["clients"]["available"], true,
        "{mcp0}"
    );
    // Timeseries at level 0 still carries NO client set or clients field.
    let (st, ts0) = get_json(
        &app,
        &bearer,
        "/api/v1/stats/timeseries?step=minute&from=-6h",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        !ts0.to_string().contains("clients"),
        "no clients in timeseries: {ts0}"
    );

    // Raise live privacy level to 2 WITHOUT purging `rollups.db` and WITHOUT waiting for Memo TTL.
    set_live_privacy(&src, 2);
    // Confirm stored sets and hour counts are STILL on disk in `rollups.db`.
    assert_eq!(db.client_sets(0, u64::MAX / 2).unwrap().sets.len(), 1);
    // Snapshot this `Rollups` handle's per-instance read counter (never a process-global counter
    // that parallel tests can increment): none of the paths below may read `client_set` or
    // `client_counts` while live privacy is 2+.
    let set_reads_before = db.set_reads();

    // 1. Part: `clients` is None, `privacy` is 2.
    let p2 = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::SixHours, now),
            series: true,
        })
        .unwrap();
    assert_eq!(p2.privacy, 2);
    assert!(
        p2.clients.is_none(),
        "part must return no clients at level 2"
    );

    // 2. Full overview (immediately, inside the 10 s Memo window): hidden!
    let (st, full2) = get_json(&app, &bearer, "/api/v1/health/overview?range=6h").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(full2["signals"]["clients"]["available"], false, "{full2}");
    assert!(full2["signals"]["clients"]["active"].is_null());
    assert!(full2["signals"]["clients"]["peak"].is_null());
    assert_eq!(
        full2["signals"]["clients"]["note"]["code"],
        "clients_privacy"
    );
    assert!(
        full2["series"]["clients"]
            .as_array()
            .unwrap()
            .iter()
            .all(serde_json::Value::is_null),
        "all series client entries must be null at level 2"
    );

    // 3. Summary overview (HTTP): hidden!
    let (st, sum2) = get_json(
        &app,
        &bearer,
        "/api/v1/health/overview?range=6h&detail=summary",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sum2["signals"]["clients"]["available"], false, "{sum2}");
    assert!(sum2["signals"]["clients"]["active"].is_null());
    assert_eq!(
        sum2["signals"]["clients"]["note"]["code"],
        "clients_privacy"
    );

    // 4. MCP `health_overview`: hidden!
    let mcp2 = mcp_overview(&app, &bearer, "6h").await;
    let mo2 = &mcp2["result"]["structuredContent"]["overview"];
    assert_eq!(mo2["signals"]["clients"]["available"], false, "{mcp2}");
    assert!(mo2["signals"]["clients"]["active"].is_null());
    assert_eq!(mo2["signals"]["clients"]["note"]["code"], "clients_privacy");

    // 5. Timeseries (minute and hour): no client data!
    for uri in [
        "/api/v1/stats/timeseries?step=minute&from=-6h",
        "/api/v1/stats/timeseries?step=hour&from=-7d",
    ] {
        let (st, ts2) = get_json(&app, &bearer, uri).await;
        assert_eq!(st, StatusCode::OK);
        assert!(!ts2.to_string().contains("clients"), "{uri}: {ts2}");
    }

    // 6. Direct `client_sets` call at level 2 returns None and reads NOTHING from `client_set` or
    // `rollup_hour` client counts on this store handle.
    assert!(
        api.client_sets(&ClientSetsQuery {
            step: Step::Minute,
            from_s: old_slot,
            to_s: now,
            series_sets: true,
            last_set: true,
        })
        .is_none()
    );
    assert_eq!(
        db.set_reads(),
        set_reads_before,
        "client_set and client_counts must never be read at level 2+"
    );
}

// REQ: OBS-041 (AGENTS rule 5) — reading client sets with a dropped `client_set` table is
// fail-soft: the overview still answers and `history_unavailable` is not raised.
#[test]
fn obs_041_dropped_client_set_table_is_fail_soft_on_api_read() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rollups.db");
    let db = Arc::new(Rollups::open(&db_path).unwrap());
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute_batch("DROP TABLE client_set")
        .unwrap();
    let mut src = crate::http::tests::sources_in(dir.path());
    src.rollups = Some(db);
    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    let read_before = crate::rollup_errors::global().count(crate::rollup_errors::Op::Read);
    let o = api.health_overview(Range::SixHours, Detail::Full).unwrap();
    assert!(!o.signals.clients.available);
    assert!(
        crate::rollup_errors::global().count(crate::rollup_errors::Op::Read) > read_before,
        "failed client_set read is counted"
    );
    assert!(
        !o.status
            .reasons
            .iter()
            .any(|r| r.code == "history_unavailable"),
        "a broken client_set table must not make history unavailable"
    );
}

// REQ: OBS-041 — damaged rows seen during `ApiBackend::client_sets` increment the damaged counter,
// and `ClientSlots::no_key()` surfaces `clients_not_recorded` with `reason = "no_key"`.
#[test]
fn obs_041_damaged_row_on_read_and_no_key_are_visible() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("rollups.db");
    let db = Arc::new(Rollups::open(&db_path).unwrap());
    let mut src = crate::http::tests::sources_in(dir.path());
    src.rollups = Some(Arc::clone(&db));

    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let slot = (now - 1800) - (now - 1800) % SLOT_S;
    rusqlite::Connection::open(&db_path)
        .unwrap()
        .execute(
            "INSERT INTO client_set (start, data) VALUES (?1, ?2)",
            rusqlite::params![i64::try_from(slot).unwrap(), b"corrupt".as_slice()],
        )
        .unwrap();

    // Trigger `no_key` on `ClientSlots` by running a close pass with `|| None`.
    {
        let mut agg = src.pipeline.telemetry.aggregates();
        agg.set_client_slots_start(slot.saturating_sub(SLOT_S * 2));
        agg.close_client_slots_with(slot + SLOT_S + 15, 0, || None, || 0);
        assert!(agg.client_slots().no_key());
    }

    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    let damaged_before = crate::rollup_errors::global().damaged_sets();
    let o = api.health_overview(Range::SixHours, Detail::Full).unwrap();
    assert!(
        crate::rollup_errors::global().damaged_sets() > damaged_before,
        "damaged client_set row was counted"
    );
    assert!(!o.signals.clients.available);
    let note = o.signals.clients.note.as_ref().expect("note");
    assert_eq!(note.code, "clients_not_recorded");
    assert_eq!(
        note.params.get("reason"),
        Some(&CodedParam::Text("no_key".into()))
    );
}

// REQ: OBS-041 — existing reads (`timeseries`, `health`, `slo_parts`) never carry a client set
// even when `client_set` and `rollup_hour` hold sets and counts.
#[test]
fn obs_041_no_existing_cluster_read_carries_a_set() {
    let mut src = crate::http::tests::sources();
    let db = Arc::new(Rollups::in_memory().unwrap());
    src.rollups = Some(Arc::clone(&db));
    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let k = ClientKey::derive(&[0x45u8; 32]);
    let slot = (now - 3600) - (now - 3600) % SLOT_S;
    let sec = make_section(&k, 0..80, 0);
    let b64 = wayline_api::health_overview::clients::encode_set(&sec);
    db.put_minutes(&[(
        slot + 60,
        Counts {
            total: 80,
            ..Counts::default()
        },
    )])
    .unwrap();
    assert!(db.put_client_set(slot, &sec).unwrap());

    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    let ts_min =
        serde_json::to_string(&api.timeseries(Step::Minute, slot - 600, now + 60)).unwrap();
    let ts_hr =
        serde_json::to_string(&api.timeseries(Step::Hour, slot - 7200, now + 3600)).unwrap();
    let hlth = serde_json::to_string(&api.health()).unwrap();
    for (name, json) in [
        ("timeseries(minute)", ts_min),
        ("timeseries(hour)", ts_hr),
        ("health", hlth),
    ] {
        assert!(!json.contains(&b64), "{name} leaked sketch base64");
        assert!(!json.contains("\"clients\""), "{name} leaked clients field");
    }
}

// REQ: OBS-041 (ADR-227) — a 7-day hour read overlays hours from the in-memory ring that have
// not yet been flushed into `rollup_hour` in `rollups.db`.
#[test]
fn obs_041_seven_day_overlays_unflushed_memory_hours() {
    let mut src = crate::http::tests::sources();
    let db = Arc::new(Rollups::in_memory().unwrap());
    src.rollups = Some(Arc::clone(&db));

    let now = src.pipeline.telemetry.ts_us(std::time::Instant::now()) / 1_000_000;
    let k = ClientKey::derive(&[0x46u8; 32]);
    // Put two closed 5-minute slots of the same hour into the memory ring ONLY (nothing in DB).
    let mem_hour = (now - now % 3600).saturating_sub(3600);
    close_mem_slot(&src, &k, mem_hour, 0..30);
    close_mem_slot(&src, &k, mem_hour + SLOT_S, 20..50);
    assert!(
        db.client_counts(wayline_store::rollup::Level::Hour, 0, u64::MAX / 2)
            .unwrap()
            .is_empty(),
        "DB has no hour rows yet"
    );

    let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
    let p7 = api
        .health_overview_part(&PartQuery {
            plan: Plan::new(Range::Week, now),
            series: true,
        })
        .unwrap();
    let c7 = p7.clients.as_ref().expect("7d part carries clients");
    assert_eq!(c7.step_s, 3600);
    assert!(c7.sets.is_empty(), "7d never carries per-hour sketches");
    let idx = usize::try_from((mem_hour - c7.first_slot_s) / 3600).unwrap();
    assert!(c7.st[idx] > 0, "unflushed memory hour must appear in 7d");
    assert!(
        (42..=58).contains(&c7.n[idx]),
        "union of 0..30 and 20..50 across two slots in memory hour: got {}",
        c7.n[idx]
    );
}
