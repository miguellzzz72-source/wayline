// REQ: OBS-001, OBS-003, OBS-012, API-010, FLT-006 (ADR-218) — a device recognized by client ID
// (`[[client]] match = ["id:..."]`: the DoT SNI label or the DoH path) has a row of its own in the
// per-device analytics, under its name, whatever address its queries came from; the analytics
// never show its key or its ID. Driven through the real routes, sign-in and backend (the harness
// of `local_access_tests`), with events put on the node's own rings and drained as the aggregator
// thread drains them. No host is contacted; every address and ID here is made up.

use std::net::Ipv4Addr;
use std::time::Instant;

use axum::http::StatusCode;
use wayline_telemetry::{Proto, QueryEvent, Status};

use super::local_access_tests::Node;

/// The proxy (a tunnel, a reverse proxy) every device recognized by its ID comes through.
pub(super) const PROXY: [u8; 4] = [10, 0, 0, 1];
/// The TV, recognized by its own address.
pub(super) const TV: [u8; 4] = [10, 0, 0, 20];

/// `phone-a` is recognized by its ID only; `phone-b` by an ID or its address; `tv` by its address.
pub(super) const BASE: &str = r#"
[[group]]
name = "default"
lists = []

[[client]]
name = "phone-a"
match = ["id:fake-alpha-1"]
groups = ["default"]

[[client]]
name = "phone-b"
match = ["id:s3cret-xyz", "10.0.0.66"]
groups = ["default"]

[[client]]
name = "tv"
match = ["10.0.0.20"]
groups = ["default"]
"#;

/// The configured index + 1 of each device, as the pipeline stores it in an event.
pub(super) const PHONE_A: u32 = 1;
pub(super) const PHONE_B: u32 = 2;
pub(super) const TV_REF: u32 = 3;

pub(super) fn config(toml: &str) -> wayline_config::Config {
    wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config
}

/// A node over `toml`, whose policy has its devices.
pub(super) fn node(toml: &str) -> Node {
    node_with(toml, false)
}

/// [`node`] with the query log on: `/queries` reads the segments a test writes under `<data>/qlog`.
pub(super) fn logging_node(toml: &str) -> Node {
    node_with(toml, true)
}

fn node_with(toml: &str, logging: bool) -> Node {
    let cfg = config(toml);
    let n = if logging {
        Node::new_logging(cfg.clone())
    } else {
        Node::new(cfg.clone())
    };
    n.src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    n
}

pub(super) fn v4(a: [u8; 4]) -> [u8; 16] {
    Ipv4Addr::from(a).to_ipv6_mapped().octets()
}

/// The analytics key ADR-218 gives the device `name`, computed here on its own: `0100:0:0:1::/64`
/// and the first 8 bytes of BLAKE3 of the name in lower case.
pub(super) fn device_key(name: &str) -> [u8; 16] {
    let h = blake3::hash(name.to_ascii_lowercase().as_bytes());
    let mut k = [0u8; 16];
    k[..8].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 1]);
    k[8..].copy_from_slice(&h.as_bytes()[..8]);
    k
}

pub(super) fn ev(ip: [u8; 16], client_ref: u32, ts_us: u64) -> QueryEvent {
    QueryEvent {
        ts_us,
        client_ip: ip,
        client_ref,
        group: 0,
        qtype: 1,
        qclass: 1,
        rcode: Some(0),
        status: Status::Forwarded,
        proto: Proto::Doh,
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

/// Puts `(transport address, client_ref, how many)` on this thread's ring of the node's hub, now,
/// and drains them into the aggregates as the aggregator thread does.
pub(super) fn feed(n: &Node, what: &[([u8; 16], u32, u64)]) {
    let hub = &n.src.pipeline.telemetry;
    let mut drainer = hub.drainer();
    let now = hub.ts_us(Instant::now());
    let mut i = 0;
    for (ip, client_ref, count) in what {
        for _ in 0..*count {
            hub.emit_query(&ev(*ip, *client_ref, now + i), b"\x07example\x03com\x00");
            i += 1;
        }
    }
    hub.drain_once(&mut drainer);
}

/// `(key, name, count)` of a top list's items.
fn rows(v: &serde_json::Value) -> Vec<(String, Option<String>, u64)> {
    v["items"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|i| {
            (
                i["key"].as_str().unwrap_or_default().to_owned(),
                i["name"].as_str().map(str::to_owned),
                i["count"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

/// Neither key, nor any address in their prefix (in whatever text form), nor an ID, nor the first
/// hex digits of an ID's hash, appears in `body`.
pub(super) fn no_key_or_id(body: &str) {
    for k in [device_key("phone-a"), device_key("phone-b")] {
        let text = wayline_telemetry::agg::client_text(k);
        assert!(!body.contains(&text), "the key {text} shows in {body}");
    }
    for token in body.split(|c: char| !(c.is_ascii_hexdigit() || c == ':' || c == '.')) {
        if let Ok(ip) = token.parse::<std::net::Ipv6Addr>() {
            assert_ne!(
                ip.octets()[..8],
                [1, 0, 0, 0, 0, 0, 0, 1],
                "a client-ID key ({token}) shows in {body}"
            );
        }
    }
    for id in ["fake-alpha-1", "s3cret-xyz"] {
        assert!(!body.contains(id), "an ID shows in {body}");
        let h = blake3::hash(id.as_bytes()).to_hex();
        let prefix = &h.as_str()[..8];
        assert!(!body.contains(prefix), "an ID's hash shows in {body}");
    }
}

// REQ: OBS-001, OBS-004, API-010 (ADR-218) — two phones recognized by their IDs behind one proxy are
// two devices in the top clients of the hour and of the last hour, each under its name; the proxy
// keeps only the queries no device was recognized in; a device recognized by its address stays
// under its address. Before ADR-218, all of the phones' queries were one row, the proxy's.
#[tokio::test]
async fn obs_001_two_client_ids_behind_one_proxy_are_two_devices() {
    let n = node(BASE);
    feed(
        &n,
        &[
            (v4(PROXY), PHONE_A, 3),
            (v4(PROXY), PHONE_B, 2),
            (v4(TV), TV_REF, 4),
            (v4(PROXY), 0, 1),
        ],
    );
    for hour in ["current", "rolling"] {
        let (s, v) = n
            .send(
                "GET",
                &format!("/api/v1/stats/top?kind=clients&hour={hour}&limit=10"),
                &n.admin,
                None,
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{hour}: {v}");
        let r = rows(&v);
        let one = |key: &str| r.iter().find(|x| x.0 == key).cloned();
        assert_eq!(
            one("phone-a"),
            Some(("phone-a".into(), Some("phone-a".into()), 3)),
            "{hour}: {r:?}"
        );
        assert_eq!(
            one("phone-b"),
            Some(("phone-b".into(), Some("phone-b".into()), 2)),
            "{hour}: {r:?}"
        );
        assert_eq!(one("10.0.0.20").map(|x| x.2), Some(4), "{hour}: {r:?}");
        assert_eq!(one("10.0.0.1").map(|x| x.2), Some(1), "{hour}: {r:?}");
        assert_eq!(r.len(), 4, "{hour}: {r:?}");
        let items = v["items"].as_array().cloned().unwrap_or_default();
        for i in &items {
            let by_id = i["byClientId"].as_bool().unwrap_or(false);
            let phone = i["key"].as_str().is_some_and(|k| k.starts_with("phone-"));
            assert_eq!(by_id, phone, "{hour}: {i}");
        }
        no_key_or_id(&v.to_string());
    }
}

// REQ: OBS-001 (ADR-218, condition 4) — a query whose source address is a device's key (inside
// `100:0:0:1::/64`; no real device has such an address) never counts under that device: the
// device's row holds its own queries only, and no row shows the key.
#[tokio::test]
async fn obs_001_a_source_inside_the_device_prefix_counts_as_one_fixed_value() {
    let n = node(BASE);
    feed(
        &n,
        &[
            (v4(PROXY), PHONE_A, 3),
            (device_key("phone-a"), 0, 5),
            (device_key("phone-b"), 0, 2),
        ],
    );
    for hour in ["current", "rolling"] {
        let (s, v) = n
            .send(
                "GET",
                &format!("/api/v1/stats/top?kind=clients&hour={hour}&limit=10"),
                &n.admin,
                None,
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{hour}: {v}");
        let r = rows(&v);
        assert_eq!(
            r.iter().find(|x| x.0 == "phone-a").map(|x| x.2),
            Some(3),
            "{hour}: {r:?}"
        );
        assert!(!r.iter().any(|x| x.0 == "phone-b"), "{hour}: {r:?}");
        no_key_or_id(&v.to_string());
    }
}

// REQ: API-010, OBS-029, OBS-031, OBS-034 (ADR-218, conditions 2 and 9) — a device recognized by
// client ID is given by its name: its heatmap and its rhythm answer for it (and name it, never by
// its key); its day, read from the query log by its name, refuses with the reason (the query log
// can't be read by such a name yet). An `id:` value is refused the same way whether or not a device
// has that ID.
#[tokio::test]
async fn api_010_device_name_works_as_client_for_heatmap_rhythm_timeline() {
    let n = node(BASE);
    feed(&n, &[(v4(PROXY), PHONE_A, 3), (v4(PROXY), PHONE_B, 2)]);
    let (s, v) = n
        .send(
            "GET",
            "/api/v1/stats/heatmap?kind=client&key=Phone-A&from=-2h",
            &n.admin,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["key"], "phone-a", "{v}");
    let total: u64 = v["values"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(serde_json::Value::as_u64)
        .sum();
    assert_eq!(total, 3, "{v}");
    no_key_or_id(&v.to_string());

    let (s, v) = n
        .send("GET", "/api/v1/clients/phone-b/rhythm", &n.admin, None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["client"], "phone-b", "{v}");
    no_key_or_id(&v.to_string());

    let (s, v) = n
        .send("GET", "/api/v1/clients/phone-a/timeline", &n.admin, None)
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["code"], "client_id_device_unsupported", "{v}");
    no_key_or_id(&v.to_string());

    // An ID, configured or not, is never a way to name a device: the same refusal for both.
    let mut seen = Vec::new();
    for id in [
        "id:fake-alpha-1",
        "id:not-a-configured-one",
        "ID:S3CRET-XYZ",
    ] {
        let (s, v) = n
            .send(
                "GET",
                &format!("/api/v1/clients/{id}/rhythm"),
                &n.admin,
                None,
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{id}: {v}");
        assert_eq!(v["code"], "client_id_given", "{id}: {v}");
        seen.push((v["title"].clone(), v["detail"].clone(), v["hint"].clone()));
        let body = v.to_string().to_ascii_lowercase();
        assert!(!body.contains(&id[3..].to_ascii_lowercase()), "{id}: {v}");
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
}

// REQ: OBS-003, OBS-009 (ADR-218, condition 5) — the device's key replaces the address before the
// privacy level is applied: at levels 0 and 1 the devices have their rows; at 2 nothing about them
// is kept (no row of theirs, no key), and reads by their name answer `privacy_level` as reads by an
// address do.
#[tokio::test]
async fn obs_003_privacy_two_hides_client_id_devices() {
    for level in [0u8, 1, 2] {
        let n = node(BASE);
        let mut cfg = (*n.src.config.load_full()).clone();
        cfg.telemetry.qlog.privacy_level = level;
        n.src.config.store(std::sync::Arc::new(cfg));
        n.src.pipeline.telemetry.set_privacy(level);
        feed(&n, &[(v4(PROXY), PHONE_A, 3), (v4(PROXY), PHONE_B, 2)]);
        let (s, v) = n
            .send(
                "GET",
                "/api/v1/stats/top?kind=clients&hour=current&limit=10",
                &n.admin,
                None,
            )
            .await;
        assert_eq!(s, StatusCode::OK, "level {level}: {v}");
        let r = rows(&v);
        let named = r.iter().filter(|x| x.0.starts_with("phone-")).count();
        if level < 2 {
            assert_eq!(named, 2, "level {level}: {r:?}");
        } else {
            assert_eq!(named, 0, "level {level}: {r:?}");
            assert!(
                r.iter().all(|x| x.0 == "::" && x.1.is_none()),
                "level {level}: {r:?}"
            );
            for path in [
                "/api/v1/stats/heatmap?kind=client&key=phone-a&from=-2h",
                "/api/v1/clients/phone-a/rhythm",
                "/api/v1/clients/phone-a/timeline",
            ] {
                let (s, v) = n.send("GET", path, &n.admin, None).await;
                assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {v}");
                assert_eq!(v["code"], "privacy_level", "{path}: {v}");
            }
        }
        no_key_or_id(&v.to_string());
    }
}

/// Only the ID and what an ID would hash to (the first hex digits of BLAKE3 of the ID, and an
/// address made from them) are absent from `text`: for the stores that keep the devices' keys
/// (made from their names), the history file and the rollups' client lists.
pub(super) fn no_id_or_its_hash(text: &str, what: &str) {
    for id in ["fake-alpha-1", "s3cret-xyz"] {
        assert!(!text.contains(id), "{what}: an ID in {text}");
        let h = blake3::hash(id.as_bytes());
        let hex = h.to_hex();
        assert!(
            !text.contains(&hex.as_str()[..8]),
            "{what}: an ID's hash in {text}"
        );
        let mut k = [0u8; 16];
        k[..8].copy_from_slice(&[1, 0, 0, 0, 0, 0, 0, 1]);
        k[8..].copy_from_slice(&h.as_bytes()[..8]);
        let addr = std::net::Ipv6Addr::from(k).to_string();
        assert!(!text.contains(&addr), "{what}: a key from an ID in {text}");
    }
}

/// One MCP tool call as the admin token: the whole answer as text.
async fn mcp(n: &Node, tool: &str, args: serde_json::Value) -> String {
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &n.admin,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": args}}),
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{tool}: {v}");
    assert!(v.get("result").is_some(), "{tool}: {v}");
    v.to_string()
}

// REQ: OBS-001, API-010, OPS-011 (ADR-218, condition 1) — with traffic from a device whose ID is
// `s3cret-xyz`, no ID, nor anything derived from one, is in any analytics answer of the API or of
// MCP, the support package (strict and standard), the node's client-ID history, or the clients'
// hourly lists the rollups keep; and no answer shows a device's key. The configuration views
// (`/api/v1/clients`, `/api/v1/config…`) are the only place an ID is shown, as before.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one walk over every read that could show an ID
async fn obs_001_no_client_id_leaves_the_configuration_views() {
    let n = logging_node(BASE);
    feed(
        &n,
        &[
            (v4(PROXY), PHONE_B, 4),
            (v4(PROXY), PHONE_A, 2),
            (v4(TV), TV_REF, 1),
        ],
    );
    let data = std::path::PathBuf::from(n.data());
    // The history, and rows in the query log that it names (REQ: OBS-001, API-010; ADR-231): the
    // log's own answers show a device's name, never an ID, a key or a hash.
    let now = crate::client_ids::now_us();
    crate::client_ids::record_change(
        &n.src.client_history,
        &data,
        now - 600_000_000,
        crate::client_ids::refs(&n.src.pipeline.current().policy.clients),
        30,
    );
    {
        let mut b = wayline_store::qlog::Builder::spawn(wayline_store::qlog::Settings {
            dir: data.join("qlog"),
            node: 0,
            privacy: 0,
            flush_interval: std::time::Duration::from_secs(3600),
            fsync: false,
            retention_days: 30,
            retention_bytes: u64::MAX,
            rotate_after: None,
        })
        .unwrap();
        let wire = wayline_proto::NameBuf::from_presentation("example.com").unwrap();
        for (i, client_ref) in [PHONE_A, PHONE_B, TV_REF, 0].into_iter().enumerate() {
            let i = u64::try_from(i).unwrap();
            b.push(
                &ev(v4(PROXY), client_ref, now - 300_000_000 + i),
                wire.as_wire(),
            );
        }
    }
    for path in [
        "/api/v1/stats/top?kind=clients&hour=current",
        "/api/v1/stats/top?kind=clients&hour=rolling",
        "/api/v1/stats/top?kind=clients&hour=rolling&group=default",
        "/api/v1/stats/top?kind=clients&from=-2h",
        "/api/v1/stats/top?kind=domains&client=phone-b",
        "/api/v1/stats/top?kind=domains&client=id:s3cret-xyz",
        "/api/v1/stats/heatmap?kind=client&key=phone-b&from=-2h",
        "/api/v1/clients/phone-b/rhythm",
        "/api/v1/clients/phone-b/identity",
        "/api/v1/clients/id:s3cret-xyz/identity",
        "/api/v1/clients/identities",
        "/api/v1/clients/phone-b/timeline",
        "/api/v1/queries?client=phone-b",
        "/api/v1/queries?client=id:s3cret-xyz",
        "/api/v1/queries?limit=50",
        "/api/v1/queries?from=-1h&name=example.com&match=exact",
        "/api/v1/analytics/anomalies",
        "/api/v1/analytics/new-domains",
        "/api/v1/analytics/new-domains?client=phone-b",
        "/api/v1/stats/summary",
        "/api/v1/stats/flow?client=phone-b",
        "/api/v1/explain?name=example.com&client=phone-b",
    ] {
        let (_, v) = n.send("GET", path, &n.admin, None).await;
        no_key_or_id(&v.to_string());
    }
    for (tool, args) in [
        ("top_items", serde_json::json!({"kind": "clients"})),
        (
            "top_items",
            serde_json::json!({"kind": "clients", "hour": "rolling"}),
        ),
        (
            "top_items",
            serde_json::json!({"kind": "domains", "client": "phone-b"}),
        ),
        (
            "get_client_profile",
            serde_json::json!({"client": "phone-b"}),
        ),
        (
            "get_client_profile",
            serde_json::json!({"client": "id:s3cret-xyz"}),
        ),
        (
            "activity_heatmap",
            serde_json::json!({"kind": "client", "key": "phone-b"}),
        ),
        ("device_timeline", serde_json::json!({"client": "phone-b"})),
        ("search_queries", serde_json::json!({"client": "phone-b"})),
        ("search_queries", serde_json::json!({"limit": 50})),
        ("identify_device", serde_json::json!({"client": "phone-b"})),
        ("find_anomalies", serde_json::json!({})),
    ] {
        no_key_or_id(&mcp(&n, tool, args).await);
    }
    // The support package, as an operator downloads it.
    let api = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    for level in ["strict", "standard"] {
        let req = wayline_api::model::SupportPackageRequest {
            level: Some(level.to_owned()),
            reveal: Vec::new(),
            query_sample: 0,
            keep_map: false,
            cluster: false,
        };
        // Packages are made one at a time per process: wait (bounded) for another test's.
        let mut out = crate::support::build(&api, &req, false);
        for _ in 0..100 {
            if out.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            out = crate::support::build(&api, &req, false);
        }
        let out = out.unwrap();
        for e in wayline_support::archive::read_tar_gz(&out.archive).unwrap() {
            assert!(!e.path.contains("client-refs"), "{level}: {}", e.path);
            no_key_or_id(&String::from_utf8_lossy(&e.data));
        }
    }
    // The node-local history: only refs, times, and the devices' keys (made from their names).
    let history = std::fs::read_to_string(data.join(crate::client_ids::FILE)).unwrap();
    no_id_or_its_hash(&history, "client-refs.json");
    assert!(!history.contains("phone"), "{history}");
    // The clients' hourly lists the rollups keep are the aggregates' client keys.
    let keys: Vec<String> = {
        let agg = n.src.pipeline.telemetry.aggregates();
        agg.top_names(
            wayline_telemetry::agg::TopKind::Clients,
            wayline_telemetry::agg::HourSel::Current,
            100,
        )
        .into_iter()
        .map(|t| t.key)
        .collect()
    };
    assert!(
        keys.contains(&wayline_telemetry::agg::client_text(device_key("phone-b"))),
        "{keys:?}"
    );
    no_id_or_its_hash(&keys.join(" "), "the rollups' client lists");
}

// REQ: API-010, OBS-034, OBS-003, AGT-012 (ADR-218, condition 9) — every read that takes a
// `client` either works for a device recognized by client ID, given by its name, or refuses with
// the reason: the reads from the query log (a device's day, the query log, the live tail, vqlog,
// a device's flow, the profile's recent queries) say they can't take such a device by its name yet
// (the query log's rows do show its name); explain and drills, which act on an address, say so; the
// analytics reads work.
#[tokio::test]
async fn api_010_client_id_device_reads_work_or_refuse_with_the_reason() {
    let n = node(BASE);
    feed(&n, &[(v4(PROXY), PHONE_A, 3)]);
    let refused = |v: &serde_json::Value| {
        v["code"] == "client_id_device_unsupported"
            && v["detail"].as_str().is_some_and(|d| d.contains("phone-a"))
    };
    for path in [
        "/api/v1/clients/phone-a/timeline",
        "/api/v1/queries?client=phone-a",
        "/api/v1/queries?client=phone-a&clientNot=true",
        "/api/v1/queries/stream?client=phone-a",
        "/api/v1/analytics/vqlog?q=where%20client%20%3D%20phone-a",
        "/api/v1/analytics/vqlog?q=where%20status%20%3D%20blocked%20or%20client%20in%20(10.0.0.9%2C%20Phone-A)",
        "/api/v1/stats/flow?client=phone-a",
        "/api/v1/explain?name=example.com&client=phone-a",
    ] {
        let (s, v) = n.send("GET", path, &n.admin, None).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {v}");
        assert!(refused(&v), "{path}: {v}");
    }
    // A drill's targets: `drill::tests::clu_014_client_id_key_is_never_a_drill_target`.
    let profile = mcp(
        &n,
        "get_client_profile",
        serde_json::json!({"client": "phone-a"}),
    )
    .await;
    assert!(
        profile.contains("client_id_device_unsupported"),
        "the profile's recent queries: {profile}"
    );
    for path in [
        "/api/v1/stats/top?kind=domains&client=phone-a",
        "/api/v1/stats/heatmap?kind=client&key=phone-a&from=-2h",
        "/api/v1/clients/phone-a/rhythm",
        "/api/v1/clients/phone-a/identity",
        "/api/v1/analytics/new-domains?client=phone-a",
    ] {
        let (s, v) = n.send("GET", path, &n.admin, None).await;
        assert_eq!(s, StatusCode::OK, "{path}: {v}");
        no_key_or_id(&v.to_string());
    }
    let (_, v) = n
        .send("GET", "/api/v1/clients/phone-a/identity", &n.admin, None)
        .await;
    assert_eq!(
        (v["available"].as_bool(), v["reason"].as_str()),
        (Some(false), Some("client_id"))
    );
    assert_eq!(v["client"], "phone-a");
    let (_, v) = n
        .send(
            "GET",
            "/api/v1/stats/top?kind=domains&client=phone-a",
            &n.admin,
            None,
        )
        .await;
    assert_eq!(v["items"][0]["key"], "example.com", "{v}");
    assert_eq!(v["items"][0]["count"], 3, "{v}");
}

// REQ: API-015 (T48.1, ADR-269) — a reverse-DNS name comes last: a configured device and a router's
// DHCP name win, an address outside `[reverse_dns] networks` is never named or asked for, IPv6
// addresses are named too, and turning it off hides the names at once.
#[tokio::test]
async fn api_015_reverse_dns_names_only_devices_without_another_name() {
    let n = node(&format!(
        "{BASE}[reverse_dns]\nenabled = true\nnetworks = [\"10.0.0.0/24\", \"fd00::/8\"]\n"
    ));
    let names = &n.src.pipeline.reverse_names;
    let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
    for (a, name) in [
        ("10.0.0.20", "tv-ptr.corp.example"),
        ("10.0.0.31", "desk-ptr.corp.example"),
        ("10.0.0.32", "pc32.corp.example"),
        ("fd00::32", "pc32-v6.corp.example"),
        ("10.9.0.1", "outside.corp.example"),
    ] {
        names.store(ip(a), Some((Some(name.into()), 3600)));
    }
    let mut leases = crate::devices::Leases::default();
    leases.insert(
        Ipv4Addr::new(10, 0, 0, 31),
        crate::devices::Lease {
            mac: String::new(),
            ip: Ipv4Addr::new(10, 0, 0, 31),
            hostname: Some("desk".into()),
            expires: 0,
            offline: false,
            unsure: false,
            stale: false,
        },
    );
    n.src
        .pipeline
        .router_leases
        .store(std::sync::Arc::new(leases));
    let shown = |a: &str| {
        let ip = match ip(a) {
            std::net::IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            std::net::IpAddr::V6(v6) => v6,
        };
        super::device_name(&n.src, ip.octets())
    };
    assert_eq!(
        shown("10.0.0.20").as_deref(),
        Some("tv"),
        "a configured device wins"
    );
    assert_eq!(
        shown("10.0.0.31").as_deref(),
        Some("desk"),
        "the router's name wins"
    );
    assert_eq!(shown("10.0.0.32").as_deref(), Some("pc32.corp.example"));
    assert_eq!(shown("fd00::32").as_deref(), Some("pc32-v6.corp.example"));
    assert_eq!(shown("10.9.0.1"), None, "outside the networks");
    let mut off = (**n.src.config.load()).clone();
    off.reverse_dns.enabled = false;
    n.src.config.store(std::sync::Arc::new(off));
    assert_eq!(shown("10.0.0.32"), None, "turned off");
}

// REQ: API-010, OBS-001 (ADR-218, condition 8) — the analytics name a client-ID key by its device
// and the device's own groups, and look nothing up by it; the query log's and the tail's naming of
// a transport address (`device_name`) never names one (a source inside the prefix, counted as the
// one fixed value, stays unnamed); a drill report's group for one is none.
#[tokio::test]
async fn api_010_client_id_key_is_named_by_its_device_and_looked_up_nowhere() {
    let n = node(BASE);
    let api = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    let k = device_key("phone-b");
    let text = wayline_telemetry::agg::client_text(k);
    assert_eq!(
        api.client_labels(wayline_api::model::TopKind::Clients, &text),
        (Some("phone-b".to_owned()), vec!["default".to_owned()])
    );
    let forged = wayline_telemetry::agg::client_text(wayline_telemetry::client_id::FORGED);
    assert_eq!(
        api.client_labels(wayline_api::model::TopKind::Clients, &forged),
        (None, Vec::new())
    );
    assert_eq!(super::device_name(&n.src, k), None);
    assert_eq!(
        super::device_name(&n.src, wayline_telemetry::client_id::FORGED),
        None
    );
    assert_eq!(super::device_name(&n.src, v4(TV)).as_deref(), Some("tv"));
    let ip = |k: [u8; 16]| std::net::IpAddr::V6(std::net::Ipv6Addr::from(k));
    assert_eq!(crate::pipeline::group_of(&n.src.pipeline, ip(k)), None);
    assert_eq!(
        crate::pipeline::group_of(&n.src.pipeline, ip(wayline_telemetry::client_id::FORGED)),
        None
    );
    assert_eq!(
        crate::pipeline::group_of(&n.src.pipeline, std::net::IpAddr::from(TV)).as_deref(),
        Some("default")
    );
}

// REQ: OBS-001, API-010 (ADR-218) — renaming a device recognized by client ID starts its row
// afresh under the new name; the old name's row (a key no device has now) is left out of every
// list rather than shown as a key.
#[tokio::test]
async fn obs_001_a_renamed_device_leaves_no_key_behind() {
    let n = node(BASE);
    // One drainer for both batches: a thread's ring goes to the first drainer that reads it.
    let hub = &n.src.pipeline.telemetry;
    let mut drainer = hub.drainer();
    let first = hub.ts_us(Instant::now());
    for i in 0..3 {
        hub.emit_query(
            &ev(v4(PROXY), PHONE_A, first + i),
            b"\x07example\x03com\x00",
        );
    }
    hub.drain_once(&mut drainer);
    let cfg = config(&BASE.replace("name = \"phone-a\"", "name = \"phone-a2\""));
    n.src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    // Past the switch's guard (a bounded wait on the clock, about a second), the same device
    // under its new name.
    let switched = hub.ts_us(Instant::now());
    for _ in 0..100 {
        if hub.ts_us(Instant::now()) > switched + wayline_telemetry::client_id::GUARD_US + 1_000 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let later = hub.ts_us(Instant::now());
    for i in 0..2 {
        hub.emit_query(
            &ev(v4(PROXY), PHONE_A, later + i),
            b"\x07example\x03com\x00",
        );
    }
    hub.drain_once(&mut drainer);
    for hour in ["current", "rolling"] {
        let (_, v) = n
            .send(
                "GET",
                &format!("/api/v1/stats/top?kind=clients&hour={hour}&limit=10"),
                &n.admin,
                None,
            )
            .await;
        let r = rows(&v);
        assert_eq!(
            r.iter().find(|x| x.0 == "phone-a2").map(|x| x.2),
            Some(2),
            "{hour}: {r:?}"
        );
        assert!(!r.iter().any(|x| x.0 == "phone-a"), "{hour}: {r:?}");
        no_key_or_id(&v.to_string());
    }
}

// REQ: OBS-005, OBS-001 (ADR-218) — the opt-in per-client series (`wayline_client_queries_total`)
// label a device recognized by client ID by its name, never by its key or an ID; once the device
// is renamed, its earlier count is in `client="other"` (a key no device has now is never shown).
#[tokio::test]
async fn obs_005_per_client_metrics_name_a_client_id_device() {
    let n = node(BASE);
    n.src.pipeline.telemetry.aggregates().exported.client_cap = 10;
    feed(
        &n,
        &[
            (v4(PROXY), PHONE_A, 3),
            (v4(TV), TV_REF, 2),
            (v4(PROXY), 0, 1),
        ],
    );
    let sample = |text: &str, client: &str| -> Option<u64> {
        let prefix = format!("wayline_client_queries_total{{client=\"{client}\"}} ");
        text.lines()
            .find_map(|l| l.strip_prefix(prefix.as_str()))
            .and_then(|v| v.trim().parse().ok())
    };
    let text = crate::http::render(&n.src);
    assert_eq!(sample(&text, "phone-a"), Some(3), "{text}");
    assert_eq!(sample(&text, "10.0.0.20"), Some(2), "{text}");
    assert_eq!(sample(&text, "10.0.0.1"), Some(1), "{text}");
    assert_eq!(sample(&text, "other"), Some(0), "{text}");
    no_key_or_id(&text);
    let cfg = config(&BASE.replace("name = \"phone-a\"", "name = \"phone-a2\""));
    n.src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    let text = crate::http::render(&n.src);
    assert_eq!(sample(&text, "phone-a"), None, "{text}");
    assert_eq!(sample(&text, "phone-a2"), None, "{text}");
    assert_eq!(sample(&text, "other"), Some(3), "{text}");
    assert_eq!(sample(&text, "10.0.0.20"), Some(2), "{text}");
    no_key_or_id(&text);
}
