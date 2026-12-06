// REQ: FLT-005, API-002 (ADR-220) — writing a group with `nodes` through the API: the dry run shows
// the plan and stores nothing, the write stores it and the configuration in force has it, a node
// that isn't in a cluster has no member to warn about, and a selector or a network the configuration
// check refuses is refused with the check's own words. Driven through the real routes, sign-in and
// backend (the harness of `local_access_tests`); every name and address here is made up.

use axum::http::StatusCode;

use super::local_access_tests::Node;
use super::site_tests::{HOMES, node};

// REQ: FLT-005, API-002 (ADR-220) — a group with `nodes` is written through the API as any group is.
#[tokio::test]
async fn flt_005_a_group_with_nodes_is_written_through_the_api() {
    let n = node(HOMES);
    let body = serde_json::json!({
        "nodes": ["site:home3"],
        "networks": ["192.168.3.0/24"],
        "lists": []
    });
    let stored = |n: &Node| {
        crate::managed::entries(n.auth.state())
            .groups
            .iter()
            .any(|(k, _)| k == "home3")
    };
    let (s, v) = n
        .put("/api/v1/groups/home3", &n.admin, true, body.clone())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["after"]["nodes"],
        serde_json::json!(["site:home3"]),
        "{v}"
    );
    assert!(!stored(&n), "a dry run stores nothing");
    assert!(
        !v["warnings"].to_string().contains("isn't known to"),
        "no cluster, no member to name: {v}"
    );
    let (s, v) = n.put("/api/v1/groups/home3", &n.admin, false, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(stored(&n));
    super::local_access_tests::apply(&n.src);
    let cfg = n.src.config.load();
    let g = cfg
        .group
        .iter()
        .find(|g| g.name.as_str() == "home3")
        .expect("the group is in the configuration in force");
    assert_eq!(
        g.nodes
            .iter()
            .map(wayline_config::SafeString::as_str)
            .collect::<Vec<_>>(),
        ["site:home3"]
    );
}

// REQ: FLT-005, API-002 (ADR-220) — a selector the configuration check refuses is refused by the
// write with the check's own words, naming the field, and nothing is stored; so is a network a group
// for the same site already has.
#[tokio::test]
async fn flt_005_a_bad_selector_is_refused_by_the_write_with_the_checks_words() {
    let n = node(HOMES);
    for bad in ["site:", "home1", "site: home1", "node:abc"] {
        let (s, v) = n
            .put(
                "/api/v1/groups/bad",
                &n.admin,
                false,
                serde_json::json!({"nodes": [bad], "networks": ["10.9.0.0/16"]}),
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "`{bad}`: {v}");
        let detail = v["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(".nodes[0]") && detail.contains("site:<name>"),
            "`{bad}`: {v}"
        );
    }
    let (s, v) = n
        .put(
            "/api/v1/groups/again",
            &n.admin,
            false,
            serde_json::json!({"nodes": ["site:home1"], "networks": ["192.168.1.0/24"]}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(
        v["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("already a network of group `pop1`"),
        "{v}"
    );
    let stored = crate::managed::entries(n.auth.state());
    assert!(
        stored
            .groups
            .iter()
            .all(|(k, _)| k != "bad" && k != "again")
    );
}
