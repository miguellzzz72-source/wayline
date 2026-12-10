//! REQ: FLT-005, CLU-002 (ADR-220) — the site a node's groups follow: the one it announces.
//!
//! A `[[group]]` with `nodes = ["site:<name>"]` applies at the nodes of that site. A node's site
//! is the one it announces to the cluster (the one recorded when it created or joined the cluster:
//! sent in its Hello, shown by `GET /api/v1/cluster`, the one rollouts and `scope=site:` match);
//! a node that is standalone, or hasn't joined yet, has its own `[cluster] site`. The groups are
//! decided when the policy is built (`ClientTable::for_site`), so nothing here runs per query.
//!
//! This module also says when that goes wrong without being invalid: a site that differs from
//! `[cluster] site`, a `site:` that no node has, a node that no group selects, and an empty
//! `WAYLINE_CLUSTER_SITE` (ADR-233).

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock, PoisonError};

use wayline_api::model::{ClusterCheck, ClusterNode, HealthReason};
use wayline_config::Config;
use wayline_policy::ClientTable;
use tracing::{info, warn};

/// The site this node announces: the one its cluster identity records, else (standalone, or not
/// joined yet) its `[cluster] site`; without a space at either end, which no selector has. Read when
/// a policy is built, never on the query path. The identity is opened only while a group has `nodes`:
/// the site matters to no one else.
pub(crate) fn announced(cfg: &Config) -> String {
    let recorded = cfg
        .group
        .iter()
        .any(|g| !g.nodes.is_empty())
        .then(|| registered(cfg))
        .flatten();
    recorded
        .unwrap_or_else(|| cfg.cluster.site.to_string())
        .trim()
        .to_owned()
}

/// The site recorded in this node's cluster identity, if it has one. The one file that holds it is
/// read, nothing else; a read that fails is said (once) and the node goes on with its
/// `[cluster] site`, as a node with no identity does.
fn registered(cfg: &Config) -> Option<String> {
    match wayline_cluster::node::registered_site(Path::new(cfg.node.data_dir.as_str())) {
        Ok(site) => site,
        Err(e) => {
            if said(&format!("identity {e}")) {
                warn!(
                    "cluster: can't read the site this node announces ({e}); groups with `nodes` follow `[cluster] site` until it can be read"
                );
            }
            None
        }
    }
}

/// `(announced, configured)` when a node's `[cluster] site` says another site than the one it
/// announces: the site is fixed when the node creates or joins the cluster, and changing the
/// setting afterwards doesn't change it.
pub(crate) fn mismatch(cfg: &Config) -> Option<(String, String)> {
    let announced = registered(cfg)?;
    (announced != cfg.cluster.site.as_str()).then(|| (announced, cfg.cluster.site.to_string()))
}

/// Whether a policy built for `built_for` has to be built again: the site this node announces is
/// another one than the one it was built for. The identity is made when the node creates or joins
/// the cluster, which happens while it starts (or by the offline command, followed by a restart):
/// a policy built a moment before it has the site of `[cluster] site`. Nothing in a running node
/// writes the identity, so this is a guard for that start-up, not a watch.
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
    // Nothing is read unless a group has `nodes`: the site matters to no one else.
    if !clients.site_scoped() {
        return Vec::new();
    }
    match mismatch(cfg) {
        Some((announced, configured)) => vec![site_differs(&announced, &configured)],
        None => Vec::new(),
    }
}

/// REQ: CLU-009 (ADR-233) — read once: a process's environment doesn't change.
pub(crate) fn site_env() -> wayline_config::SiteEnv {
    static ENV: OnceLock<wayline_config::SiteEnv> = OnceLock::new();
    *ENV.get_or_init(wayline_config::SiteEnv::from_process)
}

/// REQ: CLU-009 (ADR-233, ADR-234) — `site_empty` while `WAYLINE_CLUSTER_SITE` is empty, or
/// unset where required.
pub(crate) fn env_reasons(env: wayline_config::SiteEnv, cfg: &Config) -> Vec<HealthReason> {
    if env.fell_back() {
        vec![site_empty(&announced(cfg), env.required)]
    } else {
        Vec::new()
    }
}

/// The reason itself (also made by the tests that hold every reason to its documentation).
pub(crate) fn site_empty(site: &str, required: bool) -> HealthReason {
    let summary = if required {
        format!(
            "WAYLINE_CLUSTER_SITE is unset or empty and a site is required: it announces site `{site}`, from `[cluster] site`, but is not ready"
        )
    } else {
        format!(
            "WAYLINE_CLUSTER_SITE is empty: its site is `{site}`, from `[cluster] site`, and its devices get that site's groups"
        )
    };
    crate::health::with(
        crate::health::reason(crate::health::DEGRADED, "site_empty", summary, "#/cluster"),
        [
            ("required", if required { "true" } else { "false" }.into()),
            ("site", site.into()),
        ],
    )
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
        .map(|n| n.site.trim())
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
    // A member says its own site: only so much of it is shown.
    let list = |v: &[&str]| {
        v.iter()
            .map(|s| format!("`{}`", shown(s)))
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
            Some("Correct the `site:` selector, or start a node at that site: a node's site is its `[cluster] site` as it was when it created or joined the cluster. An ephemeral pod that left can make a site vanish until it is replaced.".to_owned()),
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

/// Whether version `first` comes before `second`, in the order the update and the rolling upgrade
/// use (`wayline_api::update_api::version_key`: a build of a version before its release, `edge.9`
/// before `edge.10`); `None` when either isn't a version that order knows (a `dev` build).
fn older(first: &str, second: &str) -> Option<bool> {
    use wayline_api::update_api::version_key;
    Some(version_key(first)? < version_key(second)?)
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
    nodes_warning_for(&cluster_members(src)?, crate::build_info::VERSION)
}

/// REQ: UPS-013, CLU-010 (ADR-264) — the warning a write that sets a group's `backup` gets while a
/// member runs an earlier version, whatever way the write came (the web UI, the API, an agent's
/// plan: they all end in the one planning step): it names them. `None` when the write sets no
/// `backup`, or no member is on an earlier version, or this node isn't in a cluster.
pub(crate) fn backup_warning(src: &crate::http::Sources, sets_backup: bool) -> Option<String> {
    if !sets_backup {
        return None;
    }
    backup_warning_for(&cluster_members(src)?, crate::build_info::VERSION)
}

/// `(label, version, witness)` of the cluster's members as this node sees them; `None` outside a
/// cluster.
fn cluster_members(src: &crate::http::Sources) -> Option<Vec<(String, String, bool)>> {
    let c = src.cluster.as_ref()?;
    let registry = c.identity.registry();
    Some(
        c.members()
            .into_iter()
            .map(|m| {
                let witness = registry.iter().any(|r| r.node_id == m.node_id && r.witness);
                let label = if m.site.is_empty() {
                    m.node_id.clone()
                } else {
                    format!("{} (site {})", m.node_id, shown(&m.site))
                };
                (label, m.version, witness)
            })
            .collect(),
    )
}

/// A site a member announced, as much of it as is shown in a warning or a check: a member says its
/// own site, and the text goes into what an operator reads.
fn shown(site: &str) -> String {
    const MAX: usize = 64;
    if site.chars().count() <= MAX {
        site.to_owned()
    } else {
        let mut cut: String = site.chars().take(MAX - 1).collect();
        cut.push('…');
        cut
    }
}

/// REQ: FLT-005 (ADR-220) — the warning for a write whose group names sites that no member of the
/// cluster announces now (`sites`: what its selectors name): its devices get no group from it until
/// a node joins at that site. `None` when it names none, or nothing is missing, or this node isn't in
/// a cluster.
pub(crate) fn unknown_sites_warning(
    src: &crate::http::Sources,
    sites: &[String],
) -> Option<String> {
    if sites.is_empty() {
        return None;
    }
    let c = src.cluster.as_ref()?;
    let have: Vec<String> = c.identity.registry().into_iter().map(|n| n.site).collect();
    unknown_sites_warning_for(sites, &have)
}

/// [`unknown_sites_warning`] for the sites the members announce (`have`).
pub(crate) fn unknown_sites_warning_for(sites: &[String], have: &[String]) -> Option<String> {
    let have: BTreeSet<&str> = have.iter().map(|s| s.trim()).collect();
    let missing: Vec<String> = sites
        .iter()
        .filter(|s| !have.contains(s.as_str()))
        .map(|s| format!("`{s}`"))
        .collect();
    (!missing.is_empty()).then(|| {
        format!(
            "no node of the cluster announces site {} now: a group with `nodes` applies at the sites its selectors name, so its devices get no group from it until a node joins at that site",
            missing.join(", ")
        )
    })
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

/// [`backup_warning`] for these members (the same ones that refuse `nodes`: the members on an earlier
/// version than this node's, or whose version can't be compared with it; a witness reads no groups).
pub(crate) fn backup_warning_for(members: &[(String, String, bool)], ours: &str) -> Option<String> {
    let refusing = members_that_refuse_nodes(members, ours);
    (!refusing.is_empty()).then(|| {
        format!(
            "`backup` isn't known to {}: a node on an earlier version refuses the shared configuration that sets it, keeps serving its last version and takes none of the changes made after it (the Cluster page shows it behind); set it once every node runs this version, and remove it before a node is rolled back",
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
/// start, and on each reload), each once, and only while a group has `nodes`: a site that differs
/// from `[cluster] site`; groups with `nodes` where none selects this node's site; and, on the
/// primary, a `site:` no member has (`members`: the sites of the cluster's registry, this node's
/// included). The last needs a registry that lists another member: a cluster whose members haven't
/// connected yet (a controller that just started) isn't told that a site is missing, and the
/// Cluster page's check, read live, says it as soon as it's true.
pub(crate) fn note(cfg: &Config, clients: &ClientTable, primary: bool, members: &[String]) {
    if !clients.site_scoped() {
        return;
    }
    if let Some((announced, configured)) = mismatch(cfg)
        && said(&format!("differs {announced} {configured}"))
    {
        warn!(
            announced = %announced,
            configured = %configured,
            "cluster: this node announces site `{announced}` (set when it created or joined the cluster), but `[cluster] site` says `{configured}`: groups with `nodes` follow `{announced}`; to change the site, leave the cluster and join again"
        );
    }
    if !clients.selects_site(clients.site()) && said(&format!("unselected {}", clients.site())) {
        info!(
            site = %clients.site(),
            "groups: groups with `nodes` select other sites ({}); none selects this node's site `{}`, so its devices get the groups without `nodes`, and `default`",
            clients.sites().join(", "),
            clients.site()
        );
    }
    if primary && members.len() > 1 {
        let have: BTreeSet<&str> = members.iter().map(|s| s.trim()).collect();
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

    // REQ: CLU-009 (ADR-233, ADR-234) — `site_empty` only while the site variable is empty, or
    // unset where required, with the site the node uses; no group needs `nodes` for it.
    #[test]
    fn clu_009_the_site_variable_says_when_the_node_fell_back() {
        use wayline_config::SiteEnv;
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "edge", "");
        let env = |vars: &[(&str, &str)]| SiteEnv::from_vars(vars.iter().copied());
        assert!(env_reasons(env(&[]), &cfg).is_empty(), "no variable");
        assert!(
            env_reasons(env(&[("WAYLINE_CLUSTER_SITE", "space")]), &cfg).is_empty(),
            "a site from the variable"
        );
        let r = env_reasons(env(&[("WAYLINE_CLUSTER_SITE", "")]), &cfg);
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].code.as_str(), r[0].level.as_str()),
            ("site_empty", "degraded")
        );
        assert_eq!(r[0].params.get("site"), Some(&"edge".into()));
        assert_eq!(r[0].params.get("required"), Some(&"false".into()));
        assert!(r[0].summary.contains("`edge`"), "{}", r[0].summary);
        let r = env_reasons(env(&[("WAYLINE_CLUSTER_SITE_REQUIRED", "true")]), &cfg);
        assert_eq!(r[0].params.get("required"), Some(&"true".into()));
        assert!(r[0].summary.contains("not ready"), "{}", r[0].summary);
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

    // REQ: FLT-005, CLU-002 (ADR-220) — a node's groups follow the site it announces, which is known
    // once it has a cluster identity; before that, its `[cluster] site`.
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

    // REQ: FLT-005, CLU-002 (ADR-220) — a node that changed `[cluster] site` after it joined
    // announces the site it joined with: one value everywhere, and the difference is said in the
    // node's health, and (once) in its log.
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

    // REQ: FLT-005 (ADR-220) — the Cluster page says when a `site:` has no node (on the primary: it
    // knows the members), and which nodes no group selects.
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

    // REQ: FLT-005, CLU-010 (ADR-220) — versions compare in the order the update and the rolling
    // upgrade use, and a version that order doesn't know compares with nothing.
    #[test]
    fn clu_010_versions_compare_as_semantic_versions() {
        for (a, b) in [
            ("0.8.1", "0.9.0-edge.447"),
            ("0.9.0-edge.9", "0.9.0-edge.10"),
            ("0.9.0-edge.446", "0.9.0-edge.447"),
            ("0.9.0-edge.447", "0.9.0"),
            ("0.9.0", "0.10.0"),
        ] {
            assert_eq!(older(a, b), Some(true), "{a} < {b}");
            assert_eq!(older(b, a), Some(false), "{b} < {a}");
        }
        assert_eq!(older("0.9.0-edge.447", "0.9.0-edge.447"), Some(false));
        assert_eq!(older("dev", "0.9.0"), None);
        assert_eq!(older("0.9.0", "dev"), None);
        assert_eq!(older("0.9", "0.9.0"), None);
        assert_eq!(older("v0.8.1+abc", "0.9.0-edge.1"), None);
    }

    // REQ: FLT-005, CLU-010 (ADR-220) — a write that sets `nodes` is warned about while a member that
    // votes or serves runs an earlier version: it names them. A witness, the same and a later
    // version aren't named; a version that can't be compared with ours is (if it differs), a `dev`
    // build among them.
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

    // REQ: UPS-013, CLU-010 (ADR-264) — a write that sets a group's `backup` is warned about while a
    // member runs an earlier version: it names them and says to remove the key before a rollback; a
    // witness, the same version and a later one aren't named; and a write that sets no `backup`,
    // or a node that is in no cluster, gets no warning at all (the same rule as `nodes`).
    #[test]
    fn clu_010_a_write_that_sets_backup_names_the_members_on_an_earlier_version() {
        let m = |label: &str, version: &str, witness: bool| {
            (label.to_owned(), version.to_owned(), witness)
        };
        let members = [
            m("a", "0.11.0", false),
            m("b (site home2)", "0.12.0-edge.3", false),
            m("c", "0.12.0-edge.4", false),
            m("d", "0.8.0", true),
        ];
        let w = backup_warning_for(&members, "0.12.0-edge.4").unwrap();
        assert!(w.starts_with("`backup` isn't known to "), "{w}");
        assert!(w.contains("a (version 0.11.0)"), "{w}");
        assert!(w.contains("b (site home2) (version 0.12.0-edge.3)"), "{w}");
        assert!(!w.contains("c ("), "{w}");
        assert!(!w.contains("d ("), "a witness reads no groups: {w}");
        assert!(w.contains("before a node is rolled back"), "{w}");
        assert_eq!(backup_warning_for(&members[2..], "0.12.0-edge.4"), None);
        assert_eq!(backup_warning_for(&[], "0.12.0-edge.4"), None);
    }

    // REQ: FLT-005 (ADR-220) — a write whose group names a site no member announces is warned about,
    // naming the sites; one that names only sites with a member isn't, and nor is one with no
    // selector. A member's site with a space at its end counts as the site without it.
    #[test]
    fn flt_005_a_write_naming_a_site_no_member_has_is_warned() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        let have = s(&["home1", "home2 "]);
        assert_eq!(
            unknown_sites_warning_for(&s(&["home1", "home2"]), &have),
            None
        );
        assert_eq!(unknown_sites_warning_for(&[], &have), None);
        let w = unknown_sites_warning_for(&s(&["home1", "home3", "home4"]), &have).unwrap();
        assert!(
            w.contains("`home3`, `home4`") && !w.contains("`home1`"),
            "{w}"
        );
    }

    // REQ: FLT-005 (ADR-220) — what a member says of its site is shown up to 64 characters.
    #[test]
    fn flt_005_a_members_site_is_cut_where_it_is_shown() {
        assert_eq!(shown("home1"), "home1");
        let long = "x".repeat(200);
        let cut = shown(&long);
        assert_eq!(cut.chars().count(), 64, "{cut}");
        assert!(cut.starts_with("xxx") && cut.ends_with('…'));
        assert_eq!(shown(&"y".repeat(64)), "y".repeat(64));
    }

    // The log says each thing once.
    #[test]
    fn flt_005_a_note_is_said_once() {
        let line = "once-a-process-test-line";
        assert!(said(line));
        assert!(!said(line));
    }
}
