use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: OBS-010 (T7.13) — event sinks: unique names and what each kind needs.
// REQ: DNS-018 (T7.22) — zones: a valid, unique apex; known groups; records under it.
fn zones(cfg: &Config, r: &mut Report) {
    let mut apexes = HashSet::new();
    let lower = |s: &str| s.trim_end_matches('.').to_ascii_lowercase();
    for (i, z) in cfg.zone.iter().enumerate() {
        let apex = lower(&z.name);
        if apex.is_empty() || apex.split('.').any(str::is_empty) {
            r.err(format!("zone[{i}].name"), "a domain, e.g. home.example.com");
        }
        let key = (apex.clone(), {
            let mut g: Vec<String> = z
                .groups
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            g.sort();
            g
        });
        if !apexes.insert(key) {
            r.err(
                format!("zone[{i}].name"),
                "the same zone twice for the same groups",
            );
        }
        if z.file.is_none() && z.record.is_empty() {
            r.err(format!("zone[{i}]"), "give a file or records");
        }
        for (j, g) in z.groups.iter().enumerate() {
            if g.as_str() != "default" && !cfg.group.iter().any(|x| x.name == *g) {
                r.err(
                    format!("zone[{i}].groups[{j}]"),
                    format!("no group `{}`", g.as_str()),
                );
            }
        }
        for (j, rec) in z.record.iter().enumerate() {
            let n = lower(rec.name.trim_start_matches("*."));
            if n != apex && !n.ends_with(&format!(".{apex}")) {
                r.err(
                    format!("zone[{i}].record[{j}].name"),
                    format!("not under {apex}"),
                );
            }
        }
    }
}

// REQ: FLT-014, FLT-015 (T7.20) — rewrites and rebinding exceptions are names; a rewrite's
// answer is an address or a name.
fn rewrites(cfg: &Config, r: &mut Report) {
    let name_ok = |s: &str| {
        let s = s.trim_end_matches('.');
        !s.is_empty()
            && s.len() <= 253
            && s.split('.').all(|l| {
                !l.is_empty()
                    && l.len() <= 63
                    && l.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
    };
    for (i, g) in cfg.group.iter().enumerate() {
        for (j, a) in g.rebinding_allow.iter().enumerate() {
            if !name_ok(a) {
                r.err(
                    format!("group[{i}].rebinding_allow[{j}]"),
                    "a domain, e.g. plex.direct",
                );
            }
        }
        // REQ: DNS-016 (T7.21)
        // REQ: DNS-016 (T9.10)
        if !g.dns64 && !g.dns64_exclude.is_empty() {
            r.err(
                format!("group[{i}].dns64_exclude"),
                "only with `dns64 = true`",
            );
        }
        // REQ: FLT-016 (T12.5) — DNS64 makes up AAAA answers; filtering them contradicts it.
        if g.dns64 && g.filter_aaaa {
            r.err(
                format!("group[{i}].filter_aaaa"),
                "not with `dns64 = true` (DNS64 makes AAAA answers; this removes them)",
            );
        }
        if let Some(p) = g.dns64_prefix
            && (!p.addr.is_ipv6() || p.prefix != 96)
        {
            r.err(
                format!("group[{i}].dns64_prefix"),
                "an IPv6 /96, e.g. 64:ff9b::/96",
            );
        }
        let mut seen = HashSet::new();
        for (j, w) in g.rewrite.iter().enumerate() {
            let d = w.domain.trim_start_matches("*.");
            if !name_ok(d) {
                r.err(
                    format!("group[{i}].rewrite[{j}].domain"),
                    "a domain, or *.domain for every name under it",
                );
            } else if !seen.insert(w.domain.to_ascii_lowercase()) {
                r.err(
                    format!("group[{i}].rewrite[{j}].domain"),
                    "rewritten twice in this group",
                );
            }
            if w.answer.parse::<std::net::IpAddr>().is_err() && !name_ok(&w.answer) {
                r.err(
                    format!("group[{i}].rewrite[{j}].answer"),
                    "an IP address or a domain",
                );
            }
        }
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    rewrites(cfg, r);
    zones(cfg, r);
}
