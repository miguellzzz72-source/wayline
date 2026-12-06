//! Client identification and group membership (`spec/03` §3 step 2, `spec/05` §1).
//!
//! REQ: FLT-005, FLT-006. Precedence: client ID (DoH path / DoT SNI) → EDNS MAC (only from
//! trusted forwarders) → MAC from the MAC table (the kernel's neighbor table, then the MACs
//! this node's routers report, then those other full cluster members' routers report: ADR-183)
//! → Kubernetes workload (FLT-017) → exact IP → most specific CIDR → the `default` group. All
//! lookups are hash maps or a short prefix list built once per config, so identifying a
//! client allocates nothing.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arc_swap::ArcSwap;
use wayline_config::{BlockMode, Cidr, Config, EdeKind, GroupConfig, MatchKey};

/// A client group (FLT-005).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub name: Box<str>,
    /// List names; `None` = every enabled list.
    pub lists: Option<Vec<Box<str>>>,
    pub priority: i32,
    pub block: BlockPolicy,
    /// Networks whose devices belong to it (ADR-050).
    pub networks: Vec<Cidr>,
    /// `#rrggbb`, when configured.
    pub color: Option<Box<str>>,
    /// REQ: FLT-012 (T7.9) — blocked services (IDs), compiled as `svc-<id>` lists.
    pub services: Vec<Box<str>>,
    /// REQ: FLT-011 (T7.11) — safe search, and YouTube's restriction with it.
    pub safe_search: Option<wayline_config::YoutubeRestrict>,
    /// REQ: FLT-015 (T7.20) — which answer addresses are refused.
    pub answers: Option<AnswerFilter>,
    /// REQ: FLT-014 (T7.20) — rewrites.
    pub rewrites: Vec<Rewrite>,
    /// REQ: DNS-016 (T7.21) — the NAT64 /96 prefix when DNS64 is on.
    pub dns64: Option<Ipv6Addr>,
    /// REQ: DNS-016 (T9.10) — the DNS64 exclusion set (RFC 6147 §5.1.4).
    pub dns64_exclude: Vec<Cidr>,
    /// REQ: FLT-016 (T12.5) — AAAA questions get an empty answer (no IPv6 addresses).
    pub filter_aaaa: bool,
}

/// REQ: FLT-015 (T7.20) — answer addresses a group refuses.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnswerFilter {
    /// Private, loopback, link-local, shared, and unspecified ranges (rebinding protection).
    pub private: bool,
    pub deny: Vec<Cidr>,
    /// Names (and everything under them) allowed to answer private addresses.
    pub allow: Vec<wayline_proto::NameBuf>,
}

/// Ranges no public name should answer with (DNS rebinding).
fn is_private(ip: IpAddr) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    };
    match ip {
        IpAddr::V4(a) => {
            let o = a.octets();
            a.is_private()
                || a.is_loopback()
                || a.is_link_local()
                || a.is_unspecified()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(a) => {
            let s = a.segments()[0];
            a.is_loopback()
                || a.is_unspecified()
                || (s & 0xfe00) == 0xfc00
                || (s & 0xffc0) == 0xfe80
        }
    }
}

impl AnswerFilter {
    /// Why `ip` is refused for `name`, if it is.
    pub fn refuses(&self, name: &wayline_proto::NameBuf, ip: IpAddr) -> Option<&'static str> {
        if self.deny.iter().any(|c| c.contains(ip)) {
            return Some("answer address blocked");
        }
        if self.private && is_private(ip) && !self.allow.iter().any(|a| name.is_subdomain_of(a)) {
            return Some("private address for a public name (rebinding protection)");
        }
        None
    }
}

/// REQ: FLT-015 — conditionally forwarded domains are local: they may answer private
/// addresses.
fn allow_routed(cfg: &Config, groups: &mut [Group]) {
    let routed: Vec<wayline_proto::NameBuf> = cfg
        .route
        .iter()
        .flat_map(|r| r.match_suffix.iter())
        .filter_map(|d| wayline_proto::NameBuf::from_presentation(d).ok())
        .collect();
    for g in groups {
        if let Some(a) = &mut g.answers {
            a.allow.extend(routed.iter().copied());
        }
    }
}

/// REQ: FLT-014 (T7.20) — one rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub name: wayline_proto::NameBuf,
    /// `*.name`: every name under it (not the name itself).
    pub wildcard: bool,
    pub target: RewriteTarget,
}

/// What a rewrite answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // few, read-only, and Copy: no indirection per lookup
pub enum RewriteTarget {
    Addr(IpAddr),
    Name(wayline_proto::NameBuf),
}

impl Group {
    /// The rewrite for `name`: an exact one first, else the most specific wildcard.
    pub fn rewrite_for(&self, name: &wayline_proto::NameBuf) -> Option<RewriteTarget> {
        if self.rewrites.is_empty() {
            return None;
        }
        self.rewrites
            .iter()
            .find(|r| !r.wildcard && r.name == *name)
            .or_else(|| {
                self.rewrites
                    .iter()
                    .filter(|r| r.wildcard && *name != r.name && name.is_subdomain_of(&r.name))
                    .max_by_key(|r| r.name.wire_len())
            })
            .map(|r| r.target)
    }
}

/// How a group's blocked queries are answered (FLT-008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockPolicy {
    pub mode: BlockMode,
    pub v4: Vec<Ipv4Addr>,
    pub v6: Vec<Ipv6Addr>,
    pub ttl: u32,
    /// RFC 8914 code: 15 (Blocked) or 17 (Filtered).
    pub ede_code: u16,
    /// Name the list in the EDE text.
    pub ede_text: bool,
}

impl Default for BlockPolicy {
    fn default() -> Self {
        Self {
            mode: BlockMode::NullIp,
            v4: Vec::new(),
            v6: Vec::new(),
            ttl: 60,
            ede_code: wayline_proto::ede::BLOCKED,
            ede_text: true,
        }
    }
}

impl BlockPolicy {
    fn from_config(g: &GroupConfig) -> Self {
        Self {
            mode: g.block_mode,
            v4: g
                .block_ips
                .iter()
                .filter_map(|ip| match ip {
                    IpAddr::V4(v) => Some(*v),
                    IpAddr::V6(_) => None,
                })
                .collect(),
            v6: g
                .block_ips
                .iter()
                .filter_map(|ip| match ip {
                    IpAddr::V6(v) => Some(*v),
                    IpAddr::V4(_) => None,
                })
                .collect(),
            ttl: g.block_ttl,
            ede_code: match g.ede {
                EdeKind::Blocked => wayline_proto::ede::BLOCKED,
                EdeKind::Filtered => wayline_proto::ede::FILTERED,
            },
            ede_text: g.ede_text,
        }
    }
}

/// Pause state (FLT-009): blocking off globally or for a group until a deadline (unix
/// seconds). Kept by name, so pauses survive config reloads. Reading it costs one atomic load
/// when nothing is paused.
#[derive(Debug, Default)]
pub struct Pause {
    global_until: AtomicU64,
    any_group: AtomicBool,
    groups: ArcSwap<HashMap<Box<str>, u64>>,
}

impl Pause {
    /// Pauses blocking for everyone until `until` (unix seconds); 0 resumes.
    pub fn pause_all(&self, until: u64) {
        self.global_until.store(until, Ordering::Release);
    }

    /// Pauses one group until `until`; 0 resumes it.
    pub fn pause_group(&self, group: &str, until: u64) {
        let mut map = (**self.groups.load()).clone();
        if until == 0 {
            map.remove(group);
        } else {
            map.insert(group.into(), until);
        }
        self.any_group.store(!map.is_empty(), Ordering::Release);
        self.groups.store(Arc::new(map));
    }

    /// Is blocking paused for a client whose settings come from `group` at `now`?
    pub fn is_paused(&self, group: &str, now: impl Fn() -> u64) -> bool {
        let global = self.global_until.load(Ordering::Acquire);
        let any = self.any_group.load(Ordering::Acquire);
        if global == 0 && !any {
            return false;
        }
        let now = now();
        global > now || (any && self.groups.load().get(group).is_some_and(|&u| u > now))
    }

    /// Active pauses: (`None` = global, group) → deadline. For metrics and the API.
    pub fn active(&self, now: u64) -> Vec<(Option<Box<str>>, u64)> {
        let mut v = Vec::new();
        let g = self.global_until.load(Ordering::Acquire);
        if g > now {
            v.push((None, g));
        }
        for (name, &until) in self.groups.load().iter() {
            if until > now {
                v.push((Some(name.clone()), until));
            }
        }
        v
    }
}

/// A configured device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub name: Box<str>,
    /// Group indices, highest priority first (the first one's settings apply).
    pub groups: Vec<u16>,
    /// The same groups by name (routing `match_group`, `$client`).
    pub group_names: Vec<Box<str>>,
    /// No groups of its own: it takes its network's group (ADR-050).
    pub inherit: bool,
}

/// How a client was recognized (shown in the query log and explain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdSource {
    ClientId,
    EdnsMac,
    NeighborMac,
    /// REQ: FLT-006 (ADR-183) — the MAC a router (this node's, or another full member's) reports
    /// for the address, when the kernel's neighbor table has none for it.
    RouterMac,
    /// REQ: FLT-017 — a Kubernetes pod address, named by its workload.
    Workload,
    Ip,
    Cidr,
    /// Unknown device: the `default` group.
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    /// Index into [`ClientTable::clients`], or `None` for an unknown device.
    pub client: Option<u16>,
    pub source: IdSource,
    /// The group a device without groups of its own takes: its network's (ADR-050), or for
    /// a Kubernetes workload the group its labels or map rules give (FLT-017).
    pub net: Option<u16>,
}

/// Where a MAC table entry came from (REQ: FLT-006, ADR-183).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacFrom {
    /// This host's kernel neighbor table (ARP/NDP): what it saw on its own link.
    Kernel,
    /// A MAC one of this node's own routers reports for the address.
    Router,
    /// A MAC another full cluster member's router reports for the address.
    Peer,
}

/// A MAC address, and which source gave it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacEntry {
    pub mac: [u8; 6],
    pub from: MacFrom,
}

/// REQ: FLT-006 (ADR-183) — the table the MAC step of [`ClientTable::identify`] reads: an address
/// to the MAC it has, from the first source that has one (the kernel's neighbor table, then this
/// node's routers, then other full members' routers). Built off the query path and swapped in
/// whole.
#[derive(Debug, Default)]
pub struct MacTable {
    map: HashMap<IpAddr, MacEntry>,
    kernel: usize,
    router: usize,
    peer: usize,
    unsure: usize,
}

impl MacTable {
    /// The table of three sources. An address goes to the first source that has it: a later
    /// source never replaces an earlier one's entry (a later duplicate within one source does,
    /// as a kernel table always did). Keys are canonical (an IPv4-mapped address is the IPv4
    /// one). `unsure` is how many bindings were withheld (a count for the metrics).
    pub fn from_sources(
        kernel: impl IntoIterator<Item = (IpAddr, [u8; 6])>,
        router: impl IntoIterator<Item = (IpAddr, [u8; 6])>,
        peer: impl IntoIterator<Item = (IpAddr, [u8; 6])>,
        unsure: usize,
    ) -> Self {
        let mut t = Self {
            unsure,
            ..Self::default()
        };
        t.kernel = t.insert_source(MacFrom::Kernel, kernel);
        t.router = t.insert_source(MacFrom::Router, router);
        t.peer = t.insert_source(MacFrom::Peer, peer);
        t
    }

    /// Adds one source's entries, in the order given, and returns how many addresses it added.
    /// An address an earlier source holds is left alone; a later duplicate in this source
    /// replaces the earlier one (and isn't counted twice).
    fn insert_source(
        &mut self,
        from: MacFrom,
        entries: impl IntoIterator<Item = (IpAddr, [u8; 6])>,
    ) -> usize {
        let mut added = 0;
        for (ip, mac) in entries {
            let ip = ip.to_canonical();
            match self.map.get(&ip) {
                Some(held) if held.from != from => {}
                Some(_) => {
                    self.map.insert(ip, MacEntry { mac, from });
                }
                None => {
                    self.map.insert(ip, MacEntry { mac, from });
                    added += 1;
                }
            }
        }
        added
    }

    /// The entry for `ip` (a canonical address).
    #[inline]
    pub fn get(&self, ip: IpAddr) -> Option<MacEntry> {
        self.map.get(&ip).copied()
    }

    /// REQ: FLT-006, API-010 (ADR-183) — how many IPv4 addresses the kernel's neighbor table gives
    /// `mac`: behind a MAC-translating extender it is the entry of every address behind it. IPv6
    /// entries are not counted (D6): a dual-stack device has a link-local and one or more global
    /// IPv6 entries beside its IPv4 one, all the same device, and the routers' bindings are IPv4
    /// only. One pass over the table: for an API read (the dialog's `macShared`), never the
    /// query path.
    pub fn kernel_addresses_of(&self, mac: [u8; 6]) -> usize {
        self.map
            .iter()
            .filter(|(ip, e)| ip.is_ipv4() && e.from == MacFrom::Kernel && e.mac == mac)
            .count()
    }

    /// REQ: FLT-006, OBS-025, OBS-031 (ADR-211) — every address the table gives `mac`, from any
    /// source (the kernel's entries, this node's routers', the members'), IPv4 addresses first and
    /// each family in address order, so one table gives one order. One pass over the table: for an
    /// API read (a device named only by its MAC, looked up by name), never the query path.
    pub fn addresses_of(&self, mac: [u8; 6]) -> Vec<IpAddr> {
        self.addresses_of_macs(&[mac])
            .remove(&mac)
            .unwrap_or_default()
    }

    /// REQ: FLT-006, OBS-025, OBS-031 (ADR-211, ADR-229) — [`Self::addresses_of`] for several MACs
    /// in ONE pass over the table: an index from each MAC asked for (each has an entry, empty when
    /// the table doesn't hold it) to its addresses, in the order `addresses_of` gives. For an API
    /// read that looks up many devices by their MAC, never the query path.
    pub fn addresses_of_macs(&self, macs: &[[u8; 6]]) -> HashMap<[u8; 6], Vec<IpAddr>> {
        let mut out: HashMap<[u8; 6], Vec<IpAddr>> =
            macs.iter().map(|m| (*m, Vec::new())).collect();
        for (ip, e) in &self.map {
            if let Some(addrs) = out.get_mut(&e.mac) {
                addrs.push(*ip);
            }
        }
        for addrs in out.values_mut() {
            // `IpAddr` orders every IPv4 address before every IPv6 one; the keys are distinct.
            addrs.sort_unstable();
        }
        out
    }

    /// Entries, from every source.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Entries the kernel's neighbor table gave.
    pub fn kernel(&self) -> usize {
        self.kernel
    }

    /// Entries this node's routers gave (those the kernel had no entry for).
    pub fn router(&self) -> usize {
        self.router
    }

    /// Entries other full members' routers gave (those no earlier source had).
    pub fn peer(&self) -> usize {
        self.peer
    }

    /// Bindings withheld because they weren't sure.
    pub fn unsure(&self) -> usize {
        self.unsure
    }
}

/// The MAC table (IP → MAC, and where each MAC came from), refreshed in the background and
/// read lock-free (one atomic load and one hash lookup).
#[derive(Debug, Default)]
pub struct Neighbors {
    map: ArcSwap<MacTable>,
}

impl Neighbors {
    /// Replaces the table with the kernel's neighbor table (every entry `Kernel`; a later
    /// duplicate address wins).
    pub fn replace(&self, entries: impl IntoIterator<Item = (IpAddr, [u8; 6])>) {
        self.map.store(Arc::new(MacTable::from_sources(
            entries,
            std::iter::empty(),
            std::iter::empty(),
            0,
        )));
    }

    /// Swaps in a whole table and returns the old one, for the caller to free off the query
    /// path.
    pub fn swap(&self, table: MacTable) -> Arc<MacTable> {
        self.map.swap(Arc::new(table))
    }

    /// The table in use now, as one value: counts read from it agree with each other (a scrape
    /// reads one table, not two swapped between loads).
    pub fn table(&self) -> Arc<MacTable> {
        self.map.load_full()
    }

    #[inline]
    pub fn get(&self, ip: IpAddr) -> Option<[u8; 6]> {
        self.map.load().get(ip).map(|e| e.mac)
    }

    /// The MAC for `ip` and where it came from.
    #[inline]
    pub fn entry(&self, ip: IpAddr) -> Option<MacEntry> {
        self.map.load().get(ip)
    }

    /// Entries, from every source.
    pub fn len(&self) -> usize {
        self.map.load().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Entries from the kernel's neighbor table.
    pub fn kernel_len(&self) -> usize {
        self.map.load().kernel()
    }

    /// Entries from this node's routers.
    pub fn router_len(&self) -> usize {
        self.map.load().router()
    }

    /// Entries from other full members' routers.
    pub fn peer_len(&self) -> usize {
        self.map.load().peer()
    }

    /// Router bindings withheld because they weren't sure.
    pub fn unsure_len(&self) -> usize {
        self.map.load().unsure()
    }
}

/// Every configured group and client, indexed for identification.
#[derive(Debug, Clone)]
pub struct ClientTable {
    groups: Vec<Group>,
    clients: Vec<Client>,
    /// REQ: OBS-001 (ADR-218) — by client index: the analytics count the device under a key of its
    /// own (`wayline_config::client_id_keyed`). Never read on the query path.
    keyed: Vec<bool>,
    by_id: HashMap<Box<str>, u16>,
    by_mac: HashMap<[u8; 6], u16>,
    by_ip: HashMap<IpAddr, u16>,
    /// Most specific first.
    cidrs: Vec<(Cidr, u16)>,
    /// Group networks → group index, most specific first (ADR-050).
    group_nets: Vec<(Cidr, u16)>,
    /// REQ: FLT-017 — group index by name, for a workload's group.
    group_index: HashMap<Box<str>, u16>,
    /// One-group slices for network membership, by group index.
    single: Vec<[u16; 1]>,
    single_names: Vec<[Box<str>; 1]>,
    trust_mac: Vec<Cidr>,
    trust_ecs: Vec<Cidr>,
    /// REQ: FLT-006 (ADR-183) — `[clients] router_macs`: a router's or a member's entry in the
    /// MAC table identifies a device (the kernel's always does).
    router_macs: bool,
    /// Index of the `default` group, for what can't be attributed to a device at all.
    default_group: [u16; 1],
    /// REQ: FLT-005 (ADR-220) — what a device nothing else places gets: its site's default group,
    /// else the `default` group (the same as `default_group` unless a group with `nodes` and no
    /// `networks` selects this table's site). It is not a network match: [`Identity::net`] stays
    /// empty for such a device.
    unplaced: [u16; 1],
    unplaced_names: [Box<str>; 1],
    /// The site this table was built for: the one the node announces.
    site: Box<str>,
    /// REQ: FLT-005 (ADR-220) — what the groups' site selectors decide, kept so the table can be
    /// read for another site. `None` while no group has a selector.
    scoped: Option<Arc<Scoped>>,
    /// REQ: FLT-015 — some group filters answer addresses (else the check is skipped).
    any_answers: bool,
    /// REQ: DNS-016 — some group has DNS64.
    any_dns64: bool,
}

/// REQ: FLT-005 (ADR-220) — the part of the group table that depends on the site: every group
/// network with the sites its group applies at, and each site's default group.
#[derive(Debug)]
struct Scoped {
    /// Every group network, most specific first.
    nets: Vec<ScopedNet>,
    /// A site's default: a group with `nodes` and no `networks`, by site.
    defaults: Vec<(Box<str>, u16)>,
    /// Every site a selector names, sorted.
    sites: Vec<Box<str>>,
    /// Every network a group with selectors lists.
    listed: Arc<[Cidr]>,
}

#[derive(Debug)]
struct ScopedNet {
    net: Cidr,
    group: u16,
    /// `None`: the group has no selector and applies at every site.
    sites: Option<Box<[Box<str>]>>,
}

impl ScopedNet {
    /// Whether the group applies at `site` (`None`: a site no selector names).
    fn selects(&self, site: Option<&str>) -> bool {
        match &self.sites {
            None => true,
            Some(list) => site.is_some_and(|s| !s.is_empty() && list.iter().any(|x| &**x == s)),
        }
    }
}

impl Default for ClientTable {
    fn default() -> Self {
        Self::from_config(&Config::default())
    }
}

impl Group {
    fn from_config(g: &wayline_config::GroupConfig) -> Self {
        Self {
            name: g.name.as_str().into(),
            lists: g
                .lists
                .as_ref()
                .map(|l| l.iter().map(|n| n.as_str().into()).collect()),
            priority: g.priority,
            block: BlockPolicy::from_config(g),
            networks: g.networks.clone(),
            color: g.color.as_ref().map(|c| c.as_str().into()),
            services: g
                .blocked_services
                .iter()
                .map(|s| s.as_str().into())
                .collect(),
            safe_search: g.safe_search.then_some(g.youtube_restrict),
            answers: (g.rebinding_protection || !g.block_answer_ips.is_empty()).then(|| {
                AnswerFilter {
                    private: g.rebinding_protection,
                    deny: g.block_answer_ips.clone(),
                    allow: g
                        .rebinding_allow
                        .iter()
                        .filter_map(|d| wayline_proto::NameBuf::from_presentation(d).ok())
                        .collect(),
                }
            }),
            dns64: g.dns64.then(|| match g.dns64_prefix {
                Some(Cidr {
                    addr: IpAddr::V6(p),
                    ..
                }) => p,
                _ => Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0),
            }),
            dns64_exclude: g.dns64_exclude.clone(),
            filter_aaaa: g.filter_aaaa,
            rewrites: g
                .rewrite
                .iter()
                .filter_map(|w| {
                    let wildcard = w.domain.starts_with("*.");
                    let name = wayline_proto::NameBuf::from_presentation(
                        w.domain.trim_start_matches("*."),
                    )
                    .ok()?;
                    let target = match w.answer.parse::<IpAddr>() {
                        Ok(ip) => RewriteTarget::Addr(ip),
                        Err(_) => RewriteTarget::Name(
                            wayline_proto::NameBuf::from_presentation(&w.answer).ok()?,
                        ),
                    };
                    Some(Rewrite {
                        name,
                        wildcard,
                        target,
                    })
                })
                .collect(),
        }
    }
}

/// REQ: FLT-005 (ADR-220) — what the groups' site selectors decide, `None` while no group has one.
/// Groups are numbered as `cfg.group` lists them, which is how [`ClientTable`] numbers them too.
fn scoped_of(cfg: &Config) -> Option<Arc<Scoped>> {
    if cfg.group.iter().all(|g| g.nodes.is_empty()) {
        return None;
    }
    let mut nets = Vec::new();
    let mut defaults: Vec<(Box<str>, u16)> = Vec::new();
    let mut sites: Vec<Box<str>> = Vec::new();
    let mut listed: Vec<Cidr> = Vec::new();
    for (i, g) in cfg.group.iter().enumerate() {
        let Ok(gi) = u16::try_from(i) else { break };
        // A group with selectors applies at the sites they name; a selector that names none (a
        // configuration that wasn't checked) makes the group apply nowhere.
        let own: Option<Vec<Box<str>>> = (!g.nodes.is_empty()).then(|| {
            g.nodes
                .iter()
                .filter_map(|n| wayline_config::group_site(n.as_str()))
                .map(Box::from)
                .collect()
        });
        if let Some(own) = &own {
            sites.extend(own.iter().cloned());
            if g.networks.is_empty() && g.name.as_str() != "default" {
                for s in own {
                    if !defaults.iter().any(|(d, _)| d == s) {
                        defaults.push((s.clone(), gi));
                    }
                }
            }
            listed.extend(g.networks.iter().copied());
        }
        nets.extend(g.networks.iter().map(|n| ScopedNet {
            net: *n,
            group: gi,
            sites: own.clone().map(Vec::into_boxed_slice),
        }));
    }
    nets.sort_by_key(|n| std::cmp::Reverse(n.net.prefix));
    sites.sort();
    sites.dedup();
    listed.sort_by_key(ToString::to_string);
    listed.dedup();
    Some(Arc::new(Scoped {
        nets,
        defaults,
        sites,
        listed: listed.into(),
    }))
}

impl ClientTable {
    /// Builds the table. The config is assumed validated (`wayline config check` rules);
    /// unparseable keys and unknown groups are skipped.
    pub fn from_config(cfg: &Config) -> Self {
        Self::for_site(cfg, cfg.cluster.site.as_str())
    }

    /// REQ: FLT-005 (ADR-220) — [`Self::from_config`] for a node of `site`: the groups with `nodes`
    /// apply only where one of their `site:` selectors names `site`, and a group with `nodes` and no
    /// `networks` is what a device nothing else places gets. The decision is made here, once, so
    /// [`Self::identify`] is the code it always was. No group is ever left out of the table: the
    /// group numbers are the same for every site.
    #[allow(clippy::too_many_lines)] // one pass over the groups, then the clients, then the keys
    pub fn for_site(cfg: &Config, site: &str) -> Self {
        let mut groups: Vec<Group> = cfg.group.iter().map(Group::from_config).collect();
        let default_idx = if let Some(i) = groups.iter().position(|g| &*g.name == "default") {
            i
        } else {
            groups.push(Group {
                name: "default".into(),
                lists: None,
                priority: i32::MIN,
                block: BlockPolicy::default(),
                networks: Vec::new(),
                color: None,
                services: Vec::new(),
                safe_search: None,
                answers: None,
                rewrites: Vec::new(),
                dns64: None,
                dns64_exclude: Vec::new(),
                filter_aaaa: false,
            });
            groups.len() - 1
        };
        allow_routed(cfg, &mut groups);
        let index: HashMap<&str, u16> = groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| Some((&*g.name, u16::try_from(i).ok()?)))
            .collect();
        let any_answers = groups.iter().any(|g| g.answers.is_some());
        let any_dns64 = groups.iter().any(|g| g.dns64.is_some());
        let mut t = Self {
            keyed: Vec::new(),
            by_id: HashMap::new(),
            by_mac: HashMap::new(),
            by_ip: HashMap::new(),
            cidrs: Vec::new(),
            group_nets: Vec::new(),
            group_index: index
                .iter()
                .map(|(name, &i)| (Box::<str>::from(*name), i))
                .collect(),
            single: Vec::new(),
            single_names: Vec::new(),
            trust_ecs: cfg.clients.trust_edns_ecs_from.clone(),
            trust_mac: cfg.clients.trust_edns_mac_from.clone(),
            router_macs: cfg.clients.router_macs,
            default_group: [u16::try_from(default_idx).unwrap_or(0)],
            unplaced: [u16::try_from(default_idx).unwrap_or(0)],
            unplaced_names: ["default".into()],
            site: site.trim().into(),
            scoped: scoped_of(cfg),
            clients: Vec::new(),
            groups: Vec::new(),
            any_answers,
            any_dns64,
        };
        for c in &cfg.client {
            let Ok(ci) = u16::try_from(t.clients.len()) else {
                break;
            };
            let mut gs: Vec<u16> = c
                .groups
                .iter()
                .filter_map(|g| index.get(g.as_str()).copied())
                .collect();
            let inherit = gs.is_empty();
            if inherit {
                gs.push(t.default_group[0]);
            }
            gs.sort_by_key(|&g| std::cmp::Reverse(groups[usize::from(g)].priority));
            gs.dedup();
            t.clients.push(Client {
                name: c.name.as_str().into(),
                group_names: gs
                    .iter()
                    .map(|&g| groups[usize::from(g)].name.clone())
                    .collect(),
                groups: gs,
                inherit,
            });
            t.keyed.push(wayline_config::client_id_keyed(c));
            for key in &c.match_keys {
                match MatchKey::parse(key) {
                    Ok(MatchKey::ClientId(id)) => {
                        t.by_id.entry(id.into()).or_insert(ci);
                    }
                    Ok(MatchKey::Mac(m)) => {
                        t.by_mac.entry(m).or_insert(ci);
                    }
                    Ok(MatchKey::Ip(ip)) => {
                        t.by_ip.entry(ip.to_canonical()).or_insert(ci);
                    }
                    Ok(MatchKey::Cidr(n)) => t.cidrs.push((n, ci)),
                    Err(_) => {}
                }
            }
        }
        t.cidrs.sort_by_key(|(n, _)| std::cmp::Reverse(n.prefix));
        for (i, g) in groups.iter().enumerate() {
            let Ok(gi) = u16::try_from(i) else { break };
            t.group_nets.extend(g.networks.iter().map(|n| (*n, gi)));
            t.single.push([gi]);
            t.single_names.push([g.name.clone()]);
        }
        t.group_nets
            .sort_by_key(|(n, _)| std::cmp::Reverse(n.prefix));
        t.groups = groups;
        // REQ: FLT-005 (ADR-220) — with site selectors, the networks and the default are the ones
        // of this site's groups.
        if t.scoped.is_some() {
            t.retarget(site);
        }
        t
    }

    /// REQ: FLT-005 (ADR-220) — this table as a node of `site` has it: the networks of the groups
    /// that apply there, and the site's default group. The groups, their numbers and every other
    /// part are the same.
    fn retarget(&mut self, site: &str) {
        // A site is matched without the spaces at its ends (a selector has none).
        let site = site.trim();
        self.site = site.into();
        let Some(s) = &self.scoped else {
            return;
        };
        let at = Some(site);
        self.group_nets = s
            .nets
            .iter()
            .filter(|n| n.selects(at))
            .map(|n| (n.net, n.group))
            .collect();
        let unplaced = s
            .defaults
            .iter()
            .find(|(d, _)| !site.is_empty() && &**d == site)
            .map_or(self.default_group[0], |(_, g)| *g);
        self.unplaced = [unplaced];
        self.unplaced_names = [self
            .groups
            .get(usize::from(unplaced))
            .map_or_else(|| "default".into(), |g| g.name.clone())];
    }

    /// REQ: FLT-005, OBS-024 (ADR-220) — this table as a node of `site` would have it: for reading
    /// what another site gives a device (the Clients page, `explain`, the change simulator). The
    /// group numbers are this table's.
    #[must_use]
    pub fn at_site(&self, site: &str) -> Self {
        let mut t = self.clone();
        t.retarget(site);
        t
    }

    /// The site this table was built for.
    pub fn site(&self) -> &str {
        &self.site
    }

    /// REQ: FLT-005 (ADR-220) — whether any group has `nodes`: whether what a device gets can
    /// depend on the site.
    pub fn site_scoped(&self) -> bool {
        self.scoped.is_some()
    }

    /// REQ: FLT-005 (ADR-220) — the sites the groups' selectors name, sorted.
    pub fn sites(&self) -> Vec<&str> {
        self.scoped
            .as_ref()
            .map(|s| s.sites.iter().map(|x| &**x).collect())
            .unwrap_or_default()
    }

    /// REQ: FLT-006, FLT-005 (ADR-183, ADR-220) — every network a group with `nodes` lists: the
    /// MAC addresses routers report identify no device inside them. Empty without selectors.
    pub fn site_scoped_networks(&self) -> Arc<[Cidr]> {
        // One empty list for every table without selectors: a few atomic operations to take.
        static NONE: std::sync::OnceLock<Arc<[Cidr]>> = std::sync::OnceLock::new();
        if let Some(s) = &self.scoped {
            return Arc::clone(&s.listed);
        }
        Arc::clone(NONE.get_or_init(|| Arc::from(Vec::new())))
    }

    /// REQ: FLT-005 (ADR-220) — whether a group with `nodes` selects `site`.
    pub fn selects_site(&self, site: &str) -> bool {
        let site = site.trim();
        !site.is_empty()
            && self
                .scoped
                .as_ref()
                .is_some_and(|s| s.sites.iter().any(|x| &**x == site))
    }

    /// REQ: FLT-005, OBS-024 (ADR-220) — the group (its number) that the address alone gives a
    /// device at `site` (`None`: a site no selector names): the group of the most specific network
    /// that applies there, else the site's default, else `default`.
    pub fn address_group_at(&self, ip: IpAddr, site: Option<&str>) -> u16 {
        let ip = ip.to_canonical();
        let Some(s) = &self.scoped else {
            return self.network_group(ip).unwrap_or(self.default_group[0]);
        };
        let site = site.map(str::trim);
        s.nets
            .iter()
            .find(|n| n.net.contains(ip) && n.selects(site))
            .map(|n| n.group)
            .or_else(|| {
                site.filter(|x| !x.is_empty())
                    .and_then(|x| s.defaults.iter().find(|(d, _)| &**d == x).map(|(_, g)| *g))
            })
            .unwrap_or(self.default_group[0])
    }

    /// REQ: FLT-005, OBS-024 (ADR-220) — whether the group an address gives a device is not the
    /// same at every site.
    pub fn depends_on_site(&self, ip: IpAddr) -> bool {
        let Some(s) = &self.scoped else {
            return false;
        };
        let first = self.address_group_at(ip, None);
        s.sites
            .iter()
            .any(|x| self.address_group_at(ip, Some(x)) != first)
    }

    /// REQ: FLT-005, OBS-024 (ADR-220) — the group (its number) the address alone gives a device at
    /// each site a selector names, and at any other site (`None`): what a page that reads groups for
    /// every site lists. One entry (`None`) without selectors.
    pub fn address_groups_by_site(&self, ip: IpAddr) -> Vec<(Option<&str>, u16)> {
        let mut out: Vec<(Option<&str>, u16)> = self
            .sites()
            .into_iter()
            .map(|s| (Some(s), self.address_group_at(ip, Some(s))))
            .collect();
        out.push((None, self.address_group_at(ip, None)));
        out
    }

    /// REQ: FLT-005, AGT-004 (ADR-220) — the group (its number) a device nothing else places gets at
    /// `site` (`None`: a site no selector names): that site's default, else `default`. What a
    /// Kubernetes workload without a group, or a device named by client ID with no groups, is in.
    pub fn unplaced_group_at(&self, site: Option<&str>) -> u16 {
        self.scoped
            .as_ref()
            .zip(site.map(str::trim).filter(|x| !x.is_empty()))
            .and_then(|(s, x)| s.defaults.iter().find(|(d, _)| &**d == x))
            .map_or(self.default_group[0], |(_, g)| *g)
    }

    /// REQ: FLT-005, AGT-004 (ADR-220) — [`Self::unplaced_group_at`] for each site a selector names,
    /// and for any other site (`None`), as [`Self::address_groups_by_site`] does for an address.
    pub fn unplaced_groups_by_site(&self) -> Vec<(Option<&str>, u16)> {
        let mut out: Vec<(Option<&str>, u16)> = self
            .sites()
            .into_iter()
            .map(|s| (Some(s), self.unplaced_group_at(Some(s))))
            .collect();
        out.push((None, self.unplaced_group_at(None)));
        out
    }

    /// REQ: FLT-005, AGT-004 (ADR-220) — whether what a device nothing else places gets is not the
    /// same at every site (some site has a default of its own).
    pub fn unplaced_depends_on_site(&self) -> bool {
        let first = self.unplaced_group_at(None);
        self.sites()
            .into_iter()
            .any(|s| self.unplaced_group_at(Some(s)) != first)
    }

    /// REQ: FLT-005, OBS-024 (ADR-220) — `id` with the group nothing placed it in made explicit
    /// (in this table's numbers), for the code that reads an identity made by another table.
    pub fn pin(&self, id: Identity) -> Identity {
        Identity {
            net: id.net.or(Some(self.unplaced[0])),
            ..id
        }
    }

    /// True if some client is identified by MAC, so the neighbor table is worth reading.
    pub fn uses_macs(&self) -> bool {
        !self.by_mac.is_empty()
    }

    /// REQ: FLT-006 (ADR-183) — whether the MACs routers report (this node's, and other full
    /// members') identify a device, as the kernel's neighbor table always does (`[clients]
    /// router_macs`).
    pub fn router_macs(&self) -> bool {
        self.router_macs
    }

    /// REQ: FLT-015 — whether any group filters answer addresses.
    pub fn any_answers(&self) -> bool {
        self.any_answers
    }

    /// REQ: DNS-016 — whether any group has DNS64.
    pub fn any_dns64(&self) -> bool {
        self.any_dns64
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn clients(&self) -> &[Client] {
        &self.clients
    }

    /// REQ: OBS-001 (ADR-218) — whether the analytics count the device at `index` in
    /// [`Self::clients`] under a key of its own (`wayline_config::client_id_keyed`).
    pub fn client_id_keyed(&self, index: usize) -> bool {
        self.keyed.get(index).copied().unwrap_or(false)
    }

    pub fn client(&self, id: Identity) -> Option<&Client> {
        self.clients.get(usize::from(id.client?))
    }

    /// REQ: FLT-017 — a group's index by name.
    pub fn group_id(&self, name: &str) -> Option<u16> {
        self.group_index.get(name).copied()
    }

    /// REQ: FLT-006 (ADR-238) — whether `sender` (the listener's peer, never an address from an
    /// option) may name its client in an ECS option.
    pub fn trusts_ecs(&self, sender: IpAddr) -> bool {
        self.trust_ecs
            .iter()
            .any(|net| net.contains(sender.to_canonical()))
    }

    /// REQ: FLT-006 (ADR-238) — whether a listed forwarder is in one of `networks`.
    pub fn any_ecs_forwarder(&self, networks: &[Cidr]) -> bool {
        self.trust_ecs.iter().any(|f| {
            networks
                .iter()
                .any(|n| n.contains(f.addr) || f.contains(n.addr))
        })
    }

    /// Identifies the sender of a query.
    pub fn identify(
        &self,
        peer: IpAddr,
        client_id: Option<&str>,
        edns_mac: Option<[u8; 6]>,
        neighbors: &Neighbors,
        workloads: &crate::workloads::Workloads,
    ) -> Identity {
        self.identify_from(peer, peer, client_id, edns_mac, neighbors, workloads)
    }

    /// REQ: FLT-006 (ADR-238) — identifies `client`, whose query `sender` (the listener's peer)
    /// sent: the EDNS MAC is trusted by `sender`, everything else is looked up by `client`.
    pub fn identify_from(
        &self,
        client: IpAddr,
        sender: IpAddr,
        client_id: Option<&str>,
        edns_mac: Option<[u8; 6]>,
        neighbors: &Neighbors,
        workloads: &crate::workloads::Workloads,
    ) -> Identity {
        let peer = client.to_canonical();
        // A short scan (a home has a handful of networks), no allocation: query path.
        let net = self
            .group_nets
            .iter()
            .find(|(n, _)| n.contains(peer))
            .map(|(_, g)| *g);
        let found = |client, source| Identity {
            client: Some(client),
            source,
            net,
        };
        if let Some(id) = client_id
            && let Some(&c) = self.by_id.get(id)
        {
            return found(c, IdSource::ClientId);
        }
        if !self.by_mac.is_empty() {
            // An EDNS MAC is only as trustworthy as whoever added it.
            if let Some(mac) = edns_mac
                && self
                    .trust_mac
                    .iter()
                    .any(|n| n.contains(sender.to_canonical()))
                && let Some(&c) = self.by_mac.get(&mac)
            {
                return found(c, IdSource::EdnsMac);
            }
            // REQ: FLT-006 (ADR-183) — the MAC table: the kernel's entry, else (with
            // `router_macs`) the MAC a router reports. One load, one lookup, a 7-byte copy.
            // (Written as a `match` and with the lookups inlined: measured 2 ns cheaper than
            // the same test as a condition, `flt_006_identify_mac`.)
            if let Some(e) = neighbors.entry(peer) {
                let source = match e.from {
                    MacFrom::Kernel => IdSource::NeighborMac,
                    MacFrom::Router | MacFrom::Peer => IdSource::RouterMac,
                };
                if (source == IdSource::NeighborMac || self.router_macs)
                    && let Some(&c) = self.by_mac.get(&e.mac)
                {
                    return found(c, source);
                }
            }
        }
        // REQ: FLT-017 (ADR-150) — a pod address is its workload, before IP and CIDR: a
        // `[[client]]` keyed by a pod address is stale after the first rollout. One relaxed
        // load when there are no workloads; else one `ArcSwap` load and one hash lookup.
        if workloads.is_active()
            && let Some(hit) = workloads.load().get(peer)
        {
            let group = hit.workload.group.as_deref().and_then(|g| self.group_id(g));
            return Identity {
                client: None,
                source: IdSource::Workload,
                net: group.or(net),
            };
        }
        if let Some(&c) = self.by_ip.get(&peer) {
            return found(c, IdSource::Ip);
        }
        if let Some((_, c)) = self.cidrs.iter().find(|(n, _)| n.contains(peer)) {
            return found(*c, IdSource::Cidr);
        }
        Identity {
            client: None,
            source: IdSource::Default,
            net,
        }
    }

    /// The group a network gives a device, if any (ADR-050).
    pub fn network_group(&self, ip: IpAddr) -> Option<u16> {
        let ip = ip.to_canonical();
        self.group_nets
            .iter()
            .find(|(n, _)| n.contains(ip))
            .map(|(_, g)| *g)
    }

    /// Group indices for an identity, highest priority first.
    pub fn group_ids(&self, id: Identity) -> &[u16] {
        match self.client(id) {
            Some(c) if !c.inherit => &c.groups,
            _ => id
                .net
                .and_then(|g| self.single.get(usize::from(g)))
                .map_or(&self.unplaced, |s| s.as_slice()),
        }
    }

    /// Group names for an identity, highest priority first (for routing `match_group`).
    pub fn group_names(&self, id: Identity) -> &[Box<str>] {
        match self.client(id) {
            Some(c) if !c.inherit => &c.group_names,
            _ => id
                .net
                .and_then(|g| self.single_names.get(usize::from(g)))
                .map_or(&self.unplaced_names, |s| s.as_slice()),
        }
    }

    /// The group whose settings apply (highest priority).
    /// The `default` group's index: where devices no group claims belong.
    pub fn default_group_id(&self) -> u16 {
        self.default_group[0]
    }

    pub fn primary_group(&self, id: Identity) -> &Group {
        let g = self
            .group_ids(id)
            .first()
            .copied()
            .unwrap_or(self.default_group[0]);
        &self.groups[usize::from(g)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workloads::Workloads;

    // REQ: FLT-005 (ADR-050) — VLANs as groups.
    #[test]
    fn flt_005_network_groups() {
        let cfg: Config = wayline_config::Loader::new()
            .toml_str(
                "t.toml",
                r#"
[[group]]
name = "iot"
networks = ["192.168.2.0/24"]

[[group]]
name = "lab"
networks = ["192.168.5.0/24"]

[[group]]
name = "kids"
priority = 10

[[group]]
name = "printers"
networks = ["192.168.2.128/25"]

[[client]]
name = "Living room TV"
match = ["192.168.2.40"]

[[client]]
name = "Kids tablet"
match = ["192.168.2.41"]
groups = ["kids"]
"#,
            )
            .load()
            .unwrap()
            .config;
        let t = ClientTable::from_config(&cfg);
        let n = Neighbors::default();
        let names = |ip: &str| -> Vec<String> {
            let id = t.identify(ip.parse().unwrap(), None, None, &n, Workloads::none());
            t.group_names(id).iter().map(ToString::to_string).collect()
        };
        // An unknown device on the IoT VLAN is in `iot`.
        assert_eq!(names("192.168.2.99"), ["iot"]);
        // Naming a device keeps its network group.
        assert_eq!(names("192.168.2.40"), ["iot"]);
        let tv = t.identify(
            "192.168.2.40".parse().unwrap(),
            None,
            None,
            &n,
            Workloads::none(),
        );
        assert_eq!(t.client(tv).unwrap().name.as_ref(), "Living room TV");
        // Explicit groups win over the network.
        assert_eq!(names("192.168.2.41"), ["kids"]);
        // The most specific network wins.
        assert_eq!(names("192.168.2.200"), ["printers"]);
        assert_eq!(names("192.168.5.10"), ["lab"]);
        // Outside every network: `default`.
        assert_eq!(names("10.1.1.1"), ["default"]);
        assert_eq!(
            t.network_group("192.168.5.10".parse().unwrap())
                .map(|g| &*t.groups()[usize::from(g)].name),
            Some("lab")
        );
        assert_eq!(
            t.primary_group(t.identify(
                "192.168.5.10".parse().unwrap(),
                None,
                None,
                &n,
                Workloads::none()
            ))
            .name
            .as_ref(),
            "lab"
        );
    }

    fn table() -> ClientTable {
        let cfg: Config = wayline_config::Loader::new()
            .toml_str(
                "t.toml",
                r#"
[[list]]
name = "ads"
rules = ["||ads.example.com^"]

[[group]]
name = "kids"
lists = ["ads"]
priority = 10

[[group]]
name = "iot"
priority = 5

[[client]]
name = "tablet"
match = ["id:kids-tablet", "aa:bb:cc:dd:ee:01"]
groups = ["kids", "iot"]

[[client]]
name = "tv"
match = ["192.168.1.30", "fd00::30"]
groups = ["iot"]

[[client]]
name = "office"
match = ["10.0.0.0/8", "10.5.0.0/16"]

[[client]]
name = "printer"
match = ["10.5.5.5"]

[clients]
trust_edns_mac_from = ["192.168.1.1/32"]
"#,
            )
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        ClientTable::from_config(&cfg)
    }

    fn who(
        t: &ClientTable,
        ip: &str,
        id: Option<&str>,
        mac: Option<[u8; 6]>,
        n: &Neighbors,
    ) -> (String, IdSource) {
        let i = t.identify(ip.parse().unwrap(), id, mac, n, Workloads::none());
        (
            t.client(i).map_or("-".into(), |c| c.name.to_string()),
            i.source,
        )
    }

    #[test]
    fn flt_006_identification_chain() {
        let t = table();
        let n = Neighbors::default();
        let tablet_mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01];
        assert_eq!(
            who(&t, "192.168.1.99", Some("kids-tablet"), None, &n),
            ("tablet".into(), IdSource::ClientId)
        );
        // EDNS MAC: only from the trusted forwarder.
        assert_eq!(
            who(&t, "192.168.1.1", None, Some(tablet_mac), &n),
            ("tablet".into(), IdSource::EdnsMac)
        );
        assert_eq!(
            who(&t, "192.168.1.77", None, Some(tablet_mac), &n),
            ("-".into(), IdSource::Default)
        );
        // Neighbor table, including IPv4-mapped IPv6 peers on dual-stack sockets.
        n.replace([("192.168.1.77".parse().unwrap(), tablet_mac)]);
        assert_eq!(
            who(&t, "192.168.1.77", None, None, &n),
            ("tablet".into(), IdSource::NeighborMac)
        );
        assert_eq!(
            who(&t, "::ffff:192.168.1.77", None, None, &n),
            ("tablet".into(), IdSource::NeighborMac)
        );
        assert_eq!(
            who(&t, "192.168.1.30", None, None, &n),
            ("tv".into(), IdSource::Ip)
        );
        assert_eq!(
            who(&t, "fd00::30", None, None, &n),
            ("tv".into(), IdSource::Ip)
        );
        // Exact IP beats CIDR; the most specific CIDR wins.
        assert_eq!(
            who(&t, "10.5.5.5", None, None, &n),
            ("printer".into(), IdSource::Ip)
        );
        assert_eq!(
            who(&t, "10.5.9.9", None, None, &n),
            ("office".into(), IdSource::Cidr)
        );
        assert_eq!(
            who(&t, "172.16.0.1", None, None, &n),
            ("-".into(), IdSource::Default)
        );
        assert!(t.uses_macs());
    }

    #[test]
    fn flt_009_pause_global_and_per_group() {
        let p = Pause::default();
        let now = || 1000;
        assert!(!p.is_paused("kids", now));
        p.pause_group("kids", 1600);
        assert!(p.is_paused("kids", now));
        assert!(!p.is_paused("default", now));
        assert!(!p.is_paused("kids", || 1600), "expires");
        p.pause_all(2000);
        assert!(p.is_paused("default", now));
        assert_eq!(p.active(1000).len(), 2);
        p.pause_all(0);
        p.pause_group("kids", 0);
        assert!(!p.is_paused("kids", now));
        assert_eq!(p.active(0), vec![]);
    }

    #[test]
    fn flt_005_groups_by_priority() {
        let t = table();
        let n = Neighbors::default();
        let tablet = t.identify(
            "1.2.3.4".parse().unwrap(),
            Some("kids-tablet"),
            None,
            &n,
            Workloads::none(),
        );
        let names: Vec<&str> = t.group_names(tablet).iter().map(|g| &**g).collect();
        assert_eq!(names, ["kids", "iot"]);
        assert_eq!(&*t.primary_group(tablet).name, "kids");
        let unknown = t.identify(
            "172.16.0.1".parse().unwrap(),
            None,
            None,
            &n,
            Workloads::none(),
        );
        assert_eq!(t.group_names(unknown).len(), 1);
        assert_eq!(&*t.primary_group(unknown).name, "default");
        assert_eq!(
            t.primary_group(unknown).lists,
            None,
            "implicit default: every list"
        );
        let office = t.identify(
            "10.1.1.1".parse().unwrap(),
            None,
            None,
            &n,
            Workloads::none(),
        );
        assert_eq!(&*t.primary_group(office).name, "default");
    }

    const TABLET: [u8; 6] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01];
    const PHONE: [u8; 6] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x02];
    /// A MAC no configured device has.
    const STRANGER: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x99];

    fn addr(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn from_toml(toml: &str) -> ClientTable {
        let cfg: Config = wayline_config::Loader::new()
            .toml_str("t.toml", toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        ClientTable::from_config(&cfg)
    }

    /// Two devices named by MAC, one by IP (the same devices as `table()`, plus the phone).
    fn mac_devices(clients_section: &str) -> ClientTable {
        from_toml(&format!(
            "{clients_section}
[[client]]
name = \"tablet\"
match = [\"aa:bb:cc:dd:ee:01\"]
[[client]]
name = \"phone\"
match = [\"AA-BB-CC-DD-EE-02\"]
[[client]]
name = \"tv\"
match = [\"192.168.1.30\"]
"
        ))
    }

    // REQ: FLT-006 (ADR-183) — a MAC a router reports identifies the device named by it, at any
    // address; this node's routers and another full member's both do, as `RouterMac`. A MAC no
    // device has identifies nothing, and a router MAC beats a device named by the exact address
    // (as a kernel entry does) until the table has nothing for it.
    #[test]
    fn flt_006_router_mac_identifies_named_device() {
        let t = mac_devices("");
        let n = Neighbors::default();
        assert!(t.router_macs(), "on by default");
        assert_eq!(
            who(&t, "192.168.1.77", None, None, &n),
            ("-".into(), IdSource::Default)
        );
        // This node's router reports the tablet at .77 (and a mapped peer address is the same).
        n.swap(MacTable::from_sources(
            [],
            [(addr("192.168.1.77"), TABLET)],
            [],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.77", None, None, &n),
            ("tablet".into(), IdSource::RouterMac)
        );
        assert_eq!(
            who(&t, "::ffff:192.168.1.77", None, None, &n),
            ("tablet".into(), IdSource::RouterMac)
        );
        // Another full member's router: the same step, the same source.
        n.swap(MacTable::from_sources(
            [],
            [],
            [(addr("192.168.1.78"), PHONE)],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.78", None, None, &n),
            ("phone".into(), IdSource::RouterMac),
            "a MAC key written AA-BB-... is the same device"
        );
        // A MAC no device has: nothing.
        n.swap(MacTable::from_sources(
            [],
            [(addr("192.168.1.79"), STRANGER)],
            [],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.79", None, None, &n),
            ("-".into(), IdSource::Default)
        );
        // The device named by the exact address loses to the MAC the router reports there, and
        // is back when the table has nothing.
        n.swap(MacTable::from_sources(
            [],
            [(addr("192.168.1.30"), TABLET)],
            [],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.30", None, None, &n),
            ("tablet".into(), IdSource::RouterMac)
        );
        n.swap(MacTable::default());
        assert_eq!(
            who(&t, "192.168.1.30", None, None, &n),
            ("tv".into(), IdSource::Ip)
        );
    }

    // REQ: FLT-006 (ADR-183) — the kernel's entry for an address wins over what routers report,
    // even when its MAC is no named device's (the kernel saw it on its own link), and an
    // IPv4-mapped key is the same address in every source.
    #[test]
    fn flt_006_kernel_entry_wins_over_router_and_peer() {
        let t = mac_devices("");
        let n = Neighbors::default();
        n.swap(MacTable::from_sources(
            [
                (addr("192.168.1.50"), TABLET),
                (addr("::ffff:192.168.1.51"), PHONE),
                (addr("192.168.1.52"), STRANGER),
            ],
            [
                (addr("192.168.1.50"), PHONE),
                (addr("192.168.1.51"), TABLET),
                (addr("192.168.1.52"), TABLET),
                (addr("192.168.1.53"), TABLET),
            ],
            [
                (addr("192.168.1.50"), PHONE),
                (addr("192.168.1.53"), PHONE),
                (addr("::ffff:192.168.1.54"), PHONE),
            ],
            0,
        ));
        let who_at = |ip: &str| who(&t, ip, None, None, &n);
        assert_eq!(
            who_at("192.168.1.50"),
            ("tablet".into(), IdSource::NeighborMac)
        );
        assert_eq!(
            who_at("192.168.1.51"),
            ("phone".into(), IdSource::NeighborMac),
            "a mapped kernel key is the IPv4 address"
        );
        assert_eq!(
            who_at("::ffff:192.168.1.51"),
            ("phone".into(), IdSource::NeighborMac)
        );
        assert_eq!(
            who_at("192.168.1.52"),
            ("-".into(), IdSource::Default),
            "the kernel saw another device there"
        );
        assert_eq!(
            who_at("192.168.1.53"),
            ("tablet".into(), IdSource::RouterMac),
            "this node's router before another member's"
        );
        assert_eq!(
            who_at("192.168.1.54"),
            ("phone".into(), IdSource::RouterMac),
            "a mapped member key is the IPv4 address"
        );
    }

    // REQ: FLT-006, OBS-025, OBS-031 (ADR-211) — the addresses a MAC has in the table come from every
    // source (the kernel's, this node's routers', the members'), each once, IPv4 first and in
    // address order whatever order the sources gave them; an address an earlier source holds with
    // another MAC isn't the MAC's, and a MAC the table doesn't hold has none.
    #[test]
    fn flt_006_addresses_of_lists_every_source() {
        let table = MacTable::from_sources(
            [
                (addr("2001:db8::9"), TABLET),
                (addr("10.0.0.9"), TABLET),
                (addr("10.0.0.2"), PHONE),
            ],
            [(addr("10.0.0.7"), TABLET), (addr("10.0.0.2"), TABLET)],
            [
                (addr("::ffff:10.0.0.3"), TABLET),
                (addr("10.0.0.7"), TABLET),
            ],
            0,
        );
        assert_eq!(
            table.addresses_of(TABLET),
            vec![
                addr("10.0.0.3"),
                addr("10.0.0.7"),
                addr("10.0.0.9"),
                addr("2001:db8::9"),
            ],
            "the kernel's 10.0.0.2 is another device's"
        );
        assert_eq!(table.addresses_of(PHONE), vec![addr("10.0.0.2")]);
        assert_eq!(table.addresses_of(STRANGER), Vec::<IpAddr>::new());
    }

    // REQ: FLT-006, OBS-025, OBS-031 (ADR-211, ADR-229) — one pass gives every MAC asked for its
    // addresses, as `addresses_of` gives them one MAC at a time; a MAC the table doesn't hold has an
    // entry with none, and a MAC not asked for has no entry.
    #[test]
    fn flt_006_addresses_of_macs_agrees_with_addresses_of() {
        let table = MacTable::from_sources(
            [
                (addr("2001:db8::9"), TABLET),
                (addr("10.0.0.9"), TABLET),
                (addr("10.0.0.2"), PHONE),
            ],
            [(addr("10.0.0.7"), TABLET), (addr("10.0.0.2"), TABLET)],
            [(addr("::ffff:10.0.0.3"), TABLET)],
            0,
        );
        let both = table.addresses_of_macs(&[TABLET, PHONE, STRANGER]);
        assert_eq!(both.len(), 3, "an entry for each MAC asked for: {both:?}");
        for mac in [TABLET, PHONE, STRANGER] {
            assert_eq!(both[&mac], table.addresses_of(mac), "{mac:?}");
        }
        assert_eq!(both[&STRANGER], Vec::<IpAddr>::new());
        let only = table.addresses_of_macs(&[PHONE]);
        assert_eq!(only.keys().copied().collect::<Vec<_>>(), vec![PHONE]);
        assert_eq!(table.addresses_of_macs(&[]), HashMap::new());
    }

    // REQ: FLT-006, OBS-005 (ADR-183) — what each source put in the table is counted (the
    // metrics); an entry an earlier source holds isn't counted for a later one.
    #[test]
    fn flt_006_router_macs_counted_by_source() {
        let n = Neighbors::default();
        assert_eq!(
            (
                n.len(),
                n.kernel_len(),
                n.router_len(),
                n.peer_len(),
                n.unsure_len()
            ),
            (0, 0, 0, 0, 0)
        );
        let table = MacTable::from_sources(
            [
                (addr("10.0.0.1"), TABLET),
                (addr("10.0.0.2"), PHONE),
                (addr("::ffff:10.0.0.2"), STRANGER),
            ],
            [
                (addr("10.0.0.2"), TABLET),
                (addr("10.0.0.3"), TABLET),
                (addr("10.0.0.4"), PHONE),
            ],
            [
                (addr("10.0.0.4"), TABLET),
                (addr("10.0.0.5"), TABLET),
                (addr("10.0.0.6"), PHONE),
                (addr("10.0.0.1"), PHONE),
            ],
            7,
        );
        assert_eq!(
            (
                table.len(),
                table.kernel(),
                table.router(),
                table.peer(),
                table.unsure()
            ),
            (6, 2, 2, 2, 7)
        );
        assert_eq!(
            table.get(addr("10.0.0.2")).map(|e| (e.mac, e.from)),
            Some((STRANGER, MacFrom::Kernel)),
            "within one source a later duplicate wins, as a kernel table always did"
        );
        assert_eq!(
            table.get(addr("10.0.0.4")).map(|e| e.from),
            Some(MacFrom::Router)
        );
        assert_eq!(
            table.get(addr("10.0.0.6")).map(|e| e.from),
            Some(MacFrom::Peer)
        );
        assert!(table.get(addr("10.0.0.99")).is_none());
        // Through `Neighbors`: the same counts, and `swap` returns the table it replaced.
        assert!(n.swap(table).is_empty());
        assert_eq!(
            (
                n.len(),
                n.kernel_len(),
                n.router_len(),
                n.peer_len(),
                n.unsure_len()
            ),
            (6, 2, 2, 2, 7)
        );
        assert_eq!(
            n.entry(addr("10.0.0.3")).map(|e| e.from),
            Some(MacFrom::Router)
        );
        assert_eq!(n.get(addr("10.0.0.3")), Some(TABLET));
        let old = n.swap(MacTable::default());
        assert_eq!(old.len(), 6);
        // `replace` is the kernel's table, as before.
        n.replace([(addr("10.1.1.1"), PHONE)]);
        assert_eq!((n.kernel_len(), n.router_len(), n.peer_len()), (1, 0, 0));
        assert_eq!(
            n.entry(addr("10.1.1.1")).map(|e| e.from),
            Some(MacFrom::Kernel)
        );
    }

    // REQ: FLT-006 (ADR-183) — without a device named by its MAC the table is never read: what
    // is in it changes nothing, whatever it holds.
    #[test]
    fn flt_006_no_mac_clients_never_read_the_table() {
        let t = from_toml(
            "[[client]]
name = \"tv\"
match = [\"192.168.1.30\"]
",
        );
        assert!(!t.uses_macs());
        let empty = Neighbors::default();
        let full = Neighbors::default();
        full.swap(MacTable::from_sources(
            [
                (addr("192.168.1.30"), TABLET),
                (addr("192.168.1.31"), PHONE),
            ],
            [
                (addr("192.168.1.32"), TABLET),
                (addr("192.168.1.30"), PHONE),
            ],
            [(addr("192.168.1.33"), PHONE)],
            0,
        ));
        for ip in [
            "192.168.1.30",
            "192.168.1.31",
            "192.168.1.32",
            "192.168.1.33",
        ] {
            assert_eq!(
                who(&t, ip, None, None, &full),
                who(&t, ip, None, None, &empty),
                "{ip}"
            );
        }
        assert_eq!(
            who(&t, "192.168.1.30", None, None, &full),
            ("tv".into(), IdSource::Ip)
        );
    }

    // REQ: FLT-006, CLU-010 (ADR-183) — `[clients] router_macs = false`: the kernel's entries and
    // trusted EDNS MACs identify as before, and the MACs routers report (this node's and other
    // members') don't.
    #[test]
    fn flt_006_router_macs_off_ignores_router_entries() {
        let t = mac_devices("[clients]\nrouter_macs = false\n");
        assert!(!t.router_macs());
        let n = Neighbors::default();
        n.swap(MacTable::from_sources(
            [(addr("192.168.1.60"), TABLET)],
            [(addr("192.168.1.61"), TABLET)],
            [(addr("192.168.1.62"), PHONE)],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.60", None, None, &n),
            ("tablet".into(), IdSource::NeighborMac)
        );
        assert_eq!(
            who(&t, "192.168.1.61", None, None, &n),
            ("-".into(), IdSource::Default)
        );
        assert_eq!(
            who(&t, "192.168.1.62", None, None, &n),
            ("-".into(), IdSource::Default)
        );
        // The device named by the exact address is not displaced by a router MAC.
        n.swap(MacTable::from_sources(
            [],
            [(addr("192.168.1.30"), TABLET)],
            [],
            0,
        ));
        assert_eq!(
            who(&t, "192.168.1.30", None, None, &n),
            ("tv".into(), IdSource::Ip)
        );
    }
}
