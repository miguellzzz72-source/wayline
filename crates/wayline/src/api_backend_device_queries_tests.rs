// REQ: OBS-003, OBS-025, FLT-006, AGT-004 (ADR-211, ADR-229) — a configured device is found in the
// query log by its name, at every address it is looked up at: all of its address keys (up to 64),
// else (a device named only by its MAC) where the MAC table recognizes it now. The same search is
// what the MCP tool `get_client_profile` shows as a device's recent and slow queries. A token
// restricted to a group finds only its group's devices by name, and only its group's rows.
// Driven through the real routes, sign-in and backend (the harness of `local_access_tests`) over a
// query log written here; no host is contacted, and every address and MAC is made up.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use axum::http::StatusCode;
use wayline_store::qlog::{Builder, Settings};

use super::local_access_tests::{Creds, Node, now};

/// `tablet` is named by this MAC alone.
const TABLET: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];

/// `laptop` has two address keys (one a single-host network), `camera` one, `tablet` a MAC only,
/// `lan` a network only, `phone-a` an ID only.
const BASE: &str = r#"
[[group]]
name = "default"
lists = []

[[group]]
name = "kids"
lists = []

[[client]]
name = "laptop"
match = ["10.0.0.11", "10.0.0.12/32"]
groups = ["kids"]

[[client]]
name = "camera"
match = ["10.0.0.30"]
groups = ["default"]

[[client]]
name = "tablet"
match = ["00:11:22:33:44:55"]
groups = ["kids"]

[[client]]
name = "lan"
match = ["10.9.0.0/24"]
groups = ["default"]

[[client]]
name = "phone-a"
match = ["id:fake-alpha-1"]
groups = ["default"]
"#;

/// A node over `toml`, whose policy has its devices and whose query log is on.
fn node(toml: &str) -> Node {
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let n = Node::with_qlog(cfg.clone(), true);
    n.src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    n
}

fn wire(name: &str) -> Vec<u8> {
    let mut w = Vec::new();
    for l in name.split('.') {
        w.push(u8::try_from(l.len()).unwrap());
        w.extend_from_slice(l.as_bytes());
    }
    w.push(0);
    w
}

/// Logs queries, oldest first, ten minutes ago on: each is (the address it came from, the group it
/// was logged under, how long it took in microseconds). The names are `q0.example.com`, ...
fn log(n: &Node, rows: &[(&str, &str, u32)]) {
    let groups: Vec<String> = n
        .src
        .pipeline
        .current()
        .policy
        .clients
        .groups()
        .iter()
        .map(|g| g.name.to_string())
        .collect();
    let mut w = Builder::spawn(Settings {
        dir: n.dir.path().join("qlog"),
        node: 1,
        privacy: 0,
        flush_interval: Duration::from_secs(3600),
        fsync: false,
        retention_days: 30,
        retention_bytes: u64::MAX,
        rotate_after: None,
    })
    .unwrap();
    let start = (now() - 600) * 1_000_000;
    for (i, (from, group, total_us)) in rows.iter().enumerate() {
        let ip: Ipv4Addr = from.parse().unwrap();
        let event = wayline_telemetry::QueryEvent {
            ts_us: start + u64::try_from(i).unwrap() * 1_000_000,
            client_ip: ip.to_ipv6_mapped().octets(),
            client_ref: 0,
            group: u16::try_from(groups.iter().position(|g| g == group).unwrap()).unwrap(),
            qtype: 1,
            qclass: 1,
            rcode: Some(0),
            status: wayline_telemetry::Status::Forwarded,
            proto: wayline_telemetry::Proto::Udp,
            flags: 0x8180,
            rule: None,
            upstream: 0,
            attempts: 1,
            t_total_us: *total_us,
            t_dnssec_us: 0,
            t_upstream_us: 50,
            resp_size: 64,
            answers: 1,
        };
        w.push(&event, &wire(&format!("q{i}.example.com")));
    }
    drop(w);
}

async fn get(n: &Node, who: &Creds, path: &str) -> (StatusCode, serde_json::Value) {
    n.send("GET", path, who, None).await
}

/// The addresses the rows of a query page came from, sorted, each once.
fn clients(page: &serde_json::Value) -> Vec<String> {
    let mut c: Vec<String> = page["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {page}"))
        .iter()
        .map(|r| r["client"].as_str().unwrap().to_owned())
        .collect();
    c.sort();
    c.dedup();
    c
}

fn rows(page: &serde_json::Value) -> usize {
    page["items"].as_array().map_or(0, Vec::len)
}

/// What the MCP tool `tool` answers to `arguments`, as `who`: the structured content (`Null` when
/// the answer was cut).
async fn tool(
    n: &Node,
    who: &Creds,
    tool: &str,
    arguments: serde_json::Value,
) -> (bool, serde_json::Value) {
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            who,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}}),
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (
        v["result"]["isError"].as_bool().unwrap_or(false),
        v["result"]["structuredContent"].clone(),
    )
}

/// `get_client_profile`'s answer for `client`, as `who`.
async fn profile(n: &Node, who: &Creds, client: &str) -> serde_json::Value {
    tool(
        n,
        who,
        "get_client_profile",
        serde_json::json!({"client": client}),
    )
    .await
    .1
}

/// The queries of a device in `BASE`, logged as they are in most of the tests below: `laptop` from
/// both of its addresses (the second one slow), a stranger, and `camera`.
fn base_traffic(n: &Node) {
    log(
        n,
        &[
            ("10.0.0.11", "kids", 100),
            ("10.0.0.12", "kids", 300_000),
            ("10.0.0.13", "default", 100),
            ("10.0.0.30", "default", 100),
            ("10.0.0.11", "kids", 100),
            ("10.0.0.12", "default", 100),
        ],
    );
}

// REQ: OBS-003, OBS-025 (ADR-229) — the query log is searched by a named device at every address
// key it has, not at its first alone: its name as `client` gives the rows of all of them, in any
// case, and `clientNot` the rows of everyone else. An address as `client` is that address, as
// before, and a name no device has is refused as before.
#[tokio::test]
async fn obs_003_a_named_device_is_searched_at_every_one_of_its_address_keys() {
    let n = node(BASE);
    base_traffic(&n);
    for name in ["laptop", "Laptop"] {
        let (s, v) = get(&n, &n.admin, &format!("/api/v1/queries?client={name}")).await;
        assert_eq!(s, StatusCode::OK, "{name}: {v}");
        assert_eq!(clients(&v), ["10.0.0.11", "10.0.0.12"], "{name}: {v}");
        assert_eq!(rows(&v), 4, "{name}: both addresses' queries: {v}");
        assert!(v.get("clientTruncated").is_none(), "{v}");
    }
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=laptop&clientNot=true").await;
    assert_eq!(clients(&v), ["10.0.0.13", "10.0.0.30"], "{v}");
    // An address is itself, even where a device has it as a key.
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=10.0.0.12").await;
    assert_eq!(
        (clients(&v), rows(&v)),
        (vec!["10.0.0.12".to_owned()], 2),
        "{v}"
    );
    // One address key: that one.
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=camera").await;
    assert_eq!(
        (clients(&v), rows(&v)),
        (vec!["10.0.0.30".to_owned()], 1),
        "{v}"
    );
    // No such device, as before.
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=nosuch").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert!(v["detail"].as_str().unwrap().contains("`nosuch`"), "{v}");
}

// REQ: OBS-003, OBS-025, AGT-005 (ADR-229) — the MCP tool `get_client_profile` shows a device's
// recent queries and its slow ones from every address key it has: the first address was the only
// one searched, so the second one's queries (here the slow one) were missing.
#[tokio::test]
async fn obs_003_get_client_profile_shows_the_queries_of_every_address_key() {
    let n = node(BASE);
    base_traffic(&n);
    let p = profile(&n, &n.admin, "laptop").await;
    assert_eq!(p["device"]["name"], "laptop", "{p}");
    assert_eq!(
        clients(&p["recentQueries"]),
        ["10.0.0.11", "10.0.0.12"],
        "{p}"
    );
    assert_eq!(rows(&p["recentQueries"]), 4, "{p}");
    assert_eq!(
        clients(&p["slowQueries"]),
        ["10.0.0.12"],
        "the slow query came from the second address: {p}"
    );
    // Given by an address, it is that address's queries, as before.
    let p = profile(&n, &n.admin, "10.0.0.12").await;
    assert_eq!(clients(&p["recentQueries"]), ["10.0.0.12"], "{p}");
}

/// A device named by `count` address keys, 10.1.0.1 on.
fn bulk(count: u8) -> String {
    let keys: Vec<String> = (1..=count).map(|i| format!("\"10.1.0.{i}\"")).collect();
    format!(
        "[[group]]\nname = \"default\"\nlists = []\n\n[[client]]\nname = \"bulk\"\nmatch = [{}]\ngroups = [\"default\"]\n",
        keys.join(", ")
    )
}

// REQ: OBS-003 (ADR-229) — a device with more than 64 address keys is searched at its first 64
// (the bound a Kubernetes workload's addresses have), and the page says it was cut: the filter is
// never unbounded. At 64 it is not cut.
#[tokio::test]
async fn obs_003_a_device_with_many_address_keys_is_searched_at_the_first_64() {
    let n = node(&bulk(70));
    log(
        &n,
        &[
            ("10.1.0.1", "default", 100),
            ("10.1.0.64", "default", 100),
            ("10.1.0.65", "default", 100),
            ("10.1.0.70", "default", 100),
            ("10.1.0.99", "default", 100),
        ],
    );
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=bulk").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(clients(&v), ["10.1.0.1", "10.1.0.64"], "{v}");
    assert_eq!(v["clientTruncated"], true, "{v}");
    let exact = node(&bulk(64));
    log(
        &exact,
        &[("10.1.0.1", "default", 100), ("10.1.0.64", "default", 100)],
    );
    let (_, v) = get(&exact, &exact.admin, "/api/v1/queries?client=bulk").await;
    assert_eq!(clients(&v), ["10.1.0.1", "10.1.0.64"], "{v}");
    assert!(v.get("clientTruncated").is_none(), "{v}");
}

// REQ: FLT-006, OBS-003 (ADR-211, ADR-229) — a device named only by its MAC is searched at the
// addresses its MAC is recognized at now (a dual-stack device has an IPv4 and an IPv6 one): by its
// name, and in its profile, which had no address for it. Recognized nowhere (no entry, or a MAC
// the node doesn't vouch for), it is a 404 that says so and shows no address; at query-log privacy
// level 2, which hides clients, it is never looked up by its MAC.
#[tokio::test]
async fn flt_006_a_device_named_only_by_its_mac_is_searched_where_its_mac_is_seen() {
    let n = node(BASE);
    log(
        &n,
        &[
            ("10.0.0.77", "kids", 100),
            ("10.0.0.78", "kids", 100),
            ("10.0.0.79", "kids", 100),
        ],
    );
    let v6: IpAddr = "fd00::77".parse().unwrap();
    // Not recognized yet: nothing to search at.
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=tablet").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(
        !v.to_string().contains("10.0.0.7"),
        "no address is given away: {v}"
    );
    let p = profile(&n, &n.admin, "tablet").await;
    assert!(p["recentQueries"].get("error").is_some(), "{p}");
    // Recognized at two IPv4 addresses (a kernel MAC behind an extender) and an IPv6 one.
    n.src.pipeline.neighbors.replace([
        (Ipv4Addr::new(10, 0, 0, 77).into(), TABLET),
        (Ipv4Addr::new(10, 0, 0, 78).into(), TABLET),
        (v6, TABLET),
    ]);
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=tablet").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(clients(&v), ["10.0.0.77", "10.0.0.78"], "{v}");
    let p = profile(&n, &n.admin, "tablet").await;
    assert_eq!(
        clients(&p["recentQueries"]),
        ["10.0.0.77", "10.0.0.78"],
        "{p}"
    );
    assert!(
        !p["recentQueries"].to_string().contains("00:11:22:33:44:55"),
        "no MAC in the queries: {p}"
    );
    // The device moves: where it is now.
    n.src
        .pipeline
        .neighbors
        .replace([(Ipv4Addr::new(10, 0, 0, 79).into(), TABLET)]);
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=tablet").await;
    assert_eq!(clients(&v), ["10.0.0.79"], "{v}");

    // Privacy level 2: never looked up by its MAC, and told for that reason.
    let hidden = node(&format!("[telemetry.qlog]\nprivacy_level = 2\n{BASE}"));
    log(&hidden, &[("10.0.0.77", "kids", 100)]);
    hidden
        .src
        .pipeline
        .neighbors
        .replace([(Ipv4Addr::new(10, 0, 0, 77).into(), TABLET)]);
    let (s, v) = get(&hidden, &hidden.admin, "/api/v1/queries?client=tablet").await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(v["code"], "privacy_level", "{v}");
    assert!(!v.to_string().contains("10.0.0.77"), "{v}");
}

/// Sources over `toml` with its policy in force, no sign-in and no query log: for the reads the
/// tests call on the backend itself.
fn bare(toml: &str) -> (tempfile::TempDir, std::sync::Arc<crate::http::Sources>) {
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let dir = tempfile::tempdir().unwrap();
    let mut s = crate::http::tests::sources_in(dir.path());
    s.file_config = arc_swap::ArcSwap::from_pointee(cfg.clone());
    s.config = arc_swap::ArcSwap::from_pointee(cfg.clone());
    let src = std::sync::Arc::new(s);
    src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    (dir, src)
}

/// `count` devices named only by a MAC (`d00` ... at `00:aa:bb:cc:00:00` ...), and `guest`, named
/// by an address.
fn mac_only(count: u8) -> String {
    let mut toml = String::from("[[group]]\nname = \"default\"\nlists = []\n");
    for i in 0..count {
        let _ = write!(
            toml,
            "\n[[client]]\nname = \"d{i:02}\"\nmatch = [\"00:aa:bb:cc:00:{i:02x}\"]\ngroups = [\"default\"]\n"
        );
    }
    toml + "\n[[client]]\nname = \"guest\"\nmatch = [\"10.0.0.9\"]\ngroups = [\"default\"]\n"
}

/// The kernel's entries for `mac_only(count)`'s devices: each at an IPv4 and an IPv6 address of its
/// own.
fn seen_at_two_addresses(src: &crate::http::Sources, count: u8) {
    let mut entries: Vec<(IpAddr, [u8; 6])> = Vec::new();
    for i in 0..count {
        let mac = [0x00, 0xaa, 0xbb, 0xcc, 0x00, i];
        entries.push((Ipv4Addr::new(10, 2, 0, i + 1).into(), mac));
        entries.push((
            std::net::Ipv6Addr::new(0xfd00, 2, 0, 0, 0, 0, 0, u16::from(i) + 1).into(),
            mac,
        ));
    }
    src.pipeline.neighbors.replace(entries);
}

fn passes() -> usize {
    super::MAC_TABLE_PASSES.with(std::cell::Cell::get)
}

fn reset_passes() {
    super::MAC_TABLE_PASSES.with(|n| n.set(0));
}

// REQ: FLT-006, OBS-025 (ADR-211, ADR-229) — ONE pass over the MAC table serves every device of a
// read: the devices list of 40 devices named only by their MAC makes one pass, not one for each of
// them (and each of their MACs); with none named by a MAC alone it makes none; and each device's
// row and lookup are what a read of that device alone gives. A device seen asking at one of its
// addresses has its identity there and is not left for the cluster's page to look up again.
#[test]
fn flt_006_a_devices_read_makes_one_pass_over_the_mac_table() {
    let (_dir, src) = bare(&mac_only(40));
    seen_at_two_addresses(&src, 40);
    let by_client = [(
        "10.2.0.6".to_owned(),
        wayline_api::model::DeviceIdentity {
            client: "10.2.0.6".into(),
            available: true,
            product: Some("Roku player".into()),
            ..wayline_api::model::DeviceIdentity::default()
        },
    )]
    .into_iter()
    .collect();
    src.identify.set_snapshot(crate::identify::Snapshot {
        reason: None,
        by_client,
        at: None,
    });
    let b = super::ApiBackend {
        src: std::sync::Arc::clone(&src),
    };
    reset_passes();
    let (rows, looked_up) = wayline_api::Backend::clients_and_lookups(&b);
    assert_eq!(passes(), 1, "one pass for the 40 devices named by a MAC");
    let looked_up = looked_up.expect("this backend says where it looked each device up");
    assert_eq!(rows.len(), 41);
    let cfg = src.config.load();
    for c in cfg.client.iter().filter(|c| c.name.as_str() != "guest") {
        let row = rows.iter().find(|r| r.name == c.name.as_str()).unwrap();
        let alone = super::device_lookup_addresses(&src, c);
        assert!(!alone.is_empty(), "{} is recognized", c.name);
        if c.name.as_str() == "d05" {
            // Seen asking at its address: its identity there, and nothing left to look up.
            assert_eq!(row.identity.as_ref().unwrap().client, "10.2.0.6");
            assert!(!looked_up.contains_key("d05"), "{looked_up:?}");
        } else {
            assert!(row.identity.is_none(), "{}", c.name);
            assert_eq!(looked_up[c.name.as_str()], alone, "{}", c.name);
        }
    }
    assert_eq!(
        looked_up.len(),
        39,
        "the one seen and `guest` are not in it"
    );

    // None named by a MAC alone: the table is not read at all.
    let (_dir, src) = bare(&bulk(3));
    let b = super::ApiBackend { src };
    reset_passes();
    let rows = wayline_api::Backend::clients(&b);
    assert_eq!((passes(), rows.len()), (0, 1));
}

// REQ: FLT-006, CLU-002 (ADR-211, ADR-229) — the cluster's Clients page, over 40 devices named only
// by their MAC that this node has not seen asking, makes ONE pass over the MAC table: the devices
// are looked up once, by the read of the devices, and the page does not look each of them up again
// by name.
#[test]
fn clu_002_the_cluster_clients_page_looks_each_mac_only_device_up_once() {
    let (dir, src) = bare(&mac_only(40));
    seen_at_two_addresses(&src, 40);
    let id = wayline_cluster::node::Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "k8s",
    )
    .unwrap();
    let local = std::sync::Arc::new(super::ApiBackend {
        src: std::sync::Arc::clone(&src),
    });
    let fed =
        crate::federated::Federated::new(local, wayline_cluster::net::Cluster::new(id, "0.1.0"));
    reset_passes();
    let rows = wayline_api::Backend::clients(&fed);
    assert_eq!(rows.len(), 41);
    assert_eq!(passes(), 1, "the devices are looked up once");
}

/// The production sources of this crate (not the files of tests), as (label, text without its
/// comment lines and whitespace).
fn production_sources() -> Vec<(String, String)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs") {
                out.push(p);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut paths = Vec::new();
    walk(&root, &mut paths);
    paths
        .into_iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !name.ends_with("tests.rs") && !p.components().any(|c| c.as_os_str() == "tests")
        })
        .filter_map(|p| {
            let text = std::fs::read_to_string(&p).ok()?;
            let code: String = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .flat_map(|l| l.split_whitespace())
                .collect();
            Some((p.strip_prefix(&root).ok()?.display().to_string(), code))
        })
        .collect()
}

// REQ: FLT-006, OBS-025 (ADR-229) — the one-pass tests count the passes `DeviceLookup` makes, so the
// code that reads the MAC table is pinned by its text: no production code of this crate asks the
// table for the addresses of ONE MAC (`MacTable::addresses_of`, a pass of its own; the workloads'
// `addresses_of` is another call) and the batch call is made in one place, `DeviceLookup::new`.
#[test]
fn flt_006_the_mac_table_is_read_in_one_place_and_in_one_pass() {
    let sources = production_sources();
    assert!(
        sources.iter().any(|(f, _)| f == "api_backend.rs"),
        "the scan reads nothing: {:?}",
        sources.iter().map(|(f, _)| f).collect::<Vec<_>>()
    );
    for (file, code) in &sources {
        for (at, _) in code.match_indices(".addresses_of(") {
            assert!(
                code[..at].ends_with("workloads.load()"),
                "{file}: `.addresses_of(` outside the workloads': {}",
                &code[at.saturating_sub(60)..at + 20]
            );
        }
    }
    let batch: usize = sources
        .iter()
        .map(|(_, code)| code.matches(".addresses_of_macs(").count())
        .sum();
    assert_eq!(batch, 1, "the batch call is made in one place");
}

/// What an agent restricted to `kids` may use to read a device and its queries.
fn kids_agent(n: &Node) -> Creds {
    n.agent("querylog:read config:read analytics:read", Some("kids"))
}

/// An answer to compare with another's: its status, its headers (but the ones that differ from one
/// request to the next) and its body, with `name`, which an answer repeats, made one word.
fn refusal(
    r: (StatusCode, axum::http::HeaderMap, serde_json::Value),
    name: &str,
) -> (StatusCode, Vec<(String, String)>, String) {
    let (status, headers, body) = r;
    let mut headers: Vec<(String, String)> = headers
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "date" | "x-request-id" | "content-length"))
        .map(|(k, v)| {
            (
                k.as_str().to_owned(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    (status, headers, body.to_string().replace(name, "NAME"))
}

// REQ: AGT-004, OBS-003 (ADR-229) — a token restricted to a group finds, by name, only its group's
// devices, and reads only its group's rows of them: the device of another group is refused as a
// name nobody has (the same answer, so the name is not given away), and an address of it, or the
// device's profile, shows none of its queries. `group` asked for by anyone else narrows the same
// way: a device outside it is not found by name.
#[tokio::test]
async fn agt_004_a_restricted_token_finds_only_its_groups_devices_by_name() {
    let n = node(BASE);
    base_traffic(&n);
    let kids = kids_agent(&n);

    // `laptop` is in `kids`: its rows of that group, from both addresses (a row logged under
    // `default` is not the token's).
    let (s, v) = get(&n, &kids, "/api/v1/queries?client=laptop").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(clients(&v), ["10.0.0.11", "10.0.0.12"], "{v}");
    assert_eq!(rows(&v), 3, "only the rows of the token's group: {v}");
    let p = profile(&n, &kids, "laptop").await;
    assert_eq!(
        clients(&p["recentQueries"]),
        ["10.0.0.11", "10.0.0.12"],
        "{p}"
    );
    assert_eq!(rows(&p["recentQueries"]), 3, "{p}");

    // `camera` is in `default`: not found by name, exactly as a name nobody has: the same status,
    // headers and body, but for the name the caller wrote, which the refusal repeats.
    let unknown = refusal(
        n.send_full("GET", "/api/v1/queries?client=nosuch", &kids, None)
            .await,
        "nosuch",
    );
    let camera = refusal(
        n.send_full("GET", "/api/v1/queries?client=camera", &kids, None)
            .await,
        "camera",
    );
    assert_eq!(camera.0, StatusCode::BAD_REQUEST, "{camera:?}");
    assert_eq!(camera, unknown);
    // Its address gives none of its queries (they are another group's), and its profile no row.
    let (_, v) = get(&n, &kids, "/api/v1/queries?client=10.0.0.30").await;
    assert_eq!(rows(&v), 0, "{v}");
    let p = profile(&n, &kids, "camera").await;
    assert!(p["device"].is_null(), "{p}");
    assert!(!p.to_string().contains("10.0.0.30"), "{p}");

    // Anyone's `group` narrows the name the same way; without it the device is found.
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=camera&group=kids").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=camera&group=default").await;
    assert_eq!(clients(&v), ["10.0.0.30"], "{v}");
    let (_, v) = get(&n, &n.admin, "/api/v1/queries?client=camera").await;
    assert_eq!(clients(&v), ["10.0.0.30"], "{v}");
}

/// Two groups, `kids` taking the devices of a network, and a device with no group of its own that
/// lives in it: `netkid` is in `kids` only by where it is.
const NETWORKS: &str = r#"
[[group]]
name = "default"
lists = []

[[group]]
name = "kids"
lists = []
networks = ["10.5.0.0/24"]

[[client]]
name = "netkid"
match = ["10.5.0.7"]

[[client]]
name = "other"
match = ["10.6.0.7"]
groups = ["default"]
"#;

// REQ: AGT-004, OBS-003 (ADR-229) — a device that is in a group only by the network its address is in
// (it has no group of its own) is found by name by a token restricted to that group, as the device
// list shows it to that token, and by the `group` filter of anyone; a device of the other group is
// not. The name is found exactly where `GET /api/v1/clients` lists it.
#[tokio::test]
async fn agt_004_a_device_in_a_group_by_its_network_is_found_by_that_groups_token() {
    let n = node(NETWORKS);
    log(
        &n,
        &[
            ("10.5.0.7", "kids", 100),
            ("10.6.0.7", "default", 100),
            ("10.5.0.7", "kids", 100),
        ],
    );
    let kids = kids_agent(&n);
    let (s, v) = get(&n, &kids, "/api/v1/clients").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let listed: Vec<&str> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(listed, ["netkid"], "{v}");
    let (s, v) = get(&n, &kids, "/api/v1/queries?client=netkid").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (clients(&v), rows(&v)),
        (vec!["10.5.0.7".to_owned()], 2),
        "{v}"
    );
    let (s, v) = get(&n, &kids, "/api/v1/queries?client=other").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    // Anyone's `group`: the name is found in the group it is in, and not in another.
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=netkid&group=kids").await;
    assert_eq!((s, rows(&v)), (StatusCode::OK, 2), "{v}");
    let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=netkid&group=default").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

// REQ: AGT-004, AGT-005, OBS-003 (ADR-229) — the MCP tool `search_queries` follows the route it
// calls: a token restricted to a group searches its group's device by name (the group's rows, from
// every address) and is refused a device of another group as a name nobody has.
#[tokio::test]
async fn agt_004_search_queries_by_name_for_a_restricted_token() {
    let n = node(BASE);
    base_traffic(&n);
    let kids = kids_agent(&n);
    let (error, out) = tool(
        &n,
        &kids,
        "search_queries",
        serde_json::json!({"client": "laptop"}),
    )
    .await;
    assert!(!error, "{out}");
    assert_eq!(
        clients(&out["queries"]),
        ["10.0.0.11", "10.0.0.12"],
        "{out}"
    );
    assert_eq!(rows(&out["queries"]), 3, "the group's rows only: {out}");
    let (camera_error, camera) = tool(
        &n,
        &kids,
        "search_queries",
        serde_json::json!({"client": "camera"}),
    )
    .await;
    let (unknown_error, unknown) = tool(
        &n,
        &kids,
        "search_queries",
        serde_json::json!({"client": "nosuch"}),
    )
    .await;
    assert!(camera_error && unknown_error, "{camera} / {unknown}");
    assert_eq!(
        camera.to_string().replace("camera", "NAME"),
        unknown.to_string().replace("nosuch", "NAME"),
        "the same answer for a device of another group and for a name nobody has"
    );
    assert!(!camera.to_string().contains("10.0.0.30"), "{camera}");
}

// REQ: OBS-003, API-010 (ADR-229) — at query-log privacy level 2 and above, which hide clients, the
// name of any device is refused with 422 `privacy_level`, whatever the device is named by: an
// address (a page with no rows would read as "no queries"), a MAC alone, a network alone, or an ID.
// At levels 0 and 1 the names are searched as before (the ID's refusal is the one it had); an
// address is searched at every level; and a restricted token is told no more for a device outside
// its group than for a name nobody has.
#[tokio::test]
async fn obs_003_privacy_level_two_refuses_every_device_name() {
    for level in 0..=3u8 {
        let n = node(&format!(
            "[telemetry.qlog]\nprivacy_level = {level}\n{BASE}"
        ));
        base_traffic(&n);
        n.src
            .pipeline
            .neighbors
            .replace([(Ipv4Addr::new(10, 0, 0, 77).into(), TABLET)]);
        for (name, below_two) in [
            ("laptop", StatusCode::OK),
            ("camera", StatusCode::OK),
            ("tablet", StatusCode::OK),
            ("lan", StatusCode::NOT_FOUND),
            ("phone-a", StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let (s, v) = get(&n, &n.admin, &format!("/api/v1/queries?client={name}")).await;
            if level >= 2 {
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "level {level}, {name}: {v}"
                );
                assert_eq!(v["code"], "privacy_level", "level {level}, {name}: {v}");
            } else {
                assert_eq!(s, below_two, "level {level}, {name}: {v}");
                assert_ne!(v["code"], "privacy_level", "level {level}, {name}: {v}");
            }
        }
        let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=10.0.0.11").await;
        assert_eq!(s, StatusCode::OK, "level {level}, an address: {v}");
        // A restricted token: a device of its group as above; one of another group, a name nobody has.
        let kids = kids_agent(&n);
        let (s, v) = get(&n, &kids, "/api/v1/queries?client=laptop").await;
        assert_eq!(
            s == StatusCode::UNPROCESSABLE_ENTITY,
            level >= 2,
            "level {level}: {v}"
        );
        let unknown = refusal(
            n.send_full("GET", "/api/v1/queries?client=nosuch", &kids, None)
                .await,
            "nosuch",
        );
        let camera = refusal(
            n.send_full("GET", "/api/v1/queries?client=camera", &kids, None)
                .await,
            "camera",
        );
        assert_eq!(camera, unknown, "level {level}");
    }
}

// REQ: OBS-003, AGT-004 (ADR-229) — the 404 for a device with no address to search at says the same
// for every way the device is named: a token that may read the query log but not the devices learns
// nothing from it about how a device is named.
#[tokio::test]
async fn obs_003_the_404_says_nothing_about_how_the_device_is_named() {
    let n = node(BASE);
    let (s_mac, by_mac) = get(&n, &n.admin, "/api/v1/queries?client=tablet").await;
    let (s_net, by_network) = get(&n, &n.admin, "/api/v1/queries?client=lan").await;
    assert_eq!(
        (s_mac, s_net),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
        "{by_mac} / {by_network}"
    );
    assert_eq!(by_mac["hint"], by_network["hint"]);
    assert_eq!(
        by_mac["detail"].as_str().unwrap().replace("tablet", "lan"),
        by_network["detail"].as_str().unwrap()
    );
    for v in [&by_mac, &by_network] {
        assert!(!v.to_string().to_lowercase().contains("mac"), "{v}");
    }
}

// REQ: OBS-003, AGT-005 (ADR-229) — the profile of a device that is named like an address is searched
// at the first of its address keys (as it always was), not at the address its name reads as.
#[tokio::test]
async fn obs_003_a_device_named_like_an_address_is_profiled_at_its_keys() {
    let n = node(
        r#"
[[group]]
name = "default"
lists = []

[[client]]
name = "10.0.0.50"
match = ["10.0.0.51/32", "10.0.0.52"]
groups = ["default"]
"#,
    );
    log(
        &n,
        &[
            ("10.0.0.50", "default", 100),
            ("10.0.0.51", "default", 100),
            ("10.0.0.52", "default", 100),
        ],
    );
    let p = profile(&n, &n.admin, "10.0.0.51/32").await;
    assert_eq!(p["device"]["name"], "10.0.0.50", "{p}");
    assert_eq!(clients(&p["recentQueries"]), ["10.0.0.51"], "{p}");
}

/// One device of every kind a name can be, in two groups: `laptop` (two address keys) and `camera`
/// (one) by address; `tablet` by a MAC alone; `segment` by a network alone; `wide-id` by a network and
/// an ID (an ID with a wider network has no key of its own: it is named by address); `phone-a` and
/// `kid-phone` by an ID alone; `tv` and `tv-out` by an address and an ID. The ones in `kids`: `laptop`,
/// `tablet`, `kid-phone`, `tv`. The others are in `default`.
const TABLE: &str = r#"
[[group]]
name = "default"
lists = []

[[group]]
name = "kids"
lists = []

[[client]]
name = "laptop"
match = ["10.0.0.11", "10.0.0.12/32"]
groups = ["kids"]

[[client]]
name = "camera"
match = ["10.0.0.30"]
groups = ["default"]

[[client]]
name = "tablet"
match = ["00:11:22:33:44:55"]
groups = ["kids"]

[[client]]
name = "segment"
match = ["10.9.0.0/24"]
groups = ["default"]

[[client]]
name = "wide-id"
match = ["10.8.0.0/24", "id:fake-wide-1"]
groups = ["default"]

[[client]]
name = "phone-a"
match = ["id:fake-alpha-1"]
groups = ["default"]

[[client]]
name = "kid-phone"
match = ["id:fake-kid-1"]
groups = ["kids"]

[[client]]
name = "tv"
match = ["10.0.0.40", "id:fake-tv-1"]
groups = ["kids"]

[[client]]
name = "tv-out"
match = ["10.0.0.41", "id:fake-tvout-1"]
groups = ["default"]
"#;

/// Every name of [`TABLE`], and the ones a token restricted to `kids` is shown.
const TABLE_NAMES: [&str; 9] = [
    "laptop",
    "camera",
    "tablet",
    "segment",
    "wide-id",
    "phone-a",
    "kid-phone",
    "tv",
    "tv-out",
];
const TABLE_KIDS: [&str; 4] = ["laptop", "tablet", "kid-phone", "tv"];

/// A node over [`TABLE`] at query-log privacy `level`, with a query from each address a name can be
/// searched at.
fn table_node(level: u8) -> Node {
    let n = node(&format!(
        "[telemetry.qlog]\nprivacy_level = {level}\n{TABLE}"
    ));
    log(
        &n,
        &[
            ("10.0.0.11", "kids", 100),
            ("10.0.0.12", "kids", 100),
            ("10.0.0.30", "default", 100),
            ("10.0.0.40", "kids", 100),
            ("10.0.0.41", "default", 100),
            ("10.0.0.77", "kids", 100),
        ],
    );
    n
}

// REQ: OBS-003, API-010, FLT-006, AGT-004 (ADR-229, ADR-231) — what `GET /api/v1/queries?client=<name>`
// answers for a caller who may see the device, at privacy levels 0 and 1, by how the device is named:
// by addresses, the rows of all of them; by an ID (alone, or with one address, or more), the refusal
// that the query log can't be read by such a name yet, and the address is not searched; by a MAC, the
// rows where the MAC is recognized now, else a 404; by a network alone, or by a network and an ID (an
// ID with a wider network has no key), the same 404. The search is the same for an unrestricted token
// and for one restricted to the device's group.
#[tokio::test]
async fn obs_003_a_device_name_answers_by_how_the_device_is_keyed() {
    for level in 0..=1u8 {
        let n = table_node(level);
        let kids = kids_agent(&n);
        let unsupported = |v: &serde_json::Value| v["code"] == "client_id_device_unsupported";
        for (who, creds) in [("admin", &n.admin), ("kids", &kids)] {
            let at = format!("level {level}, {who}");
            // (a) Address keys only: all of them, in the rows of the device.
            let (s, v) = get(&n, creds, "/api/v1/queries?client=laptop").await;
            assert_eq!(s, StatusCode::OK, "{at}: {v}");
            assert_eq!(clients(&v), ["10.0.0.11", "10.0.0.12"], "{at}: {v}");
            assert!(v.get("clientTruncated").is_none(), "{at}: {v}");
            // (b) A keyed device, alone by its ID: the refusal, whatever else the log holds.
            for name in ["kid-phone", "tv"] {
                let (s, v) = get(&n, creds, &format!("/api/v1/queries?client={name}")).await;
                assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{at}, {name}: {v}");
                assert!(unsupported(&v), "{at}, {name}: {v}");
            }
            // (d) By a MAC nothing recognizes: a 404 that shows no address.
            let (s, v) = get(&n, creds, "/api/v1/queries?client=tablet").await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{at}: {v}");
            assert_eq!(
                v["hint"], "Search by one of the device's IP addresses.",
                "{at}: {v}"
            );
        }
        // What only the unrestricted token may see: the other group's devices.
        let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=camera").await;
        assert_eq!(s, StatusCode::OK, "level {level}: {v}");
        assert_eq!(clients(&v), ["10.0.0.30"], "level {level}: {v}");
        for name in ["phone-a", "tv-out"] {
            let (s, v) = get(&n, &n.admin, &format!("/api/v1/queries?client={name}")).await;
            assert_eq!(
                s,
                StatusCode::UNPROCESSABLE_ENTITY,
                "level {level}, {name}: {v}"
            );
            assert!(unsupported(&v), "level {level}, {name}: {v}");
        }
        // (c) The address of a device that has an ID too is not what its name searches at: the
        // refusal comes first, and the address, given as an address, is searched as ever.
        let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=10.0.0.40").await;
        assert_eq!(
            (s, clients(&v)),
            (StatusCode::OK, vec!["10.0.0.40".to_owned()]),
            "{v}"
        );
        // (e) By a network alone, or by a network and an ID: the same 404, whatever the device is
        // named by.
        let (s_net, by_network) = get(&n, &n.admin, "/api/v1/queries?client=segment").await;
        let (s_wide, by_wide) = get(&n, &n.admin, "/api/v1/queries?client=wide-id").await;
        assert_eq!(
            (s_net, s_wide),
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
            "level {level}: {by_network} / {by_wide}"
        );
        assert_eq!(by_network["hint"], by_wide["hint"], "level {level}");
        assert_eq!(
            by_network["detail"]
                .as_str()
                .unwrap()
                .replace("segment", "NAME"),
            by_wide["detail"]
                .as_str()
                .unwrap()
                .replace("wide-id", "NAME"),
            "level {level}"
        );
        // (d) By a MAC that is recognized now: the rows at its address.
        n.src
            .pipeline
            .neighbors
            .replace([(Ipv4Addr::new(10, 0, 0, 77).into(), TABLET)]);
        for creds in [&n.admin, &kids] {
            let (s, v) = get(&n, creds, "/api/v1/queries?client=tablet").await;
            assert_eq!(s, StatusCode::OK, "level {level}: {v}");
            assert_eq!(clients(&v), ["10.0.0.77"], "level {level}: {v}");
        }
    }
}

// REQ: OBS-003, API-010, AGT-004 (ADR-229, ADR-231) — at query-log privacy level 2 and above, which
// hide clients, the name of every device is a 422 `privacy_level`, whatever the device is named by
// (an address, a MAC, a network, an ID, an address and an ID, a network and an ID), for every caller
// who may see the device: an unrestricted token for all of them, one restricted to `kids` for the
// devices it is shown. An address is searched at every level.
#[tokio::test]
async fn obs_003_from_level_two_every_device_name_is_a_privacy_level_422() {
    for level in [2u8, 3] {
        let n = table_node(level);
        let kids = kids_agent(&n);
        for (who, creds, names) in [
            ("admin", &n.admin, TABLE_NAMES.as_slice()),
            ("kids", &kids, TABLE_KIDS.as_slice()),
        ] {
            for name in names {
                let (s, v) = get(&n, creds, &format!("/api/v1/queries?client={name}")).await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "level {level}, {who}, {name}: {v}"
                );
                assert_eq!(
                    v["code"], "privacy_level",
                    "level {level}, {who}, {name}: {v}"
                );
            }
        }
        let (s, v) = get(&n, &n.admin, "/api/v1/queries?client=10.0.0.11").await;
        assert_eq!(s, StatusCode::OK, "level {level}, an address: {v}");
    }
}

// REQ: AGT-004, OBS-003, API-010 (ADR-229, ADR-231) — a token restricted to `kids` is told no more of
// a device it is not shown than of a string that is no device, whatever the device is named by
// (address keys, a network, a network and an ID, an ID alone, an address and an ID), at every
// privacy level: the same status, headers and text but the value it wrote, on the query log and the
// top lists, and through the MCP tool.
#[tokio::test]
async fn agt_004_a_device_the_token_is_not_shown_answers_like_an_unknown_string_whatever_its_keys()
{
    for level in [0u8, 2] {
        let n = table_node(level);
        let kids = kids_agent(&n);
        for route in [
            "/api/v1/queries?client=",
            "/api/v1/stats/top?kind=domains&client=",
        ] {
            let unknown = refusal(
                n.send_full("GET", &format!("{route}nosuch"), &kids, None)
                    .await,
                "nosuch",
            );
            assert_eq!(unknown.0, StatusCode::BAD_REQUEST, "level {level}, {route}");
            for name in ["camera", "segment", "wide-id", "phone-a", "tv-out"] {
                let outside = refusal(
                    n.send_full("GET", &format!("{route}{name}"), &kids, None)
                        .await,
                    name,
                );
                assert_eq!(outside, unknown, "level {level}, {route}{name}");
            }
        }
        let (unknown_error, unknown) = tool(
            &n,
            &kids,
            "search_queries",
            serde_json::json!({"client": "nosuch"}),
        )
        .await;
        assert!(unknown_error, "{unknown}");
        for name in ["camera", "segment", "wide-id", "phone-a", "tv-out"] {
            let (error, outside) = tool(
                &n,
                &kids,
                "search_queries",
                serde_json::json!({"client": name}),
            )
            .await;
            assert!(error, "level {level}, {name}: {outside}");
            assert_eq!(
                outside.to_string().replace(name, "NAME"),
                unknown.to_string().replace("nosuch", "NAME"),
                "level {level}, {name}"
            );
        }
    }
}
