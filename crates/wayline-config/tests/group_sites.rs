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

/// Two homes that reuse one address range, one group each.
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

// REQ: CLU-010, FLT-005 (ADR-220) — a configuration with groups and no `nodes` is shared as exactly the
// bytes the build before the key shared (so a replica one version behind still reads it, and every
// hash of it is what it was). `BEFORE` is what the last build without the key wrote for this
// configuration (taken from that build, not from this one).
#[test]
fn clu_010_groups_without_nodes_are_shared_as_the_build_before_shared_them() {
    const GROUPS: &str = r##"
[[group]]
name = "kids"
priority = 10
block_ttl = 120
networks = ["192.168.20.0/24", "fd00:20::/64"]
color = "#3b82f6"
safe_search = true
rebinding_protection = true
rebinding_allow = ["plex.direct"]
block_answer_ips = ["10.0.0.0/8"]
filter_aaaa = true

[[group.rewrite]]
domain = "tv.home.arpa"
answer = "192.168.20.5"

[[group]]
name = "guests"
networks = ["192.168.30.0/24"]

[[group]]
name = "plain"

[[client]]
name = "tv"
match = ["192.168.20.5"]
groups = ["kids"]
"##;
    const BEFORE: &str = r##"{"client":[{"groups":["kids"],"match":["192.168.20.5"],"name":"tv"}],"group":[{"block_answer_ips":["10.0.0.0/8"],"block_mode":"null_ip","block_ttl":120,"color":"#3b82f6","ede":"blocked","ede_text":true,"filter_aaaa":true,"name":"kids","networks":["192.168.20.0/24","fd00:20::/64"],"priority":10,"rebinding_allow":["plex.direct"],"rebinding_protection":true,"rewrite":[{"answer":"192.168.20.5","domain":"tv.home.arpa"}],"safe_search":true},{"block_mode":"null_ip","block_ttl":60,"ede":"blocked","ede_text":true,"name":"guests","networks":["192.168.30.0/24"],"priority":0},{"block_mode":"null_ip","block_ttl":60,"ede":"blocked","ede_text":true,"name":"plain","priority":0}]}"##;
    let cfg = load_str(GROUPS).unwrap().config;
    let now = serde_json::to_string(&wayline_config::shared::shared_part(&cfg)).unwrap();
    assert_eq!(now, BEFORE);
}

// REQ: FLT-005 (ADR-220) — the only selector is `site:` with a name.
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

// REQ: FLT-005 (ADR-220) — the same network in two groups: only for groups that all have site
// selectors, with sites that don't overlap.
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

// REQ: FLT-005 (ADR-220) — a group with `nodes` and no `networks` is the default of its sites:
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

// REQ: FLT-006, FLT-005 (ADR-183, ADR-220) — a site default says how the MAC addresses routers
// report identify devices there, while `router_macs` is on and a `[[client]]` is named by a MAC
// address (otherwise no router's MAC list identifies anything, and there is nothing to say).
#[test]
fn flt_006_site_default_with_router_macs_warns() {
    let cfg = |macs: bool, client: &str| {
        format!(
            "[clients]\nrouter_macs = {macs}\n\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n{client}"
        )
    };
    let by_mac = "\n[[client]]\nname = \"tv\"\nmatch = [\"aa:bb:cc:dd:ee:ff\"]\n";
    let w = warnings(&cfg(true, by_mac));
    assert!(
        w.iter().any(|m| m.starts_with("group[0]")
            && m.contains("MAC addresses that routers report identify devices only at the site of the router that listed them")
            && m.contains("list each site's networks in groups with `nodes`, or set `router_macs = false`")),
        "{w:?}"
    );
    let w = warnings(&cfg(false, by_mac));
    assert!(!w.iter().any(|m| m.contains("MAC addresses")), "{w:?}");
    // No device named by a MAC address: nothing a router's MAC list could identify.
    for client in [
        "",
        "\n[[client]]\nname = \"tv\"\nmatch = [\"192.168.9.9\"]\n",
        "\n[[client]]\nname = \"tv\"\nmatch = [\"id:tv-1\"]\n",
    ] {
        let w = warnings(&cfg(true, client));
        assert!(
            !w.iter().any(|m| m.contains("MAC addresses")),
            "{client}: {w:?}"
        );
    }
    // A group that lists networks isn't a site default.
    let w = warnings(&format!(
        "{TWO_HOMES}\n[clients]\nrouter_macs = true\n{by_mac}"
    ));
    assert!(!w.iter().any(|m| m.contains("site default")), "{w:?}");
}
