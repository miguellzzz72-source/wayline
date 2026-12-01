//! REQ: FLT-005, CLU-002 (ADR-220) — the site a node's groups follow: the one it announces.
//!
//! A `[[group]]` with `nodes = ["site:<name>"]` applies at the nodes of that site. A node's site
//! is the one it announces to the cluster (the one recorded when it created or joined the cluster:
//! sent in its Hello, shown by `GET /api/v1/cluster`, the one rollouts and `scope=site:` match);
//! a node that is standalone, or hasn't joined yet, has its own `[cluster] site`. The groups are
//! decided when the policy is built (`ClientTable::for_site`), so nothing here runs per query.
//!
//! This module also says when that goes wrong without being invalid: a site that differs from
//! `[cluster] site`, a `site:` that no node has, a node that no group selects.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use wayline_api::model::{ClusterCheck, ClusterNode, HealthReason};
use wayline_config::Config;
use wayline_policy::ClientTable;
use tracing::{info, warn};

/// The site this node announces: the one its cluster identity records, else (standalone, or not
/// joined yet) its `[cluster] site`. Read when a policy is built, never on the query path.
pub(crate) fn announced(cfg: &Config) -> String {
    registered(cfg).unwrap_or_else(|| cfg.cluster.site.to_string())
}

/// The site recorded in this node's cluster identity, if it has one.
fn registered(cfg: &Config) -> Option<String> {
    wayline_cluster::node::Identity::load(Path::new(cfg.node.data_dir.as_str()))
        .ok()
        .flatten()
        .map(|id| id.meta.site)
}

/// `(announced, configured)` when a node's `[cluster] site` says another site than the one it
/// announces: the site is fixed when the node creates or joins the cluster, and changing the
/// setting afterwards doesn't change it.
pub(crate) fn mismatch(cfg: &Config) -> Option<(String, String)> {
    let announced = registered(cfg)?;
    (announced != cfg.cluster.site.as_str()).then(|| (announced, cfg.cluster.site.to_string()))
}

/// Whether a policy built for `built_for` has to be built again: the site this node announces is
/// another one now (it created or joined the cluster after the policy was built).
pub(crate) fn stale(built_for: &str, cfg: &Config) -> bool {
    announced(cfg) != built_for
}

/// The sites the groups' selectors name, sorted.
pub(crate) fn named(cfg: &Config) -> BTreeSet<String> {
    cfg.group
        .iter()
        .flat_map(|g| g.nodes.iter())
        .filter_map(|n| wayline_config::group_site(n.as_str()))
        .map(str::to_owned)
        .collect()
}

/// REQ: FLT-005, CLU-002 (ADR-220) — the health reason a node has while its groups follow another
/// site than its `[cluster] site` says: `site_differs`.
pub(crate) fn reasons(cfg: &Config, clients: &ClientTable) -> Vec<HealthReason> {
    let (true, Some((announced, configured))) = (clients.site_scoped(), mismatch(cfg)) else {
        return Vec::new();
    };
    vec![site_differs(&announced, &configured)]
}

/// The reason itself (also made by the tests that hold every reason to its documentation).
pub(crate) fn site_differs(announced: &str, configured: &str) -> HealthReason {
    crate::health::with(
        crate::health::reason(
            crate::health::DEGRADED,
            "site_differs",
            format!(
                "announces site `{announced}` to the cluster, but `[cluster] site` says `{configured}`: groups with `nodes` follow `{announced}`, the site it announced when it joined"
            ),
            "#/cluster",
        ),
        [
            ("announced", announced.into()),
            ("configured", configured.into()),
        ],
    )
}

/// REQ: FLT-005 (ADR-220) — the Cluster page's check of the sites groups name: a `site:` that no
/// node announces (the primary says so: no device gets that group), and nodes whose site no group
/// selects (their devices get the groups without `nodes`, and `default`). `None` while no group
/// has a selector.
pub(crate) fn check(cfg: &Config, nodes: &[ClusterNode], primary: bool) -> Option<ClusterCheck> {
    let named = named(cfg);
    if named.is_empty() {
        return None;
    }
    let have: BTreeSet<&str> = nodes
        .iter()
        .map(|n| n.site.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let unknown: Vec<&str> = if primary {
        named
            .iter()
            .map(String::as_str)
            .filter(|s| !have.contains(s))
            .collect()
    } else {
        Vec::new()
    };
    let unselected: Vec<&str> = have
        .iter()
        .copied()
        .filter(|s| !named.contains(*s))
        .collect();
    let list = |v: &[&str]| {
        v.iter()
            .map(|s| format!("`{s}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let sites = named
        .iter()
        .map(|s| format!("`{s}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let (summary, fix) = if !unknown.is_empty() {
        (
            format!(
                "Groups name sites no node announces: {}: no device gets those groups",
                list(&unknown)
            ),
            Some("Correct the `site:` selector, or start a node at that site: a node's site is its `[cluster] site` as it was when it created or joined the cluster.".to_owned()),
        )
    } else if !unselected.is_empty() {
        (
            format!(
                "Groups name sites {sites}; no group selects {}: devices there get the groups without `nodes`, and `default`",
                list(&unselected)
            ),
            None,
        )
    } else {
        (
            format!("Groups name sites {sites}, and each has a node"),
            None,
        )
    };
    Some(ClusterCheck {
        id: "group_sites".into(),
        ok: unknown.is_empty(),
        summary,
        fix,
    })
}

/// A version as `0.9.0-edge.447` or `0.8.1` reads: the numbers of its core, and the dot-separated
/// parts after the first `-` (none for a release). `None` for anything else (`dev`).
fn parse_version(v: &str) -> Option<([u64; 3], Option<Vec<String>>)> {
    let v = v.trim().trim_start_matches('v');
    let v = v.split('+').next().unwrap_or(v);
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p.split('.').map(str::to_owned).collect::<Vec<_>>())),
        None => (v, None),
    };
    let mut n = core.split('.').map(|p| p.parse::<u64>().ok());
    let nums = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some((nums, pre))
}

/// Whether version `first` comes before `second` (semantic versioning: a build of a version comes
/// before its release, and `edge.9` before `edge.10`); `None` when either isn't a version.
fn older(first: &str, second: &str) -> Option<bool> {
    let ((core_1, pre_1), (core_2, pre_2)) = (parse_version(first)?, parse_version(second)?);
    if core_1 != core_2 {
        return Some(core_1 < core_2);
    }
    Some(match (pre_1, pre_2) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(left), Some(right)) => {
            // Numbers come before words, as semantic versioning has it.
            let part = |text: &str| match text.parse::<u64>() {
                Ok(number) => (false, number, String::new()),
                Err(_) => (true, 0, text.to_owned()),
            };
            left.iter()
                .map(|s| part(s))
                .lt(right.iter().map(|s| part(s)))
        }
    })
}

/// REQ: FLT-005, CLU-010 (ADR-220) — the members that would refuse a version of the shared
/// configuration that sets `nodes`: those on an earlier version than this node's (an older node
/// refuses an unknown key and keeps serving its last version), and those whose version can't be
/// compared with it. A witness runs no DNS and reads no groups. `members`: `(label, version,
/// witness)`.
pub(crate) fn members_that_refuse_nodes(
    members: &[(String, String, bool)],
    ours: &str,
) -> Vec<String> {
    members
        .iter()
        .filter(|(_, _, witness)| !witness)
        .filter(|(_, version, _)| older(version, ours).unwrap_or(version != ours))
        .map(|(label, version, _)| format!("{label} (version {version})"))
        .collect()
}

/// REQ: FLT-005, CLU-010 (ADR-220) — the warning a write that sets `nodes` gets while a member
/// runs an earlier version: it names them. `None` when the write sets no `nodes`, or no member is
/// on an earlier version, or this node isn't in a cluster.
pub(crate) fn nodes_warning(src: &crate::http::Sources, sets_nodes: bool) -> Option<String> {
    if !sets_nodes {
        return None;
    }
    let c = src.cluster.as_ref()?;
    let registry = c.identity.registry();
    let members: Vec<(String, String, bool)> = c
        .members()
        .into_iter()
        .map(|m| {
            let witness = registry.iter().any(|r| r.node_id == m.node_id && r.witness);
            let label = if m.site.is_empty() {
                m.node_id.clone()
            } else {
                format!("{} (site {})", m.node_id, m.site)
            };
            (label, m.version, witness)
        })
        .collect();
    nodes_warning_for(&members, crate::build_info::VERSION)
}

/// [`nodes_warning`] for these members.
pub(crate) fn nodes_warning_for(members: &[(String, String, bool)], ours: &str) -> Option<String> {
    let refusing = members_that_refuse_nodes(members, ours);
    (!refusing.is_empty()).then(|| {
        format!(
            "`nodes` isn't known to {}: a node on an earlier version refuses the configuration that sets it and keeps serving its last version (the Cluster page shows it behind); set it once every node runs this version",
            refusing.join(", ")
        )
    })
}

/// Says each line once while the process runs.
fn said(line: &str) -> bool {
    static SAID: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut said = SAID
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // A set that grew this far has been told something new every time: stop remembering.
    if said.len() >= 64 {
        said.clear();
    }
    said.insert(line.to_owned())
}

/// REQ: FLT-005, CLU-002 (ADR-220) — what the node says in its log when a policy is built (at
/// start, and on each reload), each once: a site that differs from `[cluster] site`; groups with
/// `nodes` where none selects this node's site; and, on the primary, a `site:` no member has
/// (`members`: the sites of the cluster's registry, this node's included).
pub(crate) fn note(cfg: &Config, clients: &ClientTable, primary: bool, members: &[String]) {
    if let Some((announced, configured)) = mismatch(cfg)
        && said(&format!("differs {announced} {configured}"))
    {
        warn!(
            announced = %announced,
            configured = %configured,
            "cluster: this node announces site `{announced}` (set when it created or joined the cluster), but `[cluster] site` says `{configured}`: groups with `nodes` follow `{announced}`; to change the site, leave the cluster and join again"
        );
    }
    if clients.site_scoped()
        && !clients.selects_site(clients.site())
        && said(&format!("unselected {}", clients.site()))
    {
        info!(
            site = %clients.site(),
            "groups: groups with `nodes` select other sites ({}); none selects this node's site `{}`, so its devices get the groups without `nodes`, and `default`",
            clients.sites().join(", "),
            clients.site()
        );
    }
    if primary {
        let have: BTreeSet<&str> = members.iter().map(String::as_str).collect();
        let unknown: Vec<String> = named(cfg)
            .into_iter()
            .filter(|s| !have.contains(s.as_str()))
            .collect();
        if !unknown.is_empty() && said(&format!("unknown {}", unknown.join(","))) {
            warn!(
                "groups: `nodes` names site(s) no member of the cluster announces: {}; devices at those sites get no group from them",
                unknown.join(", ")
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path, site: &str, groups: &str) -> Config {
        let text = format!(
            "[node]\ndata_dir = \"{}\"\n\n[cluster]\nsite = \"{site}\"\n{groups}",
            dir.display()
        );
        wayline_config::Loader::new()
            .toml_str("t.toml", &text)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap_or_else(|e| panic!("{e:?}"))
            .config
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

    // REQ: FLT-005, CLU-002 (ADR-220, D2) — a node's groups follow the site it announces, which is
    // known once it has a cluster identity; before that, its `[cluster] site`.
    #[test]
    fn flt_005_the_policy_follows_the_announced_site_when_it_becomes_known() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "home1", HOMES);
        assert_eq!(announced(&cfg), "home1", "no identity yet");
        let (_, policy) = crate::server::build_candidate(&cfg).unwrap();
        assert_eq!(policy.clients.site(), "home1");
        assert!(!stale("home1", &cfg));
        // The node creates the cluster at a site its configuration doesn't say (`cluster init
        // --site`): the policy built before that is stale, and the next one follows the identity.
        wayline_cluster::node::Identity::init(
            dir.path(),
            "lab",
            vec!["https://127.0.0.1:7443".to_owned()],
            "home2",
        )
        .unwrap();
        assert!(stale("home1", &cfg));
        assert_eq!(announced(&cfg), "home2");
        let (_, policy) = crate::server::build_candidate(&cfg).unwrap();
        assert_eq!(policy.clients.site(), "home2");
        assert!(!stale("home2", &cfg));
    }

    // REQ: FLT-005, CLU-002 (ADR-220, condition 1) — a node that changed `[cluster] site` after it
    // joined announces the site it joined with: one value everywhere, and the difference is said
    // in the node's health, in the Cluster page's check, and (once) in its log.
    #[test]
    fn flt_005_a_site_changed_after_joining_is_reported_and_one_value_is_used() {
        let dir = tempfile::tempdir().unwrap();
        wayline_cluster::node::Identity::init(
            dir.path(),
            "lab",
            vec!["https://127.0.0.1:7443".to_owned()],
            "home1",
        )
        .unwrap();
        // Restarted with another `[cluster] site`.
        let cfg = config(dir.path(), "home2", HOMES);
        assert_eq!(announced(&cfg), "home1");
        assert_eq!(
            mismatch(&cfg),
            Some(("home1".to_owned(), "home2".to_owned()))
        );
        let (_, policy) = crate::server::build_candidate(&cfg).unwrap();
        // The selector that matches is the announced one, not the configured one.
        assert_eq!(policy.clients.site(), "home1");
        let reasons = reasons(&cfg, &policy.clients);
        assert_eq!(reasons.len(), 1, "{reasons:?}");
        assert_eq!(reasons[0].code, "site_differs");
        assert_eq!(reasons[0].level, "degraded");
        assert!(reasons[0].summary.contains("home1") && reasons[0].summary.contains("home2"));
        // No difference, nothing to say; and with no site selector there is no reason either.
        let same = config(dir.path(), "home1", HOMES);
        let (_, p) = crate::server::build_candidate(&same).unwrap();
        assert_eq!(mismatch(&same), None);
        assert_eq!(reasons_of(&same, &p), vec![]);
        let plain = config(dir.path(), "home2", "");
        let (_, p) = crate::server::build_candidate(&plain).unwrap();
        assert!(mismatch(&plain).is_some());
        assert_eq!(reasons_of(&plain, &p), vec![], "no group has a selector");
    }

    fn reasons_of(cfg: &Config, p: &crate::pipeline::Policy) -> Vec<HealthReason> {
        reasons(cfg, &p.clients)
    }

    fn node(site: &str) -> ClusterNode {
        ClusterNode {
            site: site.to_owned(),
            ..ClusterNode::default()
        }
    }

    // REQ: FLT-005 (ADR-220, condition 5) — the Cluster page says when a `site:` has no node
    // (on the primary: it knows the members), and which nodes no group selects.
    #[test]
    fn flt_005_a_site_no_node_has_and_a_node_no_group_selects_are_noted() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "home1", HOMES);
        let both = [node("home1"), node("home2")];
        let c = check(&cfg, &both, true).unwrap();
        assert!(c.ok, "{c:?}");
        assert!(c.summary.contains("`home1`, `home2`"), "{c:?}");
        // A misspelled site: nobody has it.
        let typo = config(
            dir.path(),
            "home1",
            &HOMES.replace("site:home2", "site:hom2"),
        );
        let c = check(&typo, &both, true).unwrap();
        assert!(!c.ok, "{c:?}");
        assert!(c.summary.contains("`hom2`") && c.fix.is_some(), "{c:?}");
        // A replica doesn't know every member: it doesn't say.
        assert!(check(&typo, &both, false).unwrap().ok);
        // A node at a site no group selects.
        let extra = [node("home1"), node("home2"), node("k8s")];
        let c = check(&cfg, &extra, true).unwrap();
        assert!(
            c.ok && c.summary.contains("no group selects `k8s`"),
            "{c:?}"
        );
        // No selector, no check.
        assert!(check(&config(dir.path(), "home1", ""), &both, true).is_none());
    }

    // REQ: FLT-005, CLU-010 (ADR-220, condition 4) — a version compares as semantic versioning has it,
    // and a version that isn't one compares with nothing.
    #[test]
    fn clu_010_versions_compare_as_semantic_versions() {
        for (a, b) in [
            ("0.8.1", "0.9.0-edge.447"),
            ("0.9.0-edge.9", "0.9.0-edge.10"),
            ("0.9.0-edge.446", "0.9.0-edge.447"),
            ("0.9.0-edge.447", "0.9.0"),
            ("0.9.0", "0.10.0"),
            ("v0.8.1+abc", "0.9.0-edge.1"),
        ] {
            assert_eq!(older(a, b), Some(true), "{a} < {b}");
            assert_eq!(older(b, a), Some(false), "{b} < {a}");
        }
        assert_eq!(older("0.9.0-edge.447", "0.9.0-edge.447"), Some(false));
        assert_eq!(older("dev", "0.9.0"), None);
        assert_eq!(older("0.9.0", "dev"), None);
        assert_eq!(older("0.9", "0.9.0"), None);
    }

    // REQ: FLT-005, CLU-010 (ADR-220, condition 4) — a write that sets `nodes` is warned about while a
    // member that votes or serves runs an earlier version: it names them. A witness, the same and a
    // later version aren't named; a version that can't be compared with ours is (if it differs).
    #[test]
    fn clu_010_a_write_that_sets_nodes_names_the_members_on_an_earlier_version() {
        let m = |label: &str, version: &str, witness: bool| {
            (label.to_owned(), version.to_owned(), witness)
        };
        let members = [
            m("a (site home1)", "0.8.1", false),
            m("b (site home2)", "0.9.0-edge.446", false),
            m("c (site home2)", "0.9.0-edge.447", false),
            m("d", "0.8.0", true),
            m("e", "dev", false),
            m("f", "0.9.0", false),
        ];
        let w = nodes_warning_for(&members, "0.9.0-edge.447").unwrap();
        for named in [
            "a (site home1) (version 0.8.1)",
            "b (site home2)",
            "e (version dev)",
        ] {
            assert!(w.contains(named), "{named}: {w}");
        }
        for not in ["c (site", "d (", "f (version"] {
            assert!(!w.contains(not), "{not}: {w}");
        }
        // Everyone on this version or later, or a lone node: nothing to say.
        assert_eq!(nodes_warning_for(&members[2..4], "0.9.0-edge.447"), None);
        assert_eq!(nodes_warning_for(&[], "0.9.0-edge.447"), None);
    }

    // The log says each thing once.
    #[test]
    fn flt_005_a_note_is_said_once() {
        let line = "once-a-process-test-line";
        assert!(said(line));
        assert!(!said(line));
    }
}
