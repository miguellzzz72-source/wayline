// REQ: FLT-005, FLT-013, AGT-004 (ADR-220) — what the API says about groups when a group's `nodes`
// makes them depend on the site of the node that answers: the Groups page shows the selectors, the
// Clients page lists the groups of every site (never the entry node's alone), `explain` answers for
// the site asked (and says which, and lists every site's group when they differ), and a top list's
// row lists every group its address gets at a site. Driven through the real routes, sign-in and
// backend (the harness of `local_access_tests`); every address here is made up.

use axum::http::StatusCode;

use super::local_access_tests::Node;

/// Two homes that reuse `192.168.1.0/24`; this node (`home1`) is one of them.
pub(super) const HOMES: &str = r#"
[cluster]
site = "home1"

[[group]]
name = "default"
lists = []

[[group]]
name = "pop1"
nodes = ["site:home1"]
networks = ["192.168.1.0/24"]
lists = []

[[group]]
name = "pop2"
nodes = ["site:home2"]
networks = ["192.168.1.0/24"]
lists = []

[[group]]
name = "kids"
lists = []

[[client]]
name = "tv"
match = ["192.168.1.20"]

[[client]]
name = "tablet"
match = ["192.168.1.21"]
groups = ["kids"]

[[client]]
name = "printer"
match = ["172.16.0.5"]
"#;

pub(super) fn node(toml: &str) -> Node {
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

fn row<'a>(v: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == name)
        .unwrap_or_else(|| panic!("no `{name}` in {v}"))
}

// REQ: FLT-005 (ADR-220) — the Groups page shows each group's selectors.
#[tokio::test]
async fn flt_005_the_groups_page_shows_the_selectors() {
    let n = node(HOMES);
    let (s, v) = n.send("GET", "/api/v1/groups", &n.admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(row(&v, "pop1")["nodes"], serde_json::json!(["site:home1"]));
    assert_eq!(row(&v, "pop2")["nodes"], serde_json::json!(["site:home2"]));
    assert!(row(&v, "kids").get("nodes").is_none(), "{v}");
    // The networks are shown whichever site this node is.
    assert_eq!(
        row(&v, "pop2")["networks"],
        serde_json::json!(["192.168.1.0/24"])
    );
}

// REQ: FLT-005, AGT-004 (ADR-220, condition 2) — a device with no groups of its own, at an address
// whose group depends on the site, has no one group on the Clients page: the answer lists each
// site's, so it is the same whichever node was asked. Other devices are as they were.
#[tokio::test]
async fn flt_005_the_clients_page_lists_every_sites_group() {
    let n = node(HOMES);
    let (s, v) = n.send("GET", "/api/v1/clients", &n.admin, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let tv = row(&v, "tv");
    assert_eq!(tv["groupsFrom"], "site", "{tv}");
    assert_eq!(tv["effectiveGroups"], serde_json::json!([]), "{tv}");
    assert_eq!(
        tv["groupsBySite"],
        serde_json::json!([
            {"site": "home1", "groups": ["pop1"]},
            {"site": "home2", "groups": ["pop2"]},
            {"groups": ["default"]},
        ]),
        "{tv}"
    );
    // Own groups: the same everywhere.
    let tablet = row(&v, "tablet");
    assert_eq!(tablet["groupsFrom"], "device", "{tablet}");
    assert_eq!(tablet["effectiveGroups"], serde_json::json!(["kids"]));
    assert!(tablet.get("groupsBySite").is_none(), "{tablet}");
    // An address outside the reused range, in no network: `default` at every site.
    let printer = row(&v, "printer");
    assert_eq!(printer["groupsFrom"], "default", "{printer}");
    assert_eq!(printer["effectiveGroups"], serde_json::json!(["default"]));
    assert!(printer.get("groupsBySite").is_none(), "{printer}");
    // Without selectors the page is what it was: this node's network group.
    let plain = node(
        "[[group]]\nname = \"default\"\nlists = []\n\n[[group]]\nname = \"iot\"\nlists = []\nnetworks = [\"192.168.1.0/24\"]\n\n[[client]]\nname = \"tv\"\nmatch = [\"192.168.1.20\"]\n",
    );
    let (_, v) = plain
        .send("GET", "/api/v1/clients", &plain.admin, None)
        .await;
    assert_eq!(row(&v, "tv")["groupsFrom"], "network", "{v}");
    assert_eq!(row(&v, "tv")["effectiveGroups"], serde_json::json!(["iot"]));
}

// REQ: FLT-013, FLT-005 (ADR-220, condition 2) — `explain` answers for the site asked, says which
// site its groups are for, and lists the groups of every site when they differ: with no `site` it
// is this node's, and says so.
#[tokio::test]
async fn flt_013_explain_answers_for_a_site() {
    let n = node(HOMES);
    let ask = |extra: &'static str| {
        let n = &n;
        async move {
            let (s, v) = n
                .send(
                    "GET",
                    &format!("/api/v1/explain?name=a.example&client=192.168.1.20{extra}"),
                    &n.admin,
                    None,
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{extra}: {v}");
            v
        }
    };
    // No site: this node's own, said so, with every site's group beside it.
    let v = ask("").await;
    assert_eq!(v["client"]["groups"], serde_json::json!(["pop1"]), "{v}");
    assert_eq!(v["client"]["site"], "home1", "{v}");
    assert_eq!(
        v["client"]["groupsBySite"].as_array().unwrap().len(),
        3,
        "{v}"
    );
    let notes = v["notes"].to_string();
    assert!(notes.contains("depends on the site"), "{notes}");
    // The other home's.
    let v = ask("&site=home2").await;
    assert_eq!(v["client"]["groups"], serde_json::json!(["pop2"]), "{v}");
    assert_eq!(v["client"]["site"], "home2", "{v}");
    assert!(
        v["notes"].to_string().contains("as a node of site `home2`"),
        "{v}"
    );
    // A site no group names: the address is in no network there.
    let v = ask("&site=office").await;
    assert_eq!(v["client"]["groups"], serde_json::json!(["default"]), "{v}");
    assert!(
        v["notes"].to_string().contains(
            "no group names this site (`office`): its devices get the groups without `nodes`"
        ),
        "{v}"
    );
    // A site some group names has no such note.
    let v = ask("&site=home2").await;
    assert!(!v["notes"].to_string().contains("no group names"), "{v}");
    // This node's own site, asked for: the same as none.
    let v = ask("&site=home1").await;
    assert_eq!(v["client"]["groups"], serde_json::json!(["pop1"]), "{v}");
    // An address that has one group at every site has no list of them.
    let (_, v) = n
        .send(
            "GET",
            "/api/v1/explain?name=a.example&client=172.16.0.5",
            &n.admin,
            None,
        )
        .await;
    assert!(v["client"].get("groupsBySite").is_none(), "{v}");
    // Without selectors the site changes nothing, and the answer says so.
    let plain = node("[[group]]\nname = \"default\"\nlists = []\n");
    let (_, v) = plain
        .send(
            "GET",
            "/api/v1/explain?name=a.example&client=192.168.1.20&site=home2",
            &plain.admin,
            None,
        )
        .await;
    assert!(v["client"].get("site").is_none(), "{v}");
    assert!(
        v["notes"].to_string().contains("the site changes nothing"),
        "{v}"
    );
}

// REQ: FLT-005 (ADR-220) — a row of a top list lists every group its address gets at a site (the
// cluster's lists merge by address), not the one this node's site gives.
#[tokio::test]
async fn flt_005_a_top_list_row_lists_every_sites_group() {
    let n = node(HOMES);
    let backend = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    let (_, groups) = backend.client_labels(super::TopKind::Clients, "192.168.1.20");
    // (`tv` has no groups of its own.)
    assert_eq!(groups, ["pop1", "pop2", "default"]);
    let (_, groups) = backend.client_labels(super::TopKind::Clients, "172.16.0.5");
    assert_eq!(groups, ["default"]);
}

/// `GET /api/v1/stats/top?kind=clients&{query}` as `creds`.
async fn top_clients(
    n: &Node,
    creds: &super::local_access_tests::Creds,
    query: &str,
) -> serde_json::Value {
    let (s, v) = n
        .send(
            "GET",
            &format!("/api/v1/stats/top?kind=clients&limit=20&{query}"),
            creds,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{query}: {v}");
    v
}

/// The rows of a top list, by device name (else by key).
fn shown(v: &serde_json::Value) -> Vec<String> {
    v["items"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|i| {
            i["name"]
                .as_str()
                .or_else(|| i["key"].as_str())
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

// REQ: AGT-004, FLT-005 (ADR-220) — the last hour's top clients for a token restricted to a group follow
// the rule of the Clients page: a device with no groups of its own, at an address whose group depends
// on the site, is in no group's list (not in the first site's, whichever node answers); a device in
// one group at every site is in that group's. The rows say nothing of the other sites' groups.
#[tokio::test]
async fn agt_004_rolling_top_restricted_token_site_dependent_client_hidden() {
    use super::client_id_tests::{feed, v4};
    let n = node(HOMES);
    feed(
        &n,
        &[
            // `tv`: pop1 at home1, pop2 at home2, `default` anywhere else.
            (v4([192, 168, 1, 20]), 0, 5),
            // `tablet`: `kids` of its own, at every site.
            (v4([192, 168, 1, 21]), 0, 4),
            // In no network: `default` at every site.
            (v4([172, 16, 0, 5]), 0, 3),
        ],
    );
    let cases: [(&str, Vec<&str>); 4] = [
        ("pop1", vec![]),
        ("pop2", vec![]),
        ("kids", vec!["tablet"]),
        ("default", vec!["printer"]),
    ];
    for (group, sees) in cases {
        let agent = n.agent("analytics:read config:read", Some(group));
        let v = top_clients(&n, &agent, "hour=rolling").await;
        assert_eq!(shown(&v), sees, "a token for `{group}`: {v}");
        // Nothing names a group the token isn't for, for the rows it is given.
        for item in v["items"].as_array().unwrap() {
            let groups = item["groups"].as_array().unwrap();
            assert!(
                groups.iter().all(|x| x == "kids" || x == "default"),
                "`{group}`: {item}"
            );
        }
    }
    // Whoever may read every group reads the device with every site's group beside it.
    let v = top_clients(&n, &n.admin, "hour=rolling").await;
    assert_eq!(shown(&v), ["tv", "tablet", "printer"], "{v}");
    assert_eq!(
        v["items"][0]["groups"],
        serde_json::json!(["pop1", "pop2", "default"]),
        "{v}"
    );
    // The same for a group asked for by someone who isn't restricted: the group's list.
    let v = top_clients(&n, &n.admin, "hour=rolling&group=pop1").await;
    assert_eq!(shown(&v), Vec::<String>::new(), "{v}");
    let v = top_clients(&n, &n.admin, "hour=rolling&group=kids").await;
    assert_eq!(shown(&v), ["tablet"], "{v}");
}

// REQ: AGT-004, FLT-005, FLT-017 (ADR-220) — a Kubernetes workload with no group of its own is in the
// default of the site that answers (as a device nothing places is), and so is a device named by client
// ID with no groups: at a table where sites have defaults, such a row is in no group's list for a
// restricted token. A workload with a group of its own is in that group's list, at every site.
#[tokio::test]
async fn agt_004_rolling_top_restricted_token_site_default_workload_and_client_id() {
    use super::client_id_tests::{feed, v4};
    use wayline_policy::{GroupOrigin, Pod, Workload, WorkloadTable};
    let n = node(
        r#"
[cluster]
site = "home1"

[[group]]
name = "default"
lists = []

[[group]]
name = "home1-rest"
nodes = ["site:home1"]
lists = []

[[group]]
name = "home2-rest"
nodes = ["site:home2"]
lists = []

[[group]]
name = "apps"
lists = []

[[client]]
name = "phone"
match = ["id:fake-alpha-1"]
"#,
    );
    let workload = |name: &str, group: Option<&str>, pod: std::net::IpAddr| {
        let text = format!("ns/deploy/{name}");
        Workload {
            namespace: "ns".into(),
            kind: "deploy".into(),
            name: name.into(),
            key: wayline_telemetry::workload::key(&text),
            text: std::sync::Arc::from(text.as_str()),
            group: group.map(Into::into),
            origin: if group.is_some() {
                GroupOrigin::PodLabel
            } else {
                GroupOrigin::None
            },
            pods: vec![Pod {
                name: format!("{name}-1").into(),
                ips: vec![pod],
                deleted_s: None,
            }],
            labels: Vec::new(),
        }
    };
    let table = WorkloadTable::new(vec![
        workload("web", None, "10.42.0.7".parse().unwrap()),
        workload("api", Some("apps"), "10.42.0.8".parse().unwrap()),
    ]);
    // The analytics count a pod's queries under its workload's key, as the node installs them.
    let keys: wayline_telemetry::workload::Keys = table
        .keys()
        .into_iter()
        .map(|(ip, k)| (super::mapped(ip), k))
        .collect();
    n.src.pipeline.telemetry.set_workload_keys(Some(keys));
    n.src.pipeline.workloads.replace(table);
    feed(
        &n,
        &[
            (v4([10, 42, 0, 7]), 0, 3),
            (v4([10, 42, 0, 8]), 0, 2),
            // `phone`, the first device of the configuration, behind a proxy.
            (v4([10, 0, 0, 1]), 1, 1),
        ],
    );
    let cases: [(&str, Vec<&str>); 4] = [
        ("home1-rest", vec![]),
        ("home2-rest", vec![]),
        ("default", vec![]),
        ("apps", vec!["ns/deploy/api"]),
    ];
    for (group, sees) in cases {
        let agent = n.agent("analytics:read config:read", Some(group));
        let v = top_clients(&n, &agent, "hour=rolling").await;
        assert_eq!(shown(&v), sees, "a token for `{group}`: {v}");
    }
    // Everyone else reads each row with the groups it gets at each site.
    let v = top_clients(&n, &n.admin, "hour=rolling").await;
    assert_eq!(
        shown(&v),
        ["ns/deploy/web", "ns/deploy/api", "phone"],
        "{v}"
    );
    for i in [0_usize, 2] {
        assert_eq!(
            v["items"][i]["groups"],
            serde_json::json!(["home1-rest", "home2-rest", "default"]),
            "{v}"
        );
    }
    assert_eq!(v["items"][1]["groups"], serde_json::json!(["apps"]), "{v}");
}

// REQ: AGT-004, FLT-005 (ADR-220) — a row of a group's top list (the current hour) names that group
// for a device whose group depends on the site: a token for `pop1` is not told the same address is
// `pop2` at another site.
#[tokio::test]
async fn agt_004_group_top_row_names_only_the_group_asked_for() {
    use super::client_id_tests::{ev, v4};
    let n = node(HOMES);
    let hub = &n.src.pipeline.telemetry;
    let pop1 = n
        .src
        .pipeline
        .current()
        .policy
        .clients
        .group_id("pop1")
        .unwrap();
    let mut drainer = hub.drainer();
    let now = hub.ts_us(std::time::Instant::now());
    for i in 0..3 {
        let mut e = ev(v4([192, 168, 1, 20]), 0, now + i);
        e.group = pop1;
        hub.emit_query(&e, b"\x07example\x03com\x00");
    }
    hub.drain_once(&mut drainer);
    let agent = n.agent("analytics:read config:read", Some("pop1"));
    let v = top_clients(&n, &agent, "hour=current").await;
    assert_eq!(shown(&v), ["tv"], "{v}");
    assert_eq!(v["items"][0]["groups"], serde_json::json!(["pop1"]), "{v}");
    // Not restricted: the same list, as it was: every site's group.
    let v = top_clients(&n, &n.admin, "hour=current").await;
    assert_eq!(
        v["items"][0]["groups"],
        serde_json::json!(["pop1", "pop2", "default"]),
        "{v}"
    );
}
