//! UPS-013 (ADR-264): `[[upstream_group]] backup` in configuration: validation, and what a cluster
//! shares and withholds.
#![allow(clippy::unwrap_used)]

use wayline_config::{Config, ConfigError, Loader, SafeString};

fn load_str(toml: &str) -> Result<wayline_config::Loaded, Vec<ConfigError>> {
    Loader::new()
        .toml_str("test.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
}

/// Three upstreams and a `default` group over `a` and `b`, plus what `extra` adds.
fn with(extra: &str) -> String {
    format!(
        "[[upstream]]\nname = \"a\"\nurl = \"udp://192.0.2.1\"\n\
         [[upstream]]\nname = \"b\"\nurl = \"udp://192.0.2.2\"\n\
         [[upstream]]\nname = \"pub\"\nurl = \"tls://192.0.2.3\"\n\
         [[upstream]]\nname = \"mine\"\nurl = \"udp://10.0.0.1\"\nnode_only = true\n\
         [[upstream]]\nname = \"sub\"\nurl = \"udp://192.0.2.4\"\necs = \"client\"\n\
         {extra}"
    )
}

fn errors(toml: &str) -> Vec<(String, String)> {
    load_str(toml)
        .unwrap_err()
        .into_iter()
        .map(|e| (e.path, e.message))
        .collect()
}

/// REQ: UPS-013 (ADR-264) — the key reads, keeps its order, and is not written while empty.
#[test]
fn ups_013_backup_is_read_in_order_and_not_written_when_empty() {
    let cfg = load_str(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nbackup = [\"pub\"]\n",
    ))
    .unwrap()
    .config;
    let g = &cfg.upstream_group[0];
    assert_eq!(
        g.backup.iter().map(SafeString::as_str).collect::<Vec<_>>(),
        ["pub"]
    );
    let json = serde_json::to_value(g).unwrap();
    assert_eq!(json["backup"], serde_json::json!(["pub"]));

    let plain = load_str(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\n",
    ))
    .unwrap()
    .config;
    let json = serde_json::to_value(&plain.upstream_group[0]).unwrap();
    assert!(json.get("backup").is_none(), "{json}");
}

/// REQ: UPS-013 (ADR-264) — every name must be an upstream.
#[test]
fn ups_013_backup_names_must_exist() {
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"pub\", \"ghost\"]\n",
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].0, "upstream_group[0].backup[1]");
    assert!(errs[0].1.contains("unknown upstream `ghost`"), "{errs:?}");
}

/// REQ: UPS-013 (ADR-264) — a name is listed once.
#[test]
fn ups_013_backup_names_must_not_repeat() {
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"pub\", \"b\", \"pub\"]\n",
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].0, "upstream_group[0].backup[2]");
    assert!(errs[0].1.contains("listed twice"), "{errs:?}");
}

/// REQ: UPS-013 (ADR-264) — a member of the group can't be its backup (it would be asked as a member),
/// but a member of another group can, and a backup may serve several groups.
#[test]
fn ups_013_a_backup_is_not_a_member_of_the_same_group() {
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nbackup = [\"b\"]\n",
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].0, "upstream_group[0].backup[0]");
    assert!(
        errs[0].1.contains("already a member of this group"),
        "{errs:?}"
    );

    let ok = with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"b\", \"pub\"]\n\
         [[upstream_group]]\nname = \"other\"\nmembers = [\"b\"]\nbackup = [\"pub\"]\n",
    );
    assert!(load_str(&ok).is_ok());
}

/// REQ: UPS-013, CLU-006 (ADR-264) — a shared group can't name a `node_only` backup (other nodes
/// don't have it); a node-only group can; the members' own rules (`parallel_fanout` counts members
/// only, a group still needs one) are as before.
#[test]
fn ups_013_backup_node_only_rules() {
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"mine\"]\n",
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].0, "upstream_group[0].backup[0]");
    assert!(errs[0].1.contains("node_only"), "{errs:?}");

    assert!(
        load_str(&with(
            "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"mine\"]\nnode_only = true\n",
        ))
        .is_ok()
    );

    // A backup is not a member: two members and a fanout of 2 is fine, a fanout of 3 is not, even
    // with backups to make three.
    let ok = with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nstrategy = \"parallel\"\nparallel_fanout = 2\nbackup = [\"pub\"]\n",
    );
    assert!(load_str(&ok).is_ok());
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nstrategy = \"parallel\"\nparallel_fanout = 3\nbackup = [\"pub\"]\n",
    ));
    assert_eq!(errs[0].0, "upstream_group[0].parallel_fanout", "{errs:?}");
}

/// REQ: UPS-013, DNS-015 (ADR-264) — an upstream that sends clients' subnets can't be a backup (it
/// would send them to a resolver that is asked only while the members are benched, and put the
/// whole group's answers on per-subnet cache keys for good); it is fine as a member.
#[test]
fn ups_013_ecs_client_is_refused_on_a_backup() {
    let errs = errors(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"sub\"]\n",
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].0, "upstream_group[0].backup[0]");
    assert!(errs[0].1.contains("ecs = \"client\""), "{errs:?}");
    assert!(
        load_str(&with(
            "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"sub\"]\n"
        ))
        .is_ok()
    );
}

/// REQ: UPS-013, CLU-010 (ADR-264) — a node that doesn't know the key refuses it, and a group
/// without backups is written as before, so a rolling upgrade is safe until the key is set: the
/// shared part of a configuration with no backup carries no `backup` anywhere.
#[test]
fn clu_010_backup_empty_is_not_shared() {
    let cfg = load_str(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\n",
    ))
    .unwrap()
    .config;
    let shared = serde_json::to_string(&wayline_config::shared::shared_part(&cfg)).unwrap();
    assert!(!shared.contains("backup"), "{shared}");
    let with_backup = load_str(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nbackup = [\"pub\"]\n",
    ))
    .unwrap()
    .config;
    let shared = wayline_config::shared::shared_part(&with_backup);
    assert_eq!(
        shared["upstream_group"][0]["backup"],
        serde_json::json!(["pub"]),
        "a group that sets it shares it"
    );
}

/// REQ: UPS-013, CLU-010 (ADR-264) — a version of the shared configuration that carries `backup` is
/// read by a node that has the key, and refused, whole, by a node that doesn't: this stands in for
/// the older node with the key's own rule (`deny_unknown_fields` on `[[upstream_group]]`): an
/// unknown field in a group is an error, so the old node keeps its last version.
#[test]
fn clu_010_an_older_node_refuses_a_shared_backup() {
    let own = load_str(&with("")).unwrap().config;
    let primary = load_str(&with(
        "[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\"]\nbackup = [\"pub\"]\n",
    ))
    .unwrap()
    .config;
    let shared = wayline_config::shared::shared_part(&primary);
    let merged = wayline_config::shared::with_shared(&own, &shared).unwrap();
    assert_eq!(merged.upstream_group[0].backup.len(), 1);

    // What an older node's group type does with the same text: a key it doesn't know is an error.
    let mut text = shared["upstream_group"][0].clone();
    text["not_a_key_of_an_older_version"] = serde_json::json!(1);
    assert!(
        serde_json::from_value::<wayline_config::UpstreamGroup>(text).is_err(),
        "an unknown key in a group is refused (deny_unknown_fields)"
    );
}

/// REQ: UPS-011, UPS-013 (ADR-251, ADR-264) — withholding a plugin upstream takes it out of `backup`
/// too, and never promotes a backup to a member: a group whose members are all left out is left
/// out with its backups.
#[test]
fn ups_011_withholding_a_plugin_removes_it_from_backup_and_never_promotes_a_backup() {
    let toml = "[[upstream]]\nname = \"a\"\nurl = \"udp://192.0.2.1\"\n\
                [[upstream]]\nname = \"pub\"\nurl = \"tls://192.0.2.3\"\n\
                [[upstream]]\nname = \"p\"\nurl = \"exec:///bin/p\"\n\
                [[upstream]]\nname = \"q\"\nurl = \"exec:///bin/q\"\n\
                [[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\nbackup = [\"pub\", \"p\"]\n\
                [[upstream_group]]\nname = \"plug\"\nmembers = [\"q\"]\nbackup = [\"pub\"]\n\
                [[upstream_group]]\nname = \"onlyplug\"\nmembers = [\"a\"]\nbackup = [\"p\"]\n";
    let cfg = load_str(toml).unwrap().config;
    let (out, left): (Config, _) =
        wayline_config::shared::withhold_plugins(&cfg, &Config::default()).unwrap();
    assert_eq!(left.upstreams.len(), 2, "{left:?}");
    let default = out
        .upstream_group
        .iter()
        .find(|g| g.name.as_str() == "default")
        .unwrap();
    assert_eq!(
        default
            .backup
            .iter()
            .map(SafeString::as_str)
            .collect::<Vec<_>>(),
        ["pub"],
        "the plugin is taken out of the backups"
    );
    assert_eq!(default.members.len(), 1);
    assert!(
        out.upstream_group.iter().all(|g| g.name.as_str() != "plug"),
        "a group with no member left is left out: its backup is not promoted"
    );
    let onlyplug = out
        .upstream_group
        .iter()
        .find(|g| g.name.as_str() == "onlyplug")
        .unwrap();
    assert!(onlyplug.backup.is_empty(), "{onlyplug:?}");
    let json = serde_json::to_value(onlyplug).unwrap();
    assert!(json.get("backup").is_none(), "an empty list isn't written");
}
