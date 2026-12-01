//! FLT-005, OBS-024 (ADR-220) — a table built for one site can say what the others would give:
//! the Clients page, `explain` and the change simulator read groups for sites that aren't this
//! node's.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::net::IpAddr;

use wayline_policy::{ClientTable, Neighbors, Workloads};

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

fn names(t: &ClientTable, addr: &str) -> Vec<String> {
    let id = t.identify(
        ip(addr),
        None,
        None,
        &Neighbors::default(),
        Workloads::none(),
    );
    t.group_names(id).iter().map(ToString::to_string).collect()
}

const HOMES: &str = r#"
[[group]]
name = "pop1"
nodes = ["site:home1"]
networks = ["192.168.1.0/24"]

[[group]]
name = "pop2"
nodes = ["site:home2"]
networks = ["192.168.1.0/24"]
"#;

// REQ: FLT-005, OBS-024 (ADR-220) — the table can say what each site gives an address (the
// Clients page, `explain` and the simulator ask for it), and that it depends on the site.
#[test]
fn flt_005_a_table_says_what_every_site_gives_an_address() {
    let cfg = format!("{HOMES}\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n");
    let t = table("office", &cfg);
    assert!(t.site_scoped());
    assert_eq!(t.sites(), ["home1", "home2"]);
    let at = |addr: &str, site: Option<&str>| -> String {
        t.groups()[usize::from(t.address_group_at(ip(addr), site))]
            .name
            .to_string()
    };
    assert_eq!(at("192.168.1.20", Some("home1")), "pop1");
    assert_eq!(at("192.168.1.20", Some("home2")), "pop2");
    assert_eq!(at("192.168.1.20", None), "default");
    // Outside the reused range, home1 has its default.
    assert_eq!(at("172.16.0.9", Some("home1")), "home1");
    assert_eq!(at("172.16.0.9", Some("home2")), "default");
    assert!(t.depends_on_site(ip("192.168.1.20")));
    assert!(t.depends_on_site(ip("172.16.0.9")));
    // A table with no site selector never depends on the site.
    let plain = table(
        "home1",
        "[[group]]\nname = \"iot\"\nnetworks = [\"10.0.0.0/8\"]\n",
    );
    assert!(!plain.site_scoped());
    assert!(!plain.depends_on_site(ip("10.1.1.1")));
    assert!(!plain.depends_on_site(ip("8.8.8.8")));
}

// REQ: FLT-005, OBS-024 (ADR-220) — the table a node has for its own site, seen as another site's.
#[test]
fn flt_005_a_table_can_be_seen_from_another_site() {
    let t = table("home1", HOMES);
    assert_eq!(names(&t, "192.168.1.20"), ["pop1"]);
    let two = t.at_site("home2");
    assert_eq!(two.site(), "home2");
    assert_eq!(names(&two, "192.168.1.20"), ["pop2"]);
    // The first one is unchanged, and both have the same groups in the same order.
    assert_eq!(names(&t, "192.168.1.20"), ["pop1"]);
    assert_eq!(t.groups().len(), two.groups().len());
}

// REQ: FLT-005, AGT-004 (ADR-220) — what a device nothing else places gets (a Kubernetes workload
// with no group, a device named by client ID with none) is the default of the site, so a read that
// has no address to ask about can still say what each site gives it.
#[test]
fn flt_005_what_nothing_places_is_the_default_of_each_site() {
    let cfg = format!("{HOMES}\n[[group]]\nname = \"home1\"\nnodes = [\"site:home1\"]\n");
    let t = table("office", &cfg);
    let name = |g: u16| t.groups()[usize::from(g)].name.to_string();
    assert_eq!(name(t.unplaced_group_at(Some("home1"))), "home1");
    assert_eq!(name(t.unplaced_group_at(Some(" home1 "))), "home1");
    assert_eq!(name(t.unplaced_group_at(Some("home2"))), "default");
    assert_eq!(name(t.unplaced_group_at(None)), "default");
    assert_eq!(name(t.unplaced_group_at(Some(""))), "default");
    let by_site: Vec<(Option<String>, String)> = t
        .unplaced_groups_by_site()
        .into_iter()
        .map(|(s, g)| (s.map(str::to_owned), name(g)))
        .collect();
    assert_eq!(
        by_site,
        [
            (Some("home1".to_owned()), "home1".to_owned()),
            (Some("home2".to_owned()), "default".to_owned()),
            (None, "default".to_owned()),
        ]
    );
    assert!(t.unplaced_depends_on_site());
    // Groups with networks only: what nothing places is `default` at every site.
    let no_defaults = table("home1", HOMES);
    assert!(!no_defaults.unplaced_depends_on_site());
    // And with no selector at all.
    let plain = table(
        "home1",
        "[[group]]\nname = \"iot\"\nnetworks = [\"10.0.0.0/8\"]\n",
    );
    assert!(!plain.unplaced_depends_on_site());
    assert_eq!(plain.unplaced_groups_by_site().len(), 1);
}

// REQ: FLT-005, OBS-024 (ADR-220) — an identity made at another site and used with the table the
// masks were built for: nothing placed it, so it is pinned to the group its site gives it.
#[test]
fn flt_005_an_identity_from_another_site_is_pinned_to_its_group() {
    let cfg = format!("{HOMES}\n[[group]]\nname = \"home2\"\nnodes = [\"site:home2\"]\n");
    let mine = table("home1", &cfg);
    let theirs = mine.at_site("home2");
    let id = theirs.identify(
        ip("172.16.0.9"),
        None,
        None,
        &Neighbors::default(),
        Workloads::none(),
    );
    // Nothing places the address: `net` is empty, as `identify` leaves it...
    assert_eq!(id.net, None);
    // ...and `pin` says which group that means, in the numbers every node shares.
    let pinned = theirs.pin(id);
    let g = pinned.net.expect("pinned");
    assert_eq!(&*mine.groups()[usize::from(g)].name, "home2");
    assert_eq!(
        mine.group_names(pinned)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["home2"]
    );
    // An identity that has a group stays as it is.
    let placed = theirs.identify(
        ip("192.168.1.9"),
        None,
        None,
        &Neighbors::default(),
        Workloads::none(),
    );
    assert_eq!(theirs.pin(placed), placed);
}
