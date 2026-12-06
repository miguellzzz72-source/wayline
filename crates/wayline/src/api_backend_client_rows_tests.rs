// REQ: OBS-001, OBS-003, OBS-004, API-010, AGT-004 (ADR-231, ADR-218) — the query log's rows name a
// device recognized by client ID: this node's own rows, at the time they are read, by the node's
// history of which `client_ref` was which device (never by today's list alone, ADR-040), never a row
// another node shipped here, never at query-log privacy level 2 and above. Driven through the real
// routes, sign-in and backend (the harness of `local_access_tests`), with rows written to the node's
// `qlog` by a real `Builder` (`client_ref` and time set) and the history recorded as the server
// records it. No host is contacted; every address and ID here is made up.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use wayline_api::Backend as _;
use wayline_store::qlog::{Builder, Settings};
use tower::ServiceExt as _;

use super::client_id_tests::{
    BASE, PHONE_A, PHONE_B, PROXY, TV, TV_REF, config, device_key, ev, logging_node,
    no_id_or_its_hash, no_key_or_id, v4,
};
use super::local_access_tests::{Creds, Node};

/// A second, in microseconds.
const S: u64 = 1_000_000;
/// A device nobody configured.
const PLAIN: [u8; 4] = [10, 0, 0, 50];
/// `phone-b`'s own address.
const PHONE_B_ADDR: [u8; 4] = [10, 0, 0, 66];

/// The start of the history in these tests: an hour and a half ago, inside what a log keeps.
fn t0() -> u64 {
    crate::client_ids::now_us() - 5_400 * S
}

/// `(time, transport address, client_ref, group, queried name)`.
type Row = (u64, [u8; 16], u32, u16, &'static str);

/// Rows in the query log under `<data>/<sub>`: `qlog` is this node's, `qlog-nodes/<id>` is what
/// another node shipped here.
fn write_rows(n: &Node, sub: &str, rows: &[Row]) {
    let mut b = Builder::spawn(Settings {
        dir: Path::new(&n.data()).join(sub),
        node: 0,
        privacy: 0,
        flush_interval: Duration::from_secs(3600),
        fsync: false,
        retention_days: 30,
        retention_bytes: u64::MAX,
        rotate_after: None,
    })
    .unwrap();
    for (ts, ip, client_ref, group, name) in rows {
        let wire = wayline_proto::NameBuf::from_presentation(name).unwrap();
        let mut e = ev(*ip, *client_ref, *ts);
        e.group = *group;
        b.push(&e, wire.as_wire());
    }
}

/// The node's device list in force, recorded in its history from `at_us` on, as the server does.
fn record(n: &Node, at_us: u64) {
    crate::client_ids::record_change(
        &n.src.client_history,
        Path::new(&n.data()),
        at_us,
        crate::client_ids::refs(&n.src.pipeline.current().policy.clients),
        30,
    );
}

fn set_level(n: &Node, level: u8) {
    let mut cfg = (*n.src.config.load_full()).clone();
    cfg.telemetry.qlog.privacy_level = level;
    n.src.config.store(Arc::new(cfg));
    n.src.pipeline.telemetry.set_privacy(level);
}

/// The rows of a page as `(queried name, clientName, byClientId, client)`.
fn shown(v: &serde_json::Value) -> Vec<(String, Option<String>, bool, String)> {
    v["items"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|r| {
            (
                r["name"].as_str().unwrap_or_default().to_owned(),
                r["clientName"].as_str().map(str::to_owned),
                r["byClientId"].as_bool().unwrap_or(false),
                r["client"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// What the row for `name` shows: `(clientName, byClientId, client)`.
fn row_of(v: &serde_json::Value, name: &str) -> (Option<String>, bool, String) {
    shown(v)
        .into_iter()
        .find(|r| r.0 == name)
        .map_or_else(|| panic!("no row for {name} in {v}"), |r| (r.1, r.2, r.3))
}

async fn log(n: &Node, query: &str) -> serde_json::Value {
    let (s, v) = n
        .send(
            "GET",
            &format!("/api/v1/queries?from=-3h&limit=100{query}"),
            &n.admin,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

// REQ: OBS-001, API-010 (ADR-231) — a row of a device recognized by client ID behind a proxy shows
// the device's name (`clientName`, with `byClientId`) and, as `client`, the address the query came
// from; a device recognized by its address and a plain address keep what they showed; nothing in
// the answer is an ID, the first digits of its hash, or a device's key.
#[tokio::test]
async fn obs_001_query_rows_name_a_device_recognized_by_client_id() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    write_rows(
        &n,
        "qlog",
        &[
            (t0 + 60 * S, v4(PROXY), PHONE_A, 0, "a.example.com"),
            (t0 + 61 * S, v4(PROXY), PHONE_B, 0, "b.example.com"),
            (t0 + 62 * S, v4(TV), TV_REF, 0, "tv.example.com"),
            (t0 + 63 * S, v4(PLAIN), 0, 0, "plain.example.com"),
        ],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "a.example.com"),
        (Some("phone-a".into()), true, "10.0.0.1".into())
    );
    assert_eq!(
        row_of(&v, "b.example.com"),
        (Some("phone-b".into()), true, "10.0.0.1".into())
    );
    assert_eq!(
        row_of(&v, "tv.example.com"),
        (Some("tv".into()), false, "10.0.0.20".into()),
        "recognized by its address: named as before"
    );
    assert_eq!(
        row_of(&v, "plain.example.com"),
        (None, false, "10.0.0.50".into())
    );
    let body = v.to_string();
    no_key_or_id(&body);
    no_id_or_its_hash(&body, "the query log");
    assert_eq!(
        body.matches("byClientId").count(),
        2,
        "only where true: {body}"
    );
}

// REQ: OBS-001, API-010 (ADR-231) — a device that has a client ID is named on a row it was recognized
// on by its address too (the number says which device, not how it was recognized); a row of that
// address that no device was recognized on keeps the address's name, and isn't tagged.
#[tokio::test]
async fn obs_001_a_device_recognized_by_its_address_is_named_too() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    write_rows(
        &n,
        "qlog",
        &[
            (
                t0 + 60 * S,
                v4(PHONE_B_ADDR),
                PHONE_B,
                0,
                "by-address.example.com",
            ),
            (t0 + 61 * S, v4(PHONE_B_ADDR), 0, 0, "no-ref.example.com"),
        ],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "by-address.example.com"),
        (Some("phone-b".into()), true, "10.0.0.66".into())
    );
    assert_eq!(
        row_of(&v, "no-ref.example.com"),
        (Some("phone-b".into()), false, "10.0.0.66".into()),
        "named by its address, as before, and not tagged"
    );
}

// REQ: OBS-001, OBS-004 (ADR-231, ADR-040) — a change of the device list is not read back through
// the new list: rows before it keep the device the old numbering gave, rows after it the new one,
// and the second around the change is named by neither.
#[tokio::test]
async fn obs_001_a_device_list_change_does_not_name_a_row_by_the_new_list() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    // The two devices swap places in the list at t0 + 100 s.
    crate::client_ids::record_change(
        &n.src.client_history,
        Path::new(&n.data()),
        t0 + 100 * S,
        vec![(1, device_key("phone-b")), (2, device_key("phone-a"))],
        30,
    );
    write_rows(
        &n,
        "qlog",
        &[
            (t0 + 50 * S, v4(PROXY), 1, 0, "before.example.com"),
            (
                t0 + 99 * S + 600_000,
                v4(PROXY),
                1,
                0,
                "guard-before.example.com",
            ),
            (
                t0 + 100 * S + 500_000,
                v4(PROXY),
                1,
                0,
                "guard-after.example.com",
            ),
            (t0 + 150 * S, v4(PROXY), 1, 0, "after.example.com"),
        ],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "before.example.com").0.as_deref(),
        Some("phone-a")
    );
    assert_eq!(
        row_of(&v, "after.example.com").0.as_deref(),
        Some("phone-b")
    );
    for guard in ["guard-before.example.com", "guard-after.example.com"] {
        assert_eq!(row_of(&v, guard).0, None, "{guard}: {v}");
        assert!(!row_of(&v, guard).1, "{guard}");
    }
}

// REQ: OBS-001, OBS-004 (ADR-231, ADR-218) — a device is its name: after a rename, the rows logged
// under the old name are named by nothing (no device has their key now), and the rows after the
// reload are named by the new name.
#[tokio::test]
async fn obs_001_a_renamed_or_removed_device_leaves_its_old_rows_unnamed() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    write_rows(
        &n,
        "qlog",
        &[(t0 + 60 * S, v4(PROXY), PHONE_A, 0, "old.example.com")],
    );
    assert_eq!(
        row_of(&log(&n, "").await, "old.example.com").0.as_deref(),
        Some("phone-a")
    );
    let cfg = config(&BASE.replace("name = \"phone-a\"", "name = \"phone-a2\""));
    crate::client_ids::apply_reload(
        &n.src.pipeline,
        &n.src.client_history,
        Path::new(&n.data()),
        30,
        Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    // A row logged after the reload (past its guard second), under the new name.
    let after = crate::client_ids::now_us() + 5 * S;
    write_rows(
        &n,
        "qlog",
        &[(after, v4(PROXY), PHONE_A, 0, "new.example.com")],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "old.example.com"),
        (None, false, "10.0.0.1".into()),
        "{v}"
    );
    assert_eq!(
        row_of(&v, "new.example.com"),
        (Some("phone-a2".into()), true, "10.0.0.1".into()),
        "{v}"
    );
}

// REQ: OBS-001 (ADR-231) — a row from before the history keeps its address (and the name of the
// address), and so does a row from before the device was recognized by anything.
#[tokio::test]
async fn obs_001_a_row_before_the_history_keeps_its_address() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0 + 100 * S);
    write_rows(
        &n,
        "qlog",
        &[
            (
                t0 + 10 * S,
                v4(PHONE_B_ADDR),
                PHONE_B,
                0,
                "early.example.com",
            ),
            (
                t0 + 11 * S,
                v4(PROXY),
                PHONE_A,
                0,
                "early-proxy.example.com",
            ),
            (t0 + 150 * S, v4(PROXY), PHONE_A, 0, "late.example.com"),
        ],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "early.example.com"),
        (Some("phone-b".into()), false, "10.0.0.66".into())
    );
    assert_eq!(
        row_of(&v, "early-proxy.example.com"),
        (None, false, "10.0.0.1".into())
    );
    assert_eq!(row_of(&v, "late.example.com").0.as_deref(), Some("phone-a"));
}

// REQ: OBS-004 (ADR-231, ADR-218 condition 7) — with no history (the handle is empty), or with a
// history file that can't be read, the log is answered as it was: no panic, no name from today's
// list. A node that starts over a file it can't read starts the history afresh, and names only what
// is logged after.
#[tokio::test]
async fn obs_004_an_unreadable_or_missing_history_names_nothing() {
    let n = logging_node(BASE);
    let t0 = t0();
    write_rows(
        &n,
        "qlog",
        &[(t0 + 60 * S, v4(PROXY), PHONE_A, 0, "x.example.com")],
    );
    assert!(n.src.client_history.spans().is_none());
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "x.example.com"),
        (None, false, "10.0.0.1".into())
    );
    // A history file that doesn't parse, beside an empty handle.
    std::fs::write(
        Path::new(&n.data()).join(crate::client_ids::FILE),
        "{not json",
    )
    .unwrap();
    let v = log(&n, "").await;
    assert_eq!(row_of(&v, "x.example.com").0, None, "{v}");
    // The node starts: the file is replaced by a history that begins with the list in force.
    record(&n, t0 + 100 * S);
    write_rows(
        &n,
        "qlog",
        &[(t0 + 150 * S, v4(PROXY), PHONE_A, 0, "y.example.com")],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "x.example.com").0,
        None,
        "before the fresh history: {v}"
    );
    assert_eq!(
        row_of(&v, "y.example.com").0.as_deref(),
        Some("phone-a"),
        "{v}"
    );
}

// REQ: OBS-001, CLU-007, OBS-028 (ADR-231, ADR-219) — a row another node shipped here is never
// named by this node's history: its `client_ref` is a number of that node's list. The own rows are
// named, the shipped rows of the same number and time are not, whichever way the log is read: the
// cluster's, this node's, one shipped node's, and a combined cursor's second page. (One walk over
// every way the log is read, so it is long.)
#[tokio::test]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
async fn obs_001_shipped_rows_are_not_named_by_this_nodes_history() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    // Newest first: own, shipped, own, shipped.
    write_rows(
        &n,
        "qlog",
        &[
            (t0 + 62 * S, v4(PROXY), PHONE_A, 0, "own1.example.com"),
            (t0 + 60 * S, v4(PROXY), PHONE_A, 0, "own2.example.com"),
        ],
    );
    write_rows(
        &n,
        "qlog-nodes/ab12",
        &[
            (t0 + 61 * S, v4(PROXY), PHONE_A, 0, "shipped1.example.com"),
            (t0 + 59 * S, v4(PROXY), PHONE_A, 0, "shipped2.example.com"),
        ],
    );
    let named = |v: &serde_json::Value, name: &str| {
        let r = row_of(v, name);
        (r.0, r.1)
    };
    let (yes, no) = ((Some("phone-a".to_owned()), true), (None, false));
    let v = log(&n, "").await;
    assert_eq!(shown(&v).len(), 4, "{v}");
    for own in ["own1.example.com", "own2.example.com"] {
        assert_eq!(named(&v, own), yes, "{own}: {v}");
    }
    for shipped in ["shipped1.example.com", "shipped2.example.com"] {
        assert_eq!(named(&v, shipped), no, "{shipped}: {v}");
        assert_eq!(row_of(&v, shipped).2, "10.0.0.1");
    }
    // This node's own rows only.
    let v = log(&n, "&scope=node:local").await;
    assert_eq!(shown(&v).len(), 2, "{v}");
    assert_eq!(named(&v, "own1.example.com"), yes);
    // What node ab12 shipped here, as a read of that node's rows asks for it.
    let api = super::ApiBackend {
        src: Arc::clone(&n.src),
    };
    let page = api
        .shipped_queries(
            "ab12",
            &wayline_api::model::QueryParams::default(),
            0,
            0,
            100,
        )
        .unwrap();
    assert_eq!(page.items.len(), 2);
    for r in &page.items {
        assert_eq!(
            (&r.client_name, r.by_client_id),
            (&None, false),
            "{}",
            r.name
        );
    }
    // Two rows a page, newest first: the second page is read through the combined cursor, and each row
    // keeps what it had on the first.
    let mut seen = Vec::new();
    let mut cursor = String::new();
    for _ in 0..4 {
        let q = if cursor.is_empty() {
            "&limit=2".to_owned()
        } else {
            format!("&limit=2&cursor={cursor}")
        };
        let (s, v) = n
            .send(
                "GET",
                &format!("/api/v1/queries?from=-3h{q}"),
                &n.admin,
                None,
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        seen.extend(shown(&v));
        match v["nextCursor"].as_str() {
            Some(c) => cursor = c.to_owned(),
            None => break,
        }
    }
    assert_eq!(seen.len(), 4, "{seen:?}");
    let by = |name: &str| {
        seen.iter()
            .find(|r| r.0 == name)
            .map(|r| (r.1.clone(), r.2))
    };
    for own in ["own1.example.com", "own2.example.com"] {
        assert_eq!(by(own), Some(yes.clone()), "{seen:?}");
    }
    for shipped in ["shipped1.example.com", "shipped2.example.com"] {
        assert_eq!(by(shipped), Some(no.clone()), "{seen:?}");
    }
}

// REQ: OBS-003, OBS-009 (ADR-231, ADR-218 condition 5) — at privacy levels 0 and 1 the rows are
// named (level 1 keeps `client_ref`); at 2 and above nothing is, also rows written at level 0 and read
// at 2, and a device's name given as `client` is refused as the other reads of a device are:
// `privacy_level`. At 0 and 1 that read says it can't take the name yet.
#[tokio::test]
async fn obs_003_privacy_levels_and_named_rows() {
    for level in [0u8, 1, 2] {
        let n = logging_node(BASE);
        let t0 = t0();
        record(&n, t0);
        write_rows(
            &n,
            "qlog",
            &[(t0 + 60 * S, v4(PROXY), PHONE_A, 0, "p.example.com")],
        );
        set_level(&n, level);
        let v = log(&n, "").await;
        let r = row_of(&v, "p.example.com");
        if level < 2 {
            assert_eq!(
                (r.0.as_deref(), r.1),
                (Some("phone-a"), true),
                "level {level}: {v}"
            );
        } else {
            assert_eq!((r.0, r.1), (None, false), "level {level}: {v}");
            assert!(!v.to_string().contains("byClientId"), "level {level}: {v}");
        }
        let (s, v) = n
            .send("GET", "/api/v1/queries?client=phone-a", &n.admin, None)
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "level {level}: {v}");
        let code = if level < 2 {
            "client_id_device_unsupported"
        } else {
            "privacy_level"
        };
        assert_eq!(v["code"], code, "level {level}: {v}");
        no_key_or_id(&v.to_string());
    }
}

// REQ: OBS-001 (ADR-231, ADR-218 condition 4) — a query whose recognition gave no number (an ID no
// device has, an address nothing knows) names no row, and neither does a source address inside a
// device's key prefix (a forged one: no `client_ref` goes with it).
#[tokio::test]
async fn obs_001_an_unconfigured_id_and_a_forged_source_name_no_row() {
    let n = logging_node(BASE);
    let t0 = t0();
    record(&n, t0);
    write_rows(
        &n,
        "qlog",
        &[
            (t0 + 60 * S, v4(PROXY), 0, 0, "unknown-id.example.com"),
            (
                t0 + 61 * S,
                device_key("phone-a"),
                0,
                0,
                "forged.example.com",
            ),
        ],
    );
    let v = log(&n, "").await;
    assert_eq!(
        row_of(&v, "unknown-id.example.com"),
        (None, false, "10.0.0.1".into())
    );
    let forged = row_of(&v, "forged.example.com");
    assert_eq!((forged.0, forged.1), (None, false), "{v}");
}

/// The three-group list the restricted-token tests use. `dev-a` is in `adults` and `kids`, `dev-b` in
/// `adults` only, and `dev-c` has no group of its own: its address is in `kids`' network, which
/// `/clients` lists as its effective group.
const GROUPS: &str = r#"
[[group]]
name = "default"
lists = []

[[group]]
name = "adults"
lists = []

[[group]]
name = "kids"
lists = []
networks = ["10.0.9.0/24"]

[[client]]
name = "dev-a"
match = ["id:fake-a-1"]
groups = ["adults", "kids"]

[[client]]
name = "dev-b"
match = ["id:fake-b-2"]
groups = ["adults"]

[[client]]
name = "dev-c"
match = ["10.0.9.5", "id:fake-c-3"]
"#;

/// One GET with the answer's status, headers (without the length) and text.
async fn raw(n: &Node, uri: &str, creds: &Creds) -> (StatusCode, Vec<(String, String)>, String) {
    let mut req = axum::http::Request::builder()
        .method("GET")
        .uri(uri)
        .header("x-wayline-reason", "client rows tests");
    for (k, v) in creds {
        req = req.header(*k, v.as_str());
    }
    let resp = n
        .app
        .clone()
        .oneshot(req.body(axum::body::Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let mut headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .filter(|(k, _)| *k != axum::http::header::CONTENT_LENGTH)
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_owned()))
        .collect();
    headers.sort();
    let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

/// One MCP tool call: the whole JSON-RPC answer.
async fn mcp_as(n: &Node, creds: &Creds, tool: &str, args: serde_json::Value) -> serde_json::Value {
    let (_, v) = n
        .send(
            "POST",
            "/mcp",
            creds,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": args}}),
            ),
        )
        .await;
    v
}

// REQ: AGT-004, API-010 (ADR-231) — a group-restricted token learns nothing about a device outside
// its group from `client`: a device `/clients` doesn't show it answers as any string that is no
// device does (the same status, headers and text, the echoed value apart), through the REST route
// and the MCP tool; a device it sees answers as before; an unrestricted token gets the refusal for
// every device.
#[tokio::test]
async fn agt_004_a_device_outside_the_tokens_group_answers_like_an_unknown_string() {
    let n = logging_node(GROUPS);
    let kids = n.agent("querylog:read config:read analytics:read", Some("kids"));
    // The devices the token sees on `/clients`: the one in both groups, and the one whose effective
    // group is `kids`; not the one in `adults` only.
    let (s, v) = n.send("GET", "/api/v1/clients", &kids, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mut listed: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    listed.sort_unstable();
    assert_eq!(listed, ["dev-a", "dev-c"], "{v}");
    let like_unknown =
        |what: &str, (s, h, b): (StatusCode, Vec<(String, String)>, String), name: &str| {
            (what.to_owned(), s, h, b.replace(name, "<value>"))
        };
    for route in [
        "/api/v1/queries?client=",
        "/api/v1/stats/top?kind=domains&client=",
    ] {
        let unknown = like_unknown(
            route,
            raw(&n, &format!("{route}no-such-device"), &kids).await,
            "no-such-device",
        );
        assert_eq!(unknown.1, StatusCode::BAD_REQUEST, "{route}: {}", unknown.3);
        let outside = like_unknown(
            route,
            raw(&n, &format!("{route}dev-b"), &kids).await,
            "dev-b",
        );
        assert_eq!(
            outside, unknown,
            "{route}: a device outside the group answers as an unknown string"
        );
        // A device the token sees: refused as before (the query log can't take it by name yet), or,
        // for the analytics, the group the token is forced into doesn't combine with it.
        for visible in ["dev-a", "dev-c"] {
            let (s, _, b) = raw(&n, &format!("{route}{visible}"), &kids).await;
            if route.contains("queries") {
                assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{visible}: {b}");
                assert!(b.contains("client_id_device_unsupported"), "{visible}: {b}");
            } else {
                assert_eq!(s, StatusCode::BAD_REQUEST, "{visible}: {b}");
                assert!(b.contains("use either"), "{visible}: {b}");
            }
        }
        // An unrestricted token: the same as before for every device.
        for any in ["dev-a", "dev-b", "dev-c"] {
            let (s, _, b) = raw(&n, &format!("{route}{any}"), &n.admin).await;
            if route.contains("queries") {
                assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{any}: {b}");
            } else {
                assert_eq!(s, StatusCode::OK, "{any}: {b}");
            }
        }
    }
    // MCP: the tool calls the same route as the same token.
    let ask = |client: &'static str| {
        mcp_as(
            &n,
            &kids,
            "search_queries",
            serde_json::json!({"client": client}),
        )
    };
    let (unknown, outside) = (ask("no-such-device").await, ask("dev-b").await);
    let text = |v: &serde_json::Value, name: &str| v["result"].to_string().replace(name, "<value>");
    assert_eq!(
        text(&outside, "dev-b"),
        text(&unknown, "no-such-device"),
        "{outside} against {unknown}"
    );
    assert!(text(&ask("dev-a").await, "dev-a").contains("client_id_device_unsupported"));
    // At privacy level 2 the shapes stay: the device outside the group is still the unknown
    // string's 400, and the device the token is shown is `privacy_level`.
    set_level(&n, 2);
    let route = "/api/v1/queries?client=";
    let unknown = like_unknown(
        route,
        raw(&n, &format!("{route}no-such-device"), &kids).await,
        "no-such-device",
    );
    let outside = like_unknown(
        route,
        raw(&n, &format!("{route}dev-b"), &kids).await,
        "dev-b",
    );
    assert_eq!(unknown.1, StatusCode::BAD_REQUEST, "{}", unknown.3);
    assert_eq!(outside, unknown, "at level 2, a device outside the group");
    let (status, _, body) = raw(&n, &format!("{route}dev-a"), &kids).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("privacy_level"), "{body}");
}

// REQ: AGT-004 (ADR-231) — a group-restricted token sees the rows it saw before: the forced group
// still narrows the log, rows of other groups never appear, and the rows it sees carry the names.
#[tokio::test]
async fn agt_004_a_group_restricted_token_sees_the_rows_it_saw_before() {
    let n = logging_node(GROUPS);
    let t0 = t0();
    record(&n, t0);
    let (_, g) = n.send("GET", "/api/v1/groups", &n.admin, None).await;
    let index = |name: &str| {
        g["items"]
            .as_array()
            .unwrap()
            .iter()
            .position(|x| x["name"] == name)
            .and_then(|i| u16::try_from(i).ok())
            .unwrap()
    };
    let (adults, kids_group) = (index("adults"), index("kids"));
    write_rows(
        &n,
        "qlog",
        &[
            (t0 + 60 * S, v4(PROXY), 1, kids_group, "kid-a.example.com"),
            (t0 + 61 * S, v4(PROXY), 2, adults, "adult-b.example.com"),
            (t0 + 62 * S, v4(PROXY), 3, kids_group, "kid-c.example.com"),
        ],
    );
    let kids = n.agent("querylog:read config:read", Some("kids"));
    let (s, v) = n
        .send("GET", "/api/v1/queries?from=-3h&limit=100", &kids, None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mut names: Vec<String> = shown(&v).into_iter().map(|r| r.0).collect();
    names.sort_unstable();
    assert_eq!(names, ["kid-a.example.com", "kid-c.example.com"], "{v}");
    assert_eq!(row_of(&v, "kid-a.example.com").0.as_deref(), Some("dev-a"));
    assert_eq!(row_of(&v, "kid-c.example.com").0.as_deref(), Some("dev-c"));
    assert!(!v.to_string().contains("dev-b"), "{v}");
    // The unrestricted read names all three.
    let all = log(&n, "").await;
    assert_eq!(
        row_of(&all, "adult-b.example.com").0.as_deref(),
        Some("dev-b")
    );
}
