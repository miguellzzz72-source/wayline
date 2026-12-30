use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: OBS-010 (ADR-209) — a Telegram destination has a chat and a token file and nothing else's;
// no other kind has them.
fn telegram(d: &crate::schema::AlertDestination, p: &str, r: &mut Report) {
    if d.kind != crate::schema::AlertKind::Telegram {
        for (field, set) in [
            ("chat_id", d.chat_id.is_some()),
            ("bot_token_file", d.bot_token_file.is_some()),
        ] {
            if set {
                r.err(format!("{p}.{field}"), "only for telegram destinations");
            }
        }
        return;
    }
    if !d.url.is_empty() {
        r.err(
            format!("{p}.url"),
            "leave it out: telegram always sends to api.telegram.org",
        );
    }
    if d.token_file.is_some() {
        r.err(format!("{p}.token_file"), "telegram reads bot_token_file");
    }
    if d.bot_token_file
        .as_ref()
        .is_none_or(|v| v.trim().is_empty())
    {
        r.err(
            format!("{p}.bot_token_file"),
            "a file holding the bot's token",
        );
    }
    if d.chat_id.as_ref().is_none_or(|v| v.trim().is_empty()) {
        r.err(
            format!("{p}.chat_id"),
            "the chat's ID, or a public channel's @name",
        );
    }
}

// REQ: OBS-010 (T7.12) — alerts: unique names, rules sent to destinations that exist,
// http(s) URLs, a sane interval and threshold.
fn alerts(cfg: &Config, r: &mut Report) {
    let a = &cfg.alerts;
    if a.interval_secs < 5 {
        r.err("alerts.interval_secs", "at least 5 seconds");
    }
    let mut names = HashSet::new();
    for (i, d) in a.destination.iter().enumerate() {
        let p = format!("alerts.destination[{i}]");
        if d.name.is_empty() || !names.insert(d.name.as_str()) {
            r.err(format!("{p}.name"), "must be unique and not empty");
        }
        let u = d.url.as_str();
        telegram(d, &p, r);
        if d.kind == crate::schema::AlertKind::Email {
            // REQ: OBS-010 (T9.4)
            if !(u.starts_with("smtp://")
                || u.starts_with("smtps://")
                || u.starts_with("smtp+insecure://"))
            {
                r.err(
                    format!("{p}.url"),
                    "use smtp://host:587 (STARTTLS), smtps://host:465 (TLS), or smtp+insecure://host:port (a local catcher)",
                );
            }
            if d.from.as_ref().is_none_or(|f| !f.as_str().contains('@')) {
                r.err(format!("{p}.from"), "the sender's email address");
            }
            if d.to.is_empty() || d.to.iter().any(|t| !t.as_str().contains('@')) {
                r.err(format!("{p}.to"), "one or more email addresses");
            }
            if d.username.is_some() != d.password_file.is_some() {
                r.err(
                    format!("{p}.password_file"),
                    "username and password_file go together",
                );
            }
            if d.username.is_some() && u.starts_with("smtp+insecure://") {
                r.err(
                    format!("{p}.url"),
                    "a password is never sent unencrypted: use smtp:// or smtps://",
                );
            }
        } else if d.kind != crate::schema::AlertKind::Telegram
            && !(u.starts_with("https://") || u.starts_with("http://"))
        {
            r.err(format!("{p}.url"), "use an http:// or https:// URL");
        }
    }
    let mut rules = HashSet::new();
    for (i, x) in a.rule.iter().enumerate() {
        let p = format!("alerts.rule[{i}]");
        if x.name.is_empty() || !rules.insert(x.name.as_str()) {
            r.err(format!("{p}.name"), "must be unique and not empty");
        }
        if x.to.is_empty() {
            r.err(format!("{p}.to"), "name at least one destination");
        }
        for (j, t) in x.to.iter().enumerate() {
            if !a.destination.iter().any(|d| d.name == *t) {
                r.err(
                    format!("{p}.to[{j}]"),
                    format!("no destination `{}`", t.as_str()),
                );
            }
        }
        if x.when == crate::schema::AlertWhen::CertExpiring {
            // REQ: OBS-020 (T11.3) — days, not a percentage.
            if let Some(t) = x.threshold
                && !(1.0..=365.0).contains(&t)
            {
                r.err(format!("{p}.threshold"), "days from 1 to 365");
            }
        } else if let Some(t) = x.threshold
            && !(0.0..=100.0).contains(&t)
        {
            r.err(format!("{p}.threshold"), "a percentage from 0 to 100");
        }
    }
}

/// REQ: OBS-020 (T11.3) — a probe target's address: `scheme://IP:port[/path]` with a scheme a
/// probe speaks (the path for `https://` and `h3://` only). `Err` says what's wrong.
pub fn probe_target(t: &str) -> Result<(&str, std::net::SocketAddr, Option<&str>), &'static str> {
    let (scheme, rest) = t
        .split_once("://")
        .ok_or("use scheme://IP:port, e.g. udp://192.168.5.112:53")?;
    if !matches!(scheme, "udp" | "tcp" | "tls" | "https" | "h3" | "quic") {
        return Err("the scheme is udp, tcp, tls, https, h3, or quic");
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(&rest[i..])),
        None => (rest, None),
    };
    if path.is_some() && !matches!(scheme, "https" | "h3") {
        return Err("only https:// and h3:// targets take a path");
    }
    let addr = authority
        .parse::<std::net::SocketAddr>()
        .map_err(|_| "an IP address and port, e.g. 192.168.5.112:53 or [fd00::53]:53")?;
    Ok((scheme, addr, path))
}

// REQ: OBS-019 (T11.4) — second opinions: a reference group that exists, a bounded history,
// and a warning when the sample is large enough to add noticeable upstream traffic.
pub(super) fn upstream_check(cfg: &Config, r: &mut Report) {
    let c = &cfg.upstream_check;
    if let Some(g) = &c.reference {
        match cfg.upstream_group.iter().find(|x| x.name == *g) {
            None => r.err(
                "upstream_check.reference",
                format!("no upstream group `{}`", g.as_str()),
            ),
            // REQ: CLU-006 — the setting is shared; a node-only group is on one node only.
            Some(x) if x.node_only => r.err(
                "upstream_check.reference",
                format!(
                    "upstream group `{}` is node_only; pick a shared group",
                    g.as_str()
                ),
            ),
            Some(_) => {}
        }
    }
    if !(1..=1000).contains(&c.keep) {
        r.err("upstream_check.keep", "from 1 to 1000");
    }
    if (1..100).contains(&c.sample_every) {
        r.warn(format!(
            "upstream_check.sample_every = {}: one forwarded question in {} is asked twice (more upstream traffic, and the second upstream sees those names)",
            c.sample_every, c.sample_every
        ));
    }
}

// REQ: OBS-020 (T11.3) — probes: a sane schedule and timeout, targets by IP.
fn probes(cfg: &Config, r: &mut Report) {
    let p = &cfg.probe;
    if p.interval_secs < 5 {
        r.err("probe.interval_secs", "at least 5 seconds");
    }
    if !(100..=10_000).contains(&p.timeout_ms) {
        r.err("probe.timeout_ms", "from 100 to 10000 milliseconds");
    }
    if p.timeout_ms / 1000 >= p.interval_secs {
        r.err("probe.timeout_ms", "shorter than interval_secs");
    }
    for (i, t) in p.targets.iter().enumerate() {
        if let Err(why) = probe_target(t) {
            r.err(format!("probe.targets[{i}]"), why);
        }
    }
    if !(1..=365).contains(&p.cert_warn_days) {
        r.err("probe.cert_warn_days", "from 1 to 365 days");
    }
}

// REQ: OBS-016 (T11.1) — objectives below 100% (a 100% target leaves no budget to burn), a
// threshold Prometheus can compute too, a window the rollups hold.
fn slo(cfg: &Config, r: &mut Report) {
    let s = &cfg.slo;
    for (key, t) in [
        ("slo.availability_target", s.availability_target),
        ("slo.latency_target", s.latency_target),
    ] {
        if !(50.0..100.0).contains(&t) {
            r.err(
                key,
                "a percentage from 50 up to (not including) 100, e.g. 99.9",
            );
        }
    }
    if !crate::schema::SLO_LATENCY_MS.contains(&s.latency_ms) {
        r.err(
            "slo.latency_ms",
            format!(
                "one of {} (the /metrics histogram's bucket bounds)",
                crate::schema::SLO_LATENCY_MS
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }
    if !(1..=90).contains(&s.window_days) {
        r.err("slo.window_days", "from 1 to 90 days");
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    alerts(cfg, r);
    slo(cfg, r);
    probes(cfg, r);
}
