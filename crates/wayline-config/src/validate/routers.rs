use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: T8.2 — router integrations: unique names, http(s) URLs, the credentials each kind needs.
pub(super) fn validate(cfg: &Config, r: &mut Report) {
    let mut names = HashSet::new();
    let mut fritz_networks: Vec<(usize, crate::Cidr)> = Vec::new();
    for (i, x) in cfg.router.iter().enumerate() {
        let p = format!("router[{i}]");
        if x.name.is_empty() || !names.insert(x.name.as_str()) {
            r.err(format!("{p}.name"), "must be unique and not empty");
        }
        if !(x.url.starts_with("https://") || x.url.starts_with("http://")) {
            r.err(
                format!("{p}.url"),
                "an https:// URL, e.g. https://192.168.1.1",
            );
        }
        match x.kind {
            crate::RouterKind::Unifi => {
                if x.api_key_file.is_none() && (x.username.is_none() || x.password_file.is_none()) {
                    r.err(
                        p.clone(),
                        "UniFi needs api_key_file, or username and password_file",
                    );
                }
            }
            crate::RouterKind::Opnsense => {
                if x.api_key_file.is_none() || x.api_secret_file.is_none() {
                    r.err(p.clone(), "OPNsense needs api_key_file and api_secret_file");
                }
            }
            crate::RouterKind::Mikrotik => {
                if x.username.is_none() || x.password_file.is_none() {
                    r.err(
                        p.clone(),
                        "MikroTik needs username and password_file (a read-only RouterOS user)",
                    );
                }
                mikrotik(x, &p, r);
            }
            crate::RouterKind::Fritzbox => {
                fritzbox(x, i, &p, &mut fritz_networks, r);
            }
        }
        if x.kind != crate::RouterKind::Fritzbox && !x.client_subnets.is_empty() {
            r.err(format!("{p}.client_subnets"), "only for type fritzbox");
        }
        if x.interval_secs < 30 {
            r.err(format!("{p}.interval_secs"), "at least 30 seconds");
        }
        if x.offline_days > 365 {
            r.err(
                format!("{p}.offline_days"),
                "at most 365 days (0: only the connected clients)",
            );
        }
        // REQ: FLT-006 (ADR-207) — like an unchecked certificate: anything on the path can answer.
        if x.url.starts_with("http://") {
            r.warn(format!("{p}.url: plain http:// isn't authenticated (prefer https:// with tls_ca; keep the route to the router private)"));
        }
        if x.tls_insecure_skip_verify {
            r.warn(format!("{p}.tls_insecure_skip_verify: the router's certificate isn't checked (prefer tls_ca, with tls_server_name if the certificate doesn't name the address)"));
        }
        if let Some(n) = &x.tls_server_name {
            let host_name = !n.is_empty()
                && n.len() <= 253
                && n.split('.').all(|l| {
                    !l.is_empty()
                        && l.len() <= 63
                        && !l.starts_with('-')
                        && !l.ends_with('-')
                        && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                });
            if !host_name {
                r.err(
                    format!("{p}.tls_server_name"),
                    "a host name, e.g. unifi.local",
                );
            } else if !x.url.starts_with("https://") {
                r.err(format!("{p}.tls_server_name"), "only for an https:// url");
            } else if x.tls_insecure_skip_verify {
                r.err(
                    format!("{p}.tls_server_name"),
                    "has no effect with tls_insecure_skip_verify (the certificate isn't checked)",
                );
            }
        }
    }
}

/// REQ: FLT-006 (ADR-207) — why a FRITZ!Box client network is warned about: wider than /16, or
/// outside the private ranges (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16). From /16 on, the first
/// 16 bits decide that for every address of the network.
fn wide_or_public(net: &crate::Cidr) -> Option<&'static str> {
    let std::net::IpAddr::V4(addr) = net.addr else {
        return None;
    };
    if net.prefix < 16 {
        Some("is wider than /16")
    } else if !addr.is_private() {
        Some("is outside the private ranges (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16)")
    } else {
        None
    }
}

/// Whether `url` is an origin: a scheme, a host and a port (a trailing `/` allowed), with no path,
/// query, fragment or user. A URL without `://` is the generic check's (`routers`).
fn origin_only(url: &str) -> bool {
    url.split_once("://").is_none_or(|(_, rest)| {
        let authority = rest.strip_suffix('/').unwrap_or(rest);
        !authority.is_empty() && !authority.contains(['/', '?', '#', '@'])
    })
}

/// REQ: T8.2 (ADR-224) — a MikroTik router: the REST path is appended to its URL, so the URL is an
/// origin (a user in it would also be sent and shown in its errors); it signs in with a RouterOS
/// user and its password, never an API key; HTTP Basic ends a username at its first `:`.
fn mikrotik(router: &crate::RouterConfig, path: &str, report: &mut Report) {
    if !origin_only(router.url.as_str()) {
        report.err(
            format!("{path}.url"),
            "scheme, host and port only, e.g. https://192.168.88.1 (no path, query or user)",
        );
    }
    if router.api_key_file.is_some() || router.api_secret_file.is_some() {
        report.err(
            path.to_owned(),
            "MikroTik signs in with username and password_file, not an API key",
        );
    }
    if router.username.as_deref().is_some_and(|u| u.contains(':')) {
        report.err(
            format!("{path}.username"),
            "no `:` (HTTP Basic ends the username at the first `:`)",
        );
    }
}

// REQ: FLT-006 — match a routed query only against its configured FRITZ!Box network.
fn fritzbox(
    router: &crate::RouterConfig,
    index: usize,
    path: &str,
    networks: &mut Vec<(usize, crate::Cidr)>,
    report: &mut Report,
) {
    // The TR-064 paths are appended to the URL, so it is an origin and nothing else.
    if !origin_only(router.url.as_str()) {
        report.err(
            format!("{path}.url"),
            "scheme, host and port only, e.g. https://192.168.178.1:49443 (no path, query or user)",
        );
    }
    let subnets = format!("{path}.client_subnets");
    if router.client_subnets.is_empty() {
        report.err(subnets.clone(), "one or more IPv4 client networks");
    }
    for subnet in &router.client_subnets {
        let Some(net) = crate::Cidr::parse(subnet.as_str())
            .ok()
            .filter(|net| net.addr.is_ipv4())
        else {
            report.err(subnets.clone(), "expected an IPv4 client network");
            continue;
        };
        if networks.iter().any(|(other, previous)| {
            *other != index && (previous.contains(net.addr) || net.contains(previous.addr))
        }) {
            report.err(
                subnets.clone(),
                "must not overlap another FRITZ!Box's networks",
            );
        }
        // REQ: FLT-006 (ADR-207) — the box's list names, and can identify, devices at every
        // address of its networks: one wider than /16 or outside the private ranges is warned
        // about (never refused).
        if let Some(why) = wide_or_public(&net) {
            report.warn(format!(
                "{subnets}: `{}` {why}; this box's list names, and can identify, devices at every address in it (list only the networks behind this box)",
                subnet.as_str()
            ));
        }
        networks.push((index, net));
    }
    // REQ: T8.2 (ADR-208) — a user and its password (the whole list, signed in), or neither.
    if router.api_key_file.is_some() || router.api_secret_file.is_some() {
        report.err(
            path.to_owned(),
            "FRITZ!Box signs in with username and password_file, not an API key",
        );
    }
    if router.username.is_some() != router.password_file.is_some() {
        report.err(
            path.to_owned(),
            "FRITZ!Box needs username and password_file together (neither: read without sign-in)",
        );
    }
}
