use super::Report;
use crate::SafeString;
use crate::schema::Config;
use crate::schema::HttpVersion;
use crate::schema::Strategy;
use std::collections::HashMap;
use std::collections::HashSet;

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
// REQ: UPS-011 (T7.16) — TLS settings only for TLS upstreams; both halves of a client
// certificate; pins that look like base64 SHA-256.
fn upstream_tls(u: &crate::schema::Upstream, s: &str, p: &str, r: &mut Report) {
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

/// REQ: DNS-022 — a stub zone needs both its name and its servers.
fn stub_zone(u: &crate::schema::Upstream, p: &str, r: &mut Report) {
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
fn relay(u: &crate::schema::Upstream, scheme: &str, p: &str, r: &mut Report) {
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
fn loop_tag(cfg: &Config, u: &crate::schema::Upstream, scheme: &str, p: &str, r: &mut Report) {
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
fn upstreams<'c>(cfg: &'c Config, r: &mut Report) -> HashSet<&'c str> {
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
    r: &mut Report,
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
fn groups<'c>(cfg: &'c Config, upstreams: &HashSet<&str>, r: &mut Report) -> HashSet<&'c str> {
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

fn routes(cfg: &Config, groups: &HashSet<&str>, r: &mut Report) {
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
fn group_private_reverse(cfg: &Config, r: &mut Report) {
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

// Resolve names in dependency order. Keep the borrowed indices local to this pass.
pub(super) fn validate(cfg: &Config, r: &mut Report) {
    let upstreams = upstreams(cfg, r);
    let groups = groups(cfg, &upstreams, r);
    routes(cfg, &groups, r);
    // REQ: DNS-019, UPS-007 (ADR-199)
    group_private_reverse(cfg, r);
}
