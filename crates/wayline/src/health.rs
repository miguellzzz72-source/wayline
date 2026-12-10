//! REQ: OBS-015 (ADR-104) — one word for how Wayline is doing (`healthy`, `degraded`,
//! `severe`) and the reasons, for the web UI's health icon, scripts, and agents.
//!
//! - **severe:** DNS fails for some devices: every upstream of a group down, no node serving, or
//!   SERVFAIL for [`SERVFAIL_SEVERE`]% of the last 5 minutes' queries.
//! - **degraded:** DNS answers, but something needs a look: one upstream down, a node
//!   unreachable, not serving, or behind on configuration, a list failing to download, devices
//!   rate-limited, SERVFAIL for [`SERVFAIL_DEGRADED`]%, a data disk over [`DISK_FULL`]% full.
//!
//! Each condition is judged over a window it already has (the circuit breaker, the last 5
//! minutes, the cluster heartbeat), so a single blip doesn't flip the level. Device anomalies
//! don't count (they have their own badge). Pure functions over what the API already reads;
//! nothing here touches the query path.

use std::collections::{BTreeMap, HashSet};

use wayline_api::health_overview::CodedParam;
use wayline_api::model::{ClusterView, Health, HealthReason, ListInfo, TimeBucket, UpstreamInfo};

pub(crate) const DEGRADED: &str = "degraded";
pub(crate) const SEVERE: &str = "severe";
/// SERVFAIL shares (percent) over the last 5 minutes that degrade or are severe...
pub(crate) const SERVFAIL_DEGRADED: f64 = 5.0;
pub(crate) const SERVFAIL_SEVERE: f64 = 25.0;
/// ...once there were at least this many queries.
pub(crate) const MIN_QUERIES: u64 = 50;
/// A data disk fuller than this (percent) degrades.
pub(crate) const DISK_FULL: f64 = 90.0;
/// A replica behind the primary's configuration for this long degrades.
const SYNC_LAG_SECONDS: u64 = 60;

/// REQ: FLT-004 (ADR-180) — "list X fails to update", for the health reasons and the
/// `list_failing` alert: with the list's error, except for a list read from a local file, whose
/// error can quote a line of it or say whether it is there (an administrator sees it on
/// `GET /api/v1/lists`, and the node's log has it).
pub(crate) fn list_failing_summary(list: &ListInfo) -> String {
    let why = if list.local {
        "its local file couldn't be used (an administrator sees why on the Lists page, and the node's log says)"
    } else {
        list.error.as_deref().unwrap_or("unknown error")
    };
    format!("list {} fails to update: {why}", list.name)
}

pub(crate) fn reason(level: &str, code: &str, summary: String, link: &str) -> HealthReason {
    HealthReason {
        level: level.to_owned(),
        code: code.to_owned(),
        summary,
        params: std::collections::BTreeMap::new(),
        node: None,
        link: Some(link.to_owned()),
    }
}

/// REQ: OBS-040 (ADR-225) — a reason with the numbers and names its summary is made of, so a
/// page can say it in the reader's language (at most 4: what a part keeps).
pub(crate) fn with<const N: usize>(
    mut r: HealthReason,
    params: [(&str, CodedParam); N],
) -> HealthReason {
    for (k, v) in params {
        r.params.insert(k.to_owned(), v);
    }
    r
}

/// A share in percent, as the summaries print it (one decimal).
fn tenths(pct: f64) -> CodedParam {
    CodedParam::from((pct * 10.0).round() / 10.0)
}

/// What one node knows about itself.
pub(crate) struct Local<'a> {
    /// Its DNS listeners are bound and it isn't shutting down.
    pub(crate) serving: bool,
    pub(crate) upstreams: &'a [UpstreamInfo],
    /// Minute buckets of the last 5 minutes.
    pub(crate) recent: &'a [TimeBucket],
    /// Its lists, when it downloads them (a replica takes the primary's snapshot instead).
    pub(crate) lists: Option<&'a [ListInfo]>,
    pub(crate) disk_used_percent: Option<f64>,
    /// REQ: OBS-020 — its synthetic probes, and when a certificate expiring counts.
    pub(crate) probes: &'a [wayline_api::model::ProbeResult],
    pub(crate) cert_warn_days: u32,
    /// REQ: FLT-017 — this node watches Kubernetes and its table is this many seconds old
    /// (`None`: it doesn't watch, or the table is fresh).
    pub(crate) kubernetes_stale_s: Option<u64>,
    /// REQ: FLT-017 (ADR-249) — a resolver pod that stopped waiting for the cluster's workload
    /// table has gone this many seconds without one (`None`: it has one, or never waited).
    pub(crate) kubernetes_missing_s: Option<u64>,
    /// REQ: OBS-040 (ADR-225) — its history store fails (`None`: it works).
    pub(crate) history: Option<crate::rollup_errors::Unavailable>,
}

/// REQ: OBS-020 (ADR-107) — listeners (or extra targets) that failed their probe twice in a
/// row are degraded; when every probed listener does, the node isn't serving DNS (`not_serving`,
/// severe unless other nodes serve). A certificate within `cert_warn_days` is degraded; an
/// expired one is severe: DoT/DoH/DoQ clients can't connect.
fn probe_reasons(l: &Local<'_>, out: &mut Vec<HealthReason>) {
    let failing = |p: &&wayline_api::model::ProbeResult| {
        p.skipped.is_none() && p.consecutive_failures >= crate::probes::FAILING_AFTER
    };
    // The web UI's check (ADR-149) isn't a DNS listener: it never makes "not answering DNS".
    let listeners: Vec<_> = l
        .probes
        .iter()
        .filter(|p| p.listener && p.skipped.is_none() && p.proto != crate::probes::API_PROTO)
        .collect();
    if l.serving && !listeners.is_empty() && listeners.iter().all(failing) {
        out.push(with(
            reason(
                SEVERE,
                "not_serving",
                "isn't answering DNS: none of its listeners answers its own probe".into(),
                "#/settings?tab=system",
            ),
            [
                ("cause", "probes_fail".into()),
                ("listeners", CodedParam::from(listeners.len() as u64)),
            ],
        ));
    } else {
        for p in l.probes.iter().filter(failing) {
            let (what, kind) = if p.proto == crate::probes::API_PROTO {
                ("the web UI at", "web_ui")
            } else if p.listener {
                ("listener", "listener")
            } else {
                ("probe target", "target")
            };
            out.push(with(
                reason(
                    DEGRADED,
                    "probe_failing",
                    format!(
                        "{what} {} doesn't answer its probe ({} in a row: {})",
                        p.target,
                        p.consecutive_failures,
                        p.error.as_deref().unwrap_or("no answer")
                    ),
                    "#/settings?tab=system",
                ),
                [
                    ("kind", kind.into()),
                    ("target", p.target.as_str().into()),
                    ("failures", p.consecutive_failures.into()),
                ],
            ));
        }
    }
    for p in l.probes {
        let (who, kind) = if p.proto == crate::probes::API_PROTO {
            ("browsers and tools can't open the web UI", "web_ui")
        } else {
            ("encrypted DNS clients can't connect", "listener")
        };
        let about = |r: HealthReason, days: i64| {
            with(
                r,
                [
                    ("kind", kind.into()),
                    ("target", p.target.as_str().into()),
                    ("days", days.into()),
                ],
            )
        };
        match p.cert_days_left {
            Some(d) if d < 0 => out.push(about(
                reason(
                    SEVERE,
                    "cert_expired",
                    format!(
                        "the certificate of {} expired {} day(s) ago: {who}",
                        p.target, -d
                    ),
                    "#/settings?tab=system",
                ),
                -d,
            )),
            Some(d) if d < i64::from(l.cert_warn_days) => out.push(about(
                reason(
                    DEGRADED,
                    "cert_expiring",
                    format!("the certificate of {} expires in {d} day(s)", p.target),
                    "#/settings?tab=system",
                ),
                d,
            )),
            _ => {}
        }
    }
}

/// One node's own conditions.
#[allow(clippy::too_many_lines)] // one condition after the other, each with its parameters
pub(crate) fn local_reasons(l: &Local<'_>) -> Vec<HealthReason> {
    let mut out = Vec::new();
    if !l.serving {
        out.push(with(
            reason(
                SEVERE,
                "not_serving",
                "isn't answering DNS: its listeners aren't bound, or it's shutting down".into(),
                "#/cluster",
            ),
            [("cause", "not_bound".into())],
        ));
    }
    upstream_reasons(l.upstreams, &mut out);
    probe_reasons(l, &mut out);
    let sum =
        |f: &dyn Fn(&TimeBucket) -> u32| -> u64 { l.recent.iter().map(|b| u64::from(f(b))).sum() };
    let total = sum(&|b| b.total);
    let limited = sum(&|b| b.by_status.get("rate_limited").copied().unwrap_or(0));
    if limited > 0 {
        out.push(with(
            reason(
                DEGRADED,
                "rate_limited",
                format!(
                    "{limited} quer{} rate-limited in the last 5 minutes: a device asked faster than the per-client limit allows",
                    if limited == 1 { "y was" } else { "ies were" }
                ),
                "#/queries?status=rate_limited&from=-5m",
            ),
            [("total", limited.into())],
        ));
    }
    let servfail = sum(&|b| b.by_rcode.get("SERVFAIL").copied().unwrap_or(0));
    if total >= MIN_QUERIES {
        #[allow(clippy::cast_precision_loss)] // query counts
        let pct = servfail as f64 * 100.0 / total as f64;
        let level = if pct >= SERVFAIL_SEVERE {
            Some(SEVERE)
        } else if pct >= SERVFAIL_DEGRADED {
            Some(DEGRADED)
        } else {
            None
        };
        if let Some(level) = level {
            out.push(with(
                reason(
                    level,
                    "servfail_rate",
                    format!("SERVFAIL for {pct:.1}% of {total} queries in the last 5 minutes"),
                    "#/queries?rcode=SERVFAIL&from=-5m",
                ),
                [("pct", tenths(pct)), ("total", total.into())],
            ));
        }
    }
    for list in l.lists.unwrap_or_default() {
        // The list's name only: its error stays in the summary (agents read it without the
        // text of a line it quotes, ADR-206).
        if list.enabled && list.error.is_some() {
            out.push(with(
                reason(
                    DEGRADED,
                    "list_failing",
                    list_failing_summary(list),
                    "#/lists",
                ),
                [("list", list.name.as_str().into())],
            ));
        }
        // REQ: OBS-023 (T12.3) — downloads fine, but its content stopped changing.
        if list.enabled
            && list.error.is_none()
            && let Some(days) = list.stale_days
        {
            out.push(with(
                reason(
                    DEGRADED,
                    "list_stale",
                    format!(
                        "list {} hasn't changed in {days} days: its source may be abandoned",
                        list.name
                    ),
                    "#/lists",
                ),
                [("list", list.name.as_str().into()), ("days", days.into())],
            ));
        }
    }
    // REQ: FLT-017 (ADR-150) — the API server unreachable for 15 minutes: pods keep their
    // last names, new pods are plain addresses until it's back. DNS is unaffected.
    if let Some(s) = l.kubernetes_stale_s {
        out.push(with(
            reason(
                DEGRADED,
                "kubernetes_stale",
                format!(
                    "the Kubernetes workload table is {} minutes old: pods may be named by address until the API server is reachable",
                    s / 60
                ),
                "#/clients?tab=workloads",
            ),
            [("seconds", s.into())],
        ));
    }
    // REQ: FLT-017 (ADR-249) — a resolver pod that turned ready without the workload table:
    // pod addresses are no workloads until it comes. DNS is unaffected.
    if let Some(s) = l.kubernetes_missing_s {
        out.push(with(
            reason(
                DEGRADED,
                "kubernetes_table_missing",
                format!(
                    "no Kubernetes workload table from the cluster for {s} seconds: pods are named by address, in their network's group, until it arrives"
                ),
                "#/clients?tab=workloads",
            ),
            [("seconds", s.into())],
        ));
    }
    if let Some(d) = l.disk_used_percent.filter(|d| *d > DISK_FULL) {
        out.push(with(
            reason(
                DEGRADED,
                "disk_full",
                format!("its data disk is {d:.0}% full"),
                "#/settings?tab=system",
            ),
            [("pct", tenths(d))],
        ));
    }
    // REQ: OBS-040 (ADR-225) — its history store fails: degraded, never severe.
    if let Some(u) = &l.history {
        out.push(crate::rollup_errors::reason(u));
    }
    out
}

/// One group's two tiers, as the health reasons see them (REQ: UPS-013, ADR-264).
#[derive(Default)]
struct Tiers<'a> {
    members: usize,
    members_down: Vec<&'a str>,
    backups_down: Vec<&'a str>,
    /// The backups whose breaker is closed.
    backups_up: Vec<&'a str>,
}

/// Upstreams that aren't answering (an open or half-open circuit breaker): severe when that
/// leaves a group with none, degraded otherwise.
///
/// REQ: UPS-013, OBS-015 (ADR-264) — a group whose regular members are all benched while one of
/// its backups answers is degraded (`group_on_backup`): it serves, from its backup. It is severe
/// (`upstream_group_down`) only when its backups are benched too.
fn upstream_reasons(upstreams: &[UpstreamInfo], out: &mut Vec<HealthReason>) {
    let down = |u: &UpstreamInfo| u.breaker != "closed";
    let mut groups: BTreeMap<&str, Tiers<'_>> = BTreeMap::new();
    for u in upstreams {
        for g in &u.groups {
            let e = groups.entry(g.as_str()).or_default();
            e.members += 1;
            if down(u) {
                e.members_down.push(u.name.as_str());
            }
        }
        for g in &u.backup_groups {
            let e = groups.entry(g.as_str()).or_default();
            if down(u) {
                e.backups_down.push(u.name.as_str());
            } else {
                e.backups_up.push(u.name.as_str());
            }
        }
    }
    let mut covered: HashSet<&str> = HashSet::new();
    for (g, t) in &groups {
        if t.members == 0 || t.members_down.len() != t.members {
            continue;
        }
        if !t.backups_up.is_empty() {
            out.push(with(
                reason(
                    DEGRADED,
                    "group_on_backup",
                    format!(
                        "group {g} is running on its backup {}: every regular member is benched ({})",
                        t.backups_up.join(", "),
                        t.members_down.join(", ")
                    ),
                    "#/upstreams",
                ),
                [
                    ("group", (*g).into()),
                    ("backups", t.backups_up.join(", ").into()),
                    ("upstreams", t.members_down.join(", ").into()),
                ],
            ));
            covered.extend(t.members_down.iter().copied());
            continue;
        }
        let names: Vec<&str> = t
            .members_down
            .iter()
            .chain(&t.backups_down)
            .copied()
            .collect();
        out.push(with(
            reason(
                SEVERE,
                "upstream_group_down",
                format!(
                    "no upstream in group {g} is answering ({}): its devices' lookups fail",
                    names.join(", ")
                ),
                "#/upstreams",
            ),
            [
                ("group", (*g).into()),
                ("upstreams", names.join(", ").into()),
            ],
        ));
        covered.extend(names);
    }
    for u in upstreams
        .iter()
        .filter(|u| down(u) && !covered.contains(u.name.as_str()))
    {
        out.push(with(
            reason(
                DEGRADED,
                "upstream_down",
                format!(
                    "upstream {} isn't answering (its circuit breaker is {}); the rest of its group answers",
                    u.name,
                    u.breaker.replace('_', "-")
                ),
                "#/upstreams",
            ),
            [
                ("upstream", u.name.as_str().into()),
                ("state", u.breaker.as_str().into()),
            ],
        ));
    }
}

/// REQ: CLU-013 — canaries set and none online this long degrades (changes skip the bake).
const ROLLOUT_STUCK_SECONDS: u64 = 600;

/// REQ: CLU-013 — the cluster pinned to an older version, or a change stuck waiting for a
/// canary.
fn rollout_reasons(view: &ClusterView) -> Vec<HealthReason> {
    let Some(r) = &view.rollout else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(p) = &r.pinned {
        out.push(with(
            reason(
                DEGRADED,
                "cluster_pinned",
                format!(
                    "the cluster is pinned to version {} since {} by {}: {}; configuration changes wait until it's unpinned",
                    p.to, p.since, p.by, p.reason
                ),
                "#/cluster?tab=rollouts",
            ),
            [
                ("version", p.to.as_str().into()),
                ("since", p.since.as_str().into()),
                ("by", p.by.as_str().into()),
                ("reason", p.reason.as_str().into()),
            ],
        ));
    }
    if let Some(s) = r
        .canaries_offline_seconds
        .filter(|s| *s >= ROLLOUT_STUCK_SECONDS)
    {
        out.push(with(
            reason(
                DEGRADED,
                "rollout_stuck",
                format!(
                    "no canary node has been online for {} minutes, so configuration changes reach every node without a staged rollout",
                    s / 60
                ),
                "#/cluster?tab=rollouts",
            ),
            [("seconds", s.into())],
        ));
    }
    out
}

/// The cluster's own conditions, as this node sees them: peers unreachable or behind.
pub(crate) fn cluster_reasons(view: &ClusterView) -> Vec<HealthReason> {
    let mut out = rollout_reasons(view);
    if !view.enabled {
        return out;
    }
    for n in view.nodes.iter().filter(|n| !n.this_node && !n.witness) {
        let name = node_name(n);
        if !n.ephemeral && !n.connected {
            let mut r = with(
                reason(
                    DEGRADED,
                    "node_down",
                    format!(
                        "cluster node {name} is unreachable (last seen {} s ago)",
                        n.last_seen_seconds_ago
                    ),
                    "#/cluster",
                ),
                [("seconds", n.last_seen_seconds_ago.into())],
            );
            r.node = Some(name);
            out.push(r);
        } else if n.connected
            && n.config_lag > 0
            && n.behind_seconds.is_some_and(|s| s >= SYNC_LAG_SECONDS)
        {
            let mut r = with(
                reason(
                    DEGRADED,
                    "sync_lag",
                    format!(
                        "{name} is {} configuration version(s) behind the primary (for {} s)",
                        n.config_lag,
                        n.behind_seconds.unwrap_or(0)
                    ),
                    "#/cluster",
                ),
                [
                    ("versions", n.config_lag.into()),
                    ("seconds", n.behind_seconds.unwrap_or(0).into()),
                ],
            );
            r.node = Some(name);
            out.push(r);
        }
    }
    out
}

/// REQ: OBS-016 (ADR-105) — `[slo]` as the API's settings.
pub(crate) fn slo_settings(cfg: &wayline_config::Config) -> wayline_api::slo::Settings {
    let s = &cfg.slo;
    wayline_api::slo::Settings {
        enabled: s.enabled,
        availability_target: s.availability_target,
        latency_target: s.latency_target,
        latency_ms: s.latency_ms,
        window_days: s.window_days,
    }
}

/// REQ: OBS-016 (ADR-105) — degraded while an objective spends its error budget fast (the
/// `fast` or `slow` burn-rate pair), from `b`'s minute buckets of the last 6 hours.
pub(crate) fn slo_reasons(b: &dyn wayline_api::Backend, now: u64) -> Vec<HealthReason> {
    let s = b.slo_settings();
    if !s.enabled {
        return Vec::new();
    }
    let minutes = b.timeseries(
        wayline_api::model::Step::Minute,
        now.saturating_sub(wayline_api::slo::MINUTE_SPAN_S),
        now + 1,
    );
    slo_reasons_from(&s, now, &minutes)
}

/// REQ: OBS-016 (ADR-105) — [`slo_reasons`] from minute buckets already read (the overview's
/// parts, summed). REQ: OBS-040 (ADR-225) — each says which objective and which alert pair.
pub(crate) fn slo_reasons_from(
    s: &wayline_api::slo::Settings,
    now: u64,
    minutes: &[TimeBucket],
) -> Vec<HealthReason> {
    if !s.enabled {
        return Vec::new();
    }
    wayline_api::slo::burning(s, now, minutes)
        .into_iter()
        .map(|(objective, alert, summary)| {
            let mut r = reason(DEGRADED, "slo_burn", summary, "#/");
            r.params.insert("objective".into(), objective.into());
            r.params.insert("alert".into(), alert.into());
            r
        })
        .collect()
}

/// REQ: OBS-015 (ADR-104, ADR-118), OBS-016 — the cluster's level from every node's own reasons
/// (each labelled with its node, `reporting` nodes in all), as this node sees the cluster: a node
/// not serving is degraded while others serve, the cluster's own reasons (peers unreachable or
/// behind) are added, nodes in maintenance are left out and listed, then the objectives' own
/// (`slo`, judged over every node's answers). `GET /system/health` and the overview both use it.
pub(crate) fn cluster_health(
    mut reasons: Vec<HealthReason>,
    reporting: usize,
    mut missing: Vec<String>,
    view: &ClusterView,
    slo: Vec<HealthReason>,
    checked_at: String,
) -> Health {
    soften_not_serving(&mut reasons, reporting);
    reasons.extend(cluster_reasons(view));
    let maintenance = exclude_maintenance(&mut reasons, &mut missing, view);
    reasons.extend(slo);
    let mut h = summarize(reasons, missing, checked_at);
    h.maintenance = maintenance;
    h
}

/// How the cluster page and every other reason name a node: its pod, else its site, else its ID.
fn node_name(n: &wayline_api::model::ClusterNode) -> String {
    if let Some(pod) = n.pod.as_ref().filter(|p| !p.is_empty()) {
        pod.clone()
    } else if n.site.is_empty() {
        n.node_id.clone()
    } else {
        n.site.clone()
    }
}

/// In a cluster, a node that isn't serving leaves DNS to the others: degraded, unless none of
/// the `reporting` nodes serves.
pub(crate) fn soften_not_serving(reasons: &mut [HealthReason], reporting: usize) {
    let down = reasons.iter().filter(|r| r.code == "not_serving").count();
    if down < reporting {
        for r in reasons.iter_mut().filter(|r| r.code == "not_serving") {
            DEGRADED.clone_into(&mut r.level);
        }
    }
}

/// The level and the reasons, most serious first.
pub(crate) fn summarize(
    mut reasons: Vec<HealthReason>,
    missing_nodes: Vec<String>,
    checked_at: String,
) -> Health {
    let rank = |r: &HealthReason| u8::from(r.level == SEVERE);
    reasons.sort_by(|a, b| {
        rank(b)
            .cmp(&rank(a))
            .then_with(|| a.node.cmp(&b.node))
            .then_with(|| a.code.cmp(&b.code))
    });
    let level = if reasons.iter().any(|r| r.level == SEVERE) {
        SEVERE
    } else if reasons.is_empty() {
        "healthy"
    } else {
        DEGRADED
    };
    Health {
        level: level.to_owned(),
        reasons,
        checked_at,
        missing_nodes,
        maintenance: Vec::new(),
    }
}

/// REQ: OPS-010 (ADR-118) — leaves out the conditions of nodes in maintenance (by the label
/// reasons carry: pod, site, or ID) and lists those nodes instead. `missing` drops them too:
/// a node stopped during its window is expected to be silent.
pub(crate) fn exclude_maintenance(
    reasons: &mut Vec<HealthReason>,
    missing: &mut Vec<String>,
    view: &ClusterView,
) -> Vec<wayline_api::model::NodeMaintenance> {
    let mut out = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    for n in &view.nodes {
        if let Some(m) = &n.maintenance {
            let name = node_name(n);
            names.insert(name.clone());
            // Probe and federated labels may use the site or the ID where a pod has none.
            names.insert(n.node_id.clone());
            if !n.site.is_empty() && n.pod.is_none() {
                names.insert(n.site.clone());
            }
            let mut m = m.clone();
            m.node = Some(name);
            out.push(m);
        }
    }
    if names.is_empty() {
        return out;
    }
    reasons.retain(|r| r.node.as_ref().is_none_or(|n| !names.contains(n)));
    missing.retain(|n| !names.contains(n));
    out.sort_by(|a, b| a.node.cmp(&b.node));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayline_api::model::FailureKinds;

    fn up(name: &str, groups: &[&str], breaker: &str) -> UpstreamInfo {
        UpstreamInfo {
            id: 1,
            name: name.into(),
            endpoint: format!("udp://{name}"),
            groups: groups.iter().map(|g| (*g).to_owned()).collect(),
            backup_groups: Vec::new(),
            breaker: breaker.into(),
            requests: 0,
            failures: 0,
            failures_by_kind: FailureKinds::default(),
            latency_ewma_ms: 0.0,
        }
    }

    /// An upstream that is a backup of `groups` and a member of none.
    fn backup_of(name: &str, groups: &[&str], breaker: &str) -> UpstreamInfo {
        UpstreamInfo {
            groups: Vec::new(),
            backup_groups: groups.iter().map(|g| (*g).to_owned()).collect(),
            ..up(name, &[], breaker)
        }
    }

    fn local<'a>(ups: &'a [UpstreamInfo], recent: &'a [TimeBucket]) -> Local<'a> {
        Local {
            serving: true,
            upstreams: ups,
            recent,
            lists: None,
            disk_used_percent: Some(40.0),
            probes: &[],
            cert_warn_days: 14,
            kubernetes_stale_s: None,
            kubernetes_missing_s: None,
            history: None,
        }
    }

    // REQ: OBS-040, OBS-015 (ADR-225) — a node whose history store fails says so in its own
    // reasons: degraded, never severe, the rest of its reasons unchanged.
    #[test]
    fn obs_040_a_failing_history_store_is_a_node_reason() {
        use crate::rollup_errors::{Op, Unavailable};
        let ups = [up("quad9", &["default"], "closed")];
        let mut l = local(&ups, &[]);
        assert_eq!(local_reasons(&l), vec![]);
        l.history = Some(Unavailable {
            op: Op::Write,
            failures: 3,
        });
        let h = summarize(local_reasons(&l), vec![], String::new());
        assert_eq!(codes(&h), vec![("degraded", "history_unavailable")]);
        assert_eq!(h.level, "degraded");
    }

    /// One reason of every kind a node or the cluster raises, but `not_serving`, `slo_burn` and
    /// `history_unavailable` (the tests that need them make them).
    #[allow(clippy::too_many_lines)] // one fixture for every code
    fn every_reason() -> Vec<HealthReason> {
        use wayline_api::model::{ClusterNode, ClusterPin, ClusterRollout};
        let list = |name: &str, error: Option<&str>, stale_days: Option<u64>| ListInfo {
            name: name.into(),
            kind: "block".into(),
            enabled: true,
            mode: "enforce".into(),
            source: "https://lists.example/x.txt".into(),
            local: false,
            state: "ok".into(),
            error: error.map(Into::into),
            bytes: 0,
            lines: 0,
            entries: 0,
            unique: 0,
            regex_skipped: 0,
            hits: 0,
            overlap: Vec::new(),
            last_checked_unix_seconds: None,
            last_changed_unix_seconds: None,
            stale_days,
        };
        let ups = [
            up("quad9", &["default"], "open"),
            up("cf", &["default"], "half_open"),
            up("kids1", &["kids"], "open"),
            up("kids2", &["kids"], "closed"),
            // REQ: UPS-013 — a group on its backup.
            up("lab1", &["lab"], "open"),
            backup_of("lab-dot", &["lab"], "closed"),
        ];
        let lists = [
            list("ads", Some("HTTP 404"), None),
            list("old", None, Some(30)),
        ];
        let probes = [
            probe("udp://127.0.0.1:53", true, 3, None),
            probe("tls://127.0.0.1:853", true, 0, Some(5)),
            probe("https://127.0.0.1:443/dns-query", true, 0, Some(-2)),
        ];
        let recent = [minute(100, 3, 30)];
        let mut l = local(&ups, &recent);
        l.lists = Some(&lists);
        l.probes = &probes;
        l.kubernetes_stale_s = Some(1_200);
        l.kubernetes_missing_s = Some(45);
        l.disk_used_percent = Some(93.46);
        let mut all = local_reasons(&l);
        // The cluster's own: a node down, one behind, a pin, a stuck rollout.
        let node = |id: &str, connected: bool, lag: u64| ClusterNode {
            node_id: id.into(),
            site: id.into(),
            connected,
            up: connected,
            last_seen_seconds_ago: if connected { 2 } else { 40 },
            config_lag: lag,
            behind_seconds: (lag > 0).then_some(90),
            ..ClusterNode::default()
        };
        let mut me = node("a1", true, 0);
        me.this_node = true;
        let view = ClusterView {
            enabled: true,
            cluster_id: None,
            name: None,
            this_node: Some("a1".into()),
            newest_config_seq: 5,
            healthy: true,
            checks: Vec::new(),
            nodes: vec![me, node("pi", false, 0), node("nas", true, 2)],
            events: Vec::new(),
            authority: None,
            conflicts: Vec::new(),
            failover: None,
            source: None,
            rollout: Some(ClusterRollout {
                pinned: Some(ClusterPin {
                    to: "3.124".into(),
                    since: "2026-11-30T10:00:00Z".into(),
                    by: "alice".into(),
                    reason: "bake".into(),
                    ..ClusterPin::default()
                }),
                canaries_offline_seconds: Some(900),
                ..ClusterRollout::default()
            }),
            host: None,
        };
        all.extend(cluster_reasons(&view));
        // REQ: FLT-005 (ADR-220) — groups follow another site than `[cluster] site` says.
        all.push(crate::site_scope::site_differs("home1", "home2"));
        // REQ: CLU-009 (ADR-233) — an empty site variable.
        all.push(crate::site_scope::site_empty("k8s", false));
        all
    }

    // REQ: OBS-040, OBS-015 (ADR-225) — every reason carries the numbers and names its
    // summary is made of, by name and at most 4 (what a part keeps), so a page can say it in the
    // reader's language; a failing list's error stays in its summary only.
    #[test]
    #[allow(clippy::too_many_lines)] // one table of codes
    fn obs_040_every_reason_carries_its_parameters() {
        use wayline_api::health_overview::CodedParam as P;
        let all = every_reason();
        let want: Vec<(&str, Vec<(&str, P)>)> = vec![
            (
                "upstream_group_down",
                vec![
                    ("group", "default".into()),
                    ("upstreams", "quad9, cf".into()),
                ],
            ),
            (
                "upstream_down",
                vec![("state", "open".into()), ("upstream", "kids1".into())],
            ),
            (
                "group_on_backup",
                vec![
                    ("backups", "lab-dot".into()),
                    ("group", "lab".into()),
                    ("upstreams", "lab1".into()),
                ],
            ),
            ("rate_limited", vec![("total", 3_u64.into())]),
            (
                "servfail_rate",
                vec![("pct", 30.0.into()), ("total", 100_u64.into())],
            ),
            ("list_failing", vec![("list", "ads".into())]),
            (
                "list_stale",
                vec![("days", 30_u64.into()), ("list", "old".into())],
            ),
            ("kubernetes_stale", vec![("seconds", 1_200_u64.into())]),
            ("kubernetes_table_missing", vec![("seconds", 45_u64.into())]),
            ("disk_full", vec![("pct", 93.5.into())]),
            (
                "probe_failing",
                vec![
                    ("failures", 3_u32.into()),
                    ("kind", "listener".into()),
                    ("target", "udp://127.0.0.1:53".into()),
                ],
            ),
            (
                "cert_expiring",
                vec![
                    ("days", 5_i64.into()),
                    ("kind", "listener".into()),
                    ("target", "tls://127.0.0.1:853".into()),
                ],
            ),
            (
                "cert_expired",
                vec![
                    ("days", 2_i64.into()),
                    ("kind", "listener".into()),
                    ("target", "https://127.0.0.1:443/dns-query".into()),
                ],
            ),
            ("node_down", vec![("seconds", 40_u64.into())]),
            (
                "sync_lag",
                vec![("seconds", 90_u64.into()), ("versions", 2_u64.into())],
            ),
            (
                "cluster_pinned",
                vec![
                    ("by", "alice".into()),
                    ("reason", "bake".into()),
                    ("since", "2026-11-30T10:00:00Z".into()),
                    ("version", "3.124".into()),
                ],
            ),
            ("rollout_stuck", vec![("seconds", 900_u64.into())]),
            (
                "site_differs",
                vec![
                    ("announced", "home1".into()),
                    ("configured", "home2".into()),
                ],
            ),
            (
                "site_empty",
                vec![("required", "false".into()), ("site", "k8s".into())],
            ),
        ];
        for (code, params) in want {
            let got = all.iter().find(|r| r.code == code).unwrap();
            let params: BTreeMap<String, P> =
                params.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
            assert_eq!(got.params, params, "{code}");
            assert!(got.params.len() <= 4, "{code}");
        }
        assert!(
            !all.iter()
                .find(|r| r.code == "list_failing")
                .unwrap()
                .params
                .values()
                .any(|v| *v == P::from("HTTP 404")),
            "a list's error isn't a parameter"
        );
        // Not serving: its listeners aren't bound, or every listener fails its probe.
        let mut down = local(&[], &[]);
        down.serving = false;
        let r = local_reasons(&down);
        assert_eq!(r[0].params.get("cause"), Some(&P::from("not_bound")));
        let dead = [
            probe("udp://127.0.0.1:53", true, 2, None),
            probe("tcp://127.0.0.1:53", true, 2, None),
        ];
        let mut l = local(&[], &[]);
        l.probes = &dead;
        let r = local_reasons(&l);
        let ns = r.iter().find(|r| r.code == "not_serving").unwrap();
        assert_eq!(ns.params.get("cause"), Some(&P::from("probes_fail")));
        assert_eq!(ns.params.get("listeners"), Some(&P::from(2_u64)));
    }

    // REQ: OBS-040, OBS-015, DOC-006 (ADR-225) — the page's author finds every reason's parameters
    // in one place: `docs/running/web-ui-api-and-agents.md` has a row for each of the 20 codes that
    // names each of its parameters (the ones the code really sets, from the fixtures of the other
    // tests).
    #[test]
    fn obs_040_the_reason_parameters_are_in_the_docs() {
        use crate::rollup_errors::{Op, Unavailable};
        // The table of parameters, not the Health section's table of when each reason is raised.
        let docs = include_str!("../../../docs/running/web-ui-api-and-agents.md")
            .split("**Reasons and their parameters.**")
            .nth(1)
            .expect("the running guide has the table of parameters");
        let mut all = every_reason();
        let mut down = local(&[], &[]);
        down.serving = false;
        all.extend(local_reasons(&down));
        let dead = [
            probe("udp://127.0.0.1:53", true, 2, None),
            probe("tcp://127.0.0.1:53", true, 2, None),
        ];
        let mut l = local(&[], &[]);
        l.probes = &dead;
        all.extend(local_reasons(&l));
        let mut web = probe("https://127.0.0.1:8053", true, 0, Some(5));
        web.proto = crate::probes::API_PROTO.into();
        let mut l = local(&[], &[]);
        l.probes = std::slice::from_ref(&web);
        all.extend(local_reasons(&l));
        all.push(crate::rollup_errors::reason(&Unavailable {
            op: Op::Write,
            failures: 3,
        }));
        let burning: Vec<TimeBucket> = (0..360)
            .map(|m| {
                let mut b = TimeBucket {
                    start_unix_seconds: 1_000_000 - 60 * (m + 1),
                    total: 100,
                    ..TimeBucket::default()
                };
                b.by_rcode.insert("SERVFAIL".into(), 100);
                b
            })
            .collect();
        all.extend(slo_reasons_from(
            &wayline_api::slo::Settings {
                enabled: true,
                availability_target: 99.9,
                latency_target: 99.0,
                latency_ms: 250,
                window_days: 30,
            },
            1_000_000,
            &burning,
        ));
        let mut codes: Vec<&str> = all.iter().map(|r| r.code.as_str()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 22, "every code of OBS-015: {codes:?}");
        for code in codes {
            let row = docs
                .lines()
                .find(|l| l.starts_with(&format!("| `{code}` |")))
                .unwrap_or_else(|| {
                    panic!("`docs/running/web-ui-api-and-agents.md` has no row for `{code}`")
                });
            for r in all.iter().filter(|r| r.code == code) {
                for key in r.params.keys() {
                    assert!(
                        row.contains(&format!("`{key}`")),
                        "the row of `{code}` doesn't name `{key}`: {row}"
                    );
                }
            }
        }
    }

    // REQ: FLT-017 (ADR-150) — a watcher's table older than 15 minutes degrades, with the
    // reason in words; nothing else changes.
    #[test]
    fn flt_017_stale_workload_table_degrades() {
        let (ups, recent) = (Vec::new(), Vec::new());
        // (`HealthReason` compares since ADR-225: clippy's `assert_is_empty`.)
        assert_eq!(local_reasons(&local(&ups, &recent)), vec![]);
        let stale = Local {
            kubernetes_stale_s: Some(1_200),
            ..local(&ups, &recent)
        };
        let r = local_reasons(&stale);
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].level.as_str(), r[0].code.as_str()),
            (DEGRADED, "kubernetes_stale")
        );
        assert!(r[0].summary.contains("20 minutes"), "{}", r[0].summary);
        assert!(r[0].summary.contains("named by address"));
    }

    fn probe(
        target: &str,
        listener: bool,
        failures: u32,
        cert_days: Option<i64>,
    ) -> wayline_api::model::ProbeResult {
        wayline_api::model::ProbeResult {
            target: target.into(),
            proto: "udp".into(),
            listener,
            ok: failures == 0,
            consecutive_failures: failures,
            cert_days_left: cert_days,
            ..wayline_api::model::ProbeResult::default()
        }
    }

    // REQ: OBS-020 (ADR-107) — a probe failing twice degrades; every listener failing is
    // `not_serving`; one blip doesn't count; certificates degrade near expiry, expired is
    // severe.
    #[test]
    fn obs_020_probes_and_certificates() {
        let ps = [
            probe("udp://127.0.0.1:53", true, 0, None),
            probe("tls://127.0.0.1:853", true, 3, Some(40)),
            probe("udp://192.168.5.112:53", false, 1, None),
        ];
        let mut l = local(&[], &[]);
        l.probes = &ps;
        assert_eq!(
            codes(&summarize(local_reasons(&l), vec![], String::new())),
            vec![("degraded", "probe_failing")]
        );
        let all = [
            probe("udp://127.0.0.1:53", true, 2, None),
            probe("tcp://127.0.0.1:53", true, 5, None),
        ];
        l.probes = &all;
        let mut r = local_reasons(&l);
        assert_eq!(
            codes(&summarize(r.clone(), vec![], String::new())),
            vec![("severe", "not_serving")]
        );
        soften_not_serving(&mut r, 2);
        assert_eq!(
            summarize(r, vec![], String::new()).level,
            "degraded",
            "others serve"
        );
        let certs = [
            probe("tls://127.0.0.1:853", true, 0, Some(5)),
            probe("https://127.0.0.1:443/dns-query", true, 0, Some(-2)),
        ];
        l.probes = &certs;
        let h = summarize(local_reasons(&l), vec![], String::new());
        assert_eq!(
            codes(&h),
            vec![("severe", "cert_expired"), ("degraded", "cert_expiring")]
        );
        // REQ: API-003 (ADR-149) — the web UI's check: an expiring certificate degrades like a
        // listener's, but an answering web UI doesn't hide every DNS listener failing.
        let mut web = probe("https://127.0.0.1:8053/livez", true, 0, Some(3));
        web.proto = crate::probes::API_PROTO.into();
        let mixed = [
            probe("udp://127.0.0.1:53", true, 2, None),
            probe("tcp://127.0.0.1:53", true, 2, None),
            web,
        ];
        l.probes = &mixed;
        let h = summarize(local_reasons(&l), vec![], String::new());
        assert_eq!(
            codes(&h),
            vec![("severe", "not_serving"), ("degraded", "cert_expiring")]
        );
        assert!(
            h.reasons
                .iter()
                .any(|r| r.code == "cert_expiring" && r.summary.contains("8053"))
        );
    }

    fn codes(h: &Health) -> Vec<(&str, &str)> {
        h.reasons
            .iter()
            .map(|r| (r.level.as_str(), r.code.as_str()))
            .collect()
    }

    // REQ: OBS-015 — nothing wrong: healthy, no reasons.
    #[test]
    fn obs_015_all_good_is_healthy() {
        let ups = [
            up("quad9", &["default"], "closed"),
            up("cf", &["default"], "closed"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(h.level, "healthy");
        assert_eq!(h.reasons.len(), 0);
    }

    // REQ: UPS-013, OBS-015 (ADR-264) — a group whose regular members are all benched while a
    // backup answers is degraded, not severe: `group_on_backup` names the group, the backup that
    // serves and the benched members, and the members don't also get an `upstream_down` each.
    #[test]
    fn obs_015_a_group_on_its_backup_is_degraded_not_severe() {
        let ups = [
            up("quad9", &["default"], "open"),
            up("cf", &["default"], "half_open"),
            backup_of("dot", &["default"], "closed"),
            backup_of("dot2", &["default"], "open"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(h.level, "degraded");
        // The benched second backup is its own, lesser reason: the safety net is thinner.
        assert_eq!(
            codes(&h),
            vec![
                ("degraded", "group_on_backup"),
                ("degraded", "upstream_down")
            ]
        );
        let r = &h.reasons[0];
        assert!(
            r.summary
                .contains("group default is running on its backup dot"),
            "{}",
            r.summary
        );
        assert!(r.summary.contains("quad9, cf"), "{}", r.summary);
        assert_eq!(r.params.len(), 3);
        assert_eq!(
            h.reasons[1].params.get("upstream"),
            Some(&wayline_api::health_overview::CodedParam::from("dot2"))
        );

        // A backup that is down while a regular member answers: degraded, the net is broken.
        let ups = [
            up("quad9", &["default"], "closed"),
            backup_of("dot", &["default"], "open"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(codes(&h), vec![("degraded", "upstream_down")]);

        // Nothing wrong with a backup that is up while the members are.
        let ups = [
            up("quad9", &["default"], "closed"),
            backup_of("dot", &["default"], "closed"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(h.level, "healthy");
    }

    // REQ: UPS-013, OBS-015 (ADR-264) — regular members and backups all benched: severe, as for any
    // group with nothing answering; every one of them is named once.
    #[test]
    fn obs_015_regular_and_backup_all_down_is_severe() {
        let ups = [
            up("quad9", &["default"], "open"),
            backup_of("dot", &["default"], "half_open"),
            up("kids-dns", &["kids"], "closed"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(h.level, "severe");
        assert_eq!(
            codes(&h),
            vec![("severe", "upstream_group_down")],
            "no per-upstream repeats"
        );
        assert!(
            h.reasons[0].summary.contains("quad9, dot"),
            "{}",
            h.reasons[0].summary
        );
    }

    // REQ: OBS-015 (owner, 2026-10-08) — one upstream down while the group still answers is
    // degraded; the whole group down is severe.
    #[test]
    fn obs_015_one_upstream_down_degrades_a_whole_group_is_severe() {
        let ups = [
            up("quad9", &["default"], "open"),
            up("cf", &["default"], "closed"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(
            (h.level.as_str(), codes(&h)),
            ("degraded", vec![("degraded", "upstream_down")])
        );

        let ups = [
            up("quad9", &["default"], "open"),
            up("cf", &["default"], "half_open"),
            up("kids-dns", &["kids"], "closed"),
        ];
        let h = summarize(local_reasons(&local(&ups, &[])), vec![], String::new());
        assert_eq!(h.level, "severe");
        assert_eq!(
            codes(&h),
            vec![("severe", "upstream_group_down")],
            "no per-upstream repeats"
        );
        assert!(
            h.reasons[0].summary.contains("quad9, cf"),
            "{}",
            h.reasons[0].summary
        );
    }

    fn minute(total: u32, rate_limited: u32, servfail: u32) -> TimeBucket {
        let mut b = TimeBucket {
            total,
            ..TimeBucket::default()
        };
        b.by_status.insert("rate_limited".into(), rate_limited);
        b.by_rcode.insert("SERVFAIL".into(), servfail);
        b
    }

    // REQ: OBS-015 (owner, 2026-10-08) — a rate-limited device degrades; SERVFAIL degrades at
    // 5% and is severe at 25%, once there were enough queries to judge.
    #[test]
    fn obs_015_rate_limits_and_servfail() {
        let h = summarize(
            local_reasons(&local(&[], &[minute(100, 3, 0)])),
            vec![],
            String::new(),
        );
        assert_eq!(codes(&h), vec![("degraded", "rate_limited")]);
        let h = summarize(
            local_reasons(&local(&[], &[minute(100, 0, 6)])),
            vec![],
            String::new(),
        );
        assert_eq!(codes(&h), vec![("degraded", "servfail_rate")]);
        let h = summarize(
            local_reasons(&local(&[], &[minute(100, 0, 30)])),
            vec![],
            String::new(),
        );
        assert_eq!(codes(&h), vec![("severe", "servfail_rate")]);
        let h = summarize(
            local_reasons(&local(&[], &[minute(20, 0, 20)])),
            vec![],
            String::new(),
        );
        assert_eq!(h.level, "healthy", "too few queries to judge");
    }

    // REQ: OPS-010 (ADR-118) — a node in maintenance that went silent: its `node_down` and
    // its own reasons are left out, it isn't "missing", and it's listed under `maintenance`;
    // the level stays healthy. Another node's reasons still count.
    #[test]
    fn ops_010_health_leaves_out_nodes_in_maintenance() {
        use wayline_api::model::{ClusterNode, NodeMaintenance};
        let node = |id: &str, site: &str| ClusterNode {
            node_id: id.into(),
            site: site.into(),
            ..ClusterNode::default()
        };
        let mut me = node("a1", "k8s");
        me.this_node = true;
        me.connected = true;
        let mut pi = node("b2", "pi");
        pi.last_seen_seconds_ago = 40;
        pi.maintenance = Some(NodeMaintenance {
            until: "2026-10-09T14:00:00Z".into(),
            reason: "SD card swap".into(),
            by: "alice".into(),
            seconds_left: 600,
            ..NodeMaintenance::default()
        });
        let view = ClusterView {
            enabled: true,
            cluster_id: None,
            name: None,
            this_node: Some("a1".into()),
            newest_config_seq: 1,
            healthy: true,
            checks: Vec::new(),
            nodes: vec![me, pi],
            events: Vec::new(),
            authority: None,
            conflicts: Vec::new(),
            failover: None,
            source: None,
            rollout: None,
            host: None,
        };
        let mut reasons = cluster_reasons(&view);
        assert_eq!(reasons.len(), 1, "node_down for pi");
        let mut probe = reason(DEGRADED, "probe_failing", "x".into(), "#/");
        probe.node = Some("pi".into());
        reasons.push(probe);
        let mut other = reason(DEGRADED, "disk_full", "y".into(), "#/");
        other.node = Some("k8s".into());
        let mut missing = vec!["pi".to_owned()];
        let m = exclude_maintenance(&mut reasons, &mut missing, &view);
        assert!(
            reasons.is_empty() && missing.is_empty(),
            "{reasons:?} {missing:?}"
        );
        assert_eq!(m.len(), 1);
        assert_eq!(
            (m[0].node.as_deref(), m[0].reason.as_str()),
            (Some("pi"), "SD card swap")
        );
        let mut h = summarize(reasons, missing, String::new());
        h.maintenance = m;
        assert_eq!(h.level, "healthy");
        let mut with_other = vec![other];
        exclude_maintenance(&mut with_other, &mut Vec::new(), &view);
        assert_eq!(
            summarize(with_other, vec![], String::new()).level,
            "degraded"
        );
    }

    // REQ: FLT-004, OBS-015 (ADR-180) — a failing list read from a local file is named in the
    // health reasons without what reading it went wrong with (a line of the file, whether it is
    // there), whatever its path looks like; a URL list's error is quoted as before.
    #[test]
    fn flt_004_a_failing_local_list_is_named_without_its_error() {
        let failing = |name: &str, source: &str, local: bool, error: &str| ListInfo {
            name: name.into(),
            kind: "allow".into(),
            enabled: true,
            mode: "enforce".into(),
            source: source.into(),
            local,
            state: "failed".into(),
            error: Some(error.into()),
            bytes: 0,
            lines: 0,
            entries: 0,
            unique: 0,
            regex_skipped: 0,
            hits: 0,
            overlap: Vec::new(),
            last_checked_unix_seconds: None,
            last_changed_unix_seconds: None,
            stale_days: None,
        };
        let lists = [
            failing(
                "family-allow",
                "/etc/wayline/allow.txt",
                true,
                "not a usable list: 0 rules, 3 invalid lines (first: `bad!marker-7f3a`: invalid character in name)",
            ),
            failing(
                "urlish",
                "https://lists.example/not-a-download.txt",
                true,
                "https://lists.example/not-a-download.txt: marker-9c2e",
            ),
            failing("web", "https://lists.example/hosts.txt", false, "HTTP 404"),
        ];
        let ups = [up("quad9", &["default"], "open")];
        let mut l = local(&ups, &[]);
        l.lists = Some(&lists);
        let reasons = local_reasons(&l);
        let summary = |name: &str| {
            reasons
                .iter()
                .find(|r| r.code == "list_failing" && r.summary.contains(name))
                .map(|r| r.summary.clone())
                .unwrap_or_default()
        };
        let local = summary("family-allow");
        assert!(!local.contains("marker-7f3a"), "{local}");
        assert!(local.contains("local file"), "{local}");
        let urlish = summary("urlish");
        assert!(!urlish.contains("marker-9c2e"), "{urlish}");
        assert!(urlish.contains("local file"), "{urlish}");
        assert!(summary("web").contains("HTTP 404"), "{reasons:?}");
    }

    // REQ: OBS-015 — a node not serving is severe alone, degraded when others serve.
    #[test]
    fn obs_015_not_serving_depends_on_the_others() {
        let mut l = local(&[], &[]);
        l.serving = false;
        let mut r = local_reasons(&l);
        soften_not_serving(&mut r, 1);
        assert_eq!(summarize(r, vec![], String::new()).level, "severe");
        let mut r = local_reasons(&l);
        soften_not_serving(&mut r, 3);
        assert_eq!(summarize(r, vec![], String::new()).level, "degraded");
    }

    // REQ: OBS-015, OBS-023 — failing and stale lists and a full disk degrade; severe reasons
    // sort first.
    #[test]
    fn obs_015_lists_disk_and_order() {
        let failing = ListInfo {
            name: "hagezi".into(),
            kind: "block".into(),
            enabled: true,
            mode: "enforce".into(),
            source: "https://lists.example/hagezi.txt".into(),
            local: false,
            state: "failed".into(),
            error: Some("HTTP 404".into()),
            bytes: 0,
            lines: 0,
            entries: 0,
            unique: 0,
            regex_skipped: 0,
            hits: 0,
            overlap: Vec::new(),
            last_checked_unix_seconds: None,
            last_changed_unix_seconds: None,
            stale_days: None,
        };
        let stale = ListInfo {
            name: "old".into(),
            state: "ok".into(),
            error: None,
            stale_days: Some(45),
            ..failing.clone()
        };
        let lists = [failing, stale];
        let ups = [up("quad9", &["default"], "open")];
        let recent = [minute(100, 0, 40)];
        let mut l = local(&ups, &recent);
        l.lists = Some(&lists);
        l.disk_used_percent = Some(95.0);
        let h = summarize(local_reasons(&l), vec![], String::new());
        assert_eq!(h.level, "severe");
        let first_two: Vec<&str> = h.reasons[..2].iter().map(|r| r.code.as_str()).collect();
        assert_eq!(
            first_two,
            ["servfail_rate", "upstream_group_down"],
            "severe first"
        );
        assert!(
            h.reasons
                .iter()
                .any(|r| r.code == "list_failing" && r.level == "degraded")
        );
        assert!(
            h.reasons
                .iter()
                .any(|r| r.code == "list_stale"
                    && r.summary.contains("old hasn't changed in 45 days")),
            "{:?}",
            h.reasons
        );
        assert!(h.reasons.iter().any(|r| r.code == "disk_full"));
    }

    // REQ: CLU-013 — a pinned cluster degrades (cluster_pinned); canaries set with none online
    // for 10 minutes degrades (rollout_stuck); a version baking alone doesn't.
    #[test]
    fn clu_013_pinned_and_stuck_rollouts_degrade() {
        use wayline_api::model::{ClusterPin, ClusterRollout};
        let view = |r: Option<ClusterRollout>| ClusterView {
            enabled: true,
            cluster_id: None,
            name: None,
            this_node: None,
            newest_config_seq: 1,
            healthy: true,
            checks: Vec::new(),
            nodes: Vec::new(),
            events: Vec::new(),
            authority: None,
            conflicts: Vec::new(),
            failover: None,
            source: None,
            host: None,
            rollout: r,
        };
        let code_list = |v: &ClusterView| -> Vec<String> {
            cluster_reasons(v).into_iter().map(|r| r.code).collect()
        };
        assert_eq!(code_list(&view(None)), Vec::<String>::new());
        let baking = ClusterRollout {
            stage: "canary".into(),
            version: Some("1.8".into()),
            ..ClusterRollout::default()
        };
        assert_eq!(code_list(&view(Some(baking))), Vec::<String>::new());
        let pinned = ClusterRollout {
            stage: "pinned".into(),
            pinned: Some(ClusterPin {
                to: "1.7".into(),
                by: "the guard".into(),
                reason: "SERVFAIL 30%".into(),
                ..ClusterPin::default()
            }),
            ..ClusterRollout::default()
        };
        let r = cluster_reasons(&view(Some(pinned)));
        assert_eq!(r.len(), 1);
        assert_eq!(
            (r[0].level.as_str(), r[0].code.as_str()),
            ("degraded", "cluster_pinned")
        );
        assert!(r[0].summary.contains("1.7") && r[0].summary.contains("SERVFAIL 30%"));
        let offline = |secs| ClusterRollout {
            stage: "none".into(),
            canaries_offline_seconds: Some(secs),
            ..ClusterRollout::default()
        };
        assert_eq!(code_list(&view(Some(offline(120)))), Vec::<String>::new());
        assert_eq!(code_list(&view(Some(offline(700)))), vec!["rollout_stuck"]);
    }
}
