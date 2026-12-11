//! Semantic validation beyond what serde enforces. Collects *every* problem, each with its path.

use std::collections::{HashMap, HashSet};

use crate::schema::{CONFIG_VERSION, Config, HttpVersion, Strategy};
use crate::{ConfigError, SafeString};

/// URL schemes accepted for upstreams (`spec/04` §2).
pub const UPSTREAM_SCHEMES: &[&str] = &[
    "udp",
    "tcp",
    "tls",
    "https",
    "h3",
    "quic",
    "sdns",
    "recursive",
    "unix",
    "exec",
];

/// Accumulates errors and warnings during validation.
struct Report<'a> {
    errors: &'a mut Vec<ConfigError>,
    warnings: Vec<String>,
}

impl Report<'_> {
    fn err(&mut self, path: impl Into<String>, msg: impl std::fmt::Display) {
        self.errors.push(ConfigError::new(path, msg));
    }
    fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
}

/// Returns warnings; pushes errors.
pub(crate) fn validate(cfg: &Config, errors: &mut Vec<ConfigError>) -> Vec<String> {
    let mut r = Report {
        errors,
        warnings: Vec::new(),
    };
    node(cfg, &mut r);
    listeners(cfg, &mut r);
    let upstreams = upstreams(cfg, &mut r);
    let groups = groups(cfg, &upstreams, &mut r);
    routes(cfg, &groups, &mut r);
    // REQ: DNS-019, UPS-007 (ADR-199)
    group_private_reverse(cfg, &mut r);
    lists(cfg, &mut r);
    clients(cfg, &mut r);
    ecs_forwarders(cfg, &mut r);
    dhcp_push_sources(cfg, &mut r);
    dnsmasq_leases(cfg, &mut r);
    rules(cfg, &mut r);
    services(cfg, &mut r);
    schedules(cfg, &mut r);
    anomaly_mutes(cfg, &mut r);
    watchdog(cfg, &mut r);
    alerts(cfg, &mut r);
    slo(cfg, &mut r);
    probes(cfg, &mut r);
    // REQ: OPS-010 (T13.4) — a minute to a day, like the API's bounds.
    if !(60..=86_400).contains(&cfg.node.maintenance_default_secs) {
        r.err(
            "node.maintenance_default_secs",
            "from 60 to 86400 seconds (a minute to a day)",
        );
    }
    upstream_check(cfg, &mut r);
    sinks(cfg, &mut r);
    outbound(cfg, &mut r);
    routers(cfg, &mut r);
    rewrites(cfg, &mut r);
    zones(cfg, &mut r);
    otlp(cfg, &mut r);
    exclusions(cfg, &mut r);
    simulate(cfg, &mut r);
    identify(cfg, &mut r);
    kubernetes(cfg, &mut r);
    drill(cfg, &mut r);
    rollout(cfg, &mut r);
    cache_and_telemetry(cfg, &mut r);
    auth(cfg, &mut r);
    cluster(cfg, &mut r);
    r.warnings
}

// REQ: UPS-011 (T7.16) — TLS settings only for TLS upstreams; both halves of a client
// certificate; pins that look like base64 SHA-256.
fn upstream_tls(u: &crate::schema::Upstream, s: &str, p: &str, r: &mut Report<'_>) {
    let tls = matches!(s, "tls" | "https" | "h3" | "quic");
    for (set, what) in [
        (!u.spki_pins.is_empty(), "spki_pins"),
        (u.tls_ca.is_some(), "tls_ca"),
        (u.tls_client_cert.is_some(), "tls_client_cert"),
    ] {
        if set && !tls {
            r.err(
                format!("{p}.{what}"),
                "only for TLS upstreams (tls://, https://, h3://, quic://)",
            );
        }
    }
    if u.tls_client_cert.is_some() != u.tls_client_key.is_some() {
        r.err(
            format!("{p}.tls_client_key"),
            "set both tls_client_cert and tls_client_key",
        );
    }
    for (j, pin) in u.spki_pins.iter().enumerate() {
        let ok = pin.len() == 44
            && pin.ends_with('=')
            && pin[..43]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
        if !ok {
            r.err(
                format!("{p}.spki_pins[{j}]"),
                "a base64 SHA-256 (44 characters, ending in =)",
            );
        }
    }
}

// REQ: OBS-010 (T7.13) — event sinks: unique names and what each kind needs.
// REQ: DNS-018 (T7.22) — zones: a valid, unique apex; known groups; records under it.
fn zones(cfg: &Config, r: &mut Report<'_>) {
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
fn rewrites(cfg: &Config, r: &mut Report<'_>) {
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

// REQ: T8.2 — router integrations: unique names, http(s) URLs, the credentials each kind needs.
fn routers(cfg: &Config, r: &mut Report<'_>) {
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

/// The largest `cluster.git.max_bytes` (64 MiB). REQ: CLU-003 (ADR-253).
const GIT_MAX_BYTES_CEILING: u64 = 64 * 1024 * 1024;

/// Whether `url` is a plain `http://` URL whose host is this machine itself: exactly
/// `127.0.0.1`, `localhost` or `[::1]`, with an optional port, then `/` or the end, and no
/// user information. Anything else (a longer name that starts the same way, a name after an
/// `@`) is not loopback. REQ: CLU-003 (ADR-253).
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split_once('/').map_or(rest, |(a, _)| a);
    let (host, tail) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(i) => authority.split_at(i + 1),
            None => return false,
        }
    } else {
        authority
            .find(':')
            .map_or((authority, ""), |i| authority.split_at(i))
    };
    let port_ok = tail.is_empty()
        || tail.strip_prefix(':').is_some_and(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
        });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]") && port_ok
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
fn mikrotik(router: &crate::RouterConfig, path: &str, report: &mut Report<'_>) {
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
    report: &mut Report<'_>,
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
fn exclusions(cfg: &Config, r: &mut Report<'_>) {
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
fn simulate(cfg: &Config, r: &mut Report<'_>) {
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
fn rollout(cfg: &Config, r: &mut Report<'_>) {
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
fn drill(cfg: &Config, r: &mut Report<'_>) {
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

fn kubernetes(cfg: &Config, r: &mut Report<'_>) {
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
        r.err(
            "kubernetes.label",
            "a label key such as wayline.io/group",
        );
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
fn identify(cfg: &Config, r: &mut Report<'_>) {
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

// REQ: OBS-006 (T7.17) — OTLP: an http(s) endpoint, a sane interval.
fn otlp(cfg: &Config, r: &mut Report<'_>) {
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
fn outbound(cfg: &Config, r: &mut Report<'_>) {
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

fn sinks(cfg: &Config, r: &mut Report<'_>) {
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

// REQ: OBS-010 (ADR-209) — a Telegram destination has a chat and a token file and nothing else's;
// no other kind has them.
fn telegram(d: &crate::schema::AlertDestination, p: &str, r: &mut Report<'_>) {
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
fn alerts(cfg: &Config, r: &mut Report<'_>) {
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
fn upstream_check(cfg: &Config, r: &mut Report<'_>) {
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
fn probes(cfg: &Config, r: &mut Report<'_>) {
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
fn slo(cfg: &Config, r: &mut Report<'_>) {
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

// REQ: FLT-010 (T7.10) — schedules: unique names, known lists and services for their
// action, readable windows, and groups that name schedules that exist.
fn schedules(cfg: &Config, r: &mut Report<'_>) {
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
fn watchdog(cfg: &Config, r: &mut Report<'_>) {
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

fn anomaly_mutes(cfg: &Config, r: &mut Report<'_>) {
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
fn services(cfg: &Config, r: &mut Report<'_>) {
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
fn rules(cfg: &Config, r: &mut Report<'_>) {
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

// REQ: CLU-001 — the cluster port can't share an address with a listener (both default to
// 8443 for DoH and the cluster channel).
fn cluster(cfg: &Config, r: &mut Report<'_>) {
    if !matches!(cfg.cluster.config_source.as_str(), "file" | "gitops") {
        r.err("cluster.config_source", "must be `file` or `gitops`");
    }
    // REQ: CLU-009 — automatic cluster creation and joining (Helm).
    let c = &cfg.cluster;
    if let Some(init) = &c.init {
        if init.advertise.is_empty() {
            r.err(
                "cluster.init.advertise",
                "needs at least one URL peers can reach",
            );
        }
        if !matches!(init.config_authority.as_str(), "api" | "gitops") {
            r.err("cluster.init.config_authority", "must be `api` or `gitops`");
        }
        if c.join_url.is_some() {
            r.err(
                "cluster.join_url",
                "a node either creates a cluster (init) or joins one",
            );
        }
    }
    if c.join_url.is_some() && c.bootstrap_secret_file.is_none() {
        r.err(
            "cluster.join_url",
            "needs bootstrap_secret_file (the shared join secret)",
        );
    }
    if c.ephemeral && c.join_url.is_none() {
        r.warn("cluster.ephemeral only applies when joining with join_url");
    }
    if c.ephemeral_ttl_secs < 60 {
        r.err("cluster.ephemeral_ttl_secs", "must be at least 60");
    }
    // REQ: CLU-003 (ADR-049) — the Git config source.
    if let Some(g) = &c.git {
        let repo = g.repo.as_str();
        if !repo.starts_with("https://") && !is_loopback_http(repo) {
            r.err(
                "cluster.git.repo",
                "must be an https:// URL (plain http only on this host, for testing)",
            );
        }
        let path = g.path.as_str();
        if path.is_empty() || path.starts_with('/') || path.split('/').any(|p| p == "..") {
            r.err(
                "cluster.git.path",
                "must be a file inside the repository, e.g. wayline/shared.toml",
            );
        }
        if g.git_ref.as_str().is_empty() {
            r.err("cluster.git.ref", "must name a branch, tag, or commit");
        }
        if g.poll_secs < 5 {
            r.err("cluster.git.poll_secs", "must be at least 5");
        }
        // REQ: CLU-003 (ADR-253) — a fetch may inflate 16 times `max_bytes` in all, so the
        // setting has a ceiling: 64 MiB for one file is far beyond a settings file, and 16 times
        // it (1 GiB) still fits an address space of 32 bits.
        if g.max_bytes.bytes() > GIT_MAX_BYTES_CEILING {
            r.err("cluster.git.max_bytes", "must be at most 64MiB");
        }
        if g.require_signed && g.allowed_signers_file.is_none() {
            r.err(
                "cluster.git.allowed_signers_file",
                "require_signed needs the allowed signers",
            );
        }
    }
    let Ok(addr) = cfg.cluster.listen.as_str().parse::<std::net::SocketAddr>() else {
        r.err(
            "cluster.listen",
            "must be an address and port, e.g. 0.0.0.0:8443",
        );
        return;
    };
    // REQ: CLU-009. An ephemeral member that joins with `join_url` never opens the port.
    let opens = !(cfg.cluster.ephemeral && cfg.cluster.join_url.is_some()) || cfg.cluster.eligible;
    for (i, l) in cfg.listen.iter().enumerate() {
        if opens
            && matches!(
                l.proto,
                crate::ListenProto::Tcp | crate::ListenProto::Dot | crate::ListenProto::Doh
            )
            && l.addr.socket().is_some_and(|a| a.port() == addr.port())
        {
            r.warn(format!(
                "cluster.listen: listen[{i}] also uses TCP port {}; the cluster port opens only after `wayline cluster init|join`, and will then fail to bind",
                addr.port()
            ));
        }
    }
}

// REQ: API-003
fn auth(cfg: &Config, r: &mut Report<'_>) {
    let a = &cfg.auth;
    if a.session_ttl_hours == 0 || a.session_ttl_hours > 24 * 366 {
        r.err("auth.session_ttl_hours", "must be 1 to 8784 (a year)");
    }
    if a.session_idle_hours == 0 || a.session_idle_hours > a.session_ttl_hours {
        r.err(
            "auth.session_idle_hours",
            "must be at least 1 and at most auth.session_ttl_hours",
        );
    }
    if a.allow_insecure_basic {
        r.warn("auth.allow_insecure_basic: passwords sent with HTTP Basic cross the network in the clear");
    }
    // REQ: API-003 (ADR-149)
    if let Some(t) = &cfg.api.tls {
        match (t.self_signed, &t.cert, &t.key) {
            (true, None, None) | (false, Some(_), Some(_)) => {}
            (true, _, _) => r.err(
                "api.tls",
                "self_signed = true makes its own certificate: leave out cert and key",
            ),
            (false, _, _) => r.err(
                "api.tls",
                "set self_signed = true, or both cert and key (PEM files)",
            ),
        }
    }
    oidc(&a.oidc, r);
}

// REQ: API-004
fn oidc(o: &crate::OidcConfig, r: &mut Report<'_>) {
    let url = o.public_url.as_str();
    if !o.provider.is_empty() {
        let ok = (url.starts_with("https://") || url.starts_with("http://"))
            && url.split_once("://").is_some_and(|(_, rest)| {
                !rest.is_empty() && !rest.trim_end_matches('/').contains('/')
            });
        if !ok {
            r.err(
                "auth.oidc.public_url",
                "required with providers: the address people open the UI at, like https://dns.example.com (no path)",
            );
        } else if url.starts_with("http://") {
            r.warn("auth.oidc.public_url: plain HTTP; providers may refuse http redirect URIs except for localhost");
        }
    }
    // REQ: AGT-008 (T7.4) — MCP sign-in uses one of the configured providers.
    if !o.mcp_provider.is_empty() && !o.provider.iter().any(|p| p.id == o.mcp_provider) {
        r.err(
            "auth.oidc.mcp_provider",
            format!(
                "`{}` isn't the id of an [[auth.oidc.provider]]",
                o.mcp_provider.as_str()
            ),
        );
    }
    if o.disable_local_login && o.provider.is_empty() {
        r.err(
            "auth.oidc.disable_local_login",
            "needs at least one [[auth.oidc.provider]]: otherwise only break-glass admins could sign in",
        );
    }
    // REQ: API-004 (issue #63) — no address may then use a password: with the provider down,
    // nobody can sign in (the way back is a config edit and a restart).
    if o.disable_local_login && o.allowed_admin_networks.is_empty() {
        r.warn("auth.oidc.allowed_admin_networks: empty while disable_local_login is on, so nobody can sign in with a password if the provider is down");
    }
    // REQ: API-004 (issue #193, ADR-263) — `auto_start` is only a hint to the sign-in page, and a warning, never an
    // error: with other than one provider, or with the password form open to everyone, the page is as without it.
    if o.auto_start && o.provider.len() != 1 {
        r.warn(format!(
            "auth.oidc.auto_start: has no effect: it needs exactly one [[auth.oidc.provider]] (this configuration has {})",
            o.provider.len()
        ));
    } else if o.auto_start && !o.disable_local_login {
        r.warn("auth.oidc.auto_start: has no effect while disable_local_login is off: the sign-in page offers the password form to everyone, and auto_start never takes a form away");
    }
    let mut ids = HashSet::new();
    for (n, p) in o.provider.iter().enumerate() {
        let at = format!("auth.oidc.provider[{n}]");
        let id = p.id.as_str();
        if id.is_empty()
            || id.len() > 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            r.err(format!("{at}.id"), "1-32 lowercase letters, digits, or -");
        }
        if !ids.insert(id) {
            r.err(format!("{at}.id"), format!("duplicate provider `{id}`"));
        }
        let issuer = p.issuer.as_str();
        if !(issuer.starts_with("https://") || issuer.starts_with("http://")) {
            r.err(format!("{at}.issuer"), "must be an http(s) URL");
        } else if issuer.starts_with("http://") {
            r.warn(format!(
                "{at}.issuer: plain HTTP is only safe for local testing"
            ));
        }
        if p.client_id.is_empty() {
            r.err(format!("{at}.client_id"), "must not be empty");
        }
        if p.client_secret.is_some() && p.client_secret_file.is_some() {
            r.err(
                format!("{at}.client_secret_file"),
                "set client_secret or client_secret_file, not both",
            );
        }
        if !p.scopes.iter().any(|s| s.as_str() == "openid") {
            r.err(format!("{at}.scopes"), "must include `openid`");
        }
        if p.role.is_empty() && p.default_role.is_none() {
            r.warn(format!(
                "{at}: no [[...role]] rules and no default_role: nobody can sign in with `{id}`"
            ));
        }
    }
}

fn node(cfg: &Config, r: &mut Report<'_>) {
    if cfg.config_version != CONFIG_VERSION {
        r.err(
            "config_version",
            format!(
                "unsupported version {} (this build supports {CONFIG_VERSION})",
                cfg.config_version
            ),
        );
    }
    if cfg.node.workers > 1024 {
        r.err("node.workers", "must be at most 1024 (0 = auto)");
    }
    if cfg.node.data_dir.is_empty() {
        r.err("node.data_dir", "must not be empty");
    }
}

/// REQ: DNS-001 (ADR-236) — Linux `dev_valid_name` (`IFNAMSIZ - 1` = 15 bytes, no whitespace,
/// `/`, or `:`, and not `.` or `..`).
pub fn valid_interface_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

/// REQ: DNS-001 (ADR-236) — whether `s` names a loopback interface (`lo` or `lo0`, `lo1`, ...),
/// without misclassifying names like `local0` or `longhorn0`.
pub fn is_loopback_interface_name(s: &str) -> bool {
    s == "lo"
        || s.strip_prefix("lo")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn listener_interface(
    l: &crate::schema::Listener,
    p: &str,
    any_iface: &mut HashSet<(crate::ListenProto, std::net::SocketAddr)>,
    bound_iface: &mut HashSet<(crate::ListenProto, std::net::SocketAddr)>,
    r: &mut Report<'_>,
) {
    if let Some(name) = l.interface.as_deref() {
        if l.addr.is_unix() {
            r.err(format!("{p}.interface"), "not valid for a unix socket");
        } else if !valid_interface_name(name) {
            r.err(
                format!("{p}.interface"),
                "must be a valid network interface name (1–15 ASCII characters, no whitespace, `/`, or `:`)",
            );
        } else if let Some(sa) = l.addr.socket()
            && sa.ip().to_canonical().is_loopback()
            && !is_loopback_interface_name(name)
        {
            r.warn(format!(
                "{p}.interface: loopback address {} paired with non-loopback interface `{name}`",
                sa.ip()
            ));
        }
        if let Some(sa) = l.addr.socket() {
            if any_iface.contains(&(l.proto, sa)) {
                r.err(
                    format!("{p}.interface"),
                    format!(
                        "cannot mix an all-interfaces listener and an interface-bound listener on {:?} {}",
                        l.proto, l.addr
                    ),
                );
            }
            bound_iface.insert((l.proto, sa));
        }
    } else if let Some(sa) = l.addr.socket() {
        if bound_iface.contains(&(l.proto, sa)) {
            r.err(
                p,
                format!(
                    "cannot mix an all-interfaces listener and an interface-bound listener on {:?} {}",
                    l.proto, l.addr
                ),
            );
        }
        any_iface.insert((l.proto, sa));
    }
}

fn listeners(cfg: &Config, r: &mut Report<'_>) {
    if cfg.listen.is_empty() {
        r.err("listen", "at least one listener is required");
    }
    let mut seen = HashSet::new();
    let mut any_iface = HashSet::new();
    let mut bound_iface = HashSet::new();
    for (i, l) in cfg.listen.iter().enumerate() {
        let p = format!("listen[{i}]");
        let iface = l.interface.as_deref();
        if !seen.insert((l.proto, l.addr.clone(), iface)) {
            let suffix = iface.map_or_else(String::new, |name| format!(" on interface `{name}`"));
            r.err(
                &p,
                format!("duplicate listener {:?} on {}{suffix}", l.proto, l.addr),
            );
        }
        listener_interface(l, &p, &mut any_iface, &mut bound_iface, r);
        // REQ: DNS-003 (ADR-194) — forgetting `tls` on a `doh` listener still gives today's
        // message unless `plain_http = true` opts in explicitly.
        let plain_doh = l.proto == crate::ListenProto::Doh && l.plain_http;
        if l.proto.needs_tls() && l.tls.is_none() && !plain_doh {
            r.err(
                format!("{p}.tls"),
                "required for dot, doh, doh3, and doq listeners",
            );
        }
        if !l.proto.needs_tls() && l.tls.is_some() {
            r.err(
                format!("{p}.tls"),
                "only valid for dot, doh, doh3, and doq listeners",
            );
        }
        if let Some(path) = &l.path {
            if !l.proto.is_http() {
                r.err(format!("{p}.path"), "only valid for doh and doh3 listeners");
            } else if !path.starts_with('/') {
                r.err(format!("{p}.path"), "must start with `/`");
            }
        }
        if l.proxy_protocol && !l.proto.is_tcp_based() {
            r.err(
                format!("{p}.proxy_protocol"),
                "only valid for tcp, dot, and doh listeners",
            );
        }
        plain_http(l, &p, r);
        behind_proxies(l, &p, r);
        if l.proto == crate::ListenProto::Udp {
            if l.max_connections.is_some() {
                r.err(
                    format!("{p}.max_connections"),
                    "not valid for udp listeners",
                );
            }
            if l.max_connections_per_address.is_some() {
                r.err(
                    format!("{p}.max_connections_per_address"),
                    "not valid for udp listeners",
                );
            }
        }
        if l.max_connections == Some(0) {
            r.err(format!("{p}.max_connections"), "must be at least 1");
        }
    }
}

/// REQ: DNS-003 (ADR-194) — a plain-HTTP `doh` listener for a TLS-terminating proxy on the same
/// host: only on loopback or a Unix socket, never with `tls`, and always with a client-address
/// source (`proxy_protocol` or `x_forwarded_for`).
fn plain_http(l: &crate::schema::Listener, p: &str, r: &mut Report<'_>) {
    let doh = l.proto == crate::ListenProto::Doh;
    if l.plain_http {
        if doh {
            if l.tls.is_some() {
                r.err(
                    format!("{p}.plain_http"),
                    "set `tls` or `plain_http`, not both",
                );
            }
            if !l.addr.is_loopback() && !l.addr.is_unix() {
                r.err(
                    format!("{p}.addr"),
                    "a plain_http listener must listen on loopback (127.0.0.0/8 or ::1) or a unix socket, e.g. 127.0.0.1:8053: plain HTTP must not cross a network",
                );
            }
            if !l.proxy_protocol && !l.x_forwarded_for {
                r.err(
                    format!("{p}.plain_http"),
                    "needs the client's address from the proxy: set `proxy_protocol = true` or `x_forwarded_for = true`",
                );
            }
        } else {
            r.err(format!("{p}.plain_http"), "only valid for doh listeners");
        }
    }
    if let Some(path) = l.addr.unix_path() {
        if !(doh && l.plain_http) {
            r.err(
                format!("{p}.addr"),
                "a unix socket is only valid for a doh listener with `plain_http`",
            );
        } else if !path.is_absolute() {
            r.err(
                format!("{p}.addr"),
                "a unix socket needs an absolute path, e.g. unix:/run/wayline/doh.sock",
            );
        }
    }
    if let Some(m) = &l.unix_mode {
        if !l.addr.is_unix() {
            r.err(format!("{p}.unix_mode"), "only valid for a unix socket");
        } else if let Some(mode) = crate::parse_octal_mode(m.as_str()) {
            if mode & 0o002 != 0 {
                r.warn(format!(
                    "{p}.unix_mode: `{m}` lets every local user connect and name any client"
                ));
            }
        } else {
            r.err(
                format!("{p}.unix_mode"),
                "must be an octal mode such as 0660",
            );
        }
    }
}

/// REQ: DNS-003, DNS-020 (ADR-194) — a `doh` listener behind proxies the operator lists:
/// `trusted_proxies` goes with one source of client addresses (`proxy_protocol` or
/// `x_forwarded_for`), `x_forwarded_for` needs the list on address listeners (optional on a Unix
/// socket, where it only skips hops), and the list names proxies, not everyone.
fn behind_proxies(l: &crate::schema::Listener, p: &str, r: &mut Report<'_>) {
    let doh = l.proto == crate::ListenProto::Doh;
    if l.x_forwarded_for {
        if !doh {
            r.err(
                format!("{p}.x_forwarded_for"),
                "only valid for doh listeners",
            );
        } else if l.proxy_protocol {
            r.err(
                format!("{p}.x_forwarded_for"),
                "set `proxy_protocol` or `x_forwarded_for`, not both",
            );
        } else if l.trusted_proxies.is_empty() && !l.addr.is_unix() {
            r.err(
                format!("{p}.trusted_proxies"),
                "required with `x_forwarded_for`: list your proxies' addresses, e.g. [\"10.0.5.20/32\"]",
            );
        } else if l.max_connections_per_address.is_none() && !l.addr.is_unix() {
            r.warn(format!(
                "{p}.max_connections_per_address: with `x_forwarded_for` every connection is the proxy's; the default 32 may refuse it: raise it or set 0"
            ));
        }
    }
    if l.trusted_proxies.is_empty() {
        return;
    }
    if !doh || !(l.proxy_protocol || l.x_forwarded_for) {
        r.err(
            format!("{p}.trusted_proxies"),
            "only valid on a doh listener with `proxy_protocol` or `x_forwarded_for`",
        );
    } else if l.addr.is_unix() && !l.x_forwarded_for {
        r.err(
            format!("{p}.trusted_proxies"),
            "on a unix socket, `trusted_proxies` is only valid with `x_forwarded_for` (use `unix_mode` to restrict who connects)",
        );
    }
    let loopback = |ip: std::net::IpAddr| ip.to_canonical().is_loopback();
    for (j, n) in l.trusted_proxies.iter().enumerate() {
        let host = if n.addr.is_ipv4() { 32 } else { 128 };
        if n.prefix == 0 {
            r.err(
                format!("{p}.trusted_proxies[{j}]"),
                format!("`{n}` trusts every address: list only your proxies"),
            );
            continue;
        }
        if n.prefix < host {
            r.warn(format!(
                "{p}.trusted_proxies[{j}]: `{n}` is a network, not one proxy: every machine in it can name any client; list only your proxies"
            ));
        }
        // A loopback listener's peers are this host in the listener's own family: `127.0.0.0/8`
        // for an IPv4 one, `::1` for an IPv6 one.
        if let Some(sa) = l.addr.socket() {
            let sees_this_host = if sa.ip().to_canonical().is_ipv4() {
                let a = n.addr.to_canonical();
                (a.is_ipv4() && a.is_loopback()) || n.contains(std::net::Ipv4Addr::LOCALHOST.into())
            } else {
                n.contains(std::net::Ipv6Addr::LOCALHOST.into())
            };
            if loopback(sa.ip()) && !sees_this_host {
                r.warn(format!(
                    "{p}.trusted_proxies[{j}]: a loopback listener only sees this host; `{n}` never connects"
                ));
            }
        }
    }
}

/// REQ: DNS-022 — a stub zone needs both its name and its servers.
fn stub_zone(u: &crate::schema::Upstream, p: &str, r: &mut Report<'_>) {
    match (&u.recursive.stub_zone, u.recursive.stub_servers.is_empty()) {
        (Some(z), _) if z.is_empty() || z.len() > 253 || z.contains(' ') => r.err(
            format!("{p}.recursive.stub_zone"),
            format!("invalid domain `{z}`"),
        ),
        (Some(_), true) => r.err(
            format!("{p}.recursive.stub_servers"),
            "give the stub zone's servers, e.g. [\"10.0.0.53\"]",
        ),
        (None, false) => r.err(
            format!("{p}.recursive.stub_zone"),
            "name the zone `stub_servers` serve, e.g. \"corp.example\"",
        ),
        _ => {}
    }
}

/// REQ: UPS-003 (T9.9) — relays carry DNSCrypt only.
fn relay(u: &crate::schema::Upstream, scheme: &str, p: &str, r: &mut Report<'_>) {
    let Some(relay) = &u.relay else { return };
    let relay = relay.as_str();
    if scheme != "sdns" {
        r.err(
            format!("{p}.relay"),
            "only for DNSCrypt (sdns://) upstreams",
        );
    } else if !relay.starts_with("sdns://") && relay.parse::<std::net::SocketAddr>().is_err() {
        r.err(
            format!("{p}.relay"),
            "a relay stamp (sdns://…) or ip:port, e.g. 203.0.113.7:443",
        );
    }
}

/// REQ: UPS-009 (ADR-192) — why `ip` is this node, as far as the configuration can tell: a
/// loopback or unspecified address, or one a `[[listen]]` entry uses. The machine's other
/// addresses aren't in the configuration, and validation doesn't read them from the host.
fn this_node(cfg: &Config, ip: std::net::IpAddr) -> Option<&'static str> {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        Some("a loopback address")
    } else if ip.is_unspecified() {
        Some("the unspecified address")
    } else if cfg
        .listen
        .iter()
        .any(|l| l.addr.socket().is_some_and(|a| a.ip().to_canonical() == ip))
    {
        Some("an address a [[listen]] entry uses")
    } else {
        None
    }
}

/// The host of an upstream URL's `host[:port][/path]` part, as written (without brackets).
fn url_host(rest: &str) -> &str {
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split(']').next().unwrap_or_default();
    }
    match authority.split_once(':') {
        Some((host, port)) if !port.contains(':') => host,
        _ => authority,
    }
}

/// REQ: UPS-009 (ADR-192) — `loop_tag = false` only where it does something, and never toward
/// this node: there it doesn't fix a loop, it hides it, and the queries go round. Refused on a
/// `recursive://` upstream (it asks authoritative servers without the option either way), and
/// when the URL's host or a `bootstrap` server is this node as far as the configuration can
/// tell ([`this_node`], or the name `localhost`). A host name other than `localhost`, a DNS
/// stamp's address, the machine's other addresses, and a resolver that forwards back to this
/// node can't be known here.
fn loop_tag(cfg: &Config, u: &crate::schema::Upstream, scheme: &str, p: &str, r: &mut Report<'_>) {
    if u.loop_tag {
        return;
    }
    if scheme == "recursive" {
        r.err(
            format!("{p}.loop_tag"),
            "only for upstreams that forward: a recursive:// upstream never sends the option",
        );
        return;
    }
    let mut why = None;
    if matches!(scheme, "udp" | "tcp" | "tls" | "https" | "h3" | "quic") {
        let host = url_host(&u.url.as_str()[scheme.len() + 3..]);
        let name = host.trim_end_matches('.').to_ascii_lowercase();
        why = if name == "localhost" || name.ends_with(".localhost") {
            Some(format!("the url's host `{host}` is this node (localhost)"))
        } else {
            host.parse()
                .ok()
                .and_then(|ip| this_node(cfg, ip))
                .map(|w| format!("the url's host `{host}` is this node ({w})"))
        };
    }
    if why.is_none() {
        why = u.bootstrap.iter().find_map(|ip| {
            this_node(cfg, *ip).map(|w| format!("the bootstrap server `{ip}` is this node ({w})"))
        });
    }
    if let Some(why) = why {
        r.err(
            format!("{p}.loop_tag"),
            format!(
                "can't be false toward this node: {why}, and without the option its queries would come back and go round undetected (point the upstream at another resolver, or leave loop_tag on)"
            ),
        );
    }
}

/// The reason for an upstream URL whose text before `://` is not a supported scheme.
///
/// REQ: API-002, UPS-011 (ADR-261) — the text is quoted only when it is a plain scheme name: a
/// reader finds an address that starts with one, and does not find a text whose first part holds a
/// login, a path or a query, so that is not quoted.
fn unsupported_scheme(text: &str) -> String {
    let schemes = UPSTREAM_SCHEMES.join(", ");
    if crate::url_secrets::is_plain_scheme(text) {
        format!("unsupported scheme `{text}://` (expected one of: {schemes})")
    } else {
        format!("unsupported scheme (expected one of: {schemes})")
    }
}

/// Validates upstreams and returns the set of their names.
fn upstreams<'c>(cfg: &'c Config, r: &mut Report<'_>) -> HashSet<&'c str> {
    let mut names = HashSet::new();
    for (i, u) in cfg.upstream.iter().enumerate() {
        let p = format!("upstream[{i}]");
        if u.name.is_empty() {
            r.err(format!("{p}.name"), "must not be empty");
        } else if !names.insert(u.name.as_str()) {
            r.err(
                format!("{p}.name"),
                format!("duplicate upstream name `{}`", u.name),
            );
        }
        match u.url.split_once("://").map(|(s, _)| s) {
            Some(s) if UPSTREAM_SCHEMES.contains(&s) => {
                if u.http_version != HttpVersion::Auto && s != "https" {
                    r.err(
                        format!("{p}.http_version"),
                        "only valid for https:// upstreams",
                    );
                }
                if s != "https" && s != "h3" && !u.headers.is_empty() {
                    r.err(format!("{p}.headers"), "only valid for DoH upstreams");
                }
                // REQ: UPS-011 (T7.16)
                upstream_tls(u, s, &p, r);
                if s != "exec" && !u.args.is_empty() {
                    r.err(format!("{p}.args"), "only valid for exec:// upstreams");
                }
                if (s == "unix" || s == "exec") && !u.url.as_str()[s.len() + 3..].starts_with('/') {
                    r.err(
                        format!("{p}.url"),
                        format!("use an absolute path, e.g. `{s}:///run/plugin`"),
                    );
                }
                // REQ: DNS-015 (T7.23)
                if let Some(e) = &u.ecs
                    && !matches!(e.as_str(), "strip" | "client")
                    && crate::Cidr::parse(e).is_err()
                {
                    r.err(
                        format!("{p}.ecs"),
                        "`strip` (the default: never sent), `client` (each public client's /24 or /56), or a subnet to send instead, e.g. 203.0.113.0/24",
                    );
                }
                // REQ: UPS-010 (T7.16)
                // REQ: UPS-010 (T9.9) — udp:// only through a SOCKS5 proxy's UDP relay.
                let socks = u
                    .proxy
                    .as_ref()
                    .is_some_and(|x| x.as_str().starts_with("socks5://"));
                if u.proxy.is_some()
                    && !matches!(s, "tcp" | "tls" | "https")
                    && !(s == "udp" && socks)
                {
                    r.err(format!("{p}.proxy"), "only for tcp://, tls://, and https:// upstreams, or udp:// through a socks5:// proxy (use tcp:// with an HTTP proxy or Tor)");
                }
                relay(u, s, &p, r);
                // REQ: UPS-009 (ADR-192)
                loop_tag(cfg, u, s, &p, r);
                // REQ: DNS-012 (T7.15)
                if s != "recursive" && u.recursive != crate::schema::RecursiveConfig::default() {
                    r.err(
                        format!("{p}.recursive"),
                        "only valid for recursive:// upstreams",
                    );
                }
                if s == "recursive" && !matches!(u.url.as_str(), "recursive://" | "recursive:///") {
                    r.err(
                        format!("{p}.url"),
                        "write it as `recursive://` (it starts at the root servers)",
                    );
                }
                stub_zone(u, &p, r);
            }
            Some(s) => r.err(format!("{p}.url"), unsupported_scheme(s)),
            None => r.err(
                format!("{p}.url"),
                "must include a scheme, e.g. `udp://9.9.9.9` or `https://dns.quad9.net/dns-query`",
            ),
        }
        if u.weight == 0 {
            r.err(format!("{p}.weight"), "must be at least 1");
        }
        if u.timeout_ms == 0 || u.timeout_ms > 10_000 {
            r.err(format!("{p}.timeout_ms"), "must be between 1 and 10000");
        }
        if u.pool_size == 0 {
            r.err(format!("{p}.pool_size"), "must be at least 1");
        }
        if u.tls_insecure_skip_verify {
            r.warn(format!(
                "{p}.tls_insecure_skip_verify: certificate verification is DISABLED for upstream `{}`",
                u.name
            ));
        }
    }
    if cfg.upstream.is_empty() {
        r.warn("upstream: none configured; only local, blocked, and cached answers can be served (on a cluster replica, the primary's upstreams apply)");
    }
    names
}

/// REQ: UPS-013 (ADR-264) — a group's `backup` list: every name is an upstream, none repeats, none is
/// also one of the group's own `members` (a backup that is a member would be asked as a member), a
/// shared group names no `node_only` backup (other nodes wouldn't have it), and none sends clients'
/// subnets (`ecs = "client"` would send them to a resolver that is asked only when the members
/// are benched, and would put the whole group's answers on per-subnet cache keys for good).
/// `parallel_fanout` counts `members` only (checked by the caller).
fn backups(
    by_name: &HashMap<&str, &crate::schema::Upstream>,
    g: &crate::schema::UpstreamGroup,
    upstreams: &HashSet<&str>,
    p: &str,
    r: &mut Report<'_>,
) {
    if g.backup.is_empty() {
        return;
    }
    let members: HashSet<&str> = g.members.iter().map(SafeString::as_str).collect();
    let mut seen: HashSet<&str> = HashSet::new();
    for (j, b) in g.backup.iter().enumerate() {
        let at = format!("{p}.backup[{j}]");
        if !upstreams.contains(b.as_str()) {
            r.err(at, format!("unknown upstream `{b}`"));
            continue;
        }
        if !seen.insert(b.as_str()) {
            r.err(at, format!("upstream `{b}` is listed twice"));
        } else if members.contains(b.as_str()) {
            r.err(
                at,
                format!(
                    "upstream `{b}` is already a member of this group: a backup is asked only while every member is benched, so it can't be a member too"
                ),
            );
        } else if let Some(u) = by_name.get(b.as_str()) {
            if !g.node_only && u.node_only {
                // REQ: CLU-006, FLT-017 — other nodes wouldn't have it.
                r.err(
                    at,
                    format!("upstream `{b}` is node_only, so this group must be node_only too"),
                );
            } else if u.ecs.as_deref() == Some("client") {
                r.err(
                    at,
                    format!(
                        "upstream `{b}` has ecs = \"client\", which sends each client's subnet: it can't be a backup (use a fixed subnet or `strip`)"
                    ),
                );
            }
        }
    }
}

/// Validates upstream groups and returns the set of their names.
fn groups<'c>(cfg: &'c Config, upstreams: &HashSet<&str>, r: &mut Report<'_>) -> HashSet<&'c str> {
    let mut groups = HashSet::new();
    // The upstreams by name (the first of a name), and the names a `node_only` upstream has. A group
    // can list as many upstreams as there are, so each is looked up here, not searched for.
    let mut by_name: HashMap<&str, &crate::schema::Upstream> = HashMap::new();
    let mut local: HashSet<&str> = HashSet::new();
    for u in &cfg.upstream {
        by_name.entry(u.name.as_str()).or_insert(u);
        if u.node_only {
            local.insert(u.name.as_str());
        }
    }
    for (i, g) in cfg.upstream_group.iter().enumerate() {
        let p = format!("upstream_group[{i}]");
        if g.name.is_empty() {
            r.err(format!("{p}.name"), "must not be empty");
        } else if !groups.insert(g.name.as_str()) {
            r.err(
                format!("{p}.name"),
                format!("duplicate upstream group `{}`", g.name),
            );
        }
        if g.members.is_empty() {
            r.err(format!("{p}.members"), "must list at least one upstream");
        }
        for (j, m) in g.members.iter().enumerate() {
            if !upstreams.contains(m.as_str()) {
                r.err(
                    format!("{p}.members[{j}]"),
                    format!("unknown upstream `{m}`"),
                );
            } else if !g.node_only && local.contains(m.as_str()) {
                // REQ: CLU-006, FLT-017 — other nodes wouldn't have it.
                r.err(
                    format!("{p}.members[{j}]"),
                    format!("upstream `{m}` is node_only, so this group must be node_only too"),
                );
            }
        }
        if g.strategy == Strategy::Parallel
            && (g.parallel_fanout < 2 || usize::from(g.parallel_fanout) > g.members.len())
        {
            r.err(
                format!("{p}.parallel_fanout"),
                "must be between 2 and the number of members for strategy `parallel`",
            );
        }
        backups(&by_name, g, upstreams, &p, r);
    }
    if !cfg.upstream.is_empty() && !groups.contains("default") {
        r.warn(
            "upstream_group: no group named `default`; queries that match no route have no upstream",
        );
    }
    groups
}

fn routes(cfg: &Config, groups: &HashSet<&str>, r: &mut Report<'_>) {
    // REQ: CLU-006, FLT-017 — a node-only group exists on its own node only, so nothing the
    // cluster shares may name it.
    let node_only = |g: &str| {
        cfg.upstream_group
            .iter()
            .any(|x| x.name.as_str() == g && x.node_only)
    };
    let shared_err = |g: &str| format!("upstream group `{g}` is node_only, so this must be too");
    // REQ: UPS-007 (T9.25) — a client group's own upstream group.
    for (i, g) in cfg.group.iter().enumerate() {
        if let Some(u) = &g.upstreams {
            if !groups.contains(u.as_str()) {
                r.err(
                    format!("group[{i}].upstreams"),
                    format!("unknown upstream group `{u}`"),
                );
            } else if node_only(u) {
                r.err(
                    format!("group[{i}].upstreams"),
                    format!("upstream group `{u}` is node_only; a client group is shared, so use a route with node_only = true"),
                );
            }
        }
    }
    for (i, route) in cfg.route.iter().enumerate() {
        let p = format!("route[{i}]");
        if !groups.contains(route.upstream_group.as_str()) {
            r.err(
                format!("{p}.upstream_group"),
                format!("unknown upstream group `{}`", route.upstream_group),
            );
        } else if !route.node_only && node_only(&route.upstream_group) {
            r.err(
                format!("{p}.upstream_group"),
                shared_err(&route.upstream_group),
            );
        }
        if route.match_suffix.is_empty()
            && route.match_group.is_empty()
            && route.match_qtype.is_empty()
        {
            r.err(
                &p,
                "needs at least one of match_suffix, match_group, match_qtype",
            );
        }
        for (j, s) in route.match_suffix.iter().enumerate() {
            if s.is_empty() || s.len() > 253 || s.contains(' ') {
                r.err(
                    format!("{p}.match_suffix[{j}]"),
                    format!("invalid domain `{s}`"),
                );
            }
        }
    }
}

/// REQ: DNS-019, UPS-007 (ADR-199) — a client group whose own `upstreams` are all at private
/// addresses (a router or an office resolver, which may know this network's reverse names) isn't
/// sent its devices' reverse lookups of private addresses: only a `[[route]]` forwards those
/// (ADR-014). Say so, with the route that sends them there as before and the web UI's way, unless
/// a route already forwards some of them. With `[dnssec] mode = "validate"`, also say that such a
/// route can't carry a negative trust anchor (only a route's `match_suffix` does), so a route for
/// the reverse zone with `dnssec_nta = true` is the one to use there.
fn group_private_reverse(cfg: &Config, r: &mut Report<'_>) {
    if !cfg.special.private_ptr_nxdomain {
        return;
    }
    let validate = if cfg.dnssec.mode == crate::DnssecMode::Validate {
        ". With [dnssec] mode = \"validate\", use a route for your reverse zone instead (match_suffix = [\"168.192.in-addr.arpa\"], with match_group) and dnssec_nta = true, or list the zone under [dnssec] negative_trust_anchors: a route without match_suffix can't carry a trust anchor, so your resolver's answers for these names would be validated"
    } else {
        ""
    };
    for (i, g) in cfg.group.iter().enumerate() {
        let Some(target) = g.upstreams.as_deref() else {
            continue;
        };
        let Some(members) = cfg
            .upstream_group
            .iter()
            .find(|x| x.name.as_str() == target)
            .map(|x| &x.members)
        else {
            continue; // an unknown upstream group is an error of its own
        };
        let private = !members.is_empty()
            && members.iter().all(|m| {
                cfg.upstream
                    .iter()
                    .find(|u| u.name.as_str() == m.as_str())
                    .is_some_and(at_private_address)
            });
        let name = g.name.as_str();
        if !private
            || cfg
                .route
                .iter()
                .any(|route| forwards_private_reverse(route, name))
        {
            continue;
        }
        r.warn(format!(
            "group[{i}].upstreams: every server of upstream group `{target}` is at a private address, but this group's reverse lookups of private addresses are answered here (NXDOMAIN) and not sent to them: only a [[route]] forwards those. To send them there, add a [[route]] with match_group = [{}], match_qtype = [\"PTR\"] and upstream_group = {}, or, in the web UI, send your reverse zone (for example 168.192.in-addr.arpa) to these servers with Send a domain to another server (that forwards it for every device, not only this group's){validate}",
            toml_quoted(name),
            toml_quoted(target),
        ));
    }
}

/// REQ: DNS-019 (ADR-199) — `s` as a TOML basic string, for a sample a user copies into the
/// configuration: a quotation mark and a backslash escaped, a control character as `\uXXXX`, and
/// every other character as it is (TOML takes them as they are).
fn toml_quoted(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                // Every control character (`Cc`) is below U+00A0: four hex digits.
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// REQ: DNS-019, UPS-007 (ADR-199) — whether an upstream's URL host is an address in a private,
/// shared, link-local or unique local range: `10/8`, `172.16/12`, `192.168/16`, `100.64/10`,
/// `169.254/16`, `fc00::/7`, `fe80::/10` (an IPv4 address also in its mapped IPv6 form).
/// Loopback isn't counted (a resolver on this host is usually a recursive one, which keeps these
/// names local itself), nor is a host name, a DNS stamp, a plugin or `recursive://`: validation
/// can't tell where those answer from.
fn at_private_address(u: &crate::schema::Upstream) -> bool {
    let Some((scheme, rest)) = u.url.as_str().split_once("://") else {
        return false;
    };
    if !matches!(scheme, "udp" | "tcp" | "tls" | "https" | "h3" | "quic") {
        return false;
    }
    match url_host(rest)
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.to_canonical())
    {
        Ok(std::net::IpAddr::V4(v4)) => {
            let [a, b, ..] = v4.octets();
            v4.is_private() || v4.is_link_local() || (a == 100 && (64..=127).contains(&b))
        }
        Ok(std::net::IpAddr::V6(v6)) => v6.is_unique_local() || v6.is_unicast_link_local(),
        Err(_) => false,
    }
}

/// REQ: DNS-019, UPS-007 (ADR-199) — whether `route` forwards some of the private reverse lookups
/// of the devices of client group `group`: it names that group or no group, it takes PTR
/// questions (or every type), and it has no suffix or one that covers private reverse names
/// (`.`, `arpa`, `in-addr.arpa`, `ip6.arpa`, or a name below the last two).
fn forwards_private_reverse(route: &crate::schema::Route, group: &str) -> bool {
    let for_group =
        route.match_group.is_empty() || route.match_group.iter().any(|g| g.as_str() == group);
    let ptr = route.match_qtype.is_empty()
        || route.match_qtype.iter().any(|t| {
            t.as_str().eq_ignore_ascii_case("PTR") || t.as_str().eq_ignore_ascii_case("TYPE12")
        });
    let reverse = route.match_suffix.is_empty()
        || route.match_suffix.iter().any(|s| {
            let s = s.as_str().trim_end_matches('.').to_ascii_lowercase();
            matches!(s.as_str(), "" | "arpa" | "in-addr.arpa" | "ip6.arpa")
                || s.ends_with(".in-addr.arpa")
                || s.ends_with(".ip6.arpa")
        });
    for_group && ptr && reverse
}

/// Most lists one snapshot can hold: list-ID bitsets are 1024 bits wide (`spec/05` §3.1).
pub const MAX_LISTS: usize = 1024;

/// A list name is a file-name-safe ID.
pub fn valid_list_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

// REQ: FLT-004 — list sources and fetch limits.
fn lists(cfg: &Config, r: &mut Report<'_>) {
    if cfg.list.len() > MAX_LISTS {
        r.err("list", format!("at most {MAX_LISTS} lists are supported"));
    }
    let mut names = HashSet::new();
    for (i, l) in cfg.list.iter().enumerate() {
        let p = format!("list[{i}]");
        let name = l.name.as_str();
        if !valid_list_name(name) {
            r.err(
                format!("{p}.name"),
                "use 1-64 lowercase letters, digits, `-` or `_`",
            );
        } else if !names.insert(name) {
            r.err(format!("{p}.name"), format!("duplicate list name `{name}`"));
        }
        let sources = usize::from(l.url.is_some())
            + usize::from(l.path.is_some())
            + usize::from(!l.rules.is_empty());
        if sources != 1 {
            r.err(&p, "set exactly one of `url`, `path`, or `rules`");
        }
        // REQ: OBS-018 (T11.5) — only a block list has blocks to count.
        if l.mode == crate::schema::ListMode::Shadow && l.kind != crate::schema::ListKind::Block {
            r.err(
                format!("{p}.mode"),
                "shadow is for block lists (an allow list has nothing to count)",
            );
        }
        if let Some(url) = &l.url {
            match url.split_once("://") {
                Some(("https", rest)) if !rest.is_empty() => {}
                Some(("http", rest)) if !rest.is_empty() => r.warn(format!(
                    "{p}.url: plain http can be tampered with in transit; prefer https"
                )),
                _ => r.err(
                    format!("{p}.url"),
                    "must start with `https://` or `http://`",
                ),
            }
        }
        if let Some(path) = &l.path
            && path.is_empty()
        {
            r.err(format!("{p}.path"), "must not be empty");
        }
        if let Some(s) = l.refresh_secs
            && s < 900
        {
            r.err(
                format!("{p}.refresh_secs"),
                "must be at least 900 (15 minutes)",
            );
        }
        if let Some(b) = l.max_bytes
            && !(1024..=1 << 30).contains(&b.bytes())
        {
            r.err(format!("{p}.max_bytes"), "must be between 1KiB and 1GiB");
        }
    }
    let f = &cfg.filter;
    if f.refresh_secs < 900 {
        r.err("filter.refresh_secs", "must be at least 900 (15 minutes)");
    }
    if !(1..=16).contains(&f.fetch_concurrency) {
        r.err("filter.fetch_concurrency", "must be between 1 and 16");
    }
    if f.fetch_timeout_secs < 5 {
        r.err("filter.fetch_timeout_secs", "must be at least 5");
    }
    if f.fetch_retries > 10 {
        r.err("filter.fetch_retries", "must be at most 10");
    }
    if !(1024..=1 << 30).contains(&f.max_list_bytes.bytes()) {
        r.err("filter.max_list_bytes", "must be between 1KiB and 1GiB");
    }
    if f.max_invalid_percent > 100 {
        r.err("filter.max_invalid_percent", "must be between 0 and 100");
    }
    if f.max_shrink_percent > 100 {
        r.err("filter.max_shrink_percent", "must be between 0 and 100");
    }
    if f.max_regexes > 100_000 {
        r.err(
            "filter.max_regexes",
            "must be at most 100000 (0 = no limit)",
        );
    }
    if f.compile_threads > 64 {
        r.err("filter.compile_threads", "must be at most 64 (0 = auto)");
    }
    if f.compile_memory.bytes() < 16 << 20 {
        r.err("filter.compile_memory", "must be at least 16MiB");
    }
}

/// A client `match` key, parsed (FLT-006).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MatchKey {
    Ip(std::net::IpAddr),
    Cidr(crate::Cidr),
    Mac([u8; 6]),
    ClientId(String),
}

impl MatchKey {
    /// Parses `192.168.1.20`, `10.0.5.0/24`, `aa:bb:cc:dd:ee:ff` (or `-` separated), or
    /// `id:<client-id>` (1–63 of `a-z0-9-`, the DoH path / SNI label form).
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if let Some(id) = s.strip_prefix("id:") {
            let id = id.to_ascii_lowercase();
            if id.is_empty()
                || id.len() > 63
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err(format!("client ID `{id}`: use 1-63 of a-z, 0-9, -"));
            }
            return Ok(Self::ClientId(id));
        }
        if let Ok(ip) = s.parse::<std::net::IpAddr>() {
            return Ok(Self::Ip(ip));
        }
        if s.contains('/') {
            return crate::Cidr::parse(s).map(Self::Cidr);
        }
        let parts: Vec<&str> = s.split([':', '-']).collect();
        if parts.len() == 6 {
            let mut mac = [0u8; 6];
            for (i, p) in parts.iter().enumerate() {
                mac[i] = u8::from_str_radix(p, 16)
                    .ok()
                    .filter(|_| p.len() == 2)
                    .ok_or_else(|| format!("invalid MAC `{s}`"))?;
            }
            return Ok(Self::Mac(mac));
        }
        Err(format!("`{s}` is not an IP, CIDR, MAC, or id:<client-id>"))
    }
}

// REQ: FLT-005, FLT-006 — groups, clients, identification.
#[allow(clippy::too_many_lines)] // one pass over the groups, then the devices, then the routes
fn clients(cfg: &Config, r: &mut Report<'_>) {
    let lists: HashSet<&str> = cfg.list.iter().map(|l| l.name.as_str()).collect();
    let mut groups = HashSet::from(["default"]);
    let mut declared = HashSet::new();
    // REQ: FLT-005 (ADR-220) — each network and the groups that list it, and the sites of every
    // group's selectors (empty: the group applies at every site).
    let mut networks: std::collections::HashMap<String, (crate::Cidr, Vec<usize>)> =
        std::collections::HashMap::new();
    let mut group_sites: Vec<Vec<&str>> = Vec::new();
    let mut site_defaults: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for (i, g) in cfg.group.iter().enumerate() {
        let p = format!("group[{i}]");
        if g.name.is_empty() {
            r.err(format!("{p}.name"), "must not be empty");
        } else if !declared.insert(g.name.as_str()) {
            r.err(format!("{p}.name"), format!("duplicate group `{}`", g.name));
        }
        groups.insert(g.name.as_str());
        for (j, l) in g.lists.iter().flatten().enumerate() {
            if !lists.contains(l.as_str()) {
                r.err(format!("{p}.lists[{j}]"), format!("unknown list `{l}`"));
            }
        }
        // REQ: FLT-008
        match (g.block_mode, g.block_ips.is_empty()) {
            (crate::BlockMode::CustomIp, true) => {
                r.err(
                    format!("{p}.block_ips"),
                    "required for block_mode = \"custom_ip\"",
                );
            }
            (crate::BlockMode::CustomIp, false) | (_, true) => {}
            (_, false) => r.warn(format!(
                "{p}.block_ips: only used with block_mode = \"custom_ip\""
            )),
        }
        if g.block_ttl > 86_400 {
            r.err(format!("{p}.block_ttl"), "must be at most 86400");
        }
        // REQ: FLT-005 (ADR-050)
        if let Some(c) = &g.color
            && !(c.len() == 7
                && c.starts_with('#')
                && c.as_str()[1..].bytes().all(|b| b.is_ascii_hexdigit()))
        {
            r.err(format!("{p}.color"), "must be a color like #3b82f6");
        }
        // REQ: FLT-005 (ADR-220) — `nodes`: site selectors.
        let sites = group_site_selectors(&p, g, r);
        if !g.nodes.is_empty() && g.name.as_str() == "default" {
            r.err(
                format!("{p}.nodes"),
                "`default` is what no other group places: it can't be limited to a site (a group with `nodes` and no `networks` is the default of its sites)",
            );
        }
        // Whether an earlier group has a site of this one, asked once a group.
        let here: HashSet<&str> = sites.iter().copied().collect();
        let mut shares: std::collections::HashMap<usize, bool> = std::collections::HashMap::new();
        for (j, n) in g.networks.iter().enumerate() {
            let (_, listed) = networks.entry(n.to_string()).or_insert((*n, Vec::new()));
            // A network may be listed by more than one group only when each of them has site
            // selectors, and no site is in two of them (ADR-220).
            let clash = listed.iter().copied().find(|&o| {
                o == i
                    || g.nodes.is_empty()
                    || cfg.group[o].nodes.is_empty()
                    || *shares.entry(o).or_insert_with(|| {
                        group_sites
                            .get(o)
                            .is_some_and(|theirs| theirs.iter().any(|s| here.contains(s)))
                    })
            });
            if let Some(o) = clash {
                r.err(
                    format!("{p}.networks[{j}]"),
                    format!("{n} is already a network of group `{}`", cfg.group[o].name),
                );
            }
            listed.push(i);
        }
        // At most one group is the default of a site: one with `nodes` and no `networks`.
        if g.networks.is_empty() {
            for (j, s) in g.nodes.iter().enumerate() {
                let Some(site) = group_site(s.as_str()) else {
                    continue;
                };
                if let Some(other) = site_defaults.insert(site, g.name.as_str()) {
                    r.err(
                        format!("{p}.nodes[{j}]"),
                        format!("site `{site}` is already the default of group `{other}`"),
                    );
                }
            }
        }
        group_sites.push(sites);
    }
    group_site_warnings(cfg, &networks, r);
    if cfg.group.len() > 63 {
        r.err("group", "at most 63 groups (plus `default`)");
    }
    let mut names = HashSet::new();
    let mut keys: std::collections::HashMap<MatchKey, usize> = std::collections::HashMap::new();
    // REQ: OBS-001 (ADR-218) — every configured client ID, for the names that would show one.
    let all_ids: Vec<String> = cfg
        .client
        .iter()
        .flat_map(|c| c.match_keys.iter())
        .filter_map(|k| match MatchKey::parse(k) {
            Ok(MatchKey::ClientId(id)) => Some(id),
            _ => None,
        })
        .collect();
    for (i, c) in cfg.client.iter().enumerate() {
        let p = format!("client[{i}]");
        if c.name.is_empty() {
            r.err(format!("{p}.name"), "must not be empty");
        } else if !names.insert(c.name.to_ascii_lowercase()) {
            r.err(
                format!("{p}.name"),
                format!("duplicate client `{}`", c.name),
            );
        }
        if c.match_keys.is_empty() {
            r.err(
                format!("{p}.match"),
                "needs at least one IP, CIDR, MAC, or id:",
            );
        }
        for (j, k) in c.match_keys.iter().enumerate() {
            match MatchKey::parse(k) {
                Err(e) => r.err(format!("{p}.match[{j}]"), e),
                Ok(key) => {
                    if let Some(other) = keys.insert(key, i) {
                        r.err(
                            format!("{p}.match[{j}]"),
                            format!("`{k}` already identifies client[{other}]"),
                        );
                    }
                }
            }
        }
        for (j, g) in c.groups.iter().enumerate() {
            if !groups.contains(g.as_str()) {
                r.err(format!("{p}.groups[{j}]"), format!("unknown group `{g}`"));
            }
        }
        client_id_name(&p, c, &all_ids, r);
    }
    for (i, route) in cfg.route.iter().enumerate() {
        for g in &route.match_group {
            if !groups.contains(g.as_str()) {
                r.warn(format!(
                    "route[{i}].match_group: no group `{g}` is configured"
                ));
            }
        }
    }
    if cfg.clients.neighbor_refresh_secs < 5 {
        r.err("clients.neighbor_refresh_secs", "must be at least 5");
    }
}

/// REQ: FLT-005 (ADR-220) — the site a `[[group]] nodes` selector names: `site:<name>`, the name
/// not empty and without a space at either end. Nothing else is a selector.
#[must_use]
pub fn group_site(selector: &str) -> Option<&str> {
    let name = selector.strip_prefix("site:")?;
    (!name.is_empty() && name.trim() == name).then_some(name)
}

/// REQ: FLT-005 (ADR-220) — checks the selectors of `g` and gives the sites they name.
fn group_site_selectors<'a>(
    p: &str,
    g: &'a crate::GroupConfig,
    r: &mut Report<'_>,
) -> Vec<&'a str> {
    let mut sites: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (j, s) in g.nodes.iter().enumerate() {
        match group_site(s.as_str()) {
            None => r.err(
                format!("{p}.nodes[{j}]"),
                format!("`{s}` isn't a selector: use `site:<name>`, the site's name without spaces at its ends"),
            ),
            Some(site) if !seen.insert(site) => {
                r.err(format!("{p}.nodes[{j}]"), format!("`{s}` is listed twice"));
            }
            Some(site) => sites.push(site),
        }
    }
    sites
}

/// REQ: FLT-005, FLT-006 (ADR-220) — what a set-up with groups for sites does that the person who made it may not
/// expect, without being invalid: a device keyed by an address in a network that groups list for
/// different sites is the same device at every site, and a site's default doesn't limit what a
/// router's MAC list identifies.
fn group_site_warnings(
    cfg: &Config,
    networks: &std::collections::HashMap<String, (crate::Cidr, Vec<usize>)>,
    r: &mut Report<'_>,
) {
    let mut reused: Vec<crate::Cidr> = networks
        .values()
        .filter(|(_, listed)| listed.len() > 1)
        .map(|(n, _)| *n)
        .collect();
    reused.sort_by_key(ToString::to_string);
    if !reused.is_empty() {
        for (i, c) in cfg.client.iter().enumerate() {
            for (j, k) in c.match_keys.iter().enumerate() {
                let inside = match MatchKey::parse(k) {
                    Ok(MatchKey::Ip(ip)) => reused.iter().find(|n| n.contains(ip)),
                    Ok(MatchKey::Cidr(x)) => reused
                        .iter()
                        .find(|n| n.contains(x.addr) || x.contains(n.addr)),
                    _ => None,
                };
                if let Some(n) = inside {
                    r.warn(format!(
                        "client[{i}].match[{j}]: `{k}` is inside {n}, which groups list for different sites: a device keyed by an address is the same device at every site"
                    ));
                }
            }
        }
    }
    // Only a device named by its MAC address is recognized by a router's MAC list.
    let named_by_mac = cfg.client.iter().any(|c| {
        c.match_keys
            .iter()
            .any(|k| matches!(MatchKey::parse(k), Ok(MatchKey::Mac(_))))
    });
    if cfg.clients.router_macs && named_by_mac {
        for (i, g) in cfg.group.iter().enumerate() {
            if !g.nodes.is_empty() && g.networks.is_empty() {
                r.warn(format!(
                    "group[{i}]: `{}` is a site default, a `[[client]]` is named by a MAC address, and `[clients] router_macs` is on: MAC addresses that routers report identify devices only at the site of the router that listed them; a router's MAC list identifies no device inside a network that a group with `nodes` lists, so list each site's networks in groups with `nodes`, or set `router_macs = false`",
                    g.name
                ));
            }
        }
    }
}

/// REQ: OBS-001 (ADR-218) — whether a device of this name can be counted under a key of its own:
/// a name that is an address, or starts with `id:`, couldn't be given back as a `client` (it would
/// read as an address, or be refused as an ID). Spaces at its ends don't count.
#[must_use]
pub fn client_id_keyable_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.parse::<std::net::IpAddr>().is_err()
        && !n.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("id:"))
}

/// REQ: OBS-001 (ADR-218) — whether the analytics count the device `c` under a key of its own: it
/// has an `id:` key, no network wider than one address in its `match` (a network's hosts stay
/// rows of their own), and a name that can be keyed ([`client_id_keyable_name`]).
#[must_use]
pub fn client_id_keyed(c: &crate::ClientConfig) -> bool {
    let mut has_id = false;
    for k in &c.match_keys {
        match MatchKey::parse(k) {
            Ok(MatchKey::ClientId(_)) => has_id = true,
            Ok(MatchKey::Cidr(n)) if wide(&n) => return false,
            _ => {}
        }
    }
    has_id && client_id_keyable_name(&c.name)
}

/// A network wider than one address.
fn wide(n: &crate::Cidr) -> bool {
    n.prefix < if n.addr.is_ipv4() { 32 } else { 128 }
}

/// Shortest client ID whose appearance inside a longer name is warned about: a shorter one (`tv`)
/// says too little on its own, and would match many ordinary names.
const ID_IN_NAME_MIN: usize = 4;

/// A name as compared with the client IDs: without spaces at its ends, in lower case, and with
/// the Unicode hyphens and dashes that look like `-` written as `-` (an ID is only `a-z0-9-`).
fn id_folded(name: &str) -> String {
    name.trim()
        .chars()
        .map(|ch| match ch {
            '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FE58}' | '\u{FE63}' | '\u{FF0D}' => '-',
            ch => ch.to_ascii_lowercase(),
        })
        .collect()
}

/// REQ: FLT-006, OBS-001 (ADR-218) — the analytics (`analytics:read`) show devices by their names,
/// while client IDs are shown only to who may read the configuration: a name that is a client ID
/// (of this device or another, in any case, with or without `id:`, with spaces at its ends or a
/// Unicode hyphen for `-`), or contains one of [`ID_IN_NAME_MIN`] characters or more, would show
/// the ID there. A device with an ID whose name is an address, or starts with `id:`, can't be
/// named in a `client` parameter, and one with a network wider than one address would make the
/// network one row, so such devices keep their addresses in the analytics. Warnings only: the
/// device still works. Each warning names the entry's place, never the ID.
fn client_id_name(p: &str, c: &crate::ClientConfig, all_ids: &[String], r: &mut Report<'_>) {
    let mut has_id = false;
    let mut has_net = false;
    for k in &c.match_keys {
        match MatchKey::parse(k) {
            Ok(MatchKey::ClientId(_)) => has_id = true,
            Ok(MatchKey::Cidr(n)) if wide(&n) => has_net = true,
            _ => {}
        }
    }
    let folded = id_folded(&c.name);
    let bare = folded.strip_prefix("id:").unwrap_or(&folded);
    let shows_id = all_ids
        .iter()
        .any(|id| id == bare || (id.len() >= ID_IN_NAME_MIN && folded.contains(id.as_str())));
    if shows_id {
        r.warn(format!(
            "{p}.name: the name shows a client ID (of this device or another), and the analytics \
             show devices by their names to everyone who may read them (client IDs only to who may \
             read the configuration): give it another name"
        ));
    } else if has_id && !client_id_keyable_name(&c.name) {
        r.warn(format!(
            "{p}.name: a name that is an address or starts with `id:` can't name a device \
             recognized by client ID in the analytics, so its queries stay under the addresses \
             they came from: give it another name"
        ));
    }
    if has_id && has_net {
        r.warn(format!(
            "{p}.match: a device with both a client ID and a network wider than one address isn't \
             counted as one device in the analytics: each address its queries come from stays a \
             row of its own, as the network's hosts are; for a row of its own, give the client ID \
             a device entry without the network"
        ));
    }
}

/// REQ: FLT-006 (ADR-238) — like a proxy's `trusted_proxies`: a listed address can name any
/// client.
fn ecs_forwarders(cfg: &Config, r: &mut Report<'_>) {
    for (i, n) in cfg.clients.trust_edns_ecs_from.iter().enumerate() {
        if n.prefix == 0 {
            r.err(
                format!("clients.trust_edns_ecs_from[{i}]"),
                format!("`{n}` trusts every address: list only your forwarders"),
            );
        } else if wide(n) {
            r.warn(format!(
                "clients.trust_edns_ecs_from[{i}]: `{n}` is a network, not one forwarder: every machine in it can name any client; list only your forwarders"
            ));
        }
    }
}

/// REQ: FLT-006, API-010, T8.2 (ADR-248) — the DHCP servers on other hosts whose pushed MACs may
/// identify devices: each a name a push can use, none twice, at most [`crate::MAX_PUSH_SOURCES`].
/// Like a router, a listed source says which hosts the admin trusts to bind a MAC to an address.
fn dhcp_push_sources(cfg: &Config, r: &mut Report<'_>) {
    let list = &cfg.clients.dhcp_push_sources;
    if list.len() > crate::MAX_PUSH_SOURCES {
        r.err(
            "clients.dhcp_push_sources",
            format!("at most {} sources", crate::MAX_PUSH_SOURCES),
        );
    }
    let mut seen = HashSet::new();
    for (i, s) in list.iter().enumerate() {
        if !crate::valid_push_source(s) {
            r.err(
                format!("clients.dhcp_push_sources[{i}]"),
                "1 to 64 of letters, digits, `.`, `_` and `-` (the `source` a push names)",
            );
        } else if !seen.insert(s.as_str()) {
            r.err(
                format!("clients.dhcp_push_sources[{i}]"),
                format!("`{s}` is listed twice"),
            );
        }
    }
}

/// REQ: FLT-006, API-010, T8.2 (ADR-267) — the lease files of a `dnsmasq` on this host: at most
/// [`crate::MAX_DNSMASQ_LEASES`], each an absolute path to a file (not empty, not ending in `/`),
/// each with a name a push could not use for another source (`file:<name>` is the key of its set,
/// and a `:` never occurs in a push's `source`), no name or path twice. `identify` with
/// `[clients] router_macs` off has no effect: said, not refused (the push's answer says the same).
fn dnsmasq_leases(cfg: &Config, r: &mut Report<'_>) {
    let list = &cfg.dnsmasq_leases;
    if list.len() > crate::MAX_DNSMASQ_LEASES {
        r.err(
            "dnsmasq_leases",
            format!("at most {} lease files", crate::MAX_DNSMASQ_LEASES),
        );
    }
    let mut names = HashSet::new();
    let mut paths = HashSet::new();
    for (i, e) in list.iter().enumerate() {
        let path = e.path.as_str();
        if path.is_empty() {
            r.err(
                format!("dnsmasq_leases[{i}].path"),
                "the path of dnsmasq's lease file (its `dhcp-leasefile`, `/tmp/dhcp.leases` on OpenWrt) is required",
            );
        } else if !path.starts_with('/') || path.ends_with('/') {
            r.err(
                format!("dnsmasq_leases[{i}].path"),
                "an absolute path to a file (it starts with `/` and doesn't end with one)",
            );
        } else if !paths.insert(path) {
            r.err(
                format!("dnsmasq_leases[{i}].path"),
                format!("`{path}` is listed twice"),
            );
        }
        if !crate::valid_push_source(e.name.as_str()) {
            r.err(
                format!("dnsmasq_leases[{i}].name"),
                "1 to 64 of letters, digits, `.`, `_` and `-`",
            );
        } else if !names.insert(e.name.as_str()) {
            r.err(
                format!("dnsmasq_leases[{i}].name"),
                format!(
                    "`{}` is used twice: give each lease file a name of its own",
                    e.name
                ),
            );
        }
        if e.identify && !cfg.clients.router_macs {
            r.warn(format!(
                "dnsmasq_leases[{i}].identify: has no effect while `[clients] router_macs` is off: the file's host names name devices, its MAC addresses identify none"
            ));
        }
    }
}

fn cache_and_telemetry(cfg: &Config, r: &mut Report<'_>) {
    let c = &cfg.cache;
    if c.min_ttl > c.max_ttl {
        r.err("cache.min_ttl", "must not exceed cache.max_ttl");
    }
    if c.prefetch && !(1..=99).contains(&c.prefetch_threshold_pct) {
        r.err("cache.prefetch_threshold_pct", "must be between 1 and 99");
    }
    if c.max_bytes.bytes() < 1024 * 1024 {
        r.err("cache.max_bytes", "must be at least 1MiB");
    }

    let rl = &cfg.ratelimit;
    if rl.enabled && (rl.queries == 0 || rl.window_secs == 0) {
        r.err(
            "ratelimit",
            "queries and window_secs must be at least 1 when enabled",
        );
    }
    if rl.ipv4_prefix == 0 || rl.ipv4_prefix > 32 {
        r.err("ratelimit.ipv4_prefix", "must be between 1 and 32");
    }
    if rl.ipv6_prefix == 0 || rl.ipv6_prefix > 128 {
        r.err("ratelimit.ipv6_prefix", "must be between 1 and 128");
    }
    if !(512..=4096).contains(&cfg.dns.edns_payload) {
        r.err(
            "dns.edns_payload",
            "must be between 512 and 4096 (the UDP workers' send buffer is 4096 bytes)",
        );
    }
    if cfg.access.allowed_networks.is_empty() {
        r.err(
            "access.allowed_networks",
            "empty: nobody could query (use [\"0.0.0.0/0\", \"::/0\"] to allow everyone)",
        );
    }
    if cfg.access.allowed_networks.iter().any(|n| n.prefix == 0) {
        r.warn("access.allowed_networks: allows every address; Wayline is an open resolver if reachable from the internet");
    }

    let t = &cfg.telemetry;
    if !t.ring_slots.is_power_of_two() || t.ring_slots < 1024 {
        r.err(
            "telemetry.ring_slots",
            "must be a power of two and at least 1024",
        );
    }
    if t.qlog.privacy_level > 3 {
        r.err("telemetry.qlog.privacy_level", "must be 0, 1, 2, or 3");
    }
    if t.qlog.retention_days == 0 {
        r.err("telemetry.qlog.retention_days", "must be at least 1");
    }
    if t.ship.interval_secs < 10 {
        r.err("telemetry.ship.interval_secs", "must be at least 10");
    }
    if t.ship.buffer_bytes.bytes() < 1 << 20 {
        r.err("telemetry.ship.buffer_bytes", "must be at least 1 MiB");
    }
    if t.qlog.flush_interval_secs == 0 {
        r.err("telemetry.qlog.flush_interval_secs", "must be at least 1");
    }
}
