// REQ: FLT-005, FLT-013, AGT-004 (ADR-220) — what the API says about groups when a group's `nodes`
// makes them depend on the site of the node that answers: the Groups page shows the selectors, the
// Clients page lists the groups of every site (never the entry node's alone), `explain` answers for
// the site asked (and says which, and lists every site's group when they differ), and a top list's
// row lists every group its address gets at a site. Driven through the real routes, sign-in and
// backend (the harness of `local_access_tests`); every address here is made up.

use axum::http::StatusCode;

use super::local_access_tests::Node;

/// Two homes that reuse `192.168.1.0/24`; this node (`home1`) is one of them.
const HOMES: &str = r#"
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
