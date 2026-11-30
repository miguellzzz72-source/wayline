// REQ: FLT-006, API-010, AGT-004 (ADR-183) — `GET /api/v1/clients/{address}/identity` says how the
// address is recognized on the node that answers (`recognition`) and the MAC a device there could
// be named by, with where it comes from: the kernel's neighbor table, this node's router, or
// another full member's. The router's MACs are offered before any device matches by MAC (the
// moment the MAC is wanted), from the same function that builds the MAC table. A MAC at two or
// more addresses is given as shared, and a binding the node withholds is given as none, with the
// reason (ADR-210). A device named only by its MAC is looked up by name where the MAC table
// recognizes it now (ADR-211). Driven through the real routes, sign-in and backend (the harness of
// `local_access_tests`); no host is contacted, and every address and MAC here is made up.

use std::collections::HashMap;
use std::net::Ipv4Addr;

use axum::http::StatusCode;

use super::local_access_tests::{Creds, Node};
use crate::devices::{Lease, PeerMacs};

/// `tablet` is named by this MAC, `guest` by an address. The MAC is universally administered.
const TABLET: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x55];
const BASE: &str = r#"
[[group]]
name = "default"
lists = []

[[group]]
name = "kids"
lists = []

[[client]]
name = "tablet"
match = ["00:11:22:33:44:55"]
groups = ["kids"]

[[client]]
name = "guest"
match = ["10.0.0.9"]
groups = ["default"]
"#;
/// Only an address names a device: no device is named by its MAC.
const NO_MACS: &str = r#"
[[group]]
name = "default"
lists = []

[[client]]
name = "guest"
match = ["10.0.0.9"]
groups = ["default"]
"#;

/// A node over `toml`, whose policy has its devices.
fn node(toml: &str) -> Node {
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let n = Node::new(cfg.clone());
    n.src.pipeline.reload(
        std::sync::Arc::new(wayline_upstream::Router::default()),
        crate::pipeline::Policy {
            allowed: crate::pipeline::Policy::open().allowed,
            ..crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default())
        },
    );
    n
}

fn ip(last: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, last)
}

fn lease(last: u8, mac: &str) -> Lease {
    Lease {
        mac: mac.into(),
        ip: ip(last),
        hostname: None,
        expires: 0,
        offline: false,
        unsure: false,
        stale: false,
    }
}

/// What this node's routers say, and what the other full members' routers say.
fn routers(n: &Node, own: &[Lease], peers: &[(u8, [u8; 6])], peer_tombstones: &[u8]) {
    let leases: HashMap<Ipv4Addr, Lease> = own.iter().map(|l| (l.ip, l.clone())).collect();
    n.src
        .pipeline
        .router_leases
        .store(std::sync::Arc::new(leases));
    n.src
        .pipeline
        .peer_router_macs
        .store(std::sync::Arc::new(PeerMacs {
            macs: peers.iter().map(|(l, m)| (ip(*l), *m)).collect(),
            tombstones: peer_tombstones.iter().map(|l| ip(*l)).collect(),
            ..PeerMacs::default()
        }));
}

async fn identity(n: &Node, who: &Creds, address: &str) -> serde_json::Value {
    let (s, v) = n
        .send(
            "GET",
            &format!("/api/v1/clients/{address}/identity"),
            who,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{address}: {v}");
    v
}

// REQ: API-010 (ADR-183) — an address's identity says how it is recognized now: the device and
// how (`identifiedBy`), the MAC a device there could be named by and where it comes from, and
// whether that MAC is locally administered. A named device's identity (by name) has no recognition:
// it isn't an address.
#[tokio::test]
async fn api_010_identity_says_how_an_address_is_recognized() {
    let n = node(BASE);
    n.src.pipeline.neighbors.replace([
        (ip(77).into(), TABLET),
        (ip(78).into(), [0x02, 0, 0, 0, 0, 0x01]),
    ]);
    let r = &identity(&n, &n.admin, "10.0.0.77").await["recognition"];
    assert_eq!(r["device"], "tablet", "{r}");
    assert_eq!(r["identifiedBy"], "neighbor_mac", "{r}");
    assert_eq!(r["mac"], "00:11:22:33:44:55", "{r}");
    assert_eq!(r["macFrom"], "neighbor", "{r}");
    assert!(
        r.get("macShared").is_none() && r.get("macRandomized").is_none(),
        "false flags are left out: {r}"
    );

    // No device matches it, and the MAC is a made-up (locally administered) one.
    let r = &identity(&n, &n.admin, "10.0.0.78").await["recognition"];
    assert!(r.get("device").is_none(), "{r}");
    assert_eq!(r["identifiedBy"], "default", "{r}");
    assert_eq!(r["mac"], "02:00:00:00:00:01", "{r}");
    assert_eq!(r["macRandomized"], true, "{r}");

    // Named by its address: recognized, with no MAC to offer.
    let r = &identity(&n, &n.admin, "10.0.0.9").await["recognition"];
    assert_eq!(r["device"], "guest", "{r}");
    assert_eq!(r["identifiedBy"], "ip", "{r}");
    assert!(r.get("mac").is_none() && r.get("macFrom").is_none(), "{r}");

    // An address nobody knows.
    let r = &identity(&n, &n.admin, "10.0.0.99").await["recognition"];
    assert_eq!(r["identifiedBy"], "default", "{r}");
    assert!(r.get("device").is_none() && r.get("mac").is_none(), "{r}");

    // By name there is no address: nothing to say.
    let (s, v) = n
        .send("GET", "/api/v1/clients/tablet/identity", &n.admin, None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("recognition").is_none(), "{v}");
}

// REQ: FLT-006, API-010 (ADR-183) — while no device is named by its MAC the table holds no
// router entries, and the identity offers the router's MAC all the same: it is the MAC the
// dialog is about to name a device by. This node's router (`router`), then another member's
// (`peer`); the kernel's entry wins over both.
#[tokio::test]
async fn api_010_recognition_offers_a_router_mac_before_any_device_matches_by_mac() {
    let n = node(NO_MACS);
    assert!(!n.src.pipeline.current().policy.clients.uses_macs());
    n.src
        .pipeline
        .neighbors
        .replace([(ip(52).into(), [0x00, 0xaa, 0xaa, 0xaa, 0xaa, 0x52])]);
    routers(
        &n,
        &[
            lease(50, "02:00:00:00:00:50"),
            lease(52, "00:bb:bb:bb:bb:52"),
        ],
        &[(51, [0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0x51])],
        &[],
    );
    assert_eq!(n.src.pipeline.neighbors.router_len(), 0, "no entries yet");

    let r = &identity(&n, &n.admin, "10.0.0.50").await["recognition"];
    assert_eq!(r["identifiedBy"], "default", "{r}");
    assert_eq!(r["mac"], "02:00:00:00:00:50", "{r}");
    assert_eq!(r["macFrom"], "router", "{r}");
    assert_eq!(r["macRandomized"], true, "{r}");

    let r = &identity(&n, &n.admin, "10.0.0.51").await["recognition"];
    assert_eq!(r["mac"], "00:cc:cc:cc:cc:51", "{r}");
    assert_eq!(r["macFrom"], "peer", "{r}");
    assert!(r.get("macRandomized").is_none(), "{r}");

    let r = &identity(&n, &n.admin, "10.0.0.52").await["recognition"];
    assert_eq!(
        r["mac"], "00:aa:aa:aa:aa:52",
        "the kernel's entry wins: {r}"
    );
    assert_eq!(r["macFrom"], "neighbor", "{r}");
}

// REQ: FLT-006, API-010 (ADR-183) — a MAC the routers report at two or more addresses (a range
// extender or bridge) is given as shared, and a device named by it is recognized at none of them;
// a binding this node withholds (an `unsure` lease, a junk MAC, a member's tombstone, an offline
// client) has no MAC to offer.
#[tokio::test]
async fn api_010_recognition_withholds_a_shared_or_tombstoned_mac() {
    let n = node(NO_MACS);
    let mut unsure = lease(62, "00:dd:dd:dd:dd:62");
    unsure.unsure = true;
    let mut offline = lease(65, "00:ee:ee:ee:ee:65");
    offline.offline = true;
    routers(
        &n,
        &[
            lease(60, "00:11:11:11:11:99"),
            lease(61, "00:11:11:11:11:99"),
            unsure,
            lease(63, "01:00:5e:00:00:63"),
            lease(64, "not a mac"),
            offline,
        ],
        &[(66, [0x00, 0xff, 0xff, 0xff, 0xff, 0x66])],
        &[66],
    );
    for last in [60, 61] {
        let r = &identity(&n, &n.admin, &format!("10.0.0.{last}")).await["recognition"];
        assert_eq!(r["mac"], "00:11:11:11:11:99", "{last}: {r}");
        assert_eq!(r["macShared"], true, "{last}: {r}");
        assert_eq!(r["macFrom"], "router", "{last}: {r}");
    }
    for (last, why) in [
        (62, "an unsure lease"),
        (63, "a multicast MAC"),
        (64, "an unparsable MAC"),
        (65, "an offline client"),
        (66, "a member's tombstone, though it also has a binding"),
    ] {
        let r = &identity(&n, &n.admin, &format!("10.0.0.{last}")).await["recognition"];
        assert!(
            r.get("mac").is_none() && r.get("macFrom").is_none() && r.get("macShared").is_none(),
            "{why}: {r}"
        );
        assert_eq!(r["identifiedBy"], "default", "{why}: {r}");
    }
}

// REQ: FLT-006, CLU-010 (ADR-183) — with `[clients] router_macs = false` no router's or member's
// MAC is offered (a device named by it wouldn't be recognized by it); the kernel's still is.
#[tokio::test]
async fn api_010_recognition_offers_no_router_mac_when_router_macs_is_off() {
    let n = node(&format!("[clients]\nrouter_macs = false\n{NO_MACS}"));
    n.src
        .pipeline
        .neighbors
        .replace([(ip(52).into(), [0x00, 0xaa, 0xaa, 0xaa, 0xaa, 0x52])]);
    routers(
        &n,
        &[lease(50, "00:11:11:11:11:50")],
        &[(51, [0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0x51])],
        &[],
    );
    for last in [50, 51] {
        let r = &identity(&n, &n.admin, &format!("10.0.0.{last}")).await["recognition"];
        assert!(r.get("mac").is_none(), "{last}: {r}");
        assert_eq!(r["identifiedBy"], "default", "{last}: {r}");
    }
    let r = &identity(&n, &n.admin, "10.0.0.52").await["recognition"];
    assert_eq!(r["mac"], "00:aa:aa:aa:aa:52", "{r}");
    assert_eq!(r["macFrom"], "neighbor", "{r}");
}

// REQ: API-010 (ADR-183) — at query-log privacy level 2 and above (clients hidden) the identity
// says nothing about how an address is recognized; at level 1 it still does.
#[tokio::test]
async fn api_010_recognition_is_hidden_at_privacy_level_2() {
    for (level, shown) in [(0, true), (1, true), (2, false), (3, false)] {
        let n = node(&format!(
            "[telemetry.qlog]\nprivacy_level = {level}\n{NO_MACS}"
        ));
        routers(&n, &[lease(50, "00:11:11:11:11:50")], &[], &[]);
        let v = identity(&n, &n.admin, "10.0.0.50").await;
        assert_eq!(v.get("recognition").is_some(), shown, "level {level}: {v}");
        assert!(
            !v.to_string().contains("00:11:11:11:11:50") || shown,
            "level {level}: {v}"
        );
    }
}

// REQ: AGT-004, FLT-006 (ADR-183) — the MAC an identity offers is what `/api/v1/clients` shows in
// a device's keys, so it goes only to a caller who may read the devices: a person or API token of
// any role, an agent with `config:read` that isn't restricted to a group; an agent with only
// `analytics:read` (what `identify_device` needs) gets the recognition without the MAC. Explain
// follows the same rule.
#[tokio::test]
async fn agt_004_recognition_mac_needs_config_read() {
    let n = node(NO_MACS);
    routers(
        &n,
        &[lease(50, "00:11:11:11:11:50")],
        &[(51, [0, 0x22, 0x22, 0x22, 0x22, 0x51])],
        &[],
    );
    let analytics_only = n.agent("analytics:read", None);
    let with_devices = n.agent("analytics:read config:read", None);
    let for_a_group = n.agent("analytics:read config:read", Some("kids"));
    for (who, creds, sees) in [
        ("admin token", &n.admin, true),
        ("admin session", &n.admin_session, true),
        ("operator token", &n.operator, true),
        ("viewer token", &n.viewer, true),
        ("agent with config:read", &with_devices, true),
        ("agent with analytics:read only", &analytics_only, false),
    ] {
        for (last, mac, from) in [
            (50, "00:11:11:11:11:50", "router"),
            (51, "00:22:22:22:22:51", "peer"),
        ] {
            let (s, v) = n
                .send(
                    "GET",
                    &format!("/api/v1/clients/10.0.0.{last}/identity"),
                    creds,
                    None,
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{who}: {v}");
            let r = &v["recognition"];
            assert_eq!(
                r["identifiedBy"], "default",
                "{who}: the rest is shown: {v}"
            );
            assert_eq!(r["mac"].as_str(), sees.then_some(mac), "{who} {last}: {v}");
            assert_eq!(
                r["macFrom"].as_str(),
                sees.then_some(from),
                "{who} {last}: {v}"
            );
            assert!(
                !v.to_string().contains(&mac[..8]) || sees,
                "{who}: nothing else carries it: {v}"
            );
        }
    }
    // Shared: whether a MAC is shared is told with the MAC, not without it.
    routers(
        &n,
        &[
            lease(60, "00:33:33:33:33:33"),
            lease(61, "00:33:33:33:33:33"),
        ],
        &[],
        &[],
    );
    for (who, creds, sees) in [
        ("devices", &with_devices, true),
        ("analytics only", &analytics_only, false),
    ] {
        let (_, v) = n
            .send("GET", "/api/v1/clients/10.0.0.60/identity", creds, None)
            .await;
        assert_eq!(
            v["recognition"]["macShared"].as_bool().unwrap_or(false),
            sees,
            "{who}: {v}"
        );
        assert_eq!(v["recognition"]["mac"].is_string(), sees, "{who}: {v}");
    }
    // A token restricted to a group may not read the devices: no MAC.
    let (s, v) = n
        .send(
            "GET",
            "/api/v1/clients/10.0.0.50/identity",
            &for_a_group,
            None,
        )
        .await;
    assert!(
        s == StatusCode::FORBIDDEN
            || (s == StatusCode::OK && v["recognition"].get("mac").is_none()),
        "{s}: {v}"
    );
}

// REQ: AGT-004, FLT-013 (ADR-183) — explain's MAC and where it comes from (`macFrom`) follow the same
// rule as the identity's: a MAC the caller gave in the request is theirs.
#[tokio::test]
async fn agt_004_explain_mac_from_follows_the_mac() {
    let n = node(NO_MACS);
    let analytics_only = n.agent("analytics:read", None);
    let with_devices = n.agent("analytics:read config:read", None);
    n.src
        .pipeline
        .neighbors
        .replace([(ip(70).into(), [0x00, 0x44, 0x44, 0x44, 0x44, 0x70])]);
    let explain = "/api/v1/explain?name=example.com&client=10.0.0.70";
    for (who, creds, sees) in [
        ("admin", &n.admin, true),
        ("devices", &with_devices, true),
        ("analytics only", &analytics_only, false),
    ] {
        let (s, v) = n.send("GET", explain, creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_eq!(
            v["client"]["mac"].as_str(),
            sees.then_some("00:44:44:44:44:70"),
            "{who}: {v}"
        );
        assert_eq!(
            v["client"]["macFrom"].as_str(),
            sees.then_some("neighbor"),
            "{who}: {v}"
        );
    }
    let (_, v) = n
        .send(
            "GET",
            &format!("{explain}&mac=00:55:55:55:55:55"),
            &analytics_only,
            None,
        )
        .await;
    assert_eq!(v["client"]["mac"], "00:55:55:55:55:55", "{v}");
    assert_eq!(v["client"]["macFrom"], "given", "{v}");
}

// REQ: FLT-006, API-010 (ADR-183) — the kernel's neighbor table has no shared-MAC rule (a device is
// recognized by an entry it holds, as it always was), so behind a MAC-translating extender the
// kernel holds one MAC at every address behind it. The identity says so (`macShared`), so the
// dialog doesn't offer that MAC as if it named one device: it is withheld from the default, with
// the reason. Counted in the request, over this node's table, never on the query path.
#[tokio::test]
async fn api_010_recognition_flags_a_kernel_mac_at_two_addresses() {
    let n = node(NO_MACS);
    n.src.pipeline.neighbors.replace([
        (ip(80).into(), [0x00, 0xee, 0xee, 0xee, 0xee, 0x01]),
        (ip(81).into(), [0x00, 0xee, 0xee, 0xee, 0xee, 0x01]),
        (ip(82).into(), [0x00, 0xaa, 0xaa, 0xaa, 0xaa, 0x82]),
    ]);
    for last in [80, 81] {
        let r = &identity(&n, &n.admin, &format!("10.0.0.{last}")).await["recognition"];
        assert_eq!(r["mac"], "00:ee:ee:ee:ee:01", "{last}: {r}");
        assert_eq!(r["macFrom"], "neighbor", "{last}: {r}");
        assert_eq!(r["macShared"], true, "{last}: {r}");
    }
    let r = &identity(&n, &n.admin, "10.0.0.82").await["recognition"];
    assert_eq!(r["mac"], "00:aa:aa:aa:aa:82", "{r}");
    assert!(r.get("macShared").is_none(), "alone at its address: {r}");
}

// REQ: AGT-004, FLT-013 (ADR-183) — explain's MAC and `macFrom` are hidden at query-log privacy
// level 2 and above, as the identity's recognition is (every node reads its neighbor table now,
// so the MAC of a neighbor is there to be read); a MAC the caller gave is theirs and comes back.
#[tokio::test]
async fn agt_004_explain_mac_is_hidden_at_privacy_level_2() {
    for (level, shown) in [(0, true), (1, true), (2, false), (3, false)] {
        let n = node(&format!(
            "[telemetry.qlog]\nprivacy_level = {level}\n{NO_MACS}"
        ));
        n.src
            .pipeline
            .neighbors
            .replace([(ip(70).into(), [0x00, 0x44, 0x44, 0x44, 0x44, 0x70])]);
        let explain = "/api/v1/explain?name=example.com&client=10.0.0.70";
        let (s, v) = n.send("GET", explain, &n.admin, None).await;
        assert_eq!(s, StatusCode::OK, "level {level}: {v}");
        assert_eq!(
            v["client"]["mac"].as_str(),
            shown.then_some("00:44:44:44:44:70"),
            "level {level}: {v}"
        );
        assert_eq!(
            v["client"]["macFrom"].as_str(),
            shown.then_some("neighbor"),
            "level {level}: {v}"
        );
        let given = format!("{explain}&mac=00:55:55:55:55:55");
        let (_, v) = n.send("GET", &given, &n.admin, None).await;
        assert_eq!(
            v["client"]["mac"], "00:55:55:55:55:55",
            "level {level}: {v}"
        );
        assert_eq!(v["client"]["macFrom"], "given", "level {level}: {v}");
    }
}

// REQ: FLT-013 (ADR-183) — explain looks the client's MAC up under its canonical address, as
// identification does: a client given as an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) has the
// MAC of the IPv4 address.
#[tokio::test]
async fn flt_013_explain_finds_the_mac_of_a_mapped_address() {
    let n = node(NO_MACS);
    n.src
        .pipeline
        .neighbors
        .replace([(ip(70).into(), [0x00, 0x44, 0x44, 0x44, 0x44, 0x70])]);
    let (s, v) = n
        .send(
            "GET",
            "/api/v1/explain?name=example.com&client=::ffff:10.0.0.70",
            &n.admin,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["client"]["mac"], "00:44:44:44:44:70", "{v}");
    assert_eq!(v["client"]["macFrom"], "neighbor", "{v}");
}

// REQ: FLT-006, API-010 (ADR-183) — "a MAC at several addresses" means several IPv4 addresses (the
// routers' bindings are IPv4 only): the kernel's table holds a dual-stack device's MAC at its IPv4
// address and at its link-local and global IPv6 ones, and that is one device, not an extender, so
// no IPv6 entry makes a MAC shared. A MAC at two IPv4 addresses still is.
#[tokio::test]
async fn api_010_a_dual_stack_device_is_not_shared() {
    let n = node(NO_MACS);
    let dual: [u8; 6] = [0x00, 0xd1, 0xa1, 0x00, 0x00, 0x90];
    let extender: [u8; 6] = [0x00, 0xee, 0xee, 0xee, 0xee, 0x02];
    let v6 = |text: &str| -> std::net::IpAddr { text.parse().unwrap() };
    n.src.pipeline.neighbors.replace([
        (ip(90).into(), dual),
        (v6("fe80::2d1:a1ff:fe00:90"), dual),
        (v6("2001:db8::90"), dual),
        (ip(91).into(), extender),
        (ip(92).into(), extender),
    ]);
    let r = &identity(&n, &n.admin, "10.0.0.90").await["recognition"];
    assert_eq!(r["mac"], "00:d1:a1:00:00:90", "{r}");
    assert!(
        r.get("macShared").is_none(),
        "one IPv4 address and two IPv6 ones: {r}"
    );
    // The device's IPv6 address is the same device.
    let r = &identity(&n, &n.admin, "2001:db8::90").await["recognition"];
    assert_eq!(r["mac"], "00:d1:a1:00:00:90", "{r}");
    assert!(r.get("macShared").is_none(), "{r}");
    // Two IPv4 addresses with one MAC are still shared.
    for last in [91, 92] {
        let r = &identity(&n, &n.admin, &format!("10.0.0.{last}")).await["recognition"];
        assert_eq!(r["macShared"], true, "{last}: {r}");
    }
}

// REQ: AGT-004, FLT-006 (ADR-183) — `identify_device` through `/mcp` follows the same rule as the
// REST route it calls (the tool re-enters the router with the caller's own credentials): an agent
// with `analytics:read` alone (all `identify_device` needs) gets the recognition without the MAC,
// one that may also read the devices (`config:read`, not restricted to a group) gets it. A guard,
// not a fix: it passes on the code before this round.
#[tokio::test]
async fn agt_004_identify_device_through_mcp_gives_the_mac_only_to_who_may_read_devices() {
    let n = node(NO_MACS);
    routers(&n, &[lease(50, "00:11:11:11:11:50")], &[], &[]);
    let analytics_only = n.agent("analytics:read", None);
    let with_devices = n.agent("analytics:read config:read", None);
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "identify_device", "arguments": {"client": "10.0.0.50"}}
    });
    for (who, creds, sees) in [
        ("analytics only", &analytics_only, false),
        ("with config:read", &with_devices, true),
    ] {
        let (s, v) = n.send("POST", "/mcp", creds, Some(call.clone())).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        let text = v.to_string();
        assert!(
            text.contains("identifiedBy"),
            "{who}: the recognition is there: {text}"
        );
        assert_eq!(text.contains("00:11:11:11:11:50"), sees, "{who}: {text}");
    }
}

/// A lease as `routers::rebuild` marks the rows of a router silent for 15 minutes: `stale`, and
/// `unsure` too.
fn stale(last: u8, mac: &str) -> Lease {
    Lease {
        unsure: true,
        stale: true,
        ..lease(last, mac)
    }
}

fn unsure(last: u8, mac: &str) -> Lease {
    Lease {
        unsure: true,
        ..lease(last, mac)
    }
}

fn offline(last: u8, mac: &str) -> Lease {
    Lease {
        offline: true,
        ..lease(last, mac)
    }
}

/// The identity's `recognition` of 10.0.0.`last`, read by an admin.
async fn recognition(n: &Node, last: u8) -> serde_json::Value {
    identity(n, &n.admin, &format!("10.0.0.{last}")).await["recognition"].clone()
}

// REQ: FLT-006, API-010, OBS-005 (ADR-210) — when a router's row for an address reaches this node
// and no MAC is offered, the identity says why, in one word: this node's router has been silent
// for 15 minutes (`router_stale`), isn't sure (`router_uncertain`), lists a MAC that can't
// identify a device (`unusable_mac`: multicast, unparsable, empty, all zero), or another full
// member withholds the address (`member_withheld`). An offline client's row, a member's tombstone
// for an address this node binds itself (its MAC is given), and an address no router lists give
// none. The flags are set as the router task sets them: no clock.
#[tokio::test]
async fn api_010_recognition_says_why_a_router_mac_is_withheld() {
    let n = node(NO_MACS);
    routers(
        &n,
        &[
            stale(70, "00:aa:aa:aa:aa:70"),
            unsure(71, "00:aa:aa:aa:aa:71"),
            lease(72, "01:00:5e:00:00:72"),
            lease(73, "not a mac"),
            lease(74, ""),
            lease(75, "00:00:00:00:00:00"),
            offline(76, "00:aa:aa:aa:aa:76"),
            lease(78, "00:aa:aa:aa:aa:78"),
            offline(80, "00:aa:aa:aa:aa:80"),
        ],
        &[],
        &[77, 78, 80],
    );
    for (last, why, reason) in [
        (70, "a router silent for 15 minutes", "router_stale"),
        (71, "an unsure lease", "router_uncertain"),
        (72, "a multicast MAC", "unusable_mac"),
        (73, "an unparsable MAC", "unusable_mac"),
        (74, "an empty MAC", "unusable_mac"),
        (75, "an all-zero MAC", "unusable_mac"),
        (77, "a member's tombstone", "member_withheld"),
        (
            80,
            "a member's tombstone over an offline client",
            "member_withheld",
        ),
    ] {
        let r = recognition(&n, last).await;
        assert_eq!(r["macWithheld"], reason, "{why}: {r}");
        assert!(
            r.get("mac").is_none() && r.get("macFrom").is_none() && r.get("macShared").is_none(),
            "{why}: {r}"
        );
        assert_eq!(r["identifiedBy"], "default", "{why}: {r}");
    }
    for (last, why) in [
        (76, "an offline client"),
        (79, "an address no router lists"),
    ] {
        let r = recognition(&n, last).await;
        assert!(r.get("macWithheld").is_none(), "{why}: {r}");
        assert!(r.get("mac").is_none(), "{why}: {r}");
    }
    // This node binds the address itself: the member's tombstone doesn't withhold it here.
    let r = recognition(&n, 78).await;
    assert_eq!(r["mac"], "00:aa:aa:aa:aa:78", "{r}");
    assert_eq!(r["macFrom"], "router", "{r}");
    assert!(r.get("macWithheld").is_none(), "{r}");
}

// REQ: FLT-006, API-010 (ADR-210) — a MAC that is offered comes without a reason: the kernel's
// entry (here over a stale lease), this node's sure binding, a member's binding, and a MAC the
// routers report at two addresses (offered as shared, which says why it isn't the default).
#[tokio::test]
async fn api_010_recognition_gives_no_reason_with_a_mac() {
    let n = node(NO_MACS);
    n.src
        .pipeline
        .neighbors
        .replace([(ip(90).into(), [0x00, 0xbb, 0xbb, 0xbb, 0xbb, 0x90])]);
    routers(
        &n,
        &[
            stale(90, "00:aa:aa:aa:aa:90"),
            lease(91, "00:aa:aa:aa:aa:91"),
            lease(93, "00:aa:aa:aa:aa:93"),
            lease(94, "00:aa:aa:aa:aa:93"),
        ],
        &[(92, [0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0x92])],
        &[],
    );
    for (last, from, shared) in [
        (90, "neighbor", false),
        (91, "router", false),
        (92, "peer", false),
        (93, "router", true),
        (94, "router", true),
    ] {
        let r = recognition(&n, last).await;
        assert_eq!(r["macFrom"], from, "{last}: {r}");
        assert!(r["mac"].is_string(), "{last}: {r}");
        assert_eq!(
            r["macShared"].as_bool().unwrap_or(false),
            shared,
            "{last}: {r}"
        );
        assert!(r.get("macWithheld").is_none(), "{last}: {r}");
    }
}

// REQ: FLT-006, CLU-010, OBS-005 (ADR-210) — with `[clients] router_macs = false` an address a
// router's row reaches (this node's connected lease, a member's binding or tombstone) says so; an
// offline client's row and an unknown address say nothing, and the kernel's MAC is still offered.
#[tokio::test]
async fn api_010_recognition_says_router_macs_is_off() {
    let n = node(&format!("[clients]\nrouter_macs = false\n{NO_MACS}"));
    n.src
        .pipeline
        .neighbors
        .replace([(ip(55).into(), [0x00, 0xaa, 0xaa, 0xaa, 0xaa, 0x55])]);
    routers(
        &n,
        &[
            lease(50, "00:11:11:11:11:50"),
            unsure(53, "00:11:11:11:11:53"),
            offline(54, "00:11:11:11:11:54"),
            lease(55, "00:11:11:11:11:55"),
        ],
        &[(51, [0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0x51])],
        &[52],
    );
    for last in [50, 51, 52, 53] {
        let r = recognition(&n, last).await;
        assert_eq!(r["macWithheld"], "router_macs_off", "{last}: {r}");
        assert!(r.get("mac").is_none(), "{last}: {r}");
    }
    for last in [54, 56] {
        let r = recognition(&n, last).await;
        assert!(r.get("macWithheld").is_none(), "{last}: {r}");
    }
    let r = recognition(&n, 55).await;
    assert_eq!(r["macFrom"], "neighbor", "{r}");
    assert!(r.get("macWithheld").is_none(), "{r}");
}

// REQ: API-010, OBS-005 (ADR-210) — at query-log privacy level 2 and above the identity says
// nothing about how an address is recognized, so nothing about why a MAC isn't offered either.
#[tokio::test]
async fn api_010_recognition_reason_is_hidden_at_privacy_level_2() {
    for (level, shown) in [(0, true), (1, true), (2, false), (3, false)] {
        let n = node(&format!(
            "[telemetry.qlog]\nprivacy_level = {level}\n{NO_MACS}"
        ));
        routers(&n, &[unsure(50, "00:11:11:11:11:50")], &[], &[]);
        let v = identity(&n, &n.admin, "10.0.0.50").await;
        assert_eq!(
            v["recognition"]["macWithheld"].as_str(),
            shown.then_some("router_uncertain"),
            "level {level}: {v}"
        );
        assert!(
            shown || !v.to_string().contains("macWithheld"),
            "level {level}: {v}"
        );
    }
}

// REQ: AGT-004, OBS-005 (ADR-210) — the reason says that a router lists the address, so it goes
// with the MAC: to a person or API token of any role and an agent with `config:read` that isn't
// restricted to a group; an agent with only `analytics:read` gets the recognition without it, and
// a group-restricted agent and a wall display get no field (they can't read the route at all).
#[tokio::test]
async fn agt_004_recognition_reason_needs_config_read() {
    let n = node(NO_MACS);
    routers(&n, &[stale(50, "00:11:11:11:11:50")], &[], &[51]);
    let analytics_only = n.agent("analytics:read", None);
    let with_devices = n.agent("analytics:read config:read", None);
    let for_a_group = n.agent("analytics:read config:read", Some("kids"));
    let display = display_session(&n);
    for (who, creds, sees) in [
        ("admin token", &n.admin, true),
        ("admin session", &n.admin_session, true),
        ("operator token", &n.operator, true),
        ("viewer token", &n.viewer, true),
        ("agent with config:read", &with_devices, true),
        ("agent with analytics:read only", &analytics_only, false),
    ] {
        for (last, reason) in [(50, "router_stale"), (51, "member_withheld")] {
            let (s, v) = n
                .send(
                    "GET",
                    &format!("/api/v1/clients/10.0.0.{last}/identity"),
                    creds,
                    None,
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{who}: {v}");
            let r = &v["recognition"];
            assert_eq!(
                r["identifiedBy"], "default",
                "{who}: the rest is shown: {v}"
            );
            assert_eq!(
                r["macWithheld"].as_str(),
                sees.then_some(reason),
                "{who} {last}: {v}"
            );
            assert!(
                sees || !v.to_string().contains(reason),
                "{who}: nothing else carries it: {v}"
            );
        }
    }
    for (who, creds) in [
        ("a group-restricted agent", &for_a_group),
        ("a wall display", &display),
    ] {
        let (s, v) = n
            .send("GET", "/api/v1/clients/10.0.0.50/identity", creds, None)
            .await;
        assert!(
            s == StatusCode::FORBIDDEN
                || (s == StatusCode::OK && v["recognition"].get("macWithheld").is_none()),
            "{who}: {s}: {v}"
        );
        assert!(!v.to_string().contains("router_stale"), "{who}: {v}");
    }
}

/// A wall display's session (OBS-035): what its link opens.
fn display_session(n: &Node) -> Creds {
    use wayline_api::auth;
    let now = super::local_access_tests::now();
    let owner = n
        .auth
        .create_user(
            "wall-owner",
            "a wall owner's password",
            auth::Role::Admin,
            false,
            now,
        )
        .unwrap();
    let (id, secret) = (auth::crypto::random_id(), auth::crypto::random_secret());
    n.auth
        .state()
        .create_token(
            &id,
            owner.id,
            "hallway",
            &auth::crypto::secret_hash(&secret),
            "read",
            None,
            now,
        )
        .unwrap();
    n.auth.state().set_token_display(&id, None).unwrap();
    let (s, _) = n
        .auth
        .open_display(
            &format!("tt_{id}_{secret}"),
            "127.0.0.1".parse().unwrap(),
            now,
        )
        .unwrap();
    vec![
        ("cookie", format!("{}={}", auth::routes::COOKIE, s.cookie)),
        ("x-csrf-token", s.csrf),
    ]
}

// REQ: AGT-004, OBS-005 (ADR-210) — `identify_device` through `/mcp` follows the REST route's rule
// for the reason too: an agent with `analytics:read` alone gets the recognition without it, one
// that may also read the devices gets it.
#[tokio::test]
async fn agt_004_identify_device_through_mcp_gives_the_reason_only_to_who_may_read_devices() {
    let n = node(NO_MACS);
    routers(&n, &[stale(50, "00:11:11:11:11:50")], &[], &[]);
    let analytics_only = n.agent("analytics:read", None);
    let with_devices = n.agent("analytics:read config:read", None);
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "identify_device", "arguments": {"client": "10.0.0.50"}}
    });
    for (who, creds, sees) in [
        ("analytics only", &analytics_only, false),
        ("with config:read", &with_devices, true),
    ] {
        let (s, v) = n.send("POST", "/mcp", creds, Some(call.clone())).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        let text = v.to_string();
        assert!(
            text.contains("identifiedBy"),
            "{who}: the recognition is there: {text}"
        );
        assert_eq!(text.contains("macWithheld"), sees, "{who}: {text}");
        assert_eq!(text.contains("router_stale"), sees, "{who}: {text}");
    }
}

/// A MAC of the agreement fixture, and its text.
fn fixture_mac(b: u8) -> [u8; 6] {
    [0x00, 0x10, 0x20, 0x30, 0x40, b]
}

/// One set of this node's leases and members' bindings with every kind of entry: sure, shared,
/// `unsure`, stale, unusable and offline leases; member bindings, one of them shared, and member
/// tombstones. The members bind 4 (this node's lease there is unsure), 5 (stale) and 7 (offline)
/// too, and withhold 6 (this node's lease there has a multicast MAC): the combinations most likely
/// to drift if `router_bindings` changes.
fn agreement_fixture() -> (HashMap<Ipv4Addr, Lease>, PeerMacs) {
    let mac_of = fixture_mac;
    let text = |b: u8| format!("00:10:20:30:40:{b:02x}");
    let own_rows = [
        lease(1, &text(0xa1)),
        lease(2, &text(0xb2)),
        lease(3, &text(0xb2)),
        unsure(4, &text(0xa4)),
        stale(5, &text(0xa5)),
        lease(6, "01:00:5e:00:00:06"),
        offline(7, &text(0xa7)),
        lease(8, ""),
        lease(9, &text(0xa9)),
        offline(10, &text(0xaa)),
        lease(16, &text(0xf6)),
        offline(17, &text(0xb7)),
    ];
    let own: HashMap<Ipv4Addr, Lease> = own_rows.iter().map(|l| (l.ip, l.clone())).collect();
    let peers = PeerMacs {
        macs: [
            (4, mac_of(0xc4)),
            (5, mac_of(0xc5)),
            (7, mac_of(0xc7)),
            (11, mac_of(0xd1)),
            (12, mac_of(0xb2)),
            (13, mac_of(0xe3)),
        ]
        .into_iter()
        .map(|(l, mac)| (ip(l), mac))
        .collect(),
        tombstones: [6, 9, 10, 14, 15].into_iter().map(ip).collect(),
        withheld: [(ip(14), mac_of(0xf6))].into_iter().collect(),
    };
    (own, peers)
}

// REQ: FLT-006, OBS-005 (ADR-210) — the reason and the table agree: for one set of this node's
// leases and members' bindings, every address `router_bindings` withholds (a tombstone) has a
// reason, and every address it binds (this node's, a member's) or gives as shared has its MAC and
// none; an address it doesn't hold at all (an offline client's) has neither. Checked on the pure
// function and through the identity read.
#[tokio::test]
async fn flt_006_the_withheld_reason_agrees_with_the_table() {
    let (own, peers) = agreement_fixture();
    let bindings = crate::devices::router_bindings(&own, &peers);
    // The fixture covers each kind of entry.
    assert!(
        !bindings.own.is_empty() && !bindings.peer.is_empty() && !bindings.shared.is_empty(),
        "{bindings:?}"
    );
    assert!(bindings.tombstones.len() >= 5, "{bindings:?}");
    let reason = |l: u8| crate::devices::withheld_reason(&own, &peers, true, ip(l));
    for t in &bindings.tombstones {
        assert!(
            crate::devices::withheld_reason(&own, &peers, true, *t).is_some(),
            "tombstone {t}"
        );
    }
    for at in bindings
        .own
        .keys()
        .chain(bindings.peer.keys())
        .chain(bindings.shared.keys())
    {
        assert_eq!(
            crate::devices::withheld_reason(&own, &peers, true, *at),
            None,
            "bound or shared {at}"
        );
    }
    assert_eq!(reason(17), None, "an offline client's row alone");
    assert_eq!(reason(9), None, "bound here despite a member's tombstone");
    assert_eq!(reason(10), Some("member_withheld"));
    // This node's own lease decides over a member's binding at its address.
    assert_eq!(
        reason(4),
        Some("router_uncertain"),
        "not filled by a member"
    );
    assert_eq!(reason(5), Some("router_stale"), "not filled by a member");
    assert_eq!(reason(6), Some("unusable_mac"), "its own reason first");
    // An offline lease withholds nothing: the member's binding is used, with no reason.
    assert_eq!(reason(7), None);
    assert_eq!(
        bindings.peer.get(&ip(7)),
        Some(&fixture_mac(0xc7)),
        "{bindings:?}"
    );
    for l in [4, 5, 6] {
        assert!(bindings.tombstones.contains(&ip(l)), "{l}: {bindings:?}");
    }

    // The identity read says the same.
    let n = node(NO_MACS);
    n.src
        .pipeline
        .router_leases
        .store(std::sync::Arc::new(own.clone()));
    n.src
        .pipeline
        .peer_router_macs
        .store(std::sync::Arc::new(peers.clone()));
    for last in 1..=17u8 {
        let r = recognition(&n, last).await;
        let at = ip(last);
        if bindings.tombstones.contains(&at) {
            assert!(r.get("mac").is_none(), "{at}: {r}");
            assert_eq!(
                r["macWithheld"].as_str(),
                crate::devices::withheld_reason(&own, &peers, true, at),
                "{at}: {r}"
            );
        } else if bindings.own.contains_key(&at)
            || bindings.peer.contains_key(&at)
            || bindings.shared.contains_key(&at)
        {
            assert!(r["mac"].is_string(), "{at}: {r}");
            assert!(r.get("macWithheld").is_none(), "{at}: {r}");
        } else {
            assert!(
                r.get("mac").is_none() && r.get("macWithheld").is_none(),
                "{at}: {r}"
            );
        }
    }
}

// REQ: API-010, AGT-004 (ADR-210) — every reason the node gives is one the schema lists
// (`MacWithheld`): the four `router_bindings` gives for the fixture's tombstones, and the setting's.
#[test]
fn api_010_every_withheld_reason_is_in_the_schema() {
    let (own, peers) = agreement_fixture();
    let bindings = crate::devices::router_bindings(&own, &peers);
    let given: std::collections::BTreeSet<&str> = bindings
        .tombstones
        .iter()
        .filter_map(|t| crate::devices::withheld_reason(&own, &peers, true, *t))
        .chain(crate::devices::withheld_reason(&own, &peers, false, ip(1)))
        .collect();
    assert_eq!(given.len(), 5, "{given:?}");
    for r in given {
        assert!(
            serde_json::from_value::<wayline_api::model::MacWithheld>(serde_json::json!(r))
                .is_ok(),
            "{r}"
        );
    }
}

// ADR-211 — a device named only by its MAC, looked up by name where it is recognized now.

/// `laptop` has an address key and a MAC key; `tablet` (in [`BASE`]) only its MAC.
const LAPTOP: [u8; 6] = [0x00, 0x11, 0x22, 0x33, 0x44, 0x66];
const WITH_LAPTOP: &str = r#"
[[client]]
name = "laptop"
match = ["10.0.0.40", "00:11:22:33:44:66"]
groups = ["default"]
"#;

/// The MAC table built as the table task builds it, from the kernel's `kernel` entries and the
/// routers' and members' views stored in the pipeline (`routers`).
fn rebuild(n: &Node, kernel: &[(std::net::IpAddr, [u8; 6])]) {
    let inputs = crate::server::MacInputs::load(&n.src.pipeline);
    drop(crate::server::rebuild_now(&n.src.pipeline, kernel, &inputs));
}

/// What the identifier worked out, by address: a guess for each of `seen`.
fn seen(n: &Node, seen: &[(&str, &str)]) {
    let by_client = seen
        .iter()
        .map(|(client, product)| {
            let i = wayline_api::model::DeviceIdentity {
                client: (*client).to_owned(),
                available: true,
                product: Some((*product).to_owned()),
                class: "streaming".into(),
                level: "likely".into(),
                score: 0.7,
                source: "inferred".into(),
                ..wayline_api::model::DeviceIdentity::default()
            };
            ((*client).to_owned(), i)
        })
        .collect();
    n.src.identify.set_snapshot(crate::identify::Snapshot {
        reason: None,
        by_client,
        at: None,
    });
}

async fn by_name(n: &Node, what: &str, name: &str) -> (StatusCode, serde_json::Value) {
    n.send(
        "GET",
        &format!("/api/v1/clients/{name}/{what}"),
        &n.admin,
        None,
    )
    .await
}

/// The Clients page's row of `name`.
async fn device_row(n: &Node, name: &str) -> serde_json::Value {
    let (s, v) = n.send("GET", "/api/v1/clients", &n.admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["items"]
        .as_array()
        .and_then(|items| items.iter().find(|d| d["name"] == name).cloned())
        .unwrap_or_else(|| panic!("no {name} in {v}"))
}

// REQ: FLT-006, OBS-025 (ADR-211) — the identity of a device named only by its MAC, read by name, is
// the identity of the address where the router's binding recognizes it now, and follows the device
// when the router gives it another address; among several such addresses, one the identifier has
// seen comes first. Still no `recognition` by name (it isn't an address). On the build before,
// the read gave `not_seen` with `client` set to the name.
#[tokio::test]
async fn flt_006_identity_by_name_follows_a_mac_only_device() {
    let n = node(BASE);
    routers(&n, &[lease(30, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let (s, v) = by_name(&n, "identity", "tablet").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["client"], "10.0.0.30", "{v}");
    assert!(v.get("recognition").is_none(), "{v}");
    assert!(!v.to_string().contains("00:11:22:33:44:55"), "no MAC: {v}");
    // The router gives it another address.
    routers(&n, &[lease(31, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let (_, v) = by_name(&n, "identity", "Tablet").await;
    assert_eq!(v["client"], "10.0.0.31", "any case, as before: {v}");
    // Two addresses recognize it (a kernel MAC behind an extender): the one seen asking first.
    routers(&n, &[], &[], &[]);
    rebuild(&n, &[(ip(32).into(), TABLET), (ip(33).into(), TABLET)]);
    let (_, v) = by_name(&n, "identity", "tablet").await;
    assert_eq!(v["client"], "10.0.0.32", "in the table's order: {v}");
    seen(&n, &[("10.0.0.33", "Roku player")]);
    let (_, v) = by_name(&n, "identity", "tablet").await;
    assert_eq!(v["client"], "10.0.0.33", "{v}");
    assert_eq!(v["product"], "Roku player", "{v}");
}

// REQ: FLT-006, OBS-031 (ADR-211) — the rhythm of a device named only by its MAC, read by name, is
// the rhythm at the address where it is recognized now (here without the anomaly engine: `client`
// says which address); recognized nowhere, the read is a 404 that says so. On the build before,
// every such read was a 404 ("has no single address").
#[tokio::test]
async fn flt_006_rhythm_by_name_follows_a_mac_only_device() {
    let n = node(BASE);
    routers(&n, &[lease(30, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let (s, v) = by_name(&n, "rhythm", "tablet").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["client"], "10.0.0.30", "{v}");
    routers(&n, &[lease(31, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let (_, v) = by_name(&n, "rhythm", "tablet").await;
    assert_eq!(v["client"], "10.0.0.31", "{v}");
    // The router isn't sure of it any more: recognized nowhere.
    routers(&n, &[unsure(31, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let (s, v) = by_name(&n, "rhythm", "tablet").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(
        v.to_string()
            .contains("isn't recognized at any address now"),
        "{v}"
    );
    assert!(!v.to_string().contains("00:11:22:33:44:55"), "no MAC: {v}");
}

// REQ: OBS-025, FLT-006 (ADR-211) — the Clients page's guess of what a device named only by its MAC
// is: the identity at the address where it is recognized now. On the build before, the row had
// none.
#[tokio::test]
async fn obs_025_the_clients_page_shows_the_guess_for_a_mac_only_device() {
    let n = node(BASE);
    routers(&n, &[lease(30, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    seen(&n, &[("10.0.0.30", "Roku player"), ("10.0.0.9", "Laptop")]);
    let row = device_row(&n, "tablet").await;
    assert_eq!(row["identity"]["client"], "10.0.0.30", "{row}");
    assert_eq!(row["identity"]["product"], "Roku player", "{row}");
    assert!(!row["identity"].to_string().contains("00:11:22"), "{row}");
    // A device named by its address is looked up there, as before.
    let guest = device_row(&n, "guest").await;
    assert_eq!(guest["identity"]["product"], "Laptop", "{guest}");
    // Not seen where it is recognized now: no guess.
    routers(&n, &[lease(31, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    let row = device_row(&n, "tablet").await;
    assert!(row.get("identity").is_none(), "{row}");
}

// REQ: FLT-006 (ADR-211, ADR-183) — a MAC the node doesn't vouch for gives no address by name, so the
// answers are the ones before this change: an `unsure` lease, a MAC the routers report at two
// addresses, a member's tombstone, `router_macs = false` with only a router's binding (even with
// the router's entry still in a table built before the setting changed: the identification chain
// decides, not the table alone), and no binding at all.
#[tokio::test]
async fn flt_006_a_withheld_mac_gives_no_address_by_name() {
    async fn nothing(n: &Node, why: &str) {
        let (s, v) = by_name(n, "identity", "tablet").await;
        assert_eq!(s, StatusCode::OK, "{why}: {v}");
        assert_eq!(v["client"], "tablet", "{why}: {v}");
        assert_eq!(v["reason"], "not_seen", "{why}: {v}");
        let (s, v) = by_name(n, "rhythm", "tablet").await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{why}: {v}");
        let row = device_row(n, "tablet").await;
        assert!(row.get("identity").is_none(), "{why}: {row}");
    }
    let n = node(BASE);
    seen(
        &n,
        &[("10.0.0.30", "Roku player"), ("10.0.0.31", "Roku player")],
    );
    routers(&n, &[unsure(30, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&n, &[]);
    nothing(&n, "an unsure lease").await;
    routers(
        &n,
        &[
            lease(30, "00:11:22:33:44:55"),
            lease(31, "00:11:22:33:44:55"),
        ],
        &[],
        &[],
    );
    rebuild(&n, &[]);
    nothing(&n, "a MAC at two addresses").await;
    routers(&n, &[], &[(30, TABLET)], &[]);
    n.src
        .pipeline
        .peer_router_macs
        .store(std::sync::Arc::new(PeerMacs {
            tombstones: [ip(30)].into_iter().collect(),
            withheld: [(ip(30), TABLET)].into_iter().collect(),
            ..PeerMacs::default()
        }));
    rebuild(&n, &[]);
    nothing(&n, "a member's tombstone").await;
    routers(&n, &[], &[], &[]);
    rebuild(&n, &[]);
    nothing(&n, "no binding").await;

    let off = node(&format!("[clients]\nrouter_macs = false\n{BASE}"));
    seen(&off, &[("10.0.0.30", "Roku player")]);
    routers(&off, &[lease(30, "00:11:22:33:44:55")], &[], &[]);
    rebuild(&off, &[]);
    nothing(&off, "router_macs off").await;
    // A table that still holds the router's entry (built before the setting changed).
    let own: HashMap<Ipv4Addr, Lease> = [(ip(30), lease(30, "00:11:22:33:44:55"))].into();
    let b = crate::devices::router_bindings(&own, &PeerMacs::default());
    drop(
        off.src
            .pipeline
            .neighbors
            .swap(crate::devices::build_table(&[], Some(&b))),
    );
    assert_eq!(off.src.pipeline.neighbors.router_len(), 1);
    nothing(&off, "router_macs off, with an old table").await;
    // The kernel's entry still recognizes it with the setting off.
    rebuild(&off, &[(ip(34).into(), TABLET)]);
    let (_, v) = by_name(&off, "identity", "tablet").await;
    assert_eq!(v["client"], "10.0.0.34", "{v}");
}

// REQ: FLT-006, OBS-025, OBS-031 (ADR-211) — a device with an address key is looked up at that key
// only, exactly as before, even where its MAC key is recognized at another address that was seen.
#[tokio::test]
async fn flt_006_a_device_with_an_ip_key_keeps_its_ip_first() {
    let n = node(&format!("{BASE}{WITH_LAPTOP}"));
    routers(&n, &[lease(41, "00:11:22:33:44:66")], &[], &[]);
    rebuild(&n, &[]);
    assert_eq!(
        n.src.pipeline.neighbors.table().addresses_of(LAPTOP),
        vec![std::net::IpAddr::from(ip(41))]
    );
    seen(&n, &[("10.0.0.41", "Laptop")]);
    let (_, v) = by_name(&n, "identity", "laptop").await;
    assert_eq!(v["client"], "10.0.0.40", "{v}");
    assert_eq!(v["reason"], "not_seen", "{v}");
    let (s, v) = by_name(&n, "rhythm", "laptop").await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["client"], "10.0.0.40", "{v}");
    let row = device_row(&n, "laptop").await;
    assert!(
        row.get("identity").is_none(),
        "its own address wasn't seen: {row}"
    );
    // Its address seen: that identity, as before.
    seen(&n, &[("10.0.0.41", "Laptop"), ("10.0.0.40", "Desktop")]);
    let row = device_row(&n, "laptop").await;
    assert_eq!(row["identity"]["client"], "10.0.0.40", "{row}");
}

// REQ: FLT-006, OBS-025 (ADR-211, ADR-102) — at query-log privacy level 2 and above, which hide
// clients, a device named only by its MAC is not looked up by its MAC: its identity by name doesn't
// say where it is now, to an admin or to an agent. At levels 0 and 1 it is looked up there (the
// identity of that address already names the device recognized at it).
#[tokio::test]
async fn flt_006_identity_by_name_keeps_a_mac_only_device_hidden_at_privacy_level_2() {
    for (level, found) in [(0, true), (1, true), (2, false), (3, false)] {
        let n = node(&format!(
            "[telemetry.qlog]\nprivacy_level = {level}\n{BASE}"
        ));
        routers(&n, &[lease(30, "00:11:22:33:44:55")], &[], &[]);
        rebuild(&n, &[]);
        let agent = n.agent("analytics:read", None);
        for (who, creds) in [("admin token", &n.admin), ("analytics agent", &agent)] {
            let (s, v) = n
                .send("GET", "/api/v1/clients/tablet/identity", creds, None)
                .await;
            assert_eq!(s, StatusCode::OK, "level {level}, {who}: {v}");
            assert_eq!(
                v["client"],
                if found { "10.0.0.30" } else { "tablet" },
                "level {level}, {who}: {v}"
            );
            assert!(
                found || !v.to_string().contains("10.0.0.30"),
                "level {level}, {who}: {v}"
            );
        }
    }
}
