use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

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
fn clients(cfg: &Config, r: &mut Report) {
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
fn group_site_selectors<'a>(p: &str, g: &'a crate::GroupConfig, r: &mut Report) -> Vec<&'a str> {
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
    r: &mut Report,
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
fn client_id_name(p: &str, c: &crate::ClientConfig, all_ids: &[String], r: &mut Report) {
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
fn ecs_forwarders(cfg: &Config, r: &mut Report) {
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
fn dhcp_push_sources(cfg: &Config, r: &mut Report) {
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
fn dnsmasq_leases(cfg: &Config, r: &mut Report) {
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

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    clients(cfg, r);
    ecs_forwarders(cfg, r);
    dhcp_push_sources(cfg, r);
    dnsmasq_leases(cfg, r);
}
