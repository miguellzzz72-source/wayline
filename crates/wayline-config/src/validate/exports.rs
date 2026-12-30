use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: OBS-006 (T7.17) — OTLP: an http(s) endpoint, a sane interval.
pub(super) fn otlp(cfg: &Config, r: &mut Report) {
    let o = &cfg.telemetry.otlp;
    if let Some(e) = &o.endpoint
        && !(e.starts_with("http://") || e.starts_with("https://"))
    {
        r.err(
            "telemetry.otlp.endpoint",
            "an http:// or https:// URL, e.g. http://otel-collector:4318",
        );
    }
    if o.interval_secs < 5 {
        r.err("telemetry.otlp.interval_secs", "at least 5 seconds");
    }
    // REQ: OBS-017 (T11.6) — traces go to the same collector.
    if o.endpoint.is_none() {
        for (field, on) in [
            ("traces_sample_every", o.traces_sample_every > 0),
            ("traces_slow_ms", o.traces_slow_ms > 0),
        ] {
            if on {
                r.err(
                    format!("telemetry.otlp.{field}"),
                    "traces are sent to the OTLP collector: set telemetry.otlp.endpoint too",
                );
            }
        }
    }
    // REQ: OBS-007 (T7.18)
    let d = &cfg.telemetry.dnstap;
    if d.socket.is_some() && d.address.is_some() {
        r.err("telemetry.dnstap", "set socket or address, not both");
    }
    if let Some(a) = &d.address {
        let hp = a.strip_prefix("tcp://").unwrap_or(a);
        if !hp
            .rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
        {
            r.err("telemetry.dnstap.address", "use tcp://host:port");
        }
    }
    if d.sample_every == 0 {
        r.err("telemetry.dnstap.sample_every", "at least 1 (every query)");
    }
    if d.buffer < 100 {
        r.err("telemetry.dnstap.buffer", "at least 100");
    }
}

/// REQ: OPS-004, FLT-004 (ADR-240) — `[outbound] proxy` is a URL this node can parse: a scheme
/// it supports, a host, and a port. The full parse (and a connection) happens when a fetch runs.
fn outbound(cfg: &Config, r: &mut Report) {
    if let Some(p) = &cfg.outbound.proxy
        && let Err(why) = proxy_url(p.as_str())
    {
        r.err("outbound.proxy", why);
    }
}

/// The shape of a proxy URL (`http://`, `socks5://` or `socks5h://`), without storing it.
fn proxy_url(s: &str) -> Result<(), &'static str> {
    let (scheme, rest) = s
        .split_once("://")
        .ok_or("a proxy URL looks like http://proxy.example:3128 or socks5://127.0.0.1:1080")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "socks5" | "socks5h") {
        return Err("the scheme is http://, socks5:// or socks5h://");
    }
    let rest = rest.trim_end_matches('/');
    let (auth, hostport) = match rest.rsplit_once('@') {
        Some((a, h)) => (Some(a), h),
        None => (None, rest),
    };
    if let Some(a) = auth {
        if matches!(scheme.as_str(), "socks5" | "socks5h") {
            let (u, p) = a
                .split_once(':')
                .ok_or("SOCKS5 proxy credentials look like user:password")?;
            if u.is_empty() || p.is_empty() || u.len() > 255 || p.len() > 255 {
                return Err("SOCKS5 proxy credentials are user:password, 1 to 255 bytes each");
            }
        } else {
            let (u, _) = a
                .split_once(':')
                .ok_or("HTTP proxy credentials look like user:password")?;
            if u.is_empty() {
                return Err("HTTP proxy credentials look like user:password");
            }
        }
    }
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (host, tail) = v6
            .split_once(']')
            .ok_or("a bracketed IPv6 address needs ]")?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("the brackets hold an invalid IPv6 address");
        }
        (host, tail.strip_prefix(':').ok_or("a port is required")?)
    } else {
        let (host, port) = hostport.rsplit_once(':').ok_or("a port is required")?;
        if host.contains(':') {
            return Err("write an IPv6 address in brackets, e.g. [::1]:1080");
        }
        (host, port)
    };
    if host.is_empty() {
        return Err("the host is empty");
    }
    if host.parse::<std::net::IpAddr>().is_err()
        && !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err("the host is an IP address or a DNS name");
    }
    let port: u16 = port
        .parse()
        .map_err(|_| "the port is a number from 1 to 65535")?;
    if port == 0 {
        return Err("the port is a number from 1 to 65535");
    }
    Ok(())
}

fn sinks(cfg: &Config, r: &mut Report) {
    use crate::SinkKind;
    const STATUSES: &[&str] = &[
        "cached",
        "forwarded",
        "stale",
        "refreshed",
        "local",
        "special",
        "blocked",
        "refused",
        "rate_limited",
        "malformed",
        "servfail",
        "dropped",
    ];
    let mut names = HashSet::new();
    for (i, s) in cfg.telemetry.sink.iter().enumerate() {
        let p = format!("telemetry.sink[{i}]");
        if s.name.is_empty() || !names.insert(s.name.as_str()) {
            r.err(format!("{p}.name"), "must be unique and not empty");
        }
        match s.kind {
            SinkKind::File => {
                if s.path.as_ref().is_none_or(|x| x.is_empty()) {
                    r.err(format!("{p}.path"), "a file sink needs `path`");
                }
                if s.max_bytes.bytes() < 1024 * 1024 {
                    r.err(format!("{p}.max_bytes"), "at least 1 MiB");
                }
            }
            SinkKind::Syslog => {
                let a = s.address.as_ref().map_or("", |x| x.as_str());
                let ok = a
                    .strip_prefix("udp://")
                    .or_else(|| a.strip_prefix("tcp://"))
                    .or_else(|| a.strip_prefix("tls://"))
                    .is_some_and(|hp| {
                        hp.rsplit_once(':')
                            .is_some_and(|(h, port)| !h.is_empty() && port.parse::<u16>().is_ok())
                    });
                if !ok {
                    r.err(
                        format!("{p}.address"),
                        "use udp://host:port, tcp://host:port, or tls://host:port",
                    );
                }
                // REQ: OBS-010 (T9.11)
                if s.tls_ca.is_some() && !a.starts_with("tls://") {
                    r.err(format!("{p}.tls_ca"), "only for tls:// syslog addresses");
                }
                if s.facility > 23 {
                    r.err(format!("{p}.facility"), "a syslog facility from 0 to 23");
                }
            }
            SinkKind::Webhook => {
                let u = s.url.as_ref().map_or("", |x| x.as_str());
                if !(u.starts_with("https://") || u.starts_with("http://")) {
                    r.err(
                        format!("{p}.url"),
                        "a webhook sink needs an http:// or https:// `url`",
                    );
                }
                if s.batch == 0 || s.batch > 10_000 {
                    r.err(format!("{p}.batch"), "from 1 to 10000");
                }
                if s.flush_secs == 0 {
                    r.err(format!("{p}.flush_secs"), "at least 1");
                }
                // REQ: OBS-010 (T9.11)
                if s.spill_max_bytes.is_some_and(|b| b.bytes() < 1024 * 1024) {
                    r.err(format!("{p}.spill_max_bytes"), "at least 1 MiB");
                }
            }
        }
        if s.spill_max_bytes.is_some() && s.kind != SinkKind::Webhook {
            r.err(format!("{p}.spill_max_bytes"), "only for webhook sinks");
        }
        if s.format == crate::SinkFormat::OtlpLogs && s.kind != SinkKind::Webhook {
            r.err(format!("{p}.format"), "otlp_logs is for webhook sinks");
        }
        if s.max_buffer < 100 {
            r.err(format!("{p}.max_buffer"), "at least 100");
        }
        for (j, st) in s.statuses.iter().enumerate() {
            if !STATUSES.contains(&st.as_str()) {
                r.err(
                    format!("{p}.statuses[{j}]"),
                    format!(
                        "unknown status `{}` (one of {})",
                        st.as_str(),
                        STATUSES.join(", ")
                    ),
                );
            }
        }
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    sinks(cfg, r);
    outbound(cfg, r);
}
