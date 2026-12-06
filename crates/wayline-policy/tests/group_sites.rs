//! FLT-005 (ADR-220) — a group chosen by the site of the node that answers: the table is built for
//! one site, once; `identify` is the same code as ever.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::net::IpAddr;
use std::sync::Arc;

use wayline_policy::{
    ClientTable, GroupOrigin, IdSource, Identity, Neighbors, Pod, Workload, WorkloadTable,
    Workloads,
};

/// A configuration for a node of `site`, with `rest` after its `[cluster]` section.
fn table(site: &str, rest: &str) -> ClientTable {
    let text = format!("[cluster]\nsite = \"{site}\"\n{rest}");
    let cfg = wayline_config::Loader::new()
        .toml_str("t.toml", &text)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap_or_else(|e| panic!("{e:?}"))
        .config;
    ClientTable::from_config(&cfg)
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap_or_else(|e| panic!("`{s}`: {e}"))
}

fn who(t: &ClientTable, addr: &str) -> (Identity, Vec<String>) {
    let id = t.identify(
        ip(addr),
        None,
        None,
        &Neighbors::default(),
        Workloads::none(),
    );
    let names = t.group_names(id).iter().map(ToString::to_string).collect();
    (id, names)
}

fn names(t: &ClientTable, addr: &str) -> Vec<String> {
    who(t, addr).1
}

/// Two homes that reuse `192.168.1.0/24`, and a group no site selects.
const HOMES: &str = r#"
[[group]]
name = "pop1"
nodes = ["site:home1"]
networks = ["192.168.1.0/24"]

[[group]]
name = "pop2"
nodes = ["site:home2"]
networks = ["192.168.1.0/24"]

[[group]]
name = "kids"
priority = 10
"#;

// REQ: FLT-005 (ADR-220) — the reused range gets the group of the site of the node that answers.
#[test]
fn flt_005_reused_range_at_two_sites_gets_two_groups() {
    let one = table("home1", HOMES);
    let two = table("home2", HOMES);
    assert_eq!(names(&one, "192.168.1.20"), ["pop1"]);
    assert_eq!(names(&two, "192.168.1.20"), ["pop2"]);
    // A node of another site has neither: the address is in no network group there.
    let other = table("office", HOMES);
    assert_eq!(names(&other, "192.168.1.20"), ["default"]);
    // A node with no site at all matches no selector.
    let none = table("", HOMES);
    assert_eq!(names(&none, "192.168.1.20"), ["default"]);
    // The group is the one the query log stores: its number is the same on every node.
    assert_eq!(
        one.network_group(ip("192.168.1.20"))
            .map(|g| one.groups()[usize::from(g)].name.to_string()),
        Some("pop1".to_owned())
    );
}

// REQ: FLT-005 (ADR-220) — a node's site is matched without the spaces at its ends: a selector never
// has them, so a site recorded with one still reaches its groups; nothing stored changes.
#[test]
fn flt_005_a_site_is_matched_without_the_spaces_at_its_ends() {
    let t = table("home1 ", HOMES);
    assert_eq!(t.site(), "home1");
    assert_eq!(names(&t, "192.168.1.20"), ["pop1"]);
    assert!(t.selects_site(" home1"));
    assert!(!t.selects_site(" "));
    let two = t.at_site(" home2 ");
    assert_eq!(two.site(), "home2");
    assert_eq!(names(&two, "192.168.1.20"), ["pop2"]);
    let at = |site: &str| t.address_group_at(ip("192.168.1.20"), Some(site));
    assert_eq!(at("home1"), at(" home1 "));
    assert_ne!(at("home1"), at("home2"));
}

// REQ: FLT-005 (ADR-220) — `nodes` and `networks` are ANDed.
#[test]
fn flt_005_site_selector_and_networks_must_both_match() {
    let cfg = r#"
[[group]]
name = "lab"
nodes = ["site:home1"]
networks = ["10.5.0.0/16"]
"#;
    let one = table("home1", cfg);
    let two = table("home2", cfg);
    assert_eq!(names(&one, "10.5.1.1"), ["lab"]);
    // Right network, wrong site.
    assert_eq!(names(&two, "10.5.1.1"), ["default"]);
    // Right site, wrong network.
    assert_eq!(names(&one, "10.6.1.1"), ["default"]);
}

// REQ: FLT-005 (ADR-220) — a group with only `nodes` is the default of its site, the step before
// `default`: after a device's own groups and the network groups.
#[test]
fn flt_005_site_only_group_is_the_step_before_default() {
    let cfg = r#"
[[group]]
name = "home1"
nodes = ["site:home1"]

[[group]]
name = "iot"
networks = ["192.168.2.0/24"]
"#;
    let one = table("home1", cfg);
    let two = table("home2", cfg);
    // Nothing places it: the site's default.
    assert_eq!(names(&one, "172.16.0.9"), ["home1"]);
    assert_eq!(names(&two, "172.16.0.9"), ["default"]);
    // A network group is more specific than the site's default.
    assert_eq!(names(&one, "192.168.2.9"), ["iot"]);
    assert_eq!(names(&two, "192.168.2.9"), ["iot"]);
}

// REQ: FLT-005 (ADR-220) — a device with groups of its own has them at every site.
#[test]
fn flt_005_device_with_own_groups_wins_at_every_site() {
    let cfg = format!(
        "{HOMES}\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n\n\
         [[client]]\nname = \"tablet\"\nmatch = [\"192.168.1.40\"]\ngroups = [\"kids\"]\n\n\
         [[client]]\nname = \"tv\"\nmatch = [\"192.168.1.41\"]\n"
    );
    for site in ["home1", "home2", "office"] {
        let t = table(site, &cfg);
        assert_eq!(names(&t, "192.168.1.40"), ["kids"], "{site}");
    }
    // A named device with no groups of its own takes the group its site gives its address.
    assert_eq!(names(&table("home1", &cfg), "192.168.1.41"), ["pop1"]);
    assert_eq!(names(&table("home2", &cfg), "192.168.1.41"), ["pop2"]);
    assert_eq!(names(&table("office", &cfg), "192.168.1.41"), ["default"]);
}

// REQ: FLT-005, OBS-005 (ADR-050, ADR-220) — no group is ever left out of the table: the numbers the
// query log and the per-group statistics are kept under are the same on every node.
#[test]
fn flt_005_group_indices_equal_on_every_node() {
    let cfg = format!("{HOMES}\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n");
    let order = |site: &str| -> Vec<String> {
        table(site, &cfg)
            .groups()
            .iter()
            .map(|g| g.name.to_string())
            .collect()
    };
    let one = order("home1");
    assert_eq!(one, ["pop1", "pop2", "kids", "home1", "default"]);
    assert_eq!(one, order("home2"));
    assert_eq!(one, order("office"));
    assert_eq!(one, order(""));
}

// REQ: FLT-005 (ADR-220) — a site's default is not a network match: an address no
// network group claims has no network group at a site with a default either (the change simulator
// keeps the group a device was logged with by that), and `identify` says so.
#[test]
fn flt_005_site_default_is_not_a_network_match() {
    let cfg = r#"
[[group]]
name = "home1"
nodes = ["site:home1"]
"#;
    let t = table("home1", cfg);
    let (id, groups) = who(&t, "172.16.0.9");
    assert_eq!(id.net, None);
    assert_eq!(id.client, None);
    assert_eq!(id.source, IdSource::Default);
    assert_eq!(groups, ["home1"]);
    assert_eq!(t.network_group(ip("172.16.0.9")), None);
    // The group named `default` is still the one for what can't be attributed to any device.
    assert_eq!(
        &*t.groups()[usize::from(t.default_group_id())].name,
        "default"
    );
}

// REQ: FLT-017, FLT-005 (ADR-150, ADR-220) — a Kubernetes workload with no group of its own, at a
// site that has a default, gets that default, as any device nothing places does.
#[test]
fn flt_017_workload_without_group_at_a_site() {
    let cfg = r#"
[[group]]
name = "home1"
nodes = ["site:home1"]

[[group]]
name = "apps"
"#;
    let pod = ip("10.42.0.7");
    let workload = |group: Option<&str>| Workload {
        namespace: "ns".into(),
        kind: "deploy".into(),
        name: "web".into(),
        text: Arc::from("ns/deploy/web"),
        key: [7; 16],
        group: group.map(Into::into),
        origin: if group.is_some() {
            GroupOrigin::PodLabel
        } else {
            GroupOrigin::None
        },
        pods: vec![Pod {
            name: "web-1".into(),
            ips: vec![pod],
            deleted_s: None,
        }],
        labels: Vec::new(),
    };
    let on = |site: &str, group: Option<&str>| {
        let t = table(site, cfg);
        let wl = Workloads::default();
        wl.replace(WorkloadTable::new(vec![workload(group)]));
        let id = t.identify(pod, None, None, &Neighbors::default(), &wl);
        assert_eq!(id.source, IdSource::Workload);
        t.group_names(id)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    assert_eq!(on("home1", None), ["home1"]);
    assert_eq!(on("home2", None), ["default"]);
    // A group of its own wins at every site.
    assert_eq!(on("home1", Some("apps")), ["apps"]);
    assert_eq!(on("home2", Some("apps")), ["apps"]);
}
