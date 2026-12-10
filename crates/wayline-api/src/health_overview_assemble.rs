//! REQ: OBS-040, OBS-015, OBS-016 (ADR-225) — the overview from the nodes' parts: the series
//! summed, the signals judged with OBS-015's thresholds and `[slo]`, the nodes' DNS state from
//! their own checks carried by heartbeats (several observers), the upstreams by name, the change
//! markers as events (checked like a node's own), and the supporting checks where a source exists.
//! Pure: everything comes in [`Inputs`].

use std::collections::{BTreeMap, BTreeSet};

use super::links;
use super::parts::{LAT_BUCKETS, OverviewPart};
use super::{
    CauseSeries, Coded, Detail, HealthOverview, HealthSummary, LatencySignal, MAX_EVENTS,
    MAX_NODES, MAX_UPSTREAMS, MissingNode, NodeRow, NodesSignal, OverviewCheck, OverviewEvent,
    OverviewIncident, OverviewSeries, OverviewSignals, OverviewStatus, Plan, Range,
    ResolutionSignal, SUMMARY_BYTES, SUMMARY_EVENTS, UpstreamRow, UpstreamsSignal,
};
use crate::annotations_api::{KINDS, MAX_TEXT};
use crate::latency_heatmap::BOUNDS_US;
use crate::model::{Annotation, ClusterNode, ClusterView, Health, HealthReason};

/// OBS-015's own SERVFAIL thresholds, handed in by the server (they are its constants, not this
/// module's).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Thresholds {
    pub servfail_degraded_pct: f64,
    pub servfail_severe_pct: f64,
    pub min_queries: u64,
}

/// One node's part, with the node's ID and label.
#[derive(Debug, Clone)]
pub struct LabelledPart {
    pub id: String,
    pub label: String,
    pub part: OverviewPart,
}

/// Everything an overview is made from.
#[derive(Debug, Clone)]
pub struct Inputs {
    pub range: Range,
    pub detail: Detail,
    pub plan: Plan,
    pub now_s: u64,
    /// The node answering (its ID, `local` for a standalone node) and its label.
    pub this_id: String,
    pub this_label: String,
    /// Every part that arrived, this node's first when it is in scope.
    pub parts: Vec<LabelledPart>,
    /// The cluster as this node sees it (disabled on a standalone node).
    pub view: ClusterView,
    /// OBS-015's level and reasons for the same nodes.
    pub health: Health,
    pub missing: Vec<MissingNode>,
    pub thresholds: Thresholds,
    pub slo: crate::slo::Settings,
    /// The node IDs a scoped read covers (`None`: every node).
    pub in_scope: Option<BTreeSet<String>>,
}

const HEALTHY: &str = "healthy";
const DEGRADED: &str = "degraded";
const SEVERE: &str = "severe";
const INFO: &str = "info";

fn rank(level: &str) -> u8 {
    match level {
        SEVERE => 2,
        DEGRADED => 1,
        _ => 0,
    }
}

/// The worst level among the reasons with one of `codes`.
fn worst(reasons: &[HealthReason], codes: &[&str]) -> &'static str {
    match reasons
        .iter()
        .filter(|r| codes.contains(&r.code.as_str()))
        .map(|r| rank(&r.level))
        .max()
        .unwrap_or(0)
    {
        2 => SEVERE,
        1 => DEGRADED,
        _ => HEALTHY,
    }
}

#[allow(clippy::cast_precision_loss)] // counts as shares
fn pct(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| ((part as f64) * 10_000.0 / whole as f64).round() / 100.0)
}

/// REQ: OBS-040, OBS-030 — the `q` percentile of a latency histogram as the upper edge of the
/// bucket it falls in, in milliseconds (the overflow reads as its lower edge, 5 s): an estimate
/// that never claims more precision than the buckets have.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn bound_ms(hist: &[u64], q: f64) -> Option<f64> {
    let total: u64 = hist.iter().sum();
    if total == 0 {
        return None;
    }
    let target = ((q * total as f64) - 1e-9).ceil().max(1.0) as u64;
    let mut seen = 0u64;
    let mut at = BOUNDS_US.len();
    for (i, n) in hist.iter().enumerate() {
        seen += n;
        if seen >= target {
            at = i;
            break;
        }
    }
    let us = BOUNDS_US
        .get(at)
        .or_else(|| BOUNDS_US.last())
        .copied()
        .unwrap_or(0);
    Some(us as f64 / 1000.0)
}

fn add(into: &mut Vec<u64>, h: &[u64]) {
    if into.len() < LAT_BUCKETS {
        into.resize(LAT_BUCKETS, 0);
    }
    for (x, n) in into.iter_mut().zip(h) {
        *x += n;
    }
}

/// How a cluster node is named everywhere else: its pod, else its site, else its ID.
fn label_of(n: &ClusterNode) -> String {
    match n.pod.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => p.to_owned(),
        None if !n.site.is_empty() => n.site.clone(),
        None => n.node_id.clone(),
    }
}

/// A reason as a sentence: its code, its parameters and node, its words.
fn coded(r: &HealthReason) -> Coded {
    let mut c = Coded {
        code: r.code.clone(),
        params: r.params.clone(),
        text: r.summary.clone(),
    };
    if let Some(n) = &r.node {
        c.params.insert("node".into(), n.as_str().into());
        c.text = format!("{n}: {}", r.summary);
    }
    c
}

/// REQ: OBS-040 (ADR-225) — the overview.
#[allow(clippy::too_many_lines)] // one section of the answer after the other
pub fn assemble(i: Inputs) -> HealthOverview {
    let n = i.plan.buckets();
    let times = i.plan.times();
    let full = i.detail == Detail::Full;
    let parts: Vec<&LabelledPart> = i.parts.iter().collect();

    // The series, every node together.
    let mut answers: Vec<Option<u64>> = vec![None; n];
    let mut queries = vec![0u64; n];
    let mut servfail = vec![0u64; n];
    let mut stale = vec![0u64; n];
    let mut sf_up = vec![0u64; n];
    let mut sf_res = vec![0u64; n];
    let mut hist: Vec<Vec<u64>> = vec![Vec::new(); n];
    for p in &parts {
        let s = &p.part.series;
        for (b, sum) in answers.iter_mut().enumerate() {
            if let Some(a) = s.answers.get(b).copied().flatten() {
                *sum = Some(sum.unwrap_or(0) + a);
            }
            let at = |v: &Vec<u64>| v.get(b).copied().unwrap_or(0);
            queries[b] += at(&s.queries);
            servfail[b] += at(&s.servfail);
            stale[b] += at(&s.stale);
            sf_up[b] += at(&s.servfail_upstream);
            sf_res[b] += at(&s.servfail_resolver);
            if let Some(h) = s.hist.get(b).filter(|h| !h.is_empty()) {
                add(&mut hist[b], h);
            }
        }
    }
    let first = answers.iter().position(Option::is_some);
    let collecting_since = first.filter(|f| *f > 0).map(|f| times[f]);
    let present = |b: usize, v: u64| answers[b].map(|_| v);
    // REQ: OBS-041 (ADR-227) — merge distinct-clients sets and counts across parts.
    let clients_merged =
        super::clients::assemble_clients(i.range, &i.plan, i.now_s, &parts, &i.missing);
    let series = full.then(|| OverviewSeries {
        answers: answers.clone(),
        servfail: (0..n).map(|b| present(b, servfail[b])).collect(),
        stale: (0..n).map(|b| present(b, stale[b])).collect(),
        // Null where no node has data, as the other series (never a 0 that wasn't counted).
        servfail_causes: vec![
            CauseSeries {
                cause: "upstream".into(),
                counts: (0..n).map(|b| present(b, sf_up[b])).collect(),
            },
            CauseSeries {
                cause: "resolver".into(),
                counts: (0..n).map(|b| present(b, sf_res[b])).collect(),
            },
            CauseSeries {
                cause: "other".into(),
                counts: (0..n)
                    .map(|b| present(b, servfail[b].saturating_sub(sf_up[b] + sf_res[b])))
                    .collect(),
            },
        ],
        p50_ms: hist.iter().map(|h| bound_ms(h, 0.50)).collect(),
        p95_ms: hist.iter().map(|h| bound_ms(h, 0.95)).collect(),
        p99_ms: hist.iter().map(|h| bound_ms(h, 0.99)).collect(),
        clients: clients_merged.series,
        clients_or_more: clients_merged.or_more,
    });

    let reasons = &i.health.reasons;
    let slo_on = i.slo.enabled;
    let burning = |objective: &str| {
        reasons.iter().any(|r| {
            r.code == "slo_burn"
                && r.params
                    .get("objective")
                    .is_some_and(|o| *o == objective.into())
        })
    };

    // Resolution and latency over the last 5 minutes.
    let mut recent = super::parts::PartRecent::default();
    for p in &parts {
        let r = &p.part.recent;
        recent.queries += r.queries;
        recent.answered += r.answered;
        recent.servfail += r.servfail;
        recent.stale += r.stale;
        recent.slow += r.slow;
        add(&mut recent.hist, &r.hist);
    }
    let t = i.thresholds;
    let bad_pct = pct(recent.servfail + recent.stale, recent.queries).unwrap_or(0.0);
    let mut res_level = if recent.queries < t.min_queries {
        HEALTHY
    } else if bad_pct >= t.servfail_severe_pct {
        SEVERE
    } else if bad_pct >= t.servfail_degraded_pct {
        DEGRADED
    } else {
        HEALTHY
    };
    // REQ: OBS-015, OBS-040 (ADR-225) — never healthier than the banner: OBS-015 judges SERVFAIL
    // per node, so a node's own `servfail_rate` raises the tile even when the cluster's sum is
    // under the thresholds (a small node failing beside a busy one).
    let per_node = worst(reasons, &["servfail_rate"]);
    if rank(per_node) > rank(res_level) {
        res_level = per_node;
    }
    let avail_burn = burning("availability");
    if avail_burn && rank(res_level) < 1 {
        res_level = DEGRADED;
    }
    let lat_burn = burning("latency");
    let resolution = ResolutionSignal {
        level: res_level.into(),
        window_seconds: super::parts::RECENT_S,
        queries: recent.queries,
        min_queries: t.min_queries,
        success_pct: pct(
            recent
                .queries
                .saturating_sub(recent.servfail + recent.stale),
            recent.queries,
        ),
        servfail_pct: pct(recent.servfail, recent.queries),
        stale_pct: pct(recent.stale, recent.queries),
        target_pct: slo_on.then_some(i.slo.availability_target),
        burning: avail_burn,
    };
    let latency = LatencySignal {
        level: if lat_burn { DEGRADED } else { HEALTHY }.into(),
        window_seconds: super::parts::RECENT_S,
        p50_ms: bound_ms(&recent.hist, 0.50),
        p95_ms: bound_ms(&recent.hist, 0.95),
        slow_pct: slo_on.then(|| pct(recent.slow, recent.answered)).flatten(),
        target_ms: slo_on.then_some(i.slo.latency_ms),
        target_pct: slo_on.then_some(i.slo.latency_target),
        burning: lat_burn,
    };

    let (mut nodes, nodes_signal) = node_rows(&i, &parts, full);
    let nodes_signal = NodesSignal {
        level: worst(reasons, &["node_down", "not_serving", "probe_failing"]).into(),
        ..nodes_signal
    };
    let nodes_omitted = u32::try_from(nodes.len().saturating_sub(MAX_NODES)).unwrap_or(u32::MAX);
    nodes.truncate(MAX_NODES);

    let (upstreams, mut upstreams_signal) = upstream_rows(&parts, n, full);
    upstreams_signal.level = worst(
        reasons,
        &["upstream_down", "upstream_group_down", "group_on_backup"],
    )
    .into();

    let clients = clients_merged.signal;

    let markers = checked_markers(&parts);
    let events = events(&markers, if full { MAX_EVENTS } else { SUMMARY_EVENTS });
    let status = status(&i, &times, &queries, &servfail, &stale, &markers);
    let checks = if full {
        checks(&i, &parts, reasons)
    } else {
        Vec::new()
    };

    let mut o = HealthOverview {
        generated_at: crate::time::format_us(i.now_s.saturating_mul(1_000_000)),
        generated_unix_seconds: i.now_s,
        range: i.range.label().into(),
        detail: i.detail.label().into(),
        from_unix_seconds: i.plan.from_s,
        to_unix_seconds: i.plan.to_s,
        step_seconds: i.plan.step_s,
        times: if full { times } else { Vec::new() },
        collecting_since_unix_seconds: collecting_since,
        status,
        signals: OverviewSignals {
            resolution,
            latency,
            nodes: nodes_signal,
            upstreams: upstreams_signal,
            clients,
        },
        series,
        nodes: if full { nodes } else { Vec::new() },
        nodes_omitted: if full { nodes_omitted } else { 0 },
        upstreams: if full { upstreams } else { Vec::new() },
        events,
        checks,
        missing_nodes: i.missing,
        truncated: false,
    };
    if !full {
        brief(&mut o);
        fit_summary(&mut o);
    }
    o
}

/// REQ: OBS-045 (ADR-225) — a summary says each thing once, so a small cluster's fits whole:
/// no `detail` (it repeats `reasons`), and each event as its English sentence for an agent (a
/// [`SummaryEvent`](super::SummaryEvent) when it is sent: its `kind`, `level`, `node`, and
/// `tUnixMs`; not its RFC 3339 time, its sentence's code or parameters, or its web UI link).
fn brief(o: &mut HealthOverview) {
    o.status.detail.clear();
}

/// What the freshest observer of a node heard from it.
struct Heard {
    up_anywhere: bool,
    seen_ago: Option<u64>,
    ready: Option<bool>,
    probe_failing: Option<bool>,
    answers: Option<u64>,
    sync_error: Option<String>,
    /// The node that heard from it most recently, among those that hear it now.
    observer: Option<String>,
}

fn heard_of(id: &str, parts: &[&LabelledPart]) -> Heard {
    let mut h = Heard {
        up_anywhere: false,
        seen_ago: None,
        ready: None,
        probe_failing: None,
        answers: None,
        sync_error: None,
        observer: None,
    };
    let mut best: Option<u64> = None;
    let mut best_up: Option<u64> = None;
    for p in parts.iter().filter(|p| p.id != id) {
        for r in p.part.peers.iter().filter(|r| r.node_id == id) {
            h.up_anywhere |= r.up;
            if r.up && best_up.is_none_or(|b| r.seen_ago_seconds < b) {
                best_up = Some(r.seen_ago_seconds);
                h.observer = Some(p.label.clone());
            }
            if best.is_none_or(|b| r.seen_ago_seconds < b) {
                best = Some(r.seen_ago_seconds);
                h.ready = Some(r.ready);
                h.probe_failing = Some(r.probe_failing);
                h.answers = Some(r.answers_last_minute);
                h.sync_error.clone_from(&r.sync_error);
            }
        }
    }
    h.seen_ago = best;
    h
}

// A standalone node first: its one row, then a cluster's rows from the view.
#[allow(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::if_not_else
)]
fn node_rows(i: &Inputs, parts: &[&LabelledPart], full: bool) -> (Vec<NodeRow>, NodesSignal) {
    let part_of = |id: &str| parts.iter().find(|p| p.id == id).map(|p| &p.part);
    let missing_of = |label: &str| i.missing.iter().find(|m| m.node == label);
    let step = i.plan.step_s.max(1) as f64;
    let qps = |p: Option<&OverviewPart>| -> Vec<Option<f64>> {
        match p {
            Some(p) if full => p
                .series
                .answers
                .iter()
                .map(|a| a.map(|a| (a as f64 / step * 100.0).round() / 100.0))
                .collect(),
            _ => Vec::new(),
        }
    };
    let history = |id: &str, label: &str, witness: bool| -> (String, Option<Coded>) {
        if witness {
            return ("none".into(), None);
        }
        match part_of(id) {
            Some(p) => match p.reasons.iter().find(|r| r.code == "history_unavailable") {
                Some(r) => ("unavailable".into(), Some(coded(r))),
                None => ("ok".into(), None),
            },
            None => match missing_of(label) {
                Some(m) if m.reason == "older_version" => (
                    "older_version".into(),
                    Some(Coded::new(
                        "history_older_version",
                        "this node runs an older version: no history here",
                    )),
                ),
                Some(m) => (
                    "missing".into(),
                    Some(
                        Coded::new(
                            "history_missing",
                            format!("its history didn't arrive ({})", m.reason),
                        )
                        .with("reason", m.reason.as_str()),
                    ),
                ),
                None => ("missing".into(), None),
            },
        }
    };
    let mut rows = Vec::new();
    if !i.view.enabled {
        let p = part_of(&i.this_id);
        let me = p.map(|p| p.me.clone()).unwrap_or_default();
        let (hist_state, note) = history(&i.this_id, &i.this_label, false);
        let maintenance = !i.health.maintenance.is_empty();
        rows.push(NodeRow {
            id: i.this_id.clone(),
            name: i.this_label.clone(),
            role: "standalone".into(),
            version: p.map(|p| p.version.clone()).unwrap_or_default(),
            this_node: true,
            state: if maintenance {
                "maintenance"
            } else if !me.ready || me.probe_failing {
                "not_answering"
            } else {
                "answering"
            }
            .into(),
            contact: "heard".into(),
            observer: Some(i.this_label.clone()),
            seen_ago_seconds: Some(0),
            answers_last_minute: me.answers_last_minute,
            probe_failing: Some(me.probe_failing),
            ready: Some(me.ready),
            qps_now: me
                .answers_last_minute
                .map(|a| (a as f64 / 60.0 * 100.0).round() / 100.0),
            restarts_unclean_1h: p.map(|p| p.unclean_restarts_1h),
            history: hist_state,
            history_note: note,
            qps: qps(p),
            ..NodeRow::default()
        });
    } else {
        let primary_version = i
            .view
            .nodes
            .iter()
            .find(|n| n.role == "primary")
            .map(|n| n.version.clone());
        for n in &i.view.nodes {
            if i.in_scope.as_ref().is_some_and(|s| !s.contains(&n.node_id)) {
                continue;
            }
            let label = label_of(n);
            let p = part_of(&n.node_id);
            let heard = heard_of(&n.node_id, parts);
            // REQ: OBS-042 (ADR-225) — whose observation it is. A member this node
            // has no link to by design (`link: none`: known from the registry only, as other
            // replicas are on a replica in a star) isn't observed here, so not hearing it here
            // says nothing; another node's observation counts instead. A part that arrived came
            // over this node's link: it answered.
            let linked = n.this_node || n.link != "none";
            let (contact, observer) = if n.this_node || (linked && n.up) || p.is_some() {
                ("heard", Some(i.this_label.clone()))
            } else if heard.up_anywhere {
                (
                    if linked { "partial" } else { "heard" },
                    heard.observer.clone(),
                )
            } else {
                ("silent", None)
            };
            // Its own report when its part arrived (the freshest), else its peers'.
            let (ready, probe_failing, answers, sync_error) = match p {
                Some(p) => (
                    Some(p.me.ready),
                    Some(p.me.probe_failing),
                    p.me.answers_last_minute,
                    p.me.sync_error.clone(),
                ),
                None => (
                    heard.ready,
                    heard.probe_failing,
                    heard.answers,
                    heard.sync_error.clone(),
                ),
            };
            let says_down = ready == Some(false) || probe_failing == Some(true);
            let state = if n.maintenance.is_some() {
                "maintenance"
            } else if n.witness {
                if contact == "silent" {
                    "unreachable"
                } else {
                    "reachable"
                }
            } else if contact == "silent" {
                "unreachable"
            } else if says_down {
                "not_answering"
            } else if contact == "partial" {
                "no_contact"
            } else {
                "answering"
            };
            // A part that arrived is proof it answered just now: not its last heartbeat's age.
            let seen_ago = if n.this_node || p.is_some() {
                Some(0)
            } else {
                Some(
                    heard
                        .seen_ago
                        .map_or(n.last_seen_seconds_ago, |s| s.min(n.last_seen_seconds_ago)),
                )
            };
            let (hist_state, note) = history(&n.node_id, &label, n.witness);
            let role = if n.witness {
                "witness"
            } else if n.ephemeral {
                "resolver"
            } else if n.role == "primary" {
                "primary"
            } else {
                "replica"
            };
            rows.push(NodeRow {
                id: n.node_id.clone(),
                name: label,
                role: role.into(),
                site: n.site.clone(),
                version: n.version.clone(),
                version_differs: primary_version
                    .as_ref()
                    .is_some_and(|v| !n.version.is_empty() && *v != n.version),
                this_node: n.this_node,
                state: state.into(),
                contact: contact.into(),
                observer,
                seen_ago_seconds: seen_ago,
                answers_last_minute: answers,
                probe_failing,
                ready,
                qps_now: answers.map(|a| (a as f64 / 60.0 * 100.0).round() / 100.0),
                lag_seconds: n.behind_seconds,
                config_lag: n.config_lag,
                sync_error: sync_error.filter(|e| !e.is_empty()).map(|e| {
                    Coded::new("sync_failing", format!("configuration not applied: {e}"))
                        .with("error", e.as_str())
                }),
                restarts_unclean_1h: p.map(|p| p.unclean_restarts_1h),
                link: None,
                history: hist_state,
                history_note: note,
                qps: qps(p),
                runs: Vec::new(),
            });
        }
        // This node, then the primary, then by name.
        rows.sort_by(|a, b| {
            b.this_node
                .cmp(&a.this_node)
                .then_with(|| (b.role == "primary").cmp(&(a.role == "primary")))
                .then_with(|| a.name.cmp(&b.name))
        });
    }
    let mut s = NodesSignal::default();
    for r in rows.iter().filter(|r| r.role != "witness") {
        s.total += 1;
        match r.state.as_str() {
            "answering" => s.answering += 1,
            "not_answering" => s.not_answering += 1,
            "unreachable" => s.unreachable += 1,
            "no_contact" => s.no_contact += 1,
            "maintenance" => s.maintenance += 1,
            _ => {}
        }
    }
    (rows, s)
}

/// One upstream, every node together, before it becomes a row.
#[derive(Default)]
struct UpAcc {
    name: String,
    transport: String,
    groups: BTreeSet<String>,
    /// 0 closed, 1 half-open, 2 open.
    breaker: u8,
    benched_on: BTreeSet<String>,
    /// Configured on some node.
    configured: bool,
    /// The quietest upstreams past a cap, summed.
    folded: bool,
    /// Per bucket: null where no node that sent its answers per bucket has data.
    answers: Vec<Option<u64>>,
    /// A node counted it without sending its answers per bucket: they aren't known.
    partial: bool,
    total: u64,
    servfail: u64,
    hist: Vec<u64>,
}

impl UpAcc {
    fn absorb(&mut self, o: Self) {
        self.breaker = self.breaker.max(o.breaker);
        self.benched_on.extend(o.benched_on);
        self.configured |= o.configured;
        self.partial |= o.partial;
        if self.answers.len() < o.answers.len() {
            self.answers.resize(o.answers.len(), None);
        }
        for (x, v) in self.answers.iter_mut().zip(&o.answers) {
            if let Some(v) = v {
                *x = Some(x.unwrap_or(0) + v);
            }
        }
        self.total += o.total;
        self.servfail += o.servfail;
        add(&mut self.hist, &o.hist);
    }
}

/// REQ: OBS-040, OBS-011 — every upstream by its name, every node together, busiest first: at
/// most [`MAX_UPSTREAMS`] rows, the quietest past the cap summed into one row named `other` and
/// marked `folded` (an upstream really named `other` stays its own row); and the signal, over
/// the configured upstreams the nodes name.
#[allow(clippy::too_many_lines)] // per node, then per row
fn upstream_rows(
    parts: &[&LabelledPart],
    n: usize,
    full: bool,
) -> (Vec<UpstreamRow>, UpstreamsSignal) {
    let breaker_rank = |b: &str| match b {
        "open" => 2,
        "half_open" => 1,
        _ => 0,
    };
    let mut by: BTreeMap<(bool, String), UpAcc> = BTreeMap::new();
    for p in parts {
        let data = &p.part.series.answers;
        for u in &p.part.upstreams {
            let r = breaker_rank(&u.breaker);
            // REQ: OBS-040 (ADR-225) — per bucket only where the node sent them, and null
            // in a bucket the node has no data for: never a 0 that wasn't counted.
            let sent = !u.answers.is_empty();
            let answers = if sent {
                (0..n)
                    .map(|b| {
                        data.get(b)
                            .copied()
                            .flatten()
                            .map(|_| u.answers.get(b).copied().unwrap_or(0))
                    })
                    .collect()
            } else {
                vec![None; n]
            };
            let mut one = UpAcc {
                name: u.name.clone(),
                transport: u.transport.clone(),
                groups: u.groups.iter().cloned().collect(),
                breaker: r,
                benched_on: BTreeSet::new(),
                configured: u.configured,
                folded: u.folded,
                answers,
                partial: !sent && u.total > 0,
                total: u.total,
                servfail: u.servfail,
                hist: u.hist.clone(),
            };
            if r > 0 {
                one.benched_on.insert(p.label.clone());
            }
            match by.get_mut(&(u.folded, u.name.clone())) {
                Some(a) => {
                    a.groups.extend(std::mem::take(&mut one.groups));
                    if a.transport.is_empty() || (!a.configured && one.configured) {
                        a.transport = std::mem::take(&mut one.transport);
                    }
                    a.absorb(one);
                }
                None => {
                    by.insert((u.folded, u.name.clone()), one);
                }
            }
        }
    }
    // REQ: OBS-040 (ADR-225) — the signal counts the upstreams some node is configured with (not
    // one removed that still has answers in the range, nor a node's sum past its cap).
    let named = || by.values().filter(|a| a.configured && !a.folded);
    let count = |k: usize| u32::try_from(k).unwrap_or(u32::MAX);
    let signal = UpstreamsSignal {
        level: HEALTHY.into(),
        total: count(named().count()),
        healthy: count(named().filter(|a| a.breaker == 0).count()),
        benched: count(named().filter(|a| a.breaker > 0).count()),
    };
    let all: u64 = by.values().map(|a| a.total).sum();
    let (mut accs, folds): (Vec<UpAcc>, Vec<UpAcc>) = by.into_values().partition(|a| !a.folded);
    accs.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    let mut fold = folds.into_iter().reduce(|mut a, b| {
        a.absorb(b);
        a
    });
    if accs.len() + usize::from(fold.is_some()) > MAX_UPSTREAMS {
        let rest = accs.split_off((MAX_UPSTREAMS - 1).min(accs.len()));
        let f = fold.get_or_insert_with(|| UpAcc {
            name: "other".into(),
            transport: "other".into(),
            folded: true,
            answers: vec![None; n],
            ..UpAcc::default()
        });
        for a in rest {
            f.absorb(a);
        }
    }
    accs.extend(fold);
    let rows = accs
        .into_iter()
        .map(|a| UpstreamRow {
            breaker: if !a.configured && !a.folded {
                "unknown"
            } else {
                match a.breaker {
                    2 => "open",
                    1 => "half_open",
                    _ => "closed",
                }
            }
            .into(),
            name: a.name,
            transport: a.transport,
            groups: a.groups.into_iter().collect(),
            configured: a.configured,
            folded: a.folded,
            benched_on: a.benched_on.into_iter().collect(),
            answers: if full && !a.partial {
                a.answers
            } else {
                Vec::new()
            },
            answers_total: a.total,
            share_pct: pct(a.total, all),
            success_pct: pct(a.total.saturating_sub(a.servfail), a.total),
            p95_ms: bound_ms(&a.hist, 0.95),
        })
        .collect();
    (rows, signal)
}

/// REQ: OBS-033 (ADR-225) — every node's markers (this node's part among them), checked the
/// same way: known kinds only, a summary no longer than a note may be, and a link only when it
/// opens one of the web UI's own pages ([`links::is_app_link`]; any other link is dropped and
/// the marker stays); labelled with their node, newest first.
fn checked_markers(parts: &[&LabelledPart]) -> Vec<Annotation> {
    let mut out: Vec<Annotation> = parts
        .iter()
        .flat_map(|p| {
            p.part.markers.iter().filter_map(|a| {
                if !KINDS.contains(&a.kind.as_str()) {
                    return None;
                }
                let mut a = a.clone();
                a.summary = a.summary.chars().take(MAX_TEXT).collect();
                a.href = a.href.filter(|h| links::is_app_link(h));
                a.node = Some(p.label.clone());
                Some(a)
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.t_unix_ms
            .cmp(&a.t_unix_ms)
            .then_with(|| a.node.cmp(&b.node))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    out
}

/// A marker as an event: its level, and a sentence with the marker's own fields.
fn event_of(a: &Annotation) -> OverviewEvent {
    let level = match a.kind.as_str() {
        "upstream.breaker" if a.state.as_deref() == Some("closed") => HEALTHY,
        "upstream.breaker" => DEGRADED,
        "node.restarted" if a.unclean_shutdown == Some(true) => DEGRADED,
        "rollout.stage" if matches!(a.stage.as_deref(), Some("failed" | "aborted")) => DEGRADED,
        _ => INFO,
    };
    let mut text = Coded::new(&a.kind, a.summary.clone());
    if let Some(n) = &a.node {
        text = text.with("node", n.as_str());
    }
    if let Some(v) = a.seq {
        text = text.with("seq", v);
    }
    for (k, v) in [
        ("source", &a.source),
        ("upstream", &a.upstream),
        ("state", &a.state),
        ("version", &a.version),
        ("stage", &a.stage),
    ] {
        if let Some(v) = v {
            text = text.with(k, v.as_str());
        }
    }
    if let Some(d) = a.rules_delta {
        text = text.with("rulesDelta", d);
    }
    if let Some(u) = a.unclean_shutdown {
        text = text.with("unclean", u64::from(u));
    }
    OverviewEvent {
        t: a.t.clone(),
        t_unix_ms: a.t_unix_ms,
        kind: a.kind.clone(),
        level: level.into(),
        text,
        node: a.node.clone(),
        href: a.href.clone(),
    }
}

fn events(markers: &[Annotation], cap: usize) -> Vec<OverviewEvent> {
    markers.iter().take(cap).map(event_of).collect()
}

/// The verdict: OBS-015's level and reasons in a sentence, and the newest cleared problem.
fn status(
    i: &Inputs,
    times: &[u64],
    queries: &[u64],
    servfail: &[u64],
    stale: &[u64],
    markers: &[Annotation],
) -> OverviewStatus {
    let h = &i.health;
    let headline = h.reasons.first().map_or_else(
        || {
            if i.missing.is_empty() {
                Coded::new(
                    "all_healthy",
                    "every node answers and every upstream is healthy",
                )
            } else {
                Coded::new(
                    "healthy_partial",
                    format!(
                        "no problem found on the nodes that answered ({} didn't)",
                        i.missing.len()
                    ),
                )
                .with("missing", i.missing.len() as u64)
            }
        },
        coded,
    );
    OverviewStatus {
        level: h.level.clone(),
        headline,
        detail: h.reasons.iter().skip(1).take(2).map(coded).collect(),
        earlier: earlier(i, times, queries, servfail, stale, markers),
        reasons: h.reasons.clone(),
        maintenance: h.maintenance.clone(),
    }
}

/// REQ: OBS-040, OBS-015 (ADR-225) — the newest problem in the range that has cleared: a stretch
/// where the share of queries answered SERVFAIL or served stale (the Resolution tile's measure)
/// passed OBS-015's thresholds over its 5-minute window (an hour per bucket over 7 days), every
/// node together, from the stored minutes; or an upstream benched and answering again, from its
/// change markers. `None` while the same problem is still on.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)] // two scans, short-lived counters
fn earlier(
    i: &Inputs,
    times: &[u64],
    queries: &[u64],
    servfail: &[u64],
    stale: &[u64],
    markers: &[Annotation],
) -> Option<OverviewIncident> {
    let mut best: Option<OverviewIncident> = None;
    let mut keep = |inc: OverviewIncident| {
        if best
            .as_ref()
            .is_none_or(|b| inc.to_unix_seconds > b.to_unix_seconds)
        {
            best = Some(inc);
        }
    };
    let n = times.len();
    let step = i.plan.step_s.max(1);
    let w = usize::try_from(super::parts::RECENT_S.div_ceil(step))
        .unwrap_or(1)
        .max(1);
    let t = i.thresholds;
    // Each complete bucket (the last is still filling): the window that ends with it.
    let judged: Vec<Option<(&'static str, f64)>> = (0..n.saturating_sub(1))
        .map(|b| {
            if b + 1 < w {
                return None;
            }
            let window = b + 1 - w..=b;
            let sum = |v: &[u64]| -> u64 { v.get(window.clone()).map_or(0, |x| x.iter().sum()) };
            let q = sum(queries);
            if q < t.min_queries {
                return None;
            }
            let p = pct(sum(servfail) + sum(stale), q)?;
            if p >= t.servfail_severe_pct {
                Some((SEVERE, p))
            } else if p >= t.servfail_degraded_pct {
                Some((DEGRADED, p))
            } else {
                None
            }
        })
        .collect();
    let mut b = 0;
    while b < judged.len() {
        if judged[b].is_none() {
            b += 1;
            continue;
        }
        let start = b;
        let (mut level, mut peak) = (DEGRADED, 0.0f64);
        while b < judged.len()
            && let Some((l, p)) = judged[b]
        {
            if rank(l) > rank(level) {
                level = l;
            }
            peak = peak.max(p);
            b += 1;
        }
        // Cleared: a later complete window is under the thresholds (a stretch that runs to the
        // newest complete bucket is still on, and is the live level's business).
        if b < judged.len() {
            // From the minute the 5-minute share first passed the threshold to the end of the last
            // minute it still did: when the level would have changed, and changed back.
            let from = times[start];
            let to = times[b - 1] + step;
            keep(OverviewIncident {
                level: level.into(),
                from_unix_seconds: from,
                to_unix_seconds: to,
                text: Coded::new(
                    "earlier_servfail_rate",
                    format!("SERVFAIL and stale answers reached {peak:.1}% of queries"),
                )
                .with("pct", peak)
                .with("from", from)
                .with("to", to),
            });
        }
    }
    // An upstream benched, then answering again (oldest first per upstream and node).
    let mut open: BTreeMap<(String, String), u64> = BTreeMap::new();
    for a in markers
        .iter()
        .rev()
        .filter(|a| a.kind == "upstream.breaker")
    {
        let key = (
            a.upstream.clone().unwrap_or_default(),
            a.node.clone().unwrap_or_default(),
        );
        let at = a.t_unix_ms / 1000;
        match a.state.as_deref() {
            Some("closed") => {
                if let Some(from) = open.remove(&key) {
                    keep(OverviewIncident {
                        level: DEGRADED.into(),
                        from_unix_seconds: from,
                        to_unix_seconds: at,
                        text: Coded::new(
                            "earlier_upstream_benched",
                            format!("upstream {} was benched, then answered again", key.0),
                        )
                        .with("upstream", key.0.as_str())
                        .with("node", key.1.as_str())
                        .with("from", from)
                        .with("to", at),
                    });
                }
            }
            _ => {
                open.entry(key).or_insert(at);
            }
        }
    }
    best
}

/// REQ: OBS-040 (ADR-225) — the supporting checks, each only where a source exists, each level
/// from the OBS-015 reasons it covers (`info` where none does).
#[allow(clippy::too_many_lines)]
fn checks(i: &Inputs, parts: &[&LabelledPart], reasons: &[HealthReason]) -> Vec<OverviewCheck> {
    let mut out = Vec::new();
    let level_of = |codes: &[&str]| worst(reasons, codes).to_owned();
    // Certificates: listeners, the web UI, and the cluster's.
    let listener = parts
        .iter()
        .filter_map(|p| p.part.checks.cert_days_left)
        .min();
    let cluster = parts
        .iter()
        .filter_map(|p| p.part.checks.cluster_cert_days_left)
        .min();
    let days = [listener, cluster].into_iter().flatten().min();
    out.push(OverviewCheck {
        key: "certificates".into(),
        level: level_of(&["cert_expired", "cert_expiring"]),
        value: match days {
            Some(d) => {
                let mut c = Coded::new(
                    "certificates_days_left",
                    format!("the certificate closest to expiry has {d} day(s) left"),
                )
                .with("days", d);
                if let Some(c2) = cluster {
                    c = c.with("clusterDays", c2);
                }
                c
            }
            None => Coded::new("certificates_none", "no certificate to watch"),
        },
        href: "#/settings?tab=system".into(),
    });
    // Blocklists.
    let failing = reasons.iter().filter(|r| r.code == "list_failing").count();
    let stale = reasons.iter().filter(|r| r.code == "list_stale").count();
    let snapshots: BTreeSet<u64> = parts
        .iter()
        .filter_map(|p| p.part.checks.filter_snapshot)
        .collect();
    let mut lists = if failing + stale == 0 {
        Coded::new("lists_current", "every list updates")
    } else {
        Coded::new(
            "lists_failing",
            format!("{failing} list(s) fail to update, {stale} stopped changing"),
        )
        .with("failing", failing as u64)
        .with("stale", stale as u64)
    };
    if let Some(v) = snapshots.iter().next_back() {
        lists = lists.with("snapshot", *v);
    }
    if snapshots.len() > 1 {
        lists = lists.with("snapshots", snapshots.len() as u64);
    }
    out.push(OverviewCheck {
        key: "blocklists".into(),
        level: level_of(&["list_failing", "list_stale"]),
        value: lists,
        href: "#/lists".into(),
    });
    // Storage: the fullest data disk and the history store's errors.
    let disk = parts
        .iter()
        .filter_map(|p| p.part.checks.disk_used_pct)
        .fold(None::<f64>, |m, d| Some(m.map_or(d, |m| m.max(d))));
    let mut errs = [0u64; 3];
    for p in parts {
        for (x, v) in errs.iter_mut().zip(p.part.checks.rollup_errors) {
            *x += v;
        }
    }
    let mut storage = Coded::new(
        "storage",
        format!(
            "history store errors since start: {} open, {} write, {} read",
            errs[0], errs[1], errs[2]
        ),
    )
    .with("openErrors", errs[0])
    .with("writeErrors", errs[1])
    .with("readErrors", errs[2]);
    if let Some(d) = disk {
        storage = storage.with("diskUsedPct", (d * 10.0).round() / 10.0);
    }
    out.push(OverviewCheck {
        key: "storage".into(),
        level: level_of(&["disk_full", "history_unavailable"]),
        value: storage,
        href: "#/settings?tab=system".into(),
    });
    // Listeners: the nodes' own probes.
    let probes: u32 = parts.iter().map(|p| p.part.checks.probes).sum();
    let failing_probes: u32 = parts.iter().map(|p| p.part.checks.probes_failing).sum();
    out.push(OverviewCheck {
        key: "listeners".into(),
        level: level_of(&["not_serving", "probe_failing"]),
        value: Coded::new(
            "listeners",
            format!("{failing_probes} of {probes} listener checks failing"),
        )
        .with("probes", u64::from(probes))
        .with("failing", u64::from(failing_probes)),
        href: "#/settings?tab=system".into(),
    });
    // Telemetry: events the analytics dropped (the charts undercount; DNS and the counters don't).
    let dropped: u64 = parts.iter().map(|p| p.part.checks.telemetry_dropped).sum();
    out.push(OverviewCheck {
        key: "telemetry".into(),
        level: INFO.into(),
        value: Coded::new(
            "telemetry_dropped",
            format!("{dropped} query events dropped by the analytics since start"),
        )
        .with("dropped", dropped),
        href: "#/settings?tab=system".into(),
    });
    // Alerts: where they are evaluated.
    if let Some(a) = parts.iter().find_map(|p| p.part.checks.alerts.as_ref()) {
        out.push(OverviewCheck {
            key: "alerts".into(),
            level: INFO.into(),
            value: Coded::new(
                "alerts",
                format!(
                    "{} firing; {} of {} destinations failed their last delivery",
                    a.firing, a.failing, a.destinations
                ),
            )
            .with("firing", u64::from(a.firing))
            .with("destinations", u64::from(a.destinations))
            .with("failing", u64::from(a.failing)),
            href: "#/alerts".into(),
        });
    }
    // Configuration: pins, stuck rollouts, nodes behind, the Git source. The words come from
    // the reasons that set the level, the most telling first.
    if i.view.enabled {
        let git = i.view.source.as_ref();
        let behind = reasons.iter().filter(|r| r.code == "sync_lag").count();
        let has = |code: &str| reasons.iter().any(|r| r.code == code);
        let value = if has("cluster_pinned") {
            Coded::new(
                "config_pinned",
                "the cluster is pinned: configuration changes wait until it's unpinned",
            )
        } else if has("rollout_stuck") {
            Coded::new(
                "config_rollout_stuck",
                "no canary is online: changes reach every node without a staged rollout",
            )
        } else if behind > 0 {
            Coded::new(
                "config_behind",
                format!("{behind} node(s) behind the primary's configuration"),
            )
            .with("nodes", behind as u64)
        } else {
            match git {
                Some(s) if s.refused => {
                    Coded::new("config_git_refused", "the newest Git commit was refused")
                }
                Some(s) if s.error.is_some() => {
                    Coded::new("config_git_failing", "the Git source can't be read")
                }
                _ => Coded::new("config_ok", "every node takes the primary's configuration"),
            }
        };
        // No health reason covers the Git source: its two words are `info`, never `healthy`
        // beside a sentence that says something is wrong.
        let level = if matches!(
            value.code.as_str(),
            "config_git_refused" | "config_git_failing"
        ) {
            INFO.to_owned()
        } else {
            level_of(&["cluster_pinned", "rollout_stuck", "sync_lag"])
        };
        out.push(OverviewCheck {
            key: "config".into(),
            level,
            value,
            href: "#/cluster".into(),
        });
        // Clocks: the largest offset a heartbeat measured.
        let worst_clock = i
            .view
            .nodes
            .iter()
            .filter_map(|n| {
                n.host
                    .as_ref()
                    .and_then(|h| h.latest.clock_offset_ms)
                    .map(|o| (o.unsigned_abs(), label_of(n)))
            })
            .max();
        if let Some((ms, node)) = worst_clock {
            out.push(OverviewCheck {
                key: "clocks".into(),
                level: INFO.into(),
                value: Coded::new(
                    "clock_offset",
                    format!("the largest clock offset is {ms} ms ({node})"),
                )
                .with("offsetMs", ms)
                .with("node", node.as_str()),
                href: "#/cluster".into(),
            });
        }
    }
    // REQ: FLT-017, OBS-015 (ADR-249) — a watcher's stale table, or a resolver pod that went
    // without the table it waited for: one line, the stale table (the controller's) first.
    let kube_stale = reasons.iter().any(|r| r.code == "kubernetes_stale");
    if kube_stale || reasons.iter().any(|r| r.code == "kubernetes_table_missing") {
        let value = if kube_stale {
            Coded::new("kubernetes_stale", "the Kubernetes workload table is stale")
        } else {
            Coded::new(
                "kubernetes_table_missing",
                "a resolver pod has no Kubernetes workload table from the cluster",
            )
        };
        out.push(OverviewCheck {
            key: "kubernetes".into(),
            level: level_of(&["kubernetes_stale", "kubernetes_table_missing"]),
            value,
            href: "#/clients?tab=workloads".into(),
        });
    }
    out
}

/// REQ: OBS-045 (ADR-225) — a summary within [`SUMMARY_BYTES`] as it is sent ([`HealthSummary`]):
/// the oldest events go first, then the least serious reasons (the level and the headline always
/// stay).
pub fn fit_summary(o: &mut HealthOverview) {
    let size = |o: &HealthOverview| {
        serde_json::to_vec(&HealthSummary::from(o)).map_or(usize::MAX, |v| v.len())
    };
    while size(o) > SUMMARY_BYTES {
        if o.events.pop().is_some() {
            o.truncated = true;
            continue;
        }
        if o.status.reasons.len() > 1 {
            o.status.reasons.pop();
            o.truncated = true;
            continue;
        }
        if !o.missing_nodes.is_empty() {
            o.missing_nodes.pop();
            o.truncated = true;
            continue;
        }
        if !o.status.detail.is_empty() || o.status.earlier.is_some() {
            o.status.detail.clear();
            o.status.earlier = None;
            o.truncated = true;
            continue;
        }
        if !o.status.maintenance.is_empty() {
            o.status.maintenance.clear();
            o.truncated = true;
            continue;
        }
        // Words: the reason left and the headline, cut.
        let cut = |s: &mut String| {
            if s.chars().count() > 120 {
                *s = s.chars().take(120).collect();
            }
        };
        for r in &mut o.status.reasons {
            cut(&mut r.summary);
            r.params.clear();
        }
        cut(&mut o.status.headline.text);
        o.status.headline.params.clear();
        o.truncated = true;
        break;
    }
}
