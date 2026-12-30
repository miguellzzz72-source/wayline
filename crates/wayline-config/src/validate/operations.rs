use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

/// A domain name for a suffix list (a leading `*.` and a trailing dot are allowed).
fn suffix_name_ok(n: &str) -> bool {
    let bare = n.trim().trim_start_matches("*.").trim_end_matches('.');
    !bare.is_empty()
        && bare.len() <= 253
        && bare.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

// REQ: OBS-022 (T12.1) — excluded names are domain names (a leading `*.` is allowed); at most
// 1,000 of each, so the per-event check stays cheap.
fn exclusions(cfg: &Config, r: &mut Report) {
    let x = &cfg.exclusions;
    for (i, n) in x.names.iter().enumerate() {
        if !suffix_name_ok(n) {
            r.err(
                format!("exclusions.names[{i}]"),
                format!("`{n}` isn't a domain name (e.g. connectivitycheck.gstatic.com)"),
            );
        }
    }
    for (what, n) in [("names", x.names.len()), ("clients", x.clients.len())] {
        if n > 1000 {
            r.err(format!("exclusions.{what}"), "at most 1,000");
        }
    }
    // REQ: OBS-037 — internal names are domain names too, at most 100.
    let names = &cfg.telemetry.internal_names;
    for (i, n) in names.iter().enumerate() {
        if !suffix_name_ok(n) {
            r.err(
                format!("telemetry.internal_names[{i}]"),
                format!("`{n}` isn't a domain name (e.g. lan or home.arpa)"),
            );
        }
    }
    if names.len() > 100 {
        r.err("telemetry.internal_names", "at most 100");
    }
}

// REQ: OBS-024 (T13.1) — bounds a Pi and a pod can both keep; a window of at most 7 days.
fn simulate(cfg: &Config, r: &mut Report) {
    let s = &cfg.simulate;
    if !(1..=300).contains(&s.max_secs) {
        r.err("simulate.max_secs", "from 1 to 300 seconds");
    }
    if s.max_rows < 1000 {
        r.err("simulate.max_rows", "at least 1000");
    }
    match crate::schema::window_secs(&s.default_window) {
        Some(w) if w <= 7 * 86_400 => {}
        Some(_) => r.err("simulate.default_window", "at most 7 days (7d)"),
        None => r.err(
            "simulate.default_window",
            format!(
                "`{}`: a number and m, h, or d (e.g. 24h)",
                &*s.default_window
            ),
        ),
    }
}

// REQ: CLU-013 (T13.2) — rollout bounds, and canaries that can name a node.
fn rollout(cfg: &Config, r: &mut Report) {
    let o = &cfg.cluster.rollout;
    if o.bake_secs < 5 {
        r.err("cluster.rollout.bake_secs", "at least 5 seconds");
    }
    if o.max_bake_secs < o.bake_secs {
        r.err("cluster.rollout.max_bake_secs", "at least bake_secs");
    }
    if !(0.0..=100.0).contains(&o.servfail_pct) {
        r.err("cluster.rollout.servfail_pct", "a percentage, 0 to 100");
    }
    if !(1..=200).contains(&o.history) {
        r.err("cluster.rollout.history", "from 1 to 200 versions");
    }
    for (i, c) in o.canaries.iter().enumerate() {
        let c = c.as_str().trim();
        let ok = c == "ephemeral"
            || c.strip_prefix("site:")
                .is_some_and(|s| !s.trim().is_empty())
            || (!c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !ok {
            r.err(
                format!("cluster.rollout.canaries[{i}]"),
                format!("`{c}`: a node ID, `site:<name>`, or `ephemeral`"),
            );
        }
    }
}

// REQ: FLT-017 (T15.1) — map rules name groups that exist and kinds Wayline knows; the
// default group exists; namespace names are plain. A label value naming a missing group is
// only logged at runtime (the cluster's labels aren't configuration).
// REQ: CLU-014 — a scheduled drill names its nodes, a length of 15 to 300 s, an hour, a known
// zone and group, and not both a group and devices.
fn drill(cfg: &Config, r: &mut Report) {
    let d = &cfg.drill;
    if !(15..=300).contains(&d.for_secs) {
        r.err(
            "drill.for_secs",
            "15 to 300 seconds: longer, a drill is an outage",
        );
    }
    if d.hour > 23 {
        r.err("drill.hour", "an hour of the day, 0 to 23");
    }
    if let Some(tz) = &d.tz
        && let Err(e) = crate::schedule::time_zone(Some(tz.as_str()))
    {
        r.err("drill.tz", e);
    }
    if let Some(g) = &d.group {
        let known = g.as_str() == "default" || cfg.group.iter().any(|x| x.name == *g);
        if !known {
            r.err("drill.group", format!("unknown group `{g}`"));
        }
        if !d.clients.is_empty() {
            r.err("drill.clients", "set `group` or `clients`, not both");
        }
    }
    if d.schedule == crate::schema::DrillSchedule::Monthly && d.nodes.is_empty() {
        r.err(
            "drill.nodes",
            "name the nodes that drill themselves (sites, pod names, or node IDs)",
        );
    }
}

fn kubernetes(cfg: &Config, r: &mut Report) {
    let k = &cfg.kubernetes;
    let groups: HashSet<&str> = cfg
        .group
        .iter()
        .map(|g| g.name.as_str())
        .chain(["default"])
        .collect();
    if !k.default_group.is_empty() && !groups.contains(k.default_group.as_str()) {
        r.err(
            "kubernetes.default_group",
            format!("unknown group `{}`", k.default_group),
        );
    }
    if k.label.is_empty() || k.label.contains(char::is_whitespace) {
        r.err("kubernetes.label", "a label key such as wayline.io/group");
    }
    let plain = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'*'))
    };
    for (key, list) in [
        ("namespaces", &k.namespaces),
        ("exclude_namespaces", &k.exclude_namespaces),
    ] {
        for (i, n) in list.iter().enumerate() {
            if !plain(n) || n.contains('*') {
                r.err(
                    format!("kubernetes.{key}[{i}]"),
                    "a namespace name (lowercase letters, digits, and dashes)",
                );
            }
        }
    }
    let mut keys = HashSet::new();
    for (i, m) in k.map.iter().enumerate() {
        let p = format!("kubernetes.map[{i}]");
        if !plain(&m.namespace) {
            r.err(
                format!("{p}.namespace"),
                "a namespace or a glob such as `media*` or `*`",
            );
        }
        if !m.kind.is_empty() && !crate::schema::WORKLOAD_KINDS.contains(&m.kind.as_str()) {
            r.err(
                format!("{p}.kind"),
                format!(
                    "one of {} (or leave it out for any)",
                    crate::schema::WORKLOAD_KINDS.join(", ")
                ),
            );
        }
        if !m.name.is_empty() && !plain(&m.name) {
            r.err(format!("{p}.name"), "a workload name (no `/` or spaces)");
        }
        if !groups.contains(m.group.as_str()) {
            r.err(format!("{p}.group"), format!("unknown group `{}`", m.group));
        }
        if !keys.insert(m.key()) {
            r.err(p, format!("a second rule for `{}`", m.key()));
        }
    }
}

// REQ: OBS-025 (T13.3) — a device kind belongs to one group at most; bounded device counts.
fn identify(cfg: &Config, r: &mut Report) {
    if !(1..=65_536).contains(&cfg.identify.max_clients) {
        r.err("identify.max_clients", "from 1 to 65536");
    }
    let mut owner: std::collections::BTreeMap<crate::DeviceClass, &str> =
        std::collections::BTreeMap::new();
    for (i, g) in cfg.group.iter().enumerate() {
        for c in &g.device_classes {
            if *c == crate::DeviceClass::Unknown {
                r.err(
                    format!("group[{i}].device_classes"),
                    "`unknown` can't be suggested for a group",
                );
            } else if let Some(other) = owner.insert(*c, g.name.as_str())
                && other != g.name.as_str()
            {
                r.err(
                    format!("group[{i}].device_classes"),
                    format!(
                        "`{}` is claimed by group `{other}` too: a kind of device can belong to one group",
                        c.as_str()
                    ),
                );
            }
        }
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    exclusions(cfg, r);
    simulate(cfg, r);
    identify(cfg, r);
    kubernetes(cfg, r);
    drill(cfg, r);
    rollout(cfg, r);
}
