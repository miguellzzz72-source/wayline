// REQ: FLT-005, CLU-002, OBS-015 (ADR-220) — what a node reads and says about the site it announces:
// the identity file is opened only while a group has `nodes`, and only for the one file that holds
// the site; what is said in the log (once each) and in the Cluster page's check is said only while
// a group has `nodes`; a site is matched without the spaces at its ends, and a member's site is
// shown up to 64 characters. Driven through `site_scope`'s functions with a log subscriber; every
// site name and address here is made up.

/// A configuration whose data directory is `dir`, with `site` as `[cluster] site` and `groups` after.
fn config_in(dir: &std::path::Path, site: &str, groups: &str) -> wayline_config::Config {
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

/// Two groups that reuse one range, one for each of the sites `a` and `b`.
fn two_sites(a: &str, b: &str) -> String {
    format!(
        "\n[[group]]\nname = \"g-{a}\"\nnodes = [\"site:{a}\"]\nnetworks = [\"192.168.1.0/24\"]\n\n[[group]]\nname = \"g-{b}\"\nnodes = [\"site:{b}\"]\nnetworks = [\"192.168.1.0/24\"]\n"
    )
}

/// What `f` logged: level and message.
fn logged(f: impl FnOnce()) -> Vec<(tracing::Level, String)> {
    let seen = super::local_access_tests::Seen::default();
    tracing::subscriber::with_default(seen.subscriber(), f);
    seen.0.lock().unwrap().clone()
}

fn warned(lines: &[(tracing::Level, String)], part: &str) -> usize {
    lines
        .iter()
        .filter(|(l, m)| *l == tracing::Level::WARN && m.contains(part))
        .count()
}

// REQ: FLT-005, CLU-002, OBS-015 (ADR-220) — a health read opens the node's cluster identity only
// while a group has `nodes`; a read that fails is said once (not hidden), and the node goes on with
// its `[cluster] site`.
#[test]
fn flt_005_the_site_is_read_only_while_a_group_has_nodes_and_a_failed_read_is_said() {
    use crate::site_scope::reasons;
    let dir = tempfile::tempdir().unwrap();
    let cluster = dir.path().join("cluster");
    std::fs::create_dir_all(&cluster).unwrap();
    std::fs::write(cluster.join("cluster.json"), "{ not json").unwrap();
    let plain = config_in(dir.path(), "alpha1", "\n[[group]]\nname = \"kids\"\n");
    let used = config_in(dir.path(), "alpha1", &two_sites("alpha1", "alpha2"));
    let (plain_t, used_t) = (
        wayline_policy::ClientTable::from_config(&plain),
        wayline_policy::ClientTable::from_config(&used),
    );
    // No group has `nodes`: nothing is read, so nothing could fail.
    let lines = logged(|| assert_eq!(reasons(&plain, &plain_t).len(), 0));
    assert!(lines.is_empty(), "{lines:?}");
    // A group has: the read fails, which is said once however often health is read.
    let lines = logged(|| {
        assert_eq!(reasons(&used, &used_t).len(), 0);
        assert_eq!(reasons(&used, &used_t).len(), 0);
    });
    assert_eq!(
        warned(&lines, "can't read the site this node announces"),
        1,
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|(_, m)| m.contains("cluster.json")),
        "{lines:?}"
    );
}

// REQ: FLT-005, CLU-002, OBS-015 (ADR-220) — the site a node announces is read from `cluster.json`
// alone: without the key and the certificates beside it, a site that differs from `[cluster] site`
// is still found, and still the one the groups follow.
#[test]
fn flt_005_a_site_that_differs_is_found_without_the_nodes_key_and_certificates() {
    use crate::site_scope::{announced, reasons};
    use wayline_cluster::node::{Identity, dir_of};
    let dir = tempfile::tempdir().unwrap();
    Identity::init(
        dir.path(),
        "lab",
        vec!["https://127.0.0.1:7443".to_owned()],
        "beta1",
    )
    .unwrap();
    for f in ["node.key", "node.crt", "ca.crt"] {
        let _ = std::fs::remove_file(dir_of(dir.path()).join(f));
    }
    let cfg = config_in(dir.path(), "beta2", &two_sites("beta1", "beta2"));
    let clients = wayline_policy::ClientTable::from_config(&cfg);
    assert_eq!(announced(&cfg), "beta1");
    let r = reasons(&cfg, &clients);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0].code, "site_differs");
}

// REQ: FLT-005, CLU-002 (ADR-220) — a site that differs from `[cluster] site` is said in the log
// (once) only while a group has `nodes`: a cluster that never uses them has nothing to hear about.
#[test]
fn flt_005_a_site_that_differs_is_said_only_while_a_group_has_nodes() {
    use crate::site_scope::note;
    use wayline_cluster::node::Identity;
    let dir = tempfile::tempdir().unwrap();
    Identity::init(
        dir.path(),
        "lab",
        vec!["https://127.0.0.1:7443".to_owned()],
        "gamma1",
    )
    .unwrap();
    let plain = config_in(dir.path(), "gamma2", "\n[[group]]\nname = \"kids\"\n");
    let used = config_in(dir.path(), "gamma2", &two_sites("gamma1", "gamma3"));
    let (plain_t, used_t) = (
        wayline_policy::ClientTable::from_config(&plain),
        wayline_policy::ClientTable::from_config(&used),
    );
    let lines = logged(|| note(&plain, &plain_t, false, &[]));
    assert_eq!(warned(&lines, "announces site"), 0, "{lines:?}");
    let lines = logged(|| {
        note(&used, &used_t, false, &[]);
        note(&used, &used_t, false, &[]);
    });
    assert_eq!(warned(&lines, "announces site `gamma1`"), 1, "{lines:?}");
}

// REQ: FLT-005, CLU-002 (ADR-220) — the primary says a site no member announces only when its
// registry lists a member besides itself (one that has just started hasn't heard from the others),
// and says it once.
#[test]
fn flt_005_a_missing_site_is_said_when_the_registry_lists_other_members() {
    use crate::site_scope::note;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path(), "delta1", &two_sites("delta1", "delta2"));
    let clients = wayline_policy::ClientTable::from_config(&cfg);
    let said =
        |lines: &[(tracing::Level, String)]| warned(lines, "no member of the cluster announces");
    // The registry lists this node only: the others may not have joined yet.
    let lines = logged(|| note(&cfg, &clients, true, &["delta1".to_owned()]));
    assert_eq!(said(&lines), 0, "{lines:?}");
    // A replica doesn't know every member, so it says nothing.
    let members = ["delta1".to_owned(), "delta3".to_owned()];
    let lines = logged(|| note(&cfg, &clients, false, &members));
    assert_eq!(said(&lines), 0, "{lines:?}");
    // Another member, at another site: `delta2` has none; said once.
    let lines = logged(|| {
        note(&cfg, &clients, true, &members);
        note(&cfg, &clients, true, &members);
    });
    assert_eq!(said(&lines), 1, "{lines:?}");
    assert!(lines.iter().any(|(_, m)| m.contains("delta2")), "{lines:?}");
}

// REQ: FLT-005 (ADR-220) — the Cluster page's check for a site no node announces says what an
// ephemeral pod that left does.
#[test]
fn flt_005_the_check_for_a_missing_site_says_what_an_ephemeral_pod_does() {
    use wayline_api::model::ClusterNode;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path(), "eps1", &two_sites("eps1", "eps2"));
    let nodes = [ClusterNode {
        site: "eps1".to_owned(),
        ..ClusterNode::default()
    }];
    let c = crate::site_scope::check(&cfg, &nodes, true).unwrap();
    assert!(!c.ok, "{c:?}");
    let fix = c.fix.unwrap();
    assert!(
        fix.contains("An ephemeral pod that left can make a site vanish until it is replaced"),
        "{fix}"
    );
}

// REQ: FLT-005 (ADR-220) — a site is matched without the spaces at its ends where it is read (a
// selector has none), and a member's site is shown up to 64 characters in a check.
#[test]
fn flt_005_a_site_is_matched_trimmed_and_a_members_site_is_shown_cut() {
    use wayline_api::model::ClusterNode;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_in(dir.path(), "zeta1 ", &two_sites("zeta1", "zeta2"));
    assert_eq!(crate::site_scope::announced(&cfg), "zeta1");
    let node = |site: &str| ClusterNode {
        site: site.to_owned(),
        ..ClusterNode::default()
    };
    let c = crate::site_scope::check(&cfg, &[node("zeta1 "), node(" zeta2")], true).unwrap();
    assert!(c.ok && c.summary.contains("each has a node"), "{c:?}");
    let long = "x".repeat(200);
    let c =
        crate::site_scope::check(&cfg, &[node("zeta1"), node("zeta2"), node(&long)], true).unwrap();
    assert!(c.summary.contains(&"x".repeat(63)), "{c:?}");
    assert!(!c.summary.contains(&"x".repeat(64)), "{c:?}");
}
