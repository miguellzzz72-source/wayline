//! The cluster's shared configuration (REQ: CLU-003, CLU-006; ADR-047): what the primary
//! replicates, and how a replica combines it with its own node-local sections.
//!
//! Node-local sections stay with each node: where it listens, its identity and data
//! directory, its cluster port, the API listener and sign-in (ADR-045 replicates identities
//! separately), telemetry/query-log retention, and the cache size. Everything else (upstreams,
//! routes, records, lists, groups, clients, access, rate limits, special names) is the
//! primary's.

use serde_json::{Map, Value};

use crate::{Config, ConfigError, validate_config};

/// REQ: UPS-011 (ADR-180) — an upstream URL that names a program the server starts (`exec://`)
/// or a local socket it connects to (`unix://`), in any letter case: a plugin upstream. The one
/// definition: the API's checks and the cluster's shared configuration (ADR-251) use it.
#[must_use]
pub fn is_plugin_url(url: &str) -> bool {
    url.trim_start()
        .split_once("://")
        .is_some_and(|(s, _)| s.eq_ignore_ascii_case("exec") || s.eq_ignore_ascii_case("unix"))
}

/// REQ: UPS-011, API-002 (ADR-180) — the field that makes an upstream a plugin one: its `url`, or
/// `args` (a program's arguments). Plugin upstreams are defined in the config file, so a write
/// through the API, or a pre-save check, that has one is refused.
#[must_use]
pub fn plugin_field(url: &str, has_args: bool) -> Option<&'static str> {
    if is_plugin_url(url) {
        Some("url")
    } else if has_args {
        Some("args")
    } else {
        None
    }
}

/// REQ: UPS-011 (ADR-251) — whether a shared `[[upstream]]` entry (as JSON) is a plugin upstream.
fn is_plugin_entry(u: &Value) -> bool {
    let url = u.get("url").and_then(Value::as_str).unwrap_or_default();
    let has_args = u
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    plugin_field(url, has_args).is_some()
}

/// REQ: UPS-011, CLU-003 (ADR-251) — what a node does not run of the configuration it holds
/// because it names a program or a local socket that this node's own configuration doesn't allow
/// (`[cluster] accept_shared_plugins`, or the same definition in its own file), and what was
/// adjusted because it named them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginsLeftOut {
    /// The plugin upstreams left out.
    pub upstreams: Vec<String>,
    /// The upstream groups left out because none of their members is left.
    pub upstream_groups: Vec<String>,
    /// The client groups that sent their queries to an upstream group left out: they use the
    /// default now.
    pub client_groups: Vec<String>,
    /// How many routes to an upstream group left out were left out too.
    pub routes: usize,
    /// The `match_suffix` values of those routes: the names that the default upstream group
    /// answers now (a route without a suffix adds none).
    pub route_suffixes: Vec<String>,
    /// `[upstream_check] reference` named an upstream group left out: it is unset now.
    pub reference: bool,
}

impl PluginsLeftOut {
    /// Nothing was left out.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.upstreams.is_empty()
    }
}

/// Top-level sections that never leave a node.
pub const NODE_LOCAL: &[&str] = &[
    "config_version",
    "node",
    "cluster",
    "listen",
    "api",
    "auth",
    "telemetry",
    "cache",
    "support",
    "watchdog",
    // REQ: CLU-006, FLT-006 (ADR-267) — a path on this node's own disk.
    "dnsmasq_leases",
];

/// Shared lists whose entries can say `node_only = true` (CLU-006): such an entry stays on
/// its node. FLT-017: the chart's route to `CoreDNS`, which only pods in that cluster can reach.
const NODE_ONLY_LISTS: &[&str] = &["record", "upstream", "upstream_group", "route"];

fn node_only(v: &Value) -> bool {
    v.get("node_only") == Some(&Value::Bool(true))
}

/// The shared part of `cfg` as a JSON object. Serializing the same struct always gives the
/// same key order, so equal configs give equal bytes and equal hashes.
pub fn shared_part(cfg: &Config) -> Value {
    let mut v = serde_json::to_value(cfg).unwrap_or(Value::Null);
    if let Value::Object(m) = &mut v {
        for k in NODE_LOCAL {
            m.remove(*k);
        }
        // Node-only entries stay on their node (CLU-006).
        for k in NODE_ONLY_LISTS {
            if let Some(Value::Array(list)) = m.get_mut(*k) {
                list.retain(|v| !node_only(v));
            }
        }
        // REQ: CLU-013 — `[cluster.rollout]` is the one part of `[cluster]` the cluster shares
        // (who the canaries are, for every node to show). Older replicas skip `cluster`.
        if cfg.cluster.rollout != crate::RolloutConfig::default()
            && let Ok(r) = serde_json::to_value(&cfg.cluster.rollout)
        {
            let mut c = Map::new();
            c.insert("rollout".into(), r);
            m.insert("cluster".into(), Value::Object(c));
        }
        // REQ: CLU-010 — sections left at their defaults aren't sent: a replica one version
        // behind would refuse a section it doesn't know even when nobody uses it. Replicas
        // read a missing section as the default (`with_shared`).
        if let Ok(Value::Object(d)) = serde_json::to_value(Config::default()) {
            m.retain(|k, v| d.get(k) != Some(v));
        }
    }
    v
}

/// Shared sections a replica's own configuration sets, which the primary's replace
/// (CLU-006): they're ignored, and the node says so. Node-only records don't count.
pub fn ignored_on_replica(own: &Config) -> Vec<String> {
    let (Value::Object(mine), Value::Object(defaults)) =
        (shared_part(own), shared_part(&Config::default()))
    else {
        return Vec::new();
    };
    mine.iter()
        .filter(|(k, v)| defaults.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// `local` with every shared section replaced by the primary's `shared`, validated as a
/// whole. Unknown sections in `shared` (a newer primary) are an error, so a replica never
/// silently drops settings it doesn't understand.
///
/// REQ: UPS-011 (ADR-251) — the result is the configuration as it was received, plugin upstreams
/// included: it is what a primary publishes. What a node runs of it is [`withhold_plugins`].
pub fn with_shared(local: &Config, shared: &Value) -> Result<Config, Vec<ConfigError>> {
    let Value::Object(shared) = shared else {
        return Err(vec![ConfigError::new(
            "cluster",
            "the shared configuration isn't an object",
        )]);
    };
    let mut merged: Map<String, Value> = match serde_json::to_value(local) {
        Ok(Value::Object(m)) => m,
        _ => {
            return Err(vec![ConfigError::new(
                "cluster",
                "cannot serialize the local configuration",
            )]);
        }
    };
    // This node's node-only entries survive the merge (CLU-006).
    let own: Vec<(&str, Vec<Value>)> = NODE_ONLY_LISTS
        .iter()
        .map(|k| match merged.get(*k) {
            Some(Value::Array(l)) => (*k, l.iter().filter(|v| node_only(v)).cloned().collect()),
            _ => (*k, Vec::new()),
        })
        .collect();
    // A shared section the primary didn't send is at its default (see `shared_part`).
    if let Ok(Value::Object(d)) = serde_json::to_value(Config::default()) {
        for (k, v) in d {
            if !NODE_LOCAL.contains(&k.as_str()) && !shared.contains_key(&k) {
                merged.insert(k, v);
            }
        }
    }
    // REQ: CLU-013 — the primary's `[cluster.rollout]` (the default when it didn't send one);
    // the rest of `[cluster]` stays this node's.
    let rollout = shared
        .get("cluster")
        .and_then(|c| c.get("rollout"))
        .cloned()
        .or_else(|| serde_json::to_value(crate::RolloutConfig::default()).ok());
    if let (Some(r), Some(Value::Object(c))) = (rollout, merged.get_mut("cluster")) {
        c.insert("rollout".into(), r);
    }
    for (k, v) in shared {
        if NODE_LOCAL.contains(&k.as_str()) {
            continue;
        }
        if !merged.contains_key(k) {
            return Err(vec![ConfigError::new(
                k.clone(),
                "the primary sent a setting this version doesn't know; upgrade this node",
            )]);
        }
        merged.insert(k.clone(), v.clone());
    }
    for (k, mine) in own.into_iter().filter(|(_, l)| !l.is_empty()) {
        if let Some(Value::Array(l)) = merged.get_mut(k) {
            // A named entry of this node's own takes the place of the cluster's of that name
            // (an older primary that still shares it, mid-rollout).
            if matches!(k, "upstream" | "upstream_group") {
                l.retain(|v| !mine.iter().any(|m| m.get("name") == v.get("name")));
            }
            l.extend(mine);
        } else {
            merged.insert(k.into(), Value::Array(mine));
        }
    }
    let cfg: Config = serde_json::from_value(Value::Object(merged)).map_err(|e| {
        vec![ConfigError::new(
            "cluster",
            format!("shared configuration: {e}"),
        )]
    })?;
    validate_config(&cfg)?;
    Ok(cfg)
}

/// REQ: UPS-011 (ADR-251) — whether `own` (the node's configuration file) defines the shared
/// plugin upstream `u` itself: an upstream of the same name, the same `url` and the same `args`
/// that isn't `node_only`. The administrator of this node wrote it, so it runs.
fn defined_in_own_file(u: &Value, own: &Config) -> bool {
    let name = u.get("name").and_then(Value::as_str).unwrap_or_default();
    let url = u.get("url").and_then(Value::as_str).unwrap_or_default();
    let args: Vec<&str> = u
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    own.upstream.iter().any(|o| {
        !o.node_only
            && o.name.as_str() == name
            && o.url.as_str() == url
            && o.args
                .iter()
                .map(crate::SafeString::as_str)
                .eq(args.iter().copied())
    })
}

/// REQ: UPS-011, CLU-003 (ADR-251) — what a node runs of `cfg`, a configuration it holds as
/// received (the cluster's shared sections merged with its own, the entries made through the API
/// on top): a plugin upstream (`exec://`, `unix://`, or with `args`) is run only when the node's
/// own file `own` defines the same one (same name, `url` and `args`, not `node_only`) or the entry
/// is the node's own (`node_only`). The others are left out, and what named them is adjusted, in
/// every entry, the node's own and those made through the API included:
/// - an upstream group loses them as members; a `parallel` group left with fewer members than it
///   races races them all, or with one uses `failover`;
/// - a group left with no member is left out, a route to it is left out (its names go to the
///   default group), a client group that sent its queries to it uses the default, and
///   `[upstream_check] reference` naming it is unset;
/// - the rest of the configuration applies as usual: this doesn't fail because of it.
///
/// `cfg` itself is not changed: what a node publishes is the configuration as received.
///
/// # Errors
/// If the adjusted configuration doesn't validate (it does whenever `cfg` did).
pub fn withhold_plugins(
    cfg: &Config,
    own: &Config,
) -> Result<(Config, PluginsLeftOut), Vec<ConfigError>> {
    let Ok(Value::Object(mut m)) = serde_json::to_value(cfg) else {
        return Err(vec![ConfigError::new(
            "cluster",
            "cannot serialize the configuration",
        )]);
    };
    let mut left = PluginsLeftOut::default();
    if let Some(Value::Array(list)) = m.get_mut("upstream") {
        list.retain(|u| {
            if !is_plugin_entry(u) || node_only(u) || defined_in_own_file(u, own) {
                return true;
            }
            if let Some(n) = u.get("name").and_then(Value::as_str) {
                left.upstreams.push(n.to_owned());
            }
            false
        });
    }
    if left.upstreams.is_empty() {
        return Ok((cfg.clone(), left));
    }
    without_upstreams(&mut m, &mut left);
    let out: Config = serde_json::from_value(Value::Object(m)).map_err(|e| {
        vec![ConfigError::new(
            "cluster",
            format!("configuration without the plugin upstreams: {e}"),
        )]
    })?;
    validate_config(&out)?;
    Ok((out, left))
}

/// REQ: UPS-011 (ADR-251) — `merged` without the references to the upstreams in `left.upstreams`,
/// as ADR-180 does for entries made through the API: an upstream group loses them as members (one
/// left with no member is left out, a `parallel` one left with fewer members than it races races them
/// all, or with one uses `failover`) and as backups (UPS-013: a backup is never promoted to a
/// member, so a group left with no member is left out with its backups); then a route to a group
/// left out is left out, a client group
/// that sent its queries to one uses the default, and `[upstream_check] reference` naming one is
/// unset. Applies to this node's own entries as well as the cluster's, so the merged
/// configuration validates whenever it did with the upstreams in it.
fn without_upstreams(merged: &mut Map<String, Value>, left: &mut PluginsLeftOut) {
    let gone = |n: &Value| {
        n.as_str()
            .is_some_and(|n| left.upstreams.iter().any(|g| g == n))
    };
    let mut groups_out: Vec<String> = Vec::new();
    if let Some(Value::Array(groups)) = merged.get_mut("upstream_group") {
        groups.retain_mut(|g| {
            // REQ: UPS-013 (ADR-264) — a backup that is left out is taken out of `backup`, and
            // nothing is promoted: a group whose members are all left out is left out with its
            // backups, never run on them alone.
            if let Some(Value::Array(backup)) = g.get_mut("backup") {
                backup.retain(|m| !gone(m));
            }
            let Some(Value::Array(members)) = g.get_mut("members") else {
                return true;
            };
            let had = members.len();
            members.retain(|m| !gone(m));
            let kept = members.len();
            if kept == had {
                return true;
            }
            if kept == 0 {
                if let Some(n) = g.get("name").and_then(Value::as_str) {
                    groups_out.push(n.to_owned());
                }
                return false;
            }
            let parallel = g.get("strategy").and_then(Value::as_str) == Some("parallel");
            let fanout = g
                .get("parallel_fanout")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if parallel && fanout > kept as u64 {
                if kept >= 2 {
                    g["parallel_fanout"] = Value::from(kept);
                } else {
                    g["strategy"] = Value::from("failover");
                }
            }
            true
        });
    }
    let named = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|n| groups_out.iter().any(|g| g == n))
    };
    if let Some(Value::Array(routes)) = merged.get_mut("route") {
        let had = routes.len();
        routes.retain(|r| {
            let out = named(r.get("upstream_group"));
            if out && let Some(Value::Array(suffixes)) = r.get("match_suffix") {
                left.route_suffixes
                    .extend(suffixes.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            !out
        });
        left.routes = had - routes.len();
    }
    if let Some(Value::Array(clients)) = merged.get_mut("group") {
        for g in clients {
            if named(g.get("upstreams"))
                && let Some(o) = g.as_object_mut()
            {
                o.remove("upstreams");
                if let Some(n) = o.get("name").and_then(Value::as_str) {
                    left.client_groups.push(n.to_owned());
                }
            }
        }
    }
    if let Some(Value::Object(c)) = merged.get_mut("upstream_check")
        && named(c.get("reference"))
    {
        c.remove("reference");
        left.reference = true;
    }
    left.upstream_groups = groups_out;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Loader;

    // REQ: CLU-010 — a section at its defaults isn't sent (an older replica doesn't know new
    // sections), and a replica reads a missing section as the default, not as its own.
    #[test]
    fn clu_010_default_sections_stay_out_of_the_shared_part() {
        let primary = load("[[record]]\nname = \"a.test\"\ntype = \"A\"\nvalue = \"10.0.0.1\"\n");
        let shared = shared_part(&primary);
        let keys: Vec<&String> = shared.as_object().unwrap().keys().collect();
        assert!(keys.iter().any(|k| *k == "record"), "{keys:?}");
        assert!(
            !keys.iter().any(|k| *k == "dnssec"),
            "an unused section isn't sent: {keys:?}"
        );
        // The replica's own (ignored) DNSSEC setting gives way to the primary's default.
        let replica = load("[dnssec]\nmode = \"validate\"\n");
        let merged = with_shared(&replica, &shared).unwrap();
        assert_eq!(merged.dnssec.mode, crate::DnssecMode::Off);
        assert_eq!(merged.record.len(), 1);
        // A used setting is sent.
        let p2 = load("[dnssec]\nmode = \"validate\"\n");
        assert!(shared_part(&p2).as_object().unwrap().contains_key("dnssec"));
    }

    fn load(toml: &str) -> Config {
        Loader::new().toml_str("t", toml).load().unwrap().config
    }

    // REQ: OBS-038, CLU-003 — an anomaly mute set on the primary reaches a replica with the shared
    // part (the TVs ask both nodes, so every node must mute them), and resolves there against the
    // shared devices; taking it away at the primary takes it away there too.
    #[test]
    fn obs_038_anomaly_mutes_are_shared() {
        let primary = load(
            "[[client]]
name = \"lg-tv\"
match = [\"192.168.1.20\"]
[[anomaly_mute]]
name = \"sweep\"
devices = [\"lg-tv\"]
kinds = [\"nxdomain_storm\"]
",
        );
        let shared = shared_part(&primary);
        assert!(shared.get("anomaly_mute").is_some(), "{shared}");
        let replica = load(
            "[node]
name = \"pi\"
",
        );
        let merged = with_shared(&replica, &shared).unwrap();
        assert_eq!(merged.anomaly_mute.len(), 1);
        let resolved = crate::mute::resolve(&merged);
        assert_eq!(resolved.len(), 1, "it resolves on the replica");
        assert_eq!(resolved[0].nets.len(), 1);
        // No mutes at the primary: none sent, and the replica drops its copy.
        let none = shared_part(&load(""));
        assert!(none.get("anomaly_mute").is_none());
        let off = with_shared(&merged, &none).unwrap();
        assert_eq!(off.anomaly_mute, Vec::new());
    }

    // REQ: CLU-010, OBS-038 (ADR-186) — a replica one version behind refuses a shared mute that
    // names `reverse_sweep` (it doesn't know the kind), so nothing but such a mute writes the
    // value: no mute, or one of `nxdomain_storm` alone, sends no `reverse_sweep`; one naming it does.
    #[test]
    fn clu_010_the_shared_part_names_reverse_sweep_only_when_a_mute_does() {
        let shared = |kinds: &str| {
            shared_part(&load(&format!(
                "[[anomaly_mute]]\nname = \"tv\"\ndevices = [\"192.168.1.30\"]\nkinds = {kinds}\n"
            )))
            .to_string()
        };
        assert!(!shared_part(&load("")).to_string().contains("reverse_sweep"));
        let storm_only = shared("[\"nxdomain_storm\"]");
        assert!(
            storm_only.contains("nxdomain_storm") && !storm_only.contains("reverse_sweep"),
            "{storm_only}"
        );
        assert!(shared("[\"reverse_sweep\"]").contains("\"reverse_sweep\""));
    }

    // REQ: CLU-013 — `[cluster.rollout]` travels with the shared part (the rest of `[cluster]`
    // doesn't); a replica takes the primary's, and the default when the primary sends none.
    #[test]
    fn clu_013_rollout_settings_are_shared() {
        let primary = load(
            "[cluster]\nsite = \"k8s\"\nlisten = \"0.0.0.0:9443\"\n[cluster.rollout]\ncanaries = [\"ephemeral\"]\nbake_secs = 60\n",
        );
        let shared = shared_part(&primary);
        let c = shared["cluster"].as_object().unwrap();
        assert_eq!(
            c.keys().collect::<Vec<_>>(),
            vec!["rollout"],
            "only the rollout"
        );
        let replica = load("[cluster]\nsite = \"pi\"\n");
        let merged = with_shared(&replica, &shared).unwrap();
        assert_eq!(merged.cluster.rollout.canaries.len(), 1);
        assert_eq!(merged.cluster.rollout.bake_secs, 60);
        assert_eq!(
            merged.cluster.site.as_str(),
            "pi",
            "the rest stays the node's"
        );
        assert_eq!(merged.cluster.listen.as_str(), "0.0.0.0:8443");
        // Off at the primary: off everywhere; the default isn't sent at all.
        let none = shared_part(&load(""));
        assert!(none.get("cluster").is_none());
        let off = with_shared(&merged, &none).unwrap();
        assert_eq!(off.cluster.rollout, crate::RolloutConfig::default());
        // Validation: bounds and canary names.
        assert!(
            Loader::new()
                .toml_str("t", "[cluster.rollout]\nbake_secs = 1\n")
                .load()
                .is_err()
        );
        assert!(
            Loader::new()
                .toml_str("t", "[cluster.rollout]\ncanaries = [\"site:\"]\n")
                .load()
                .is_err()
        );
    }

    // REQ: OBS-022, DNS-021, CLU-003 (regression 2026-10-09) — a replica whose own files leave
    // the M12 sections at their defaults takes the primary's: `[exclusions]` was skipped when
    // default, so the replica's merge didn't know the key and refused the whole version.
    #[test]
    fn clu_003_replica_takes_new_sections_it_leaves_at_defaults() {
        let primary = load(
            "[dns]\nnsid = true\n[exclusions]\nnames = [\"technitium1.dnscluster\"]\n[filter]\nstale_after_days = 7\n[[group]]\nname = \"guest\"\nnetworks = [\"10.9.0.0/24\"]\nfilter_aaaa = true\n",
        );
        let shared = shared_part(&primary);
        let replica = load("[node]\nname = \"pi\"\n");
        let merged = with_shared(&replica, &shared).unwrap();
        assert!(merged.dns.nsid);
        assert_eq!(merged.exclusions.names.len(), 1);
        assert_eq!(merged.filter.stale_after_days, 7);
        assert!(merged.group.iter().any(|g| g.filter_aaaa));
        // And back: the primary turning them off again reaches the replica too.
        let off = with_shared(&merged, &shared_part(&load(""))).unwrap();
        assert!(!off.dns.nsid && off.exclusions.names.is_empty());
    }

    // REQ: CLU-010, FLT-006 (ADR-183) — `[clients] router_macs` is shared (identity must agree on
    // every node) but is not written while it is on: a replica one version behind refuses a
    // `[clients]` key it doesn't know ("unknown field"), so a primary at the default must send
    // exactly the keys that replica knows. Off, it is sent and a replica takes it; back on, the
    // replica reads it as on again, not as its own.
    #[test]
    fn clu_010_router_macs_left_out_of_the_shared_part_at_its_default() {
        let keys = |shared: &Value| -> Vec<String> {
            let mut k: Vec<String> = shared["clients"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            k.sort_unstable();
            k
        };
        let primary = load("[clients]\ninfrastructure = [\"10.42.0.0/16\"]\n");
        let shared = shared_part(&primary);
        assert_eq!(
            keys(&shared),
            [
                "infrastructure",
                "mdns",
                "mdns_port",
                "neighbor_refresh_secs",
                "neighbor_table",
                "trust_edns_mac_from"
            ],
            "a primary at the default sends no key an older replica doesn't know"
        );

        // Off at the primary: the key is sent, and a replica (whatever its own file says) takes it.
        let off = load("[clients]\ninfrastructure = [\"10.42.0.0/16\"]\nrouter_macs = false\n");
        let shared_off = shared_part(&off);
        assert_eq!(shared_off["clients"]["router_macs"], false);
        let merged = with_shared(&load("[node]\nname = \"pi\"\n"), &shared_off).unwrap();
        assert!(!merged.clients.router_macs);

        // Back at the default: not sent, and the replica reads it as on.
        let back = with_shared(&merged, &shared).unwrap();
        assert!(back.clients.router_macs);
        assert_eq!(back.clients.infrastructure, primary.clients.infrastructure);
        let own_off = load("[clients]\nrouter_macs = false\n");
        assert!(
            with_shared(&own_off, &shared).unwrap().clients.router_macs,
            "a replica's own `false` gives way to the primary's default"
        );
        assert!(
            ignored_on_replica(&own_off).contains(&"clients".to_owned()),
            "and the node says its own setting is ignored"
        );
    }

    // REQ: CLU-010, FLT-006 (ADR-248) — `[clients] dhcp_push_sources` is shared (every node
    // decides which pushed MACs identify a device the same way) and not written while it is
    // empty: a replica one version behind refuses a `[clients]` key it doesn't know, so a
    // primary that doesn't list a source sends exactly the keys that replica knows. Listed, it
    // is sent and a replica takes it; emptied again, the replica reads it as empty, not as its
    // own.
    #[test]
    fn clu_010_dhcp_push_sources_left_out_of_the_shared_part_while_empty() {
        let none = shared_part(&load("[clients]\ninfrastructure = [\"10.42.0.0/16\"]\n"));
        assert!(
            none["clients"].get("dhcp_push_sources").is_none(),
            "an empty list is not sent: {none}"
        );
        let listed = load("[clients]\ndhcp_push_sources = [\"dnsmasq-main\"]\n");
        let shared = shared_part(&listed);
        assert_eq!(
            shared["clients"]["dhcp_push_sources"],
            serde_json::json!(["dnsmasq-main"])
        );
        let replica = load("[node]\nname = \"pi\"\n");
        let merged = with_shared(&replica, &shared).unwrap();
        assert_eq!(merged.clients.dhcp_push_sources, ["dnsmasq-main"]);
        let back = with_shared(&merged, &none).unwrap();
        assert_eq!(back.clients.dhcp_push_sources, Vec::<String>::new());
        let own = load("[clients]\ndhcp_push_sources = [\"mine\"]\n");
        assert!(
            with_shared(&own, &none)
                .unwrap()
                .clients
                .dhcp_push_sources
                .is_empty(),
            "a replica's own list gives way to the primary's"
        );
    }

    // REQ: CLU-006, FLT-006 (ADR-267) — `[[dnsmasq_leases]]` names a file on this node's own disk,
    // so it is node-local: never in the shared part (an older replica, which refuses a key it
    // doesn't know, never sees it), kept by a replica through a merge, and not taken from a
    // primary that happens to have one.
    #[test]
    fn clu_006_dnsmasq_leases_is_node_local_and_never_shared() {
        assert!(NODE_LOCAL.contains(&"dnsmasq_leases"));
        let primary = load("[[dnsmasq_leases]]\npath = \"/tmp/primary.leases\"\nname = \"p\"\n");
        let shared = shared_part(&primary);
        assert!(
            shared.get("dnsmasq_leases").is_none(),
            "never sent to a replica: {shared}"
        );
        let replica = load(
            "[node]\nname = \"pi\"\n[[dnsmasq_leases]]\npath = \"/tmp/own.leases\"\nidentify = true\n",
        );
        let merged = with_shared(&replica, &shared).unwrap();
        let json = serde_json::to_value(&merged).unwrap();
        assert_eq!(
            json["dnsmasq_leases"],
            serde_json::json!([{"path": "/tmp/own.leases", "name": "dnsmasq", "identify": true}]),
            "the replica keeps its own"
        );
        // A replica with none stays without, whatever the primary has.
        let bare = load("[node]\nname = \"pi2\"\n");
        let merged = with_shared(&bare, &shared).unwrap();
        assert!(
            serde_json::to_value(&merged)
                .unwrap()
                .get("dnsmasq_leases")
                .is_none()
        );
        // And a primary that sent the key anyway (a version that shares it) is not taken.
        let mut sent = shared.clone();
        sent["dnsmasq_leases"] = serde_json::json!([{"path": "/tmp/x"}]);
        let merged = with_shared(&bare, &sent).unwrap();
        assert!(
            serde_json::to_value(&merged)
                .unwrap()
                .get("dnsmasq_leases")
                .is_none(),
            "a node-local section is never taken from the cluster"
        );
        // Not a reason for a replica's own entries to be called "ignored".
        assert!(!ignored_on_replica(&replica).contains(&"dnsmasq_leases".to_owned()));
    }

    // REQ: CLU-010, DNS-019 (ADR-187) — `[special] resolver_arpa` is shared and, like
    // `router_macs`, not written while it is on: a replica one version behind refuses a
    // `[special]` key it doesn't know ("unknown field"), so a primary that changes another
    // special-name rule, with this one at its default, sends exactly the four keys that replica
    // knows. Off, it is sent and a replica takes it; back on, the replica reads it as on again.
    #[test]
    fn clu_010_resolver_arpa_left_out_of_the_shared_part_at_its_default() {
        let keys = |shared: &Value| -> Vec<String> {
            let mut k: Vec<String> = shared["special"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            k.sort_unstable();
            k
        };
        let primary = load("[special]\nlocalhost = false\n");
        let shared = shared_part(&primary);
        assert_eq!(
            keys(&shared),
            [
                "block_firefox_canary",
                "localhost",
                "private_ptr_nxdomain",
                "refuse_chaos"
            ],
            "a primary at the default sends no key an older replica doesn't know"
        );
        assert!(
            shared_part(&load("")).get("special").is_none(),
            "every rule at its default: the section isn't sent at all"
        );

        // Off at the primary: the key is sent, and a replica (whatever its own file says) takes it.
        let off = load("[special]\nresolver_arpa = false\n");
        let shared_off = shared_part(&off);
        assert_eq!(shared_off["special"]["resolver_arpa"], false);
        let merged = with_shared(&load("[node]\nname = \"pi\"\n"), &shared_off).unwrap();
        assert!(!merged.special.resolver_arpa);
        assert!(merged.special.localhost);

        // Back at the default: not sent, and the replica reads it as on.
        let back = with_shared(&merged, &shared).unwrap();
        assert!(back.special.resolver_arpa);
        assert!(!back.special.localhost, "the rest is the primary's section");
        let own_off = load("[special]\nresolver_arpa = false\n");
        assert!(
            with_shared(&own_off, &shared)
                .unwrap()
                .special
                .resolver_arpa,
            "a replica's own `false` gives way to the primary's default"
        );
        assert!(
            ignored_on_replica(&own_off).contains(&"special".to_owned()),
            "and the node says its own setting is ignored"
        );

        // What a node does with a `[special]` key it doesn't know (an older one, sent this key):
        // it refuses the shared configuration, which is why the default is never sent.
        let mut newer = shared.clone();
        newer["special"]["from_a_newer_version"] = Value::Bool(false);
        let e = with_shared(&load(""), &newer)
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        assert!(e.contains("unknown field"), "{e}");
    }

    // REQ: DNS-011, CLU-010 (ADR-230) — `[dnssec] prefetch` is shared and, like `resolver_arpa`, not
    // written while it is on: a replica one version behind refuses a `[dnssec]` key it doesn't
    // know ("unknown field"), so a primary that uses DNSSEC, with this one at its default, sends
    // exactly the three keys that replica knows. Off, it is sent and a replica takes it; back on, the
    // replica reads it as on again.
    #[test]
    fn clu_010_dnssec_prefetch_left_out_of_the_shared_part_at_its_default() {
        let keys = |shared: &Value| -> Vec<String> {
            let mut k: Vec<String> = shared["dnssec"]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            k.sort_unstable();
            k
        };
        let primary = load("[dnssec]\nmode = \"validate\"\n");
        let shared = shared_part(&primary);
        assert_eq!(
            keys(&shared),
            ["aggressive_nsec", "mode", "negative_trust_anchors"],
            "a primary at the default sends no key an older replica doesn't know"
        );
        let off = load("[dnssec]\nmode = \"validate\"\nprefetch = false\n");
        let shared_off = shared_part(&off);
        assert_eq!(shared_off["dnssec"]["prefetch"], false);
        let merged = with_shared(&load("[node]\nname = \"pi\"\n"), &shared_off).unwrap();
        assert!(!merged.dnssec.prefetch);
        assert_eq!(merged.dnssec.mode, crate::DnssecMode::Validate);
        let back = with_shared(&merged, &shared).unwrap();
        assert!(back.dnssec.prefetch, "back at the default: on");
        let own_off = load("[dnssec]\nprefetch = false\n");
        assert!(
            with_shared(&own_off, &shared).unwrap().dnssec.prefetch,
            "a replica's own `false` gives way to the primary's default"
        );
        assert!(
            ignored_on_replica(&own_off).contains(&"dnssec".to_owned()),
            "and the node says its own setting is ignored"
        );
        let mut newer = shared.clone();
        newer["dnssec"]["from_a_newer_version"] = Value::Bool(false);
        let e = with_shared(&load(""), &newer)
            .unwrap_err()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        assert!(e.contains("unknown field"), "{e}");
    }

    // REQ: UPS-009, CLU-010 (ADR-192) — an upstream's `loop_tag` is not written while it is on
    // (unset or `true`): a replica one version behind refuses an `[[upstream]]` key it doesn't
    // know, so a primary whose upstreams leave the switch on sends exactly the entries that
    // replica reads. Off, it is sent and a replica takes it; back on, the replica reads it as on.
    #[test]
    fn ups_009_loop_tag_default_is_not_shared() {
        let primary = |extra: &str| {
            load(&format!(
                "[[upstream]]\nname = \"u\"\nurl = \"udp://192.0.2.1\"\n{extra}\n[[upstream_group]]\nname = \"default\"\nmembers = [\"u\"]\n"
            ))
        };
        let bytes = |cfg: &Config| serde_json::to_vec(&shared_part(cfg)).unwrap();
        let unset = shared_part(&primary(""));
        let entry = unset["upstream"][0].as_object().unwrap();
        assert!(!entry.contains_key("loop_tag"), "{unset}");

        // Written as `true`: the same shared part, byte for byte.
        assert_eq!(bytes(&primary("loop_tag = true")), bytes(&primary("")));

        // Off at the primary: the key is sent, and a replica takes it.
        let shared_off = shared_part(&primary("loop_tag = false"));
        assert_eq!(shared_off["upstream"][0]["loop_tag"], false);
        let merged = with_shared(&load("[node]\nname = \"pi\"\n"), &shared_off).unwrap();
        assert_eq!(shared_part(&merged)["upstream"][0]["loop_tag"], false);

        // Back at the default: not sent, and the replica reads it as on (not written again).
        let back = with_shared(&merged, &unset).unwrap();
        assert_eq!(bytes(&back), bytes(&primary("")));
    }

    // REQ: CLU-010, OBS-010 (ADR-209) — Telegram destinations add `chat_id` and `bot_token_file`
    // (not written when unset) and let `url` be left out: alerts with no Telegram destination send
    // the shared bytes the build before them sent, so a replica one version behind still reads them.
    // `BEFORE` is that build's shared part of this configuration, every other kind's fields set.
    #[test]
    fn clu_010_alert_destinations_serialize_unchanged_without_telegram_fields() {
        const BEFORE: &str = r#"{"alerts":{"destination":[{"name":"hook","type":"webhook","url":"https://hooks.example/alert"},{"name":"phone","token_file":"/run/secrets/ntfy-token","type":"ntfy","url":"https://ntfy.sh/my-home-dns"},{"name":"push","token_file":"/run/secrets/gotify-token","type":"gotify","url":"https://gotify.example"},{"name":"chat","type":"slack","url":"https://hooks.slack.example/services/x"},{"from":"dns@example.com","name":"inbox","password_file":"/run/secrets/smtp-password","tls_ca":"/etc/wayline/mail-ca.pem","to":["me@example.com","you@example.com"],"type":"email","url":"smtp://smtp.example.com:587","username":"dns@example.com"}],"interval_secs":45,"rule":[{"enabled":true,"for_secs":60,"name":"upstreams","to":["phone","inbox"],"when":"upstream_down"},{"enabled":false,"for_secs":120,"name":"servfail","threshold":7.5,"to":["hook","push","chat"],"when":"servfail_rate"}]}}"#;
        let primary = load(
            r#"
[alerts]
interval_secs = 45

[[alerts.destination]]
name = "hook"
type = "webhook"
url = "https://hooks.example/alert"

[[alerts.destination]]
name = "phone"
type = "ntfy"
url = "https://ntfy.sh/my-home-dns"
token_file = "/run/secrets/ntfy-token"

[[alerts.destination]]
name = "push"
type = "gotify"
url = "https://gotify.example"
token_file = "/run/secrets/gotify-token"

[[alerts.destination]]
name = "chat"
type = "slack"
url = "https://hooks.slack.example/services/x"

[[alerts.destination]]
name = "inbox"
type = "email"
url = "smtp://smtp.example.com:587"
from = "dns@example.com"
to = ["me@example.com", "you@example.com"]
username = "dns@example.com"
password_file = "/run/secrets/smtp-password"
tls_ca = "/etc/wayline/mail-ca.pem"

[[alerts.rule]]
name = "upstreams"
when = "upstream_down"
to = ["phone", "inbox"]

[[alerts.rule]]
name = "servfail"
when = "servfail_rate"
threshold = 7.5
for_secs = 120
enabled = false
to = ["hook", "push", "chat"]
"#,
        );
        let shared = serde_json::to_string(&shared_part(&primary)).unwrap();
        println!("clu_010 shared part: {shared}");
        assert_eq!(shared, BEFORE, "the shared bytes changed");

        // What that build sends, this one reads, and sends on unchanged.
        let replica = with_shared(
            &load("[node]\nname = \"pi\"\n"),
            &serde_json::from_str(BEFORE).unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&shared_part(&replica)).unwrap(),
            BEFORE
        );
    }

    #[test]
    fn clu_006_local_sections_stay_and_shared_ones_come_from_the_primary() {
        let primary = load(
            r#"
[node]
name = "pi"
[[listen]]
proto = "udp"
addr = "0.0.0.0:53"
[[upstream]]
name = "q9"
url = "udp://9.9.9.9"
[[upstream_group]]
name = "default"
members = ["q9"]
[[record]]
name = "nas.home.arpa"
type = "A"
value = "192.168.1.10"
"#,
        );
        let replica = load(
            r#"
[node]
name = "k8s"
[[listen]]
proto = "udp"
addr = "0.0.0.0:5300"
[[upstream]]
name = "cf"
url = "udp://1.1.1.1"
[[upstream_group]]
name = "default"
members = ["cf"]
[cache]
max_bytes = "128 MiB"
"#,
        );
        let shared = shared_part(&primary);
        assert!(shared.get("node").is_none() && shared.get("listen").is_none());
        let merged = with_shared(&replica, &shared).unwrap();
        // Local: name, listeners, cache. Shared: upstreams, records.
        assert_eq!(merged.node.name.as_str(), "k8s");
        assert_eq!(merged.listen, replica.listen);
        assert_eq!(merged.cache, replica.cache);
        assert_eq!(merged.upstream, primary.upstream);
        assert_eq!(merged.record, primary.record);
        // Same config, same bytes.
        assert_eq!(
            serde_json::to_vec(&shared_part(&primary)).unwrap(),
            serde_json::to_vec(&shared).unwrap()
        );
    }

    // REQ: CLU-006 — node-only records stay put; a replica's own shared settings are listed.
    #[test]
    fn clu_006_node_only_records_and_ignored_settings() {
        let primary = load(
            r#"
[[record]]
name = "nas.home.arpa"
type = "A"
value = "192.168.1.10"

[[record]]
name = "primary-only.home.arpa"
type = "A"
value = "10.0.0.1"
node_only = true
"#,
        );
        let replica = load(
            r#"
[[record]]
name = "pi.home.arpa"
type = "A"
value = "192.168.3.2"
node_only = true

[[record]]
name = "old.home.arpa"
type = "A"
value = "192.168.1.99"

[[list]]
name = "mine"
rules = ["||x.test^"]
"#,
        );
        let shared = shared_part(&primary);
        let names = |c: &Config| {
            c.record
                .iter()
                .map(|r| r.name.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            shared["record"].as_array().unwrap().len(),
            1,
            "node-only records aren't shared"
        );
        let merged = with_shared(&replica, &shared).unwrap();
        assert_eq!(names(&merged), ["nas.home.arpa", "pi.home.arpa"]);
        assert_eq!(ignored_on_replica(&replica), ["list", "record"]);
        assert_eq!(
            ignored_on_replica(&load(
                "[[record]]\nname = \"pi.home.arpa\"\ntype = \"A\"\nvalue = \"192.168.3.2\"\nnode_only = true\n"
            )),
            Vec::<String>::new()
        );
    }

    // REQ: FLT-017, CLU-006 (regression 2026-10-19) — the chart's route to CoreDNS is
    // node-only: a Pi in the same cluster can't reach 10.43.0.10, and got the upstream, timed
    // out on it, and reported its group as down. Pods in the cluster keep it.
    #[test]
    fn flt_017_kubernetes_route_stays_on_the_nodes_in_the_cluster() {
        let chart = r#"
[[upstream]]
name = "q9"
url = "udp://9.9.9.9"
[[upstream_group]]
name = "default"
members = ["q9"]
[[upstream]]
name = "kubernetes-dns"
url = "udp://10.43.0.10"
node_only = true
[[upstream_group]]
name = "kubernetes"
members = ["kubernetes-dns"]
node_only = true
[[route]]
match_suffix = ["cluster.local"]
upstream_group = "kubernetes"
node_only = true
"#;
        let primary = load(chart);
        let shared = shared_part(&primary);
        let names = |v: &Value, k: &str| -> Vec<String> {
            v[k].as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|x| x["name"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(names(&shared, "upstream"), ["q9"]);
        assert_eq!(names(&shared, "upstream_group"), ["default"]);
        assert!(shared.get("route").is_none(), "{shared}");
        // The Pi: the cluster's default group, no route to CoreDNS.
        let pi = with_shared(&load("[node]\nname = \"pi\"\n"), &shared).unwrap();
        assert_eq!(pi.upstream.len(), 1);
        assert!(pi.route.is_empty() && pi.upstream_group.len() == 1);
        // A resolver pod loads the same chart file: it keeps its own route.
        let pod = with_shared(&primary, &shared).unwrap();
        assert_eq!(pod.upstream, primary.upstream);
        assert_eq!(pod.upstream_group, primary.upstream_group);
        assert_eq!(pod.route, primary.route);
        assert_eq!(
            ignored_on_replica(&load(chart)),
            ["upstream", "upstream_group"]
        );
        // Mid-rollout, an older primary still shares the chart's upstream and group (no
        // node_only); the pod's own copies take their place instead of clashing.
        let mut old = shared.clone();
        for (k, x) in [
            ("upstream", serde_json::to_value(&primary.upstream)),
            (
                "upstream_group",
                serde_json::to_value(&primary.upstream_group),
            ),
        ] {
            old[k] = x.unwrap();
            for v in old[k].as_array_mut().unwrap() {
                v.as_object_mut().unwrap().remove("node_only");
            }
        }
        let pod = with_shared(&primary, &old).unwrap();
        assert_eq!(pod.upstream.len(), 2);
        assert!(
            pod.upstream
                .iter()
                .all(|u| u.name.as_str() == "q9" || u.node_only)
        );
        // Nothing shared may lean on a node-only entry: other nodes wouldn't have it.
        for bad in [
            "[[upstream]]\nname = \"k\"\nurl = \"udp://10.43.0.10\"\nnode_only = true\n[[upstream_group]]\nname = \"default\"\nmembers = [\"k\"]\n",
            "[[upstream]]\nname = \"k\"\nurl = \"udp://10.43.0.10\"\n[[upstream_group]]\nname = \"g\"\nmembers = [\"k\"]\nnode_only = true\n[[route]]\nmatch_suffix = [\"cluster.local\"]\nupstream_group = \"g\"\n",
        ] {
            let e = Loader::new()
                .toml_str("t", bad)
                .load()
                .unwrap_err()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            assert!(e.contains("node_only"), "{e}");
        }
    }

    #[test]
    fn clu_003_an_unknown_or_invalid_shared_setting_is_refused() {
        let local = Config::default();
        let mut shared = shared_part(&local);
        shared["from_the_future"] = Value::Bool(true);
        assert!(with_shared(&local, &shared).is_err());
        // A route to a group that doesn't exist fails validation as a whole.
        let mut shared = shared_part(&local);
        shared["route"] =
            serde_json::json!([{ "match_suffix": ["x.test"], "upstream_group": "nope" }]);
        assert!(with_shared(&local, &shared).is_err());
    }

    // ---- ADR-251: a node runs a shared plugin upstream only when its own configuration allows it ----

    /// A primary whose files define plugin upstreams next to a plain one, a group of both, a group
    /// of only plugins, a client group, routes, and a reference group for second opinions.
    const PRIMARY_WITH_PLUGINS: &str = "
[[upstream]]
name = \"plain\"
url = \"udp://9.9.9.9\"
[[upstream]]
name = \"bridge\"
url = \"exec:///usr/local/bin/bridge\"
args = [\"--zone\", \"lab\"]
[[upstream]]
name = \"sock\"
url = \"unix:///run/magic.sock\"
[[upstream_group]]
name = \"default\"
members = [\"plain\", \"bridge\"]
[[upstream_group]]
name = \"lab\"
members = [\"bridge\", \"sock\"]
[[upstream_group]]
name = \"both\"
members = [\"plain\", \"bridge\", \"sock\"]
strategy = \"parallel\"
parallel_fanout = 3
[[group]]
name = \"kids\"
networks = [\"10.9.0.0/24\"]
upstreams = \"lab\"
[[route]]
match_suffix = [\"lab.test\"]
upstream_group = \"lab\"
[[route]]
match_suffix = [\"other.test\"]
upstream_group = \"lab\"
[[route]]
match_suffix = [\"plain.test\"]
upstream_group = \"both\"
[upstream_check]
reference = \"lab\"
";

    fn names<T>(items: &[T], f: impl Fn(&T) -> &str) -> Vec<String> {
        items.iter().map(|i| f(i).to_owned()).collect()
    }

    /// What a node whose own file is `own` holds after `shared` arrives, and what it runs of it.
    fn received_and_run(own: &Config, shared: &Value) -> (Config, Config, PluginsLeftOut) {
        let received = with_shared(own, shared).expect("the cluster's configuration merges");
        let (run, out) = withhold_plugins(&received, own).expect("the rest still applies");
        (received, run, out)
    }

    // REQ: UPS-011, CLU-003 (ADR-251) — a node runs a plugin upstream of the cluster's shared
    // configuration (an `exec://` one, a `unix://` one) only when its own file defines the same
    // one: otherwise it is left out, what named it is adjusted, the rest applies without an error,
    // and what the node holds as received still has it.
    #[test]
    fn ups_011_a_node_leaves_out_shared_plugin_upstreams_by_default() {
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let (received, cfg, out) = received_and_run(&load(""), &shared);
        assert_eq!(names(&cfg.upstream, |u| u.name.as_str()), ["plain"]);
        // The plain upstream stays in the groups that had one; `lab` had only plugins.
        let groups = names(&cfg.upstream_group, |g| g.name.as_str());
        assert_eq!(groups, ["default", "both"]);
        assert_eq!(cfg.upstream_group[0].members.len(), 1);
        let both = &cfg.upstream_group[1];
        assert_eq!(both.members.len(), 1);
        // A `parallel` group left with one member uses `failover`.
        assert_eq!(both.strategy, crate::Strategy::Failover);
        // What named the emptied group: the client group goes to the default, the routes to it
        // are left out (the one to a group that stays is kept), and the reference group is unset.
        assert!(cfg.group[0].upstreams.is_none());
        assert_eq!(cfg.route.len(), 1, "{:?}", cfg.route);
        assert_eq!(cfg.route[0].upstream_group.as_str(), "both");
        assert!(cfg.upstream_check.reference.is_none());
        assert!(!out.is_empty());
        // REQ: CLU-003 (ADR-251) — leaving them out of what runs doesn't change what the node
        // holds as received, which is what a primary publishes.
        assert_eq!(received.upstream.len(), 3);
        assert_eq!(received.route.len(), 3);
        assert_eq!(shared_part(&received), shared);
    }

    // REQ: UPS-011 (ADR-251) — a `parallel` group that keeps two or more members races them.
    #[test]
    fn ups_011_a_parallel_group_races_the_members_it_keeps() {
        let shared = shared_part(&load(
            "[[upstream]]\nname = \"a\"\nurl = \"udp://9.9.9.9\"\n[[upstream]]\nname = \"b\"\nurl = \"udp://1.1.1.1\"\n[[upstream]]\nname = \"p\"\nurl = \"exec:///bin/p\"\n[[upstream_group]]\nname = \"default\"\nmembers = [\"a\", \"b\", \"p\"]\nstrategy = \"parallel\"\nparallel_fanout = 3\n",
        ));
        let (_, cfg, _) = received_and_run(&load(""), &shared);
        let g = &cfg.upstream_group[0];
        assert_eq!(g.members.len(), 2);
        assert_eq!(g.strategy, crate::Strategy::Parallel);
        assert_eq!(g.parallel_fanout, 2);
    }

    // REQ: UPS-011 (ADR-251) — a plugin upstream is told by its `url` scheme in any letter case
    // (with leading white space too), or by `args`, whatever the url.
    #[test]
    fn ups_011_plugin_upstreams_are_told_by_scheme_in_any_case_or_by_args() {
        for (entry, plugin) in [
            (
                serde_json::json!({"name": "x", "url": "exec:///bin/x"}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": "EXEC:///bin/x"}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": "Unix:///run/x.sock"}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": " exec:///bin/x"}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": "\tunix:///run/x"}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": "udp://9.9.9.9", "args": ["--a"]}),
                true,
            ),
            (
                serde_json::json!({"name": "x", "url": "udp://9.9.9.9", "args": []}),
                false,
            ),
            (
                serde_json::json!({"name": "x", "url": "udp://9.9.9.9"}),
                false,
            ),
            (
                serde_json::json!({"name": "x", "url": "https://dns.example/dns-query"}),
                false,
            ),
        ] {
            assert_eq!(is_plugin_entry(&entry), plugin, "{entry}");
        }
        // The same through the merge: left out, not refused.
        for entry in [
            serde_json::json!({"name": "x", "url": "exec:///bin/x"}),
            serde_json::json!({"name": "x", "url": "unix:///run/x.sock"}),
            serde_json::json!({"name": "x", "url": "exec:///bin/x", "args": ["--a"]}),
        ] {
            let mut shared = shared_part(&load(
                "[[upstream]]\nname = \"a\"\nurl = \"udp://9.9.9.9\"\n[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\n",
            ));
            shared["upstream"]
                .as_array_mut()
                .unwrap()
                .push(entry.clone());
            shared["upstream_group"][0]["members"]
                .as_array_mut()
                .unwrap()
                .push("x".into());
            let (_, cfg, _) = received_and_run(&load(""), &shared);
            assert_eq!(names(&cfg.upstream, |u| u.name.as_str()), ["a"], "{entry}");
            assert_eq!(cfg.upstream_group[0].members.len(), 1, "{entry}");
        }
    }

    // REQ: UPS-011, CLU-010 (ADR-251) — a version is validated as received, plugin entries included,
    // before anything is left out, as it was before the gate: an entry the validator rejects (`args`
    // on a `udp://` url) makes the merge fail, so a replica refuses that version and stays on its
    // last one; the gate is not a repair.
    #[test]
    fn ups_011_a_version_is_validated_as_received_plugin_entries_included() {
        let mut shared = shared_part(&load(
            "[[upstream]]\nname = \"a\"\nurl = \"udp://9.9.9.9\"\n[[upstream_group]]\nname = \"default\"\nmembers = [\"a\"]\n",
        ));
        shared["upstream"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "x", "url": "udp://9.9.9.9", "args": ["--a"]}));
        assert!(with_shared(&load(""), &shared).is_err());
    }

    // REQ: UPS-011, CLU-003 (ADR-251) — a node that accepts them runs what the cluster publishes,
    // as before.
    #[test]
    fn ups_011_a_node_that_accepts_shared_plugins_runs_them() {
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let cfg = with_shared(&load("[cluster]\naccept_shared_plugins = true\n"), &shared).unwrap();
        assert_eq!(
            names(&cfg.upstream, |u| u.name.as_str()),
            ["plain", "bridge", "sock"]
        );
        assert_eq!(cfg.upstream_group.len(), 3);
        assert_eq!(cfg.route.len(), 3);
        assert!(cfg.upstream_check.reference.is_some());
    }

    // REQ: CLU-006, UPS-011 (ADR-251) — the key is this node's own: it never goes in the shared
    // part, so a node one version behind never sees it.
    #[test]
    fn clu_006_accept_shared_plugins_is_never_shared() {
        let shared = shared_part(&load(
            "[cluster]\naccept_shared_plugins = true\n[[upstream]]\nname = \"a\"\nurl = \"udp://9.9.9.9\"\n",
        ));
        assert!(shared.get("cluster").is_none(), "{shared}");
        assert!(!shared.to_string().contains("accept_shared_plugins"));
    }

    // REQ: UPS-011 (ADR-251) — a plugin upstream this node's own file defines (`node_only`, the
    // part of the file a replica keeps) is kept, with its own groups.
    #[test]
    fn ups_011_a_nodes_own_plugin_upstream_is_kept() {
        let local = load(
            "[[upstream]]\nname = \"mine\"\nurl = \"unix:///run/mine.sock\"\nnode_only = true\n[[upstream]]\nname = \"mine2\"\nurl = \"exec:///bin/mine\"\nargs = [\"-x\"]\nnode_only = true\n[[upstream_group]]\nname = \"local\"\nmembers = [\"mine\", \"mine2\"]\nnode_only = true\n[[route]]\nmatch_suffix = [\"here.test\"]\nupstream_group = \"local\"\nnode_only = true\n",
        );
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let (_, cfg, _) = received_and_run(&local, &shared);
        let up = names(&cfg.upstream, |u| u.name.as_str());
        assert!(
            up.contains(&"mine".to_owned()) && up.contains(&"mine2".to_owned()),
            "{up:?}"
        );
        let local_group = cfg
            .upstream_group
            .iter()
            .find(|g| g.name.as_str() == "local");
        assert_eq!(local_group.map(|g| g.members.len()), Some(2));
        assert!(
            cfg.route
                .iter()
                .any(|r| r.upstream_group.as_str() == "local")
        );
        assert!(!up.contains(&"bridge".to_owned()), "{up:?}");
    }

    // REQ: UPS-011 (ADR-251) — a plugin upstream of the cluster runs on a node whose own file
    // defines the same one (the same name, `url` and `args`, not `node_only`): the administrator of
    // the node wrote it, so setups that keep one file on every node keep working. The same name
    // with another `url` or other `args` is left out; a `node_only` definition of the node is the
    // one that runs under that name, and the cluster's is not run beside it.
    #[test]
    fn ups_011_a_shared_plugin_upstream_runs_where_the_node_file_defines_the_same_one() {
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let file = |extra: &str| {
            load(&format!(
                "{extra}[[upstream]]\nname = \"plain\"\nurl = \"udp://9.9.9.9\"\n"
            ))
        };
        let bridge = |url: &str, args: &str, node_only: &str| {
            format!("[[upstream]]\nname = \"bridge\"\nurl = \"{url}\"\nargs = {args}\n{node_only}")
        };
        let sock = "[[upstream]]\nname = \"sock\"\nurl = \"unix:///run/magic.sock\"\n";
        // Identical bridge and sock: both run, with their groups and routes.
        let own = file(&format!(
            "{}{sock}",
            bridge("exec:///usr/local/bin/bridge", "[\"--zone\", \"lab\"]", "")
        ));
        let (_, cfg, out) = received_and_run(&own, &shared);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(cfg.upstream.len(), 3);
        assert_eq!(cfg.route.len(), 3);
        // Only the bridge is defined here: the socket is left out, the groups adjust.
        let own = file(&bridge(
            "exec:///usr/local/bin/bridge",
            "[\"--zone\", \"lab\"]",
            "",
        ));
        let (_, cfg, out) = received_and_run(&own, &shared);
        assert_eq!(out.upstreams, ["sock"]);
        assert_eq!(
            names(&cfg.upstream, |u| u.name.as_str()),
            ["plain", "bridge"]
        );
        // The same name, another url or other args: left out.
        for other in [
            bridge("exec:///usr/local/bin/other", "[\"--zone\", \"lab\"]", ""),
            bridge("exec:///usr/local/bin/bridge", "[\"--zone\", \"home\"]", ""),
            bridge("exec:///usr/local/bin/bridge", "[]", ""),
        ] {
            let (_, cfg, out) = received_and_run(&file(&other), &shared);
            assert!(out.upstreams.contains(&"bridge".to_owned()), "{other}");
            assert_eq!(
                names(&cfg.upstream, |u| u.name.as_str()),
                ["plain"],
                "{other}"
            );
        }
        // The node's `node_only` definition replaces the cluster's of that name (when no shared
        // group names it: a shared group can't name a `node_only` upstream): it runs, once.
        let unused = shared_part(&load(
            "[[upstream]]
name = \"plain\"
url = \"udp://9.9.9.9\"
[[upstream]]
name = \"bridge\"
url = \"exec:///usr/local/bin/bridge\"
args = [\"--zone\", \"lab\"]
",
        ));
        let own = file(&bridge(
            "exec:///usr/local/bin/bridge",
            "[\"--zone\", \"lab\"]",
            "node_only = true
",
        ));
        let (_, cfg, out) = received_and_run(&own, &unused);
        assert!(out.is_empty(), "{out:?}");
        let bridges: Vec<_> = cfg
            .upstream
            .iter()
            .filter(|u| u.name.as_str() == "bridge")
            .collect();
        assert_eq!(bridges.len(), 1);
        assert!(bridges[0].node_only);
    }

    // REQ: UPS-011 (ADR-251) — a group of this node's own that names a shared plugin upstream the
    // node leaves out loses it as a member; one left empty, with its route, is left out too, and the
    // configuration still validates.
    #[test]
    fn ups_011_a_nodes_own_group_that_named_a_left_out_upstream_is_adjusted() {
        let local = load(
            "[[upstream]]\nname = \"keep\"\nurl = \"udp://9.9.9.9\"\nnode_only = true\n[[upstream_group]]\nname = \"mixed\"\nmembers = [\"keep\"]\nnode_only = true\n",
        );
        // The node's own groups name `bridge`, which only the cluster defines (a file written
        // for a primary that shares it; the node's own file can't load alone, so it is built here).
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let mut own = serde_json::to_value(&local).unwrap();
        own["upstream_group"] = serde_json::json!([
            {"name": "mixed", "members": ["keep", "bridge"], "node_only": true},
            {"name": "only", "members": ["bridge"], "node_only": true}
        ]);
        own["route"] = serde_json::json!([
            {"match_suffix": ["x.test"], "upstream_group": "only", "node_only": true}
        ]);
        let local: Config = serde_json::from_value(own).unwrap();
        let (_, cfg, _) = received_and_run(&local, &shared);
        let mixed = cfg
            .upstream_group
            .iter()
            .find(|g| g.name.as_str() == "mixed")
            .unwrap();
        assert_eq!(names(&mixed.members, |m| m.as_str()), ["keep"]);
        assert!(cfg.upstream_group.iter().all(|g| g.name.as_str() != "only"));
        assert!(
            cfg.route
                .iter()
                .all(|r| r.upstream_group.as_str() != "only")
        );
    }

    // REQ: UPS-011, CLU-003 (ADR-251) — what is left out is reported: the upstreams, the groups,
    // the route suffixes whose names the default group answers now. Nothing is reported when
    // nothing is left out.
    #[test]
    fn ups_011_the_node_reports_what_it_left_out() {
        let shared = shared_part(&load(PRIMARY_WITH_PLUGINS));
        let (_, _, out) = received_and_run(&load(""), &shared);
        assert_eq!(out.upstreams, ["bridge", "sock"]);
        assert_eq!(out.upstream_groups, ["lab"]);
        assert_eq!(out.client_groups, ["kids"]);
        assert_eq!(out.routes, 2);
        assert_eq!(out.route_suffixes, ["lab.test", "other.test"]);
        assert!(out.reference);
        assert!(!out.is_empty());
        let plain = shared_part(&load(
            "[[upstream]]\nname = \"a\"\nurl = \"udp://9.9.9.9\"\n",
        ));
        let (_, _, none) = received_and_run(&load(""), &plain);
        assert!(none.is_empty());
    }
}
