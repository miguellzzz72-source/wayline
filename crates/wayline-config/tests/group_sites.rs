//! FLT-005 (ADR-220) — `[[group]] nodes`: groups chosen by the site of the node that answers.
//! These tests check the configuration alone: what loads, what is refused, what is warned about.
#![allow(clippy::unwrap_used, clippy::panic)]

use wayline_config::{ConfigError, Loader};

fn load_str(toml: &str) -> Result<wayline_config::Loaded, Vec<ConfigError>> {
    Loader::new()
        .toml_str("test.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
}

fn errors(toml: &str) -> Vec<String> {
    match load_str(toml) {
        Err(e) => e.iter().map(ToString::to_string).collect(),
        Ok(_) => panic!("loaded, but was to be refused:\n{toml}"),
    }
}

fn warnings(toml: &str) -> Vec<String> {
    load_str(toml).unwrap_or_else(|e| panic!("{e:?}")).warnings
}

/// Two homes that reuse one private range, one group each.
const TWO_HOMES: &str = r#"
[[group]]
name = "pop1"
nodes = ["site:home1"]
networks = ["192.168.1.0/24"]

[[group]]
name = "pop2"
nodes = ["site:home2"]
networks = ["192.168.1.0/24"]
"#;

// REQ: FLT-005 (ADR-220) — a group takes `site:<name>` selectors, and writes none when it has none.
#[test]
fn flt_005_a_group_takes_site_selectors() {
    let c = load_str(TWO_HOMES).unwrap().config;
    let nodes = |i: usize| serde_json::to_value(&c.group[i]).unwrap()["nodes"].clone();
    assert_eq!(nodes(0), serde_json::json!(["site:home1"]));
    assert_eq!(nodes(1), serde_json::json!(["site:home2"]));
}

// REQ: FLT-005, CLU-010 (ADR-220) — `nodes` is not written for a group that has none, so the
// shared bytes of every existing configuration (and an older replica's view of them) don't change.
#[test]
fn clu_010_group_nodes_not_written_when_empty() {
    let c = load_str("[[group]]\nname = \"kids\"\n").unwrap().config;
    let json = serde_json::to_value(&c.group[0]).unwrap();
    assert!(json.get("nodes").is_none(), "{json}");
    let c = load_str(TWO_HOMES).unwrap().config;
    let json = serde_json::to_value(&c.group[0]).unwrap();
    assert_eq!(json["nodes"], serde_json::json!(["site:home1"]));
}

// REQ: FLT-005 (ADR-220, D1) — the only selector is `site:` with a name.
#[test]
fn flt_005_a_selector_must_be_a_site_with_a_name() {
    for bad in [
        "home1",
        "site:",
        "site: ",
        "site: home1",
        "site:home1 ",
        "node:abc123",
        "ephemeral",
        "",
    ] {
        let e = errors(&format!(
            "[[group]]\nname = \"g\"\nnodes = [\"{bad}\"]\nnetworks = [\"10.0.0.0/8\"]\n"
        ));
        assert!(
            e.iter()
                .any(|m| m.starts_with("group[0].nodes[0]") && m.contains("site:<name>")),
            "`{bad}`: {e:?}"
        );
    }
    let e = errors(
        "[[group]]\nname = \"g\"\nnodes = [\"site:a\", \"site:a\"]\nnetworks = [\"10.0.0.0/8\"]\n",
    );
    assert!(
        e.iter()
            .any(|m| m.starts_with("group[0].nodes[1]") && m.contains("twice")),
        "{e:?}"
    );
}

// REQ: FLT-005 (ADR-220, D5) — the same network in two groups: only for groups that have site
// selectors only, with sites that don't overlap.
#[test]
fn flt_005_same_network_allowed_only_for_disjoint_sites() {
    // Disjoint sites: fine.
    load_str(TWO_HOMES).unwrap();
    // A group with several sites and another with another site: fine.
    load_str(
        r#"
[[group]]
name = "a"
nodes = ["site:s1", "site:s2"]
networks = ["10.1.0.0/16"]

[[group]]
name = "b"
nodes = ["site:s3"]
networks = ["10.1.0.0/16"]
"#,
    )
    .unwrap();
    // One site in both: refused, naming the other group.
    let e = errors(
        r#"
[[group]]
name = "a"
nodes = ["site:s1", "site:s2"]
networks = ["10.1.0.0/16"]

[[group]]
name = "b"
nodes = ["site:s2"]
networks = ["10.1.0.0/16"]
"#,
    );
    assert!(
        e.iter().any(|m| m.starts_with("group[1].networks[0]")
            && m.contains("already a network of group `a`")),
        "{e:?}"
    );
    // A group without a selector shares a network with nobody: today's error, as before.
    let e = errors(
        r#"
[[group]]
name = "a"
networks = ["10.1.0.0/16"]

[[group]]
name = "b"
nodes = ["site:s3"]
networks = ["10.1.0.0/16"]
"#,
    );
    assert!(
        e.iter().any(|m| m.starts_with("group[1].networks[0]")
            && m.contains("already a network of group `a`")),
        "{e:?}"
    );
    // ...whichever of the two comes first.
    let e = errors(
        r#"
[[group]]
name = "b"
nodes = ["site:s3"]
networks = ["10.1.0.0/16"]

[[group]]
name = "a"
networks = ["10.1.0.0/16"]
"#,
    );
    assert!(
        e.iter().any(|m| m.starts_with("group[1].networks[0]")
            && m.contains("already a network of group `b`")),
        "{e:?}"
    );
}

// REQ: FLT-005 (ADR-220, D5) — a group with `nodes` and no `networks` is the default of its sites:
// one per site.
#[test]
fn flt_005_two_site_defaults_for_one_site_refused() {
    // One per site: fine.
    load_str(
        r#"
[[group]]
name = "home1"
nodes = ["site:home1"]

[[group]]
name = "home2"
nodes = ["site:home2"]
"#,
    )
    .unwrap();
    let e = errors(
        r#"
[[group]]
name = "x"
nodes = ["site:home1", "site:home2"]

[[group]]
name = "y"
nodes = ["site:home2"]
"#,
    );
    assert!(
        e.iter().any(|m| m.starts_with("group[1].nodes[0]")
            && m.contains("home2")
            && m.contains("already the default of")
            && m.contains("`x`")),
        "{e:?}"
    );
    // A group with networks beside a default for the same site is fine.
    load_str(
        r#"
[[group]]
name = "x"
nodes = ["site:home1"]

[[group]]
name = "y"
nodes = ["site:home1"]
networks = ["10.0.0.0/8"]
"#,
    )
    .unwrap();
}

// REQ: FLT-005 (ADR-220) — `default` is what nothing else places: it isn't limited to a site.
#[test]
fn flt_005_default_group_cannot_be_limited_to_a_site() {
    let e = errors("[[group]]\nname = \"default\"\nnodes = [\"site:home1\"]\n");
    assert!(
        e.iter()
            .any(|m| m.starts_with("group[0].nodes") && m.contains("`default`")),
        "{e:?}"
    );
}

// REQ: FLT-005 (ADR-220) — an address-keyed device inside a network that two groups list for
// different sites is the same device at every site: said, never refused.
#[test]
fn flt_005_reused_range_with_address_keyed_device_warns() {
    let with = |key: &str| {
        format!(
            "{TWO_HOMES}\n[[client]]\nname = \"tv\"\nmatch = [\"{key}\"]\ngroups = [\"pop1\"]\n"
        )
    };
    for key in ["192.168.1.20", "192.168.1.0/28", "192.168.0.0/16"] {
        let w = warnings(&with(key));
        assert!(
            w.iter().any(|m| m.starts_with("client[0].match[0]")
                && m.contains("192.168.1.0/24")
                && m.contains("every site")),
            "`{key}`: {w:?}"
        );
    }
    // Another network, a MAC, a client ID, or no reuse: nothing to say.
    for key in ["10.9.9.9", "aa:bb:cc:dd:ee:ff", "id:tv"] {
        let w = warnings(&with(key));
        assert!(
            !w.iter().any(|m| m.contains("every site")),
            "`{key}`: {w:?}"
        );
    }
    let w = warnings(
        "[[group]]\nname = \"pop1\"\nnodes = [\"site:home1\"]\nnetworks = [\"192.168.1.0/24\"]\n\n\
         [[client]]\nname = \"tv\"\nmatch = [\"192.168.1.20\"]\ngroups = [\"pop1\"]\n",
    );
    assert!(!w.iter().any(|m| m.contains("every site")), "{w:?}");
}

// REQ: FLT-006, FLT-005 (ADR-183, ADR-220) — a site default while `router_macs` is on says how the
// MAC addresses routers report identify devices there.
#[test]
fn flt_006_site_default_with_router_macs_warns() {
    let cfg = |macs: bool| {
        format!(
            "[clients]\nrouter_macs = {macs}\n\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n"
        )
    };
    let w = warnings(&cfg(true));
    assert!(
        w.iter().any(|m| m.starts_with("group[0]")
            && m.contains("MAC addresses that routers report identify devices only at the site of the router that listed them")),
        "{w:?}"
    );
    let w = warnings(&cfg(false));
    assert!(!w.iter().any(|m| m.contains("MAC addresses")), "{w:?}");
    // A group that lists networks isn't a site default.
    let w = warnings(&format!("{TWO_HOMES}\n[clients]\nrouter_macs = true\n"));
    assert!(!w.iter().any(|m| m.contains("site default")), "{w:?}");
}
