//! Explain (FLT-013): why a name is or isn't blocked for a client, and where it would go.
//!
//! Walks the query pipeline's stages (`spec/03` §3) with the pipeline's own helpers, on a
//! real parsed query, so the explanation can't drift from what the server does. Used by
//! `wayline explain`; from M3 also by `GET /api/v1/explain` and the `explain_decision` MCP
//! tool (`spec/05` §5, `spec/13`).

use std::net::IpAddr;

use serde::Serialize;
use wayline_config::BlockMode;
use wayline_filter::explain::{Explained, explain as explain_rules};
use wayline_filter::matcher::{ClientCtx, Tier};
use wayline_policy::{ClientTable, IdSource, Neighbors, Pause, RewriteTarget, Special, Workloads};
use wayline_proto::{NameBuf, Query, build_query, class, parse_query, rcode};
use wayline_upstream::Question;

use crate::pipeline::{Dynamic, FilterState, Pipeline, ScheduleNow, unix_now};

/// What to explain.
#[derive(Debug, Clone)]
pub(crate) struct Request<'a> {
    pub(crate) name: &'a str,
    pub(crate) qtype: u16,
    pub(crate) client: IpAddr,
    /// The device's MAC, as the neighbor table would report it.
    pub(crate) mac: Option<[u8; 6]>,
    /// A DoH/DoT client ID.
    pub(crate) client_id: Option<&'a str>,
    /// REQ: FLT-005, FLT-013 (ADR-220) — the site of the node that would answer: groups with
    /// `nodes` apply at their sites only. `None`: this node's own.
    pub(crate) site: Option<&'a str>,
}

/// What the server would do with the query, and why.
#[derive(Debug, Serialize)]
pub(crate) struct Explanation {
    pub(crate) name: String,
    pub(crate) qtype: u16,
    pub(crate) client: ClientInfo,
    pub(crate) outcome: Outcome,
    /// One sentence for people.
    pub(crate) summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) block: Option<BlockInfo>,
    /// Blocking is paused for this client until this time (unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) paused_until: Option<u64>,
    /// Every matching rule, in precedence order. `None` until a filter snapshot is loaded.
    pub(crate) filter: Option<Explained>,
    /// The upstream group a forwarded query goes to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) route: Option<RouteInfo>,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// The client is outside `allowed_networks`.
    Refused,
    /// ANY, or a special-use name (`spec/04` §6) answered without forwarding.
    Special,
    /// Answered from local records (DNS-010).
    Local,
    /// A block rule wins.
    Blocked,
    /// An allow rule wins; resolved normally.
    Allowed,
    /// No rule applies (or blocking is paused); resolved normally.
    Resolved,
}

#[derive(Debug, Serialize)]
pub(crate) struct ClientInfo {
    pub(crate) ip: IpAddr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mac: Option<String>,
    /// REQ: FLT-006 (ADR-183) — where the MAC comes from: `given` (the caller named it), or the
    /// MAC table's entry: `neighbor` (this host's kernel table), `router` (this node's router) or
    /// `peer` (another full member's router).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mac_from: Option<&'static str>,
    /// The configured client it was recognized as.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) device: Option<String>,
    pub(crate) identified_by: &'static str,
    /// Highest priority first; the first one's settings apply.
    pub(crate) groups: Vec<String>,
    /// REQ: FLT-005, FLT-013 (ADR-220) — the site `groups` are for, while groups have `nodes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) site: Option<String>,
    /// REQ: FLT-005 (ADR-220) — the groups at each site, when they differ.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) groups_by_site: Vec<wayline_api::model::SiteGroups>,
    /// REQ: FLT-017 — the Kubernetes workload a pod address belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workload: Option<WorkloadInfo>,
}

/// REQ: FLT-017 — a pod address's workload, its pod, and where the group came from.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct WorkloadInfo {
    pub(crate) name: String,
    pub(crate) pod: String,
    /// `pod_label`, `namespace_label`, `map`, `default_group`, or `none`.
    pub(crate) group_from: &'static str,
}

#[derive(Debug, Serialize)]
pub(crate) struct BlockInfo {
    pub(crate) list: String,
    pub(crate) mode: BlockMode,
    pub(crate) ttl: u32,
    pub(crate) ede_code: u16,
}

#[derive(Debug, Serialize)]
pub(crate) struct RouteInfo {
    pub(crate) group: String,
    /// A route chose the upstream group (an explicit `[[route]]`, or the client group's own
    /// `upstreams`), not just the default group.
    pub(crate) routed: bool,
    /// REQ: FLT-013, API-011, DNS-019 (ADR-199) — what chose it: [`route_source`].
    pub(crate) source: &'static str,
}

/// REQ: FLT-013, API-011, DNS-019 (ADR-199) — what chose a selection's upstream group: `route`
/// (an explicit `[[route]]`), `group_upstreams` (the client group's own `[[group]] upstreams`), or
/// `default`.
pub(crate) fn route_source(sel: &wayline_upstream::Selection<'_>) -> &'static str {
    match (sel.routed, sel.by_group_upstreams) {
        (true, false) => "route",
        (true, true) => "group_upstreams",
        (false, _) => "default",
    }
}

pub(crate) fn source_name(s: IdSource) -> &'static str {
    match s {
        IdSource::ClientId => "client_id",
        IdSource::EdnsMac => "edns_mac",
        IdSource::NeighborMac => "neighbor_mac",
        // REQ: FLT-006 (ADR-183) — the MAC a router reported for the address.
        IdSource::RouterMac => "router_mac",
        IdSource::Workload => "kubernetes",
        IdSource::Ip => "ip",
        IdSource::Cidr => "cidr",
        IdSource::Default => "default",
    }
}

/// REQ: FLT-006 (ADR-183) — the name of a MAC table source in an explanation and an identity:
/// `neighbor` (this host's kernel table), `router` (this node's router), `peer` (another full
/// member's router).
pub(crate) fn mac_from_name(f: wayline_policy::MacFrom) -> &'static str {
    match f {
        wayline_policy::MacFrom::Kernel => "neighbor",
        wayline_policy::MacFrom::Router => "router",
        wayline_policy::MacFrom::Peer => "peer",
    }
}

pub(crate) fn mac_text(m: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

/// The pipeline state an explanation reads.
pub(crate) struct State<'a> {
    pub(crate) dynamic: &'a Dynamic,
    pub(crate) filter: Option<&'a FilterState>,
    pub(crate) neighbors: &'a Neighbors,
    /// REQ: FLT-017 — pod addresses → workloads.
    pub(crate) workloads: &'a Workloads,
    pub(crate) pause: &'a Pause,
    /// REQ: FLT-010 — which schedules are on right now.
    pub(crate) schedules: &'a ScheduleNow,
}

/// Explains `req` against `st`, reading list sources through `source(list name)`.
// REQ: FLT-013
#[allow(clippy::too_many_lines)] // the pipeline's steps, in order
pub(crate) fn explain(
    st: &State<'_>,
    req: &Request<'_>,
    source: impl Fn(&str) -> Option<Vec<u8>>,
) -> Result<Explanation, String> {
    let name = NameBuf::from_presentation(req.name).map_err(|e| format!("name: {e}"))?;
    let mut buf = [0u8; 512];
    let len = build_query(&mut buf, 0, &name, req.qtype, class::IN, true, None)
        .map_err(|_| "name too long".to_owned())?;
    let q =
        parse_query(&buf[..len]).map_err(|_| "cannot build a query for this name".to_owned())?;
    let policy = &st.dynamic.policy;
    // The filter's client table is the one its masks were built for (they match after a
    // reload; before the first snapshot only the policy's exists).
    let own: &ClientTable = st.filter.map_or(&policy.clients, |f| &f.clients);
    // REQ: FLT-005, FLT-013 (ADR-220) — groups with `nodes` apply at their sites: for another site
    // than this node's the table is read as that site has it (the group numbers are the same).
    let sited;
    let clients: &ClientTable = match req.site {
        Some(s) if own.site_scoped() && s != own.site() => {
            sited = own.at_site(s);
            &sited
        }
        _ => own,
    };
    let other_site = !std::ptr::eq(clients, own);
    let given;
    let neighbors = match req.mac {
        Some(mac) => {
            given = Neighbors::default();
            given.replace([(req.client, mac)]);
            &given
        }
        None => st.neighbors,
    };
    let mut ident = clients.identify(req.client, req.client_id, None, neighbors, st.workloads);
    if other_site {
        // What nothing placed is the group that site gives it, in this table's group numbers: the
        // filter's masks are this node's.
        ident = clients.pin(ident);
    }
    let groups_by_site = site_groups(own, req, neighbors, st.workloads);
    // REQ: FLT-017 — a pod address is named by its workload (and `$client` rules match it).
    let workload = (ident.source == IdSource::Workload)
        .then(|| st.workloads.load())
        .and_then(|t| {
            t.get(req.client).map(|h| {
                (
                    WorkloadInfo {
                        name: h.workload.text.to_string(),
                        pod: h.pod.name.to_string(),
                        group_from: h.workload.origin.label(),
                    },
                    h.workload.origin,
                )
            })
        });
    let device = clients
        .client(ident)
        .map(|c| c.name.to_string())
        .or_else(|| workload.as_ref().map(|(w, _)| w.name.clone()));
    let mut e = Explanation {
        name: q.qname.display().to_string(),
        qtype: req.qtype,
        client: ClientInfo {
            ip: req.client,
            // The table is keyed by canonical addresses (an IPv4-mapped IPv6 client is its IPv4 one).
            mac: req
                .mac
                .or_else(|| neighbors.get(req.client.to_canonical()))
                .map(mac_text),
            // REQ: FLT-006 (ADR-183) — the caller's own MAC is `given`; else the table's source.
            mac_from: if req.mac.is_some() {
                Some("given")
            } else {
                neighbors
                    .entry(req.client.to_canonical())
                    .map(|e| mac_from_name(e.from))
            },
            device: device.clone(),
            identified_by: source_name(ident.source),
            groups: clients
                .group_names(ident)
                .iter()
                .map(ToString::to_string)
                .collect(),
            site: own.site_scoped().then(|| clients.site().to_owned()),
            groups_by_site,
            workload: workload.as_ref().map(|(w, _)| w.clone()),
        },
        outcome: Outcome::Resolved,
        summary: String::new(),
        block: None,
        paused_until: None,
        filter: None,
        route: None,
        notes: Vec::new(),
    };
    // REQ: FLT-005 (ADR-220) — the answer says whose groups it gives.
    if own.site_scoped() {
        if other_site {
            e.notes.push(format!(
                "groups as a node of site `{}` has them (a group with `nodes` applies at its sites only)",
                clients.site()
            ));
        }
        if !e.client.groups_by_site.is_empty() && req.site.is_none() {
            e.notes.push(format!(
                "the group depends on the site of the node that answers: this is for this node's site `{}`; ask with `site` for another, or read `groups_by_site`",
                own.site()
            ));
        }
        // REQ: FLT-005, FLT-013 (ADR-220) — a site no group names: its devices get the groups that
        // have no `nodes`.
        if let Some(asked) = req.site
            && !own.selects_site(asked)
        {
            e.notes.push(format!(
                "no group names this site (`{}`): its devices get the groups without `nodes`",
                asked.trim()
            ));
        }
    } else if req.site.is_some() {
        e.notes
            .push("no group has `nodes`, so the site changes nothing".to_owned());
    }
    if let Some((w, origin)) = &workload {
        let group = clients.primary_group(ident).name.to_string();
        let from = if *origin == wayline_policy::GroupOrigin::None {
            "its network's group, as for any device".to_owned()
        } else {
            origin.words().to_owned()
        };
        e.notes.push(format!(
            "recognized as Kubernetes workload {} (pod {}), group {group} {from}",
            w.name, w.pod
        ));
    }

    // REQ: FLT-006 (ADR-238) — a forwarder's client needn't be allowed to ask itself.
    let forwarded = policy.forwarded_only(req.client);
    if forwarded {
        e.notes.push(format!(
            "{} is outside allowed_networks: asking directly it is REFUSED; this is the answer through a forwarder in trust_edns_ecs_from",
            req.client
        ));
    }
    let groups = clients.group_names(ident);
    let special = match answered_early(policy, &q, req.client, forwarded, groups) {
        Ok(special) => special,
        Err((outcome, summary)) => {
            e.outcome = outcome;
            e.summary = summary;
            return Ok(e);
        }
    };

    // Step 6: the filter.
    let group = clients.primary_group(ident);
    let mut winner = None;
    match st.filter {
        Some(f) => {
            let ctx = ClientCtx {
                ip: req.client,
                name: device.as_deref(),
                client_id: req.client_id,
            };
            let wire = q.qname.as_wire();
            let matches = f.matcher.matches(wire, q.qtype, &ctx, f.mask(ident));
            let explained = explain_rules(&f.matcher, wire, &matches, source);
            winner = explained
                .rules
                .iter()
                .find(|r| r.winner)
                .map(|r| (r.tier, r.list.clone()));
            e.filter = Some(explained);
        }
        None => e
            .notes
            .push("no filter snapshot is loaded yet, so nothing is blocked".into()),
    }
    // REQ: FLT-005 (T6.12, ADR-067) — quick rules decide before the lists shown above.
    let quick = quick_decision(
        policy,
        q.qname.as_wire(),
        ident,
        req.client,
        clients,
        st.pause,
    );
    if let Some((allow, desc)) = quick {
        if allow {
            e.outcome = Outcome::Allowed;
            e.summary =
                format!("allowed by a quick rule ({desc}), before any list; resolved normally");
        } else {
            e.outcome = Outcome::Blocked;
            e.summary = format!(
                "blocked by a quick rule ({desc}) for group {}: answered {}",
                group.name,
                block_answer_text(group.block.mode)
            );
            e.block = Some(BlockInfo {
                list: format!("quick rule: {desc}"),
                mode: group.block.mode,
                ttl: group.block.ttl,
                ede_code: group.block.ede_code,
            });
            return Ok(e);
        }
        if e.filter.is_some() {
            e.notes
                .push("quick rules decide before lists: the list matches below don't apply".into());
        }
    } else if schedule_block(&mut e, st, clients, ident, group)
        || list_rewrite_step(&mut e, st, &q, ident, req)
        || decide(&mut e, winner, group, st.pause)
    {
        return Ok(e);
    }
    // REQ: FLT-016 (T12.5) — no IPv6 addresses for the group: after blocking, before rewrites.
    if q.qtype == wayline_proto::rtype::AAAA && group.filter_aaaa {
        e.outcome = Outcome::Special;
        e.summary = format!(
            "group {} gets no IPv6 addresses (filter_aaaa): answered NOERROR with no records",
            group.name
        );
        return Ok(e);
    }
    // The group's rewrites and safe search come after the filter (blocks above win).
    if rewrite_step(&mut e, &q, group) {
        return Ok(e);
    }

    // Step 7+: where a forwarded query goes.
    let groups = clients.group_names(ident);
    let selection = st.dynamic.router.select(&Question::from_query(&q), groups);
    // Same rules as the pipeline's `resolve_or_defer`.
    if special == Some(Special::PrivatePtr)
        && crate::pipeline::private_ptr_answered_here(selection.as_ref())
    {
        // REQ: DNS-019 (ADR-014, ADR-199) — only an explicit `[[route]]` forwards it.
        e.outcome = Outcome::Special;
        e.summary = match selection.as_ref().filter(|s| s.by_group_upstreams) {
            Some(s) => format!(
                "private reverse lookup with no [[route]] for it: NXDOMAIN without forwarding (RFC 6303); the client group's own upstreams ({}) get the device's other names, and these only through a [[route]]",
                s.group.name
            ),
            None => "private reverse lookup with no [[route]] for it: NXDOMAIN without forwarding (RFC 6303)".into(),
        };
    } else if special == Some(Special::LocallyServed)
        && crate::pipeline::resolver_arpa_answered_here(selection.as_ref().map(|s| s.suffix_labels))
    {
        // REQ: DNS-019, UPS-007 (ADR-187) — forwarded only by a route for it or a name below it.
        e.outcome = Outcome::Special;
        e.summary = "resolver.arpa (encrypted-DNS discovery) with no [[route]] for resolver.arpa or a name below it: NOERROR with no records, without forwarding (RFC 9462)".into();
    } else if let Some(sel) = selection {
        e.route = Some(RouteInfo {
            group: sel.group.name.clone(),
            routed: sel.routed,
            source: route_source(&sel),
        });
    } else {
        e.notes
            .push("no upstream group serves this query: answered REFUSED".into());
    }
    if st.filter.is_some() {
        e.notes.push(
            "CNAME targets in the upstream answer are checked too (FLT-007); explain a target name to see its rules"
                .into(),
        );
    }
    Ok(e)
}

/// The quick rule deciding `name` for this client, as (allow, a description), or `None`. A
/// paused group gets no blocks from quick rules (the pipeline's rule).
/// REQ: FLT-005 (ADR-220) — the groups the request's client gets at each site a group's `nodes`
/// names, and at any other site, when they aren't the same everywhere (and nothing at all while no
/// group has `nodes`): what the Clients page, an agent and `explain` list when the site decides.
fn site_groups(
    own: &ClientTable,
    req: &Request<'_>,
    neighbors: &Neighbors,
    workloads: &Workloads,
) -> Vec<wayline_api::model::SiteGroups> {
    if !own.site_scoped() {
        return Vec::new();
    }
    let at: Vec<(Option<String>, Vec<String>)> = own
        .sites()
        .into_iter()
        .map(|s| Some(s.to_owned()))
        .chain([None])
        .map(|site| {
            // A site no group names is told by the empty one, which no selector matches.
            let t = own.at_site(site.as_deref().unwrap_or(""));
            let id = t.identify(req.client, req.client_id, None, neighbors, workloads);
            let names = t.group_names(id).iter().map(ToString::to_string).collect();
            (site, names)
        })
        .collect();
    if at.iter().all(|(_, g)| *g == at[0].1) {
        return Vec::new();
    }
    at.into_iter()
        .map(|(site, groups)| wayline_api::model::SiteGroups { site, groups })
        .collect()
}

fn quick_decision(
    policy: &crate::pipeline::Policy,
    name: &[u8],
    ident: wayline_policy::Identity,
    client: IpAddr,
    clients: &ClientTable,
    pause: &Pause,
) -> Option<(bool, String)> {
    use std::fmt::Write as _;
    let now = unix_now();
    let m = policy.quick.decide(
        name,
        ident,
        client,
        clients.group_ids(ident),
        i64::try_from(now).unwrap_or(i64::MAX),
    )?;
    if !m.allow && pause.is_paused(&clients.primary_group(ident).name, || now) {
        return None;
    }
    let r = policy.quick.rules().get(m.rule as usize)?;
    let mut desc = r.note.as_deref().unwrap_or(&r.domain).to_owned();
    if !r.targets.is_empty() {
        let _ = write!(desc, ", for {}", r.targets.join(", "));
    }
    if let Some(at) = r.expires {
        let left = at - i64::try_from(now).unwrap_or(0);
        let _ = write!(desc, ", ends in {} min", (left + 59) / 60);
    }
    Some((m.allow, desc))
}

/// REQ: FLT-010 — a block-everything schedule that's on for the client's group decides
/// before the lists (the pipeline's `schedule_block`), unless blocking is paused. True if
/// the query is blocked by it.
fn schedule_block(
    e: &mut Explanation,
    st: &State<'_>,
    clients: &ClientTable,
    ident: wayline_policy::Identity,
    group: &wayline_policy::Group,
) -> bool {
    let Some(&g) = clients.group_ids(ident).first() else {
        return false;
    };
    let Some(Some((reason, _))) = st.schedules.block_all.get(usize::from(g)) else {
        return false;
    };
    if st.pause.is_paused(&group.name, unix_now) {
        return false;
    }
    e.outcome = Outcome::Blocked;
    e.summary = format!(
        "{reason} for group {}: answered {}",
        group.name,
        block_answer_text(group.block.mode)
    );
    e.block = Some(BlockInfo {
        list: reason.clone(),
        mode: group.block.mode,
        ttl: group.block.ttl,
        ede_code: group.block.ede_code,
    });
    if e.filter.is_some() {
        e.notes
            .push("a schedule decides before lists: the list matches below don't apply".into());
    }
    true
}

/// REQ: FLT-014 (T9.20), FLT-013 — a list's `$dnsrewrite` answer for this client wins over
/// blocking (the pipeline's `list_rewrite`: one function, `FilterState::list_rewrite`). True
/// if the query is answered by it.
fn list_rewrite_step(
    e: &mut Explanation,
    st: &State<'_>,
    q: &Query<'_>,
    ident: wayline_policy::Identity,
    req: &Request<'_>,
) -> bool {
    use wayline_filter::rewrite::ListRewrite;
    let Some(f) = st.filter else { return false };
    let Some((rewrite, list)) = f.list_rewrite(
        q,
        |_| ident,
        req.client,
        req.client_id,
        st.pause,
        st.workloads,
    ) else {
        return false;
    };
    let list = f
        .matcher
        .snapshot()
        .and_then(|s| s.list_name(list))
        .unwrap_or("?");
    let by = format!("by a $dnsrewrite rule in list {list}, before blocking");
    match rewrite {
        ListRewrite::Rcode(rc) => {
            e.outcome = Outcome::Local;
            e.summary = format!("answered {} {by}", rcode_text(rc));
        }
        ListRewrite::Cname(target) => {
            e.outcome = Outcome::Resolved;
            e.summary =
                format!("rewritten to CNAME {target} {by}; the target is resolved like any name");
        }
        ListRewrite::Addrs(ips) => {
            let ips: Vec<String> = ips.iter().map(ToString::to_string).collect();
            e.outcome = Outcome::Local;
            e.summary = format!("answered {} {by}", ips.join(", "));
        }
    }
    e.notes.push(
        "a list rewrite decides before blocking: the other list matches above don't apply".into(),
    );
    true
}

/// REQ: FLT-014 (T7.20), FLT-011 (T7.11), FLT-013 — the group's rewrite for the name, else
/// its safe-search target: the pipeline's own functions (`Group::rewrite_for`,
/// `Pipeline::safe_search_target`). True if the query is answered by one of them.
fn rewrite_step(e: &mut Explanation, q: &Query<'_>, group: &wayline_policy::Group) -> bool {
    match group.rewrite_for(&q.qname) {
        Some(RewriteTarget::Addr(ip)) => {
            e.outcome = Outcome::Local;
            e.summary = format!(
                "rewritten to {ip} for group {} ([[rewrite]]): answered locally (no data for other record types)",
                group.name
            );
            return true;
        }
        Some(RewriteTarget::Name(target)) => {
            e.outcome = Outcome::Resolved;
            e.summary = format!(
                "rewritten to CNAME {} for group {} ([[rewrite]]); the target is resolved like any name",
                target.display(),
                group.name
            );
            return true;
        }
        None => {}
    }
    if let Some(target) = Pipeline::safe_search_target(q, group) {
        e.outcome = Outcome::Resolved;
        e.summary = format!(
            "safe search for group {}: answered as CNAME {}, which is resolved like any name (HTTPS and SVCB get no data)",
            group.name,
            target.display()
        );
        return true;
    }
    false
}

fn rcode_text(rc: u16) -> String {
    match rc {
        rcode::NOERROR => "NOERROR with no records".to_owned(),
        rcode::NXDOMAIN => "NXDOMAIN".to_owned(),
        rcode::SERVFAIL => "SERVFAIL".to_owned(),
        rcode::REFUSED => "REFUSED".to_owned(),
        other => format!("rcode {other}"),
    }
}

/// `spec/03` §3 steps 2–5 (access, ANY, special names, local records and zones): the outcome
/// if one of them answers, else the special-name class to continue with. Rate limiting
/// depends on the moment, not the name, so it isn't explained. `forwarded`: a forwarder that may
/// ask sends the query (FLT-006), so `client` needn't be allowed.
pub(crate) fn answered_early(
    policy: &crate::pipeline::Policy,
    q: &wayline_proto::Query<'_>,
    client: IpAddr,
    forwarded: bool,
    groups: &[Box<str>],
) -> Result<Option<Special>, (Outcome, String)> {
    if !forwarded && !wayline_policy::is_allowed(&policy.allowed, client) {
        return Err((
            Outcome::Refused,
            format!("{client} is outside allowed_networks: REFUSED"),
        ));
    }
    if q.is_any() {
        return Err((
            Outcome::Special,
            "ANY queries get the minimal RFC 8482 answer".into(),
        ));
    }
    // REQ: DNS-019 (ADR-126)
    if q.is_zone_transfer() {
        return Err((
            Outcome::Special,
            "zone transfers (AXFR, IXFR) aren't served: REFUSED without forwarding".into(),
        ));
    }
    let special = wayline_policy::classify(q, &policy.special);
    let text = match special {
        Some(Special::Refused) => "special-use query: REFUSED without forwarding",
        Some(Special::Nxdomain) => "special-use name: NXDOMAIN without forwarding",
        Some(Special::Localhost) => "localhost: answered with loopback addresses",
        _ => {
            // Local records are authoritative.
            let mut out = [0u8; 4096];
            if policy.local.answer(q, &mut out, None).is_some() {
                return Err((Outcome::Local, "answered from local records".into()));
            }
            // REQ: DNS-018 — an authoritative zone this client's groups see answers before
            // any filtering (the pipeline's `zone_answer`).
            if let Some(z) = policy.zones.iter().find(|z| {
                q.qname.is_subdomain_of(&z.apex)
                    && (z.groups.is_empty() || z.groups.iter().any(|g| groups.contains(g)))
            }) {
                return Err((
                    Outcome::Local,
                    format!(
                        "answered from the authoritative zone {} (local data, never filtered)",
                        z.apex.display()
                    ),
                ));
            }
            return Ok(special);
        }
    };
    Err((Outcome::Special, text.into()))
}

/// Sets the outcome from the winning rule and any pause. True if the query is blocked.
fn decide(
    e: &mut Explanation,
    winner: Option<(Tier, String)>,
    group: &wayline_policy::Group,
    pause: &Pause,
) -> bool {
    let now = unix_now();
    if pause.is_paused(&group.name, || now) {
        e.paused_until = pause
            .active(now)
            .into_iter()
            .filter(|(g, _)| g.as_deref().is_none_or(|g| *g == *group.name))
            .map(|(_, until)| until)
            .max();
    }
    match (winner, e.paused_until) {
        (Some((Tier::ImportantBlock | Tier::Block, list)), None) => {
            e.outcome = Outcome::Blocked;
            e.summary = format!(
                "blocked by list {list} for group {}: answered {}",
                group.name,
                block_answer_text(group.block.mode)
            );
            e.block = Some(BlockInfo {
                list,
                mode: group.block.mode,
                ttl: group.block.ttl,
                ede_code: group.block.ede_code,
            });
            return true;
        }
        (Some((_, list)), None) => {
            e.outcome = Outcome::Allowed;
            e.summary = format!("allowed by list {list}; resolved normally");
        }
        (Some(_), Some(_)) => {
            e.summary = format!(
                "a rule matches, but blocking is paused for group {}; resolved normally",
                group.name
            );
        }
        (None, _) => {
            e.summary = "no rule applies; resolved normally".into();
        }
    }
    false
}
fn block_answer_text(mode: BlockMode) -> &'static str {
    match mode {
        BlockMode::NullIp => "0.0.0.0 / ::",
        BlockMode::Nxdomain => "NXDOMAIN",
        BlockMode::Nodata => "NODATA",
        BlockMode::Refused => "REFUSED",
        BlockMode::CustomIp => "the group's block_ips",
    }
}

/// `wayline explain`: explains a query offline, from the config and the data directory
/// (newest snapshot, stored list sources, and the kernel neighbor table).
pub(crate) fn run_cli(
    cfg: &wayline_config::Config,
    req: &Request<'_>,
    qtype_text: &str,
    json: bool,
    out: &mut dyn std::io::Write,
) -> Result<(), String> {
    let (router, policy) = crate::server::build_dynamic(cfg, None).map_err(|e| e.join("; "))?;
    let uses_macs = policy.clients.uses_macs();
    let pipeline = crate::pipeline::Pipeline::new(
        crate::pipeline::Settings::default(),
        std::sync::Arc::new(wayline_cache::Cache::new(
            wayline_cache::CachePolicy::default(),
        )),
        router,
        policy,
    );
    let matcher = crate::lists::newest_matcher(cfg)?;
    let snapshot_loaded = matcher.is_some();
    if let Some(m) = matcher {
        pipeline.set_filter(Some(std::sync::Arc::new(m)));
    }
    if uses_macs
        && req.mac.is_none()
        && let Ok(n) = wayline_net::neighbors()
    {
        pipeline
            .neighbors
            .replace(n.into_iter().map(|x| (x.ip, x.mac)));
    }
    let mut e = pipeline.explain(req, crate::lists::source_reader(cfg))?;
    if !snapshot_loaded && !cfg.list.is_empty() {
        e.notes.push(
            "no snapshot in the data directory: run `wayline lists fetch` and `wayline lists compile`, or start the server"
                .into(),
        );
    }
    let io = |err: std::io::Error| err.to_string();
    if json {
        let text = serde_json::to_string_pretty(&e).map_err(|err| err.to_string())?;
        return writeln!(out, "{text}").map_err(io);
    }
    // REQ: OBS-018 — the lists in shadow mode, marked in the rules.
    let shadow: Vec<&str> = cfg
        .list
        .iter()
        .filter(|l| l.mode == wayline_config::ListMode::Shadow)
        .map(|l| l.name.as_str())
        .collect();
    render(&e, qtype_text, &shadow, out).map_err(io)
}

fn tier_text(t: Tier) -> &'static str {
    match t {
        Tier::ImportantAllow => "allow!",
        Tier::ImportantBlock => "block!",
        Tier::Allow => "allow",
        Tier::Block => "block",
    }
}

/// Human-readable form of an explanation.
fn render(
    e: &Explanation,
    qtype: &str,
    shadow: &[&str],
    out: &mut dyn std::io::Write,
) -> std::io::Result<()> {
    writeln!(
        out,
        "{} {} from {}",
        e.name,
        qtype.to_ascii_uppercase(),
        e.client.ip
    )?;
    let who = match (&e.client.device, &e.client.mac) {
        (Some(d), Some(m)) => format!("{d} ({m}, identified by {})", e.client.identified_by),
        (Some(d), None) => format!("{d} (identified by {})", e.client.identified_by),
        (None, _) => "unknown device".to_owned(),
    };
    writeln!(
        out,
        "client   {who}; groups: {}",
        e.client.groups.join(", ")
    )?;
    let outcome = match e.outcome {
        Outcome::Refused => "REFUSED",
        Outcome::Special => "SPECIAL",
        Outcome::Local => "LOCAL",
        Outcome::Blocked => "BLOCKED",
        Outcome::Allowed => "ALLOWED",
        Outcome::Resolved => "RESOLVED",
    };
    writeln!(out, "outcome  {outcome}: {}", e.summary)?;
    if let Some(until) = e.paused_until {
        writeln!(
            out,
            "paused   blocking paused for {} more seconds",
            until.saturating_sub(unix_now())
        )?;
    }
    if let Some(f) = &e.filter {
        match (f.snapshot, f.rules.is_empty()) {
            (Some(v), true) => writeln!(out, "rules    none match (snapshot {v})")?,
            (v, false) => {
                let v = v.map_or_else(String::new, |v| format!("snapshot {v}, "));
                writeln!(
                    out,
                    "rules    {v}in precedence order (* decides, - list not used by this client, ~ shadow list: counted, never blocks)"
                )?;
                for r in &f.rules {
                    let mark = if r.winner {
                        "*"
                    } else if shadow.contains(&r.list.as_str()) {
                        // REQ: OBS-018 — what the list would do, not what it does.
                        "~"
                    } else if r.enabled {
                        " "
                    } else {
                        "-"
                    };
                    let what = match (&r.name, r.scope) {
                        (Some(n), Some(s)) => format!("{n} ({})", scope_text(s)),
                        (None, Some(s)) => format!("modifier rule ({})", scope_text(s)),
                        _ => "regex".to_owned(),
                    };
                    writeln!(
                        out,
                        "  {mark} {:<6} {:<20} {what}",
                        tier_text(r.tier),
                        r.list
                    )?;
                    for l in &r.lines {
                        writeln!(out, "             {}:{}  {}", r.list, l.line, l.text)?;
                    }
                }
            }
            (None, true) => {}
        }
    }
    if let Some(r) = &e.route {
        // REQ: FLT-013, API-011 (ADR-199) — what chose the upstream group.
        let how = match r.source {
            "group_upstreams" => "the client group's own upstreams",
            "route" => "by [[route]]",
            _ => "default",
        };
        writeln!(out, "route    upstream group {} ({how})", r.group)?;
    }
    for n in &e.notes {
        writeln!(out, "note     {n}")?;
    }
    Ok(())
}

fn scope_text(s: wayline_filter::parse::Scope) -> &'static str {
    match s {
        wayline_filter::parse::Scope::Subtree => "and subdomains",
        wayline_filter::parse::Scope::Exact => "exact",
        wayline_filter::parse::Scope::Subdomains => "subdomains only",
    }
}

#[cfg(test)]
mod tests;
