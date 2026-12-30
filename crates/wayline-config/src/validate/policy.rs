use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: FLT-010 (T7.10) — schedules: unique names, known lists and services for their
// action, readable windows, and groups that name schedules that exist.
fn schedules(cfg: &Config, r: &mut Report) {
    use crate::schema::ScheduleAction;
    let mut names = HashSet::new();
    for (i, s) in cfg.schedule.iter().enumerate() {
        let p = format!("schedule[{i}]");
        if s.name.is_empty() || !names.insert(s.name.as_str()) {
            r.err(format!("{p}.name"), "must be unique and not empty");
        }
        match s.action {
            ScheduleAction::EnableLists if s.lists.is_empty() => {
                r.err(
                    format!("{p}.lists"),
                    "`enable_lists` needs at least one list",
                );
            }
            ScheduleAction::BlockServices if s.services.is_empty() => {
                r.err(
                    format!("{p}.services"),
                    "`block_services` needs at least one service",
                );
            }
            _ => {}
        }
        for (j, l) in s.lists.iter().enumerate() {
            if !cfg.list.iter().any(|x| x.name == *l) {
                r.err(
                    format!("{p}.lists[{j}]"),
                    format!("no list `{}`", l.as_str()),
                );
            }
        }
        for (j, x) in s.services.iter().enumerate() {
            if crate::services::find(x.as_str()).is_none() {
                r.err(
                    format!("{p}.services[{j}]"),
                    format!("no service `{}` (see `wayline services list`)", x.as_str()),
                );
            }
        }
        if s.window.is_empty() {
            r.err(format!("{p}.window"), "needs at least one window");
        }
        for (j, w) in s.window.iter().enumerate() {
            if let Err(e) = crate::schedule::parse_window(w) {
                r.err(format!("{p}.window[{j}]"), e);
            }
        }
        if let Some(tz) = &s.tz
            && let Err(e) = crate::schedule::time_zone(Some(tz.as_str()))
        {
            r.err(format!("{p}.tz"), e);
        }
    }
    for (i, g) in cfg.group.iter().enumerate() {
        for (j, s) in g.schedules.iter().enumerate() {
            if !cfg.schedule.iter().any(|x| x.name == *s) {
                r.err(
                    format!("group[{i}].schedules[{j}]"),
                    format!("no schedule `{}`", s.as_str()),
                );
            }
        }
    }
}

// REQ: OBS-038 (ADR-161) — anomaly mutes: unique names, at least one device or group and one
// kind, devices and groups that exist and have addresses, a readable end time.
/// REQ: OPS-012 (ADR-163) — the watchdog's limits.
fn watchdog(cfg: &Config, r: &mut Report) {
    let w = &cfg.watchdog;
    if !(20..=600).contains(&w.stall_secs) {
        r.err(
            "watchdog.stall_secs",
            "use 20 to 600 seconds: a busy node still answers within a few seconds, and a longer wait only delays the restart",
        );
    }
    if w.max_restarts_per_hour > 60 {
        r.err(
            "watchdog.max_restarts_per_hour",
            "use 0 to 60 (0 never restarts)",
        );
    }
}

fn anomaly_mutes(cfg: &Config, r: &mut Report) {
    if cfg.anomaly_mute.len() > crate::schema::MAX_ANOMALY_MUTES {
        r.err(
            "anomaly_mute",
            format!("at most {} anomaly mutes", crate::schema::MAX_ANOMALY_MUTES),
        );
    }
    let mut names = HashSet::new();
    for (i, m) in cfg.anomaly_mute.iter().enumerate() {
        let p = format!("anomaly_mute[{i}]");
        if !names.insert(m.name.as_str()) {
            r.err(format!("{p}.name"), format!("`{}` is used twice", m.name));
        }
        for (field, msg) in crate::mute::problems(cfg, m) {
            r.err(format!("{p}.{field}"), msg);
        }
    }
}

// REQ: FLT-012 (T7.9) — blocked services exist; `svc-` list names are theirs.
fn services(cfg: &Config, r: &mut Report) {
    for (i, g) in cfg.group.iter().enumerate() {
        for (j, s) in g.blocked_services.iter().enumerate() {
            if crate::services::find(s.as_str()).is_none() {
                r.err(
                    format!("group[{i}].blocked_services[{j}]"),
                    format!("no service `{}` (see `wayline services list`)", s.as_str()),
                );
            }
        }
    }
    for (i, l) in cfg.list.iter().enumerate() {
        if l.name.as_str().starts_with(crate::services::PREFIX) {
            r.err(
                format!("list[{i}].name"),
                format!(
                    "names starting with `{}` are kept for blocked services",
                    crate::services::PREFIX
                ),
            );
        }
    }
}

/// REQ: FLT-005 (T6.12, ADR-067; GitHub issue #73) — can a quick rule name `dev`? A configured
/// device (`[[client]]`) by its name in any case, or an IP or CIDR; `names` are the configured
/// devices' names, lowercased. Nothing else is a target, and the answer comes from the
/// configuration alone, so every node gives the same one: a name a router, mDNS, or another node
/// gives an address (what the query log shows for a device nobody named) is not a device here.
#[must_use]
pub fn rule_device_known<S: std::hash::BuildHasher>(names: &HashSet<String, S>, dev: &str) -> bool {
    names.contains(&dev.to_ascii_lowercase()) || crate::Cidr::parse(dev).is_ok()
}

// REQ: FLT-005 (T6.12, ADR-067) — quick rules: a real domain, known groups, devices that are
// named devices or addresses, a readable expiry, unique IDs, and at most MAX_RULES.
fn rules(cfg: &Config, r: &mut Report) {
    let groups: HashSet<&str> = cfg
        .group
        .iter()
        .map(|g| g.name.as_str())
        .chain(["default"])
        .collect();
    if cfg.rule.len() > crate::schema::MAX_RULES {
        r.err(
            "rule",
            format!("at most {} quick rules", crate::schema::MAX_RULES),
        );
    }
    let devices: HashSet<String> = cfg
        .client
        .iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    let mut ids = HashSet::new();
    for (i, rule) in cfg.rule.iter().enumerate() {
        let p = format!("rule[{i}]");
        if rule.id.is_empty() || !ids.insert(rule.id.as_str()) {
            r.err(
                format!("{p}.id"),
                format!("must be unique and not empty (`{}`)", rule.id),
            );
        }
        let d = rule.domain.trim_end_matches('.');
        if d.is_empty()
            || d.len() > 253
            || d.split('.').any(|l| l.is_empty() || l.len() > 63)
            || d.contains(['*', '/', ' '])
        {
            r.err(
                format!("{p}.domain"),
                format!(
                    "`{}` isn't a domain name (subdomains are included; no wildcards)",
                    rule.domain
                ),
            );
        }
        for (j, dev) in rule.devices.iter().enumerate() {
            if !rule_device_known(&devices, dev) {
                r.err(
                    format!("{p}.devices[{j}]"),
                    format!("`{dev}` isn't a named device (`[[client]]`), an IP, or a CIDR"),
                );
            }
        }
        for (j, g) in rule.groups.iter().enumerate() {
            if !groups.contains(g.as_str()) {
                r.err(format!("{p}.groups[{j}]"), format!("unknown group `{g}`"));
            }
        }
        if let Some(e) = &rule.expires
            && crate::types::parse_rfc3339(e).is_none()
        {
            r.err(
                format!("{p}.expires"),
                format!("`{e}` isn't an RFC 3339 time like 2026-10-05T21:30:00Z"),
            );
        }
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    rules(cfg, r);
    services(cfg, r);
    schedules(cfg, r);
    anomaly_mutes(cfg, r);
    watchdog(cfg, r);
}
