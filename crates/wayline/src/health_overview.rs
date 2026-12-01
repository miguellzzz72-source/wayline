//! REQ: OBS-040, OBS-045 (ADR-225) — this node's part of the Service health overview, and a
//! standalone node's overview.
//!
//! A part is made on a blocking thread (the API's, or the one a peer's cluster read runs on) from
//! what the node already keeps: its time buckets summed into the overview's buckets, its last
//! minutes, its health reasons, its change markers, its probes, what its heartbeats say about its
//! peers. Nothing here is on the query path, and nothing waits on the runtime (CLU-004, ADR-174).

use wayline_api::Backend;
use wayline_api::health_overview::parts::{
    self, AlertsBrief, OverviewPart, PART_MARKERS, PART_PEERS, PART_UPSTREAMS, PartChecks,
    PartQuery, PartUpstream, PeerReport, SelfReport,
};
use wayline_api::health_overview::{
    Detail, HealthOverview, Inputs, LabelledPart, Plan, Range, Thresholds,
};
use wayline_api::model::{AnnotationFilter, Health, Step};

use crate::http::Sources;

/// OBS-015's own SERVFAIL thresholds, for the overview's signals (no thresholds of its own).
pub(crate) fn thresholds() -> Thresholds {
    Thresholds {
        servfail_degraded_pct: crate::health::SERVFAIL_DEGRADED,
        servfail_severe_pct: crate::health::SERVFAIL_SEVERE,
        min_queries: crate::health::MIN_QUERIES,
    }
}

fn days_left(seconds: i64) -> i64 {
    seconds.div_euclid(86_400)
}

/// REQ: OBS-040 (ADR-225) — this node's part, and its own health (whose reasons the part
/// carries).
#[allow(clippy::too_many_lines)] // one field of the part after the other
pub(crate) fn part(src: &Sources, b: &dyn Backend, q: &PartQuery) -> (OverviewPart, Health) {
    let now = b.now_unix_seconds();
    let plan = q.plan;
    let six_hours_ago = now.saturating_sub(wayline_api::slo::MINUTE_SPAN_S);
    let buckets = if q.series {
        b.timeseries(plan.read_step(), plan.from_s, plan.to_s)
    } else {
        Vec::new()
    };
    // The last 6 hours of minutes: from the series' own read when it has them.
    let minutes = if q.series && plan.read_step() == Step::Minute && plan.from_s <= six_hours_ago {
        buckets
            .iter()
            .filter(|x| x.start_unix_seconds >= six_hours_ago)
            .cloned()
            .collect()
    } else {
        b.timeseries(Step::Minute, six_hours_ago, now + 1)
    };
    let (series, mut ups) = parts::part_series(&buckets, &plan);
    // Every configured upstream, by name: its transport (never its address), groups, breaker.
    for u in b.upstreams() {
        let i = if let Some(i) = ups.iter().position(|x| x.name == u.name) {
            i
        } else {
            ups.push(PartUpstream {
                name: u.name.clone(),
                answers: if q.series {
                    vec![0; plan.buckets()]
                } else {
                    Vec::new()
                },
                ..PartUpstream::default()
            });
            ups.len() - 1
        };
        ups[i].transport = parts::transport_of(&u.endpoint).into();
        ups[i].groups = u.groups;
        ups[i].breaker = u.breaker;
    }
    // Answers by an upstream no longer configured keep their name; its state is unknown.
    for u in ups.iter_mut().filter(|u| u.breaker.is_empty()) {
        u.breaker = "closed".into();
        "other".clone_into(&mut u.transport);
    }
    let health = b.health();
    let now_ms = now.saturating_mul(1000);
    let markers = b.annotations(&AnnotationFilter {
        from_ms: plan.from_s.saturating_mul(1000),
        to_ms: now_ms + 1,
        kinds: Vec::new(),
        limit: PART_MARKERS,
    });
    let restarts = b.annotations(&AnnotationFilter {
        from_ms: now_ms.saturating_sub(3_600_000),
        to_ms: now_ms + 1,
        kinds: vec!["node.restarted".into()],
        limit: 100,
    });
    let unclean = restarts
        .iter()
        .filter(|a| a.unclean_shutdown == Some(true))
        .count();
    let probes = src.probes.results();
    let listener = |p: &&wayline_api::model::ProbeResult| {
        p.listener && p.skipped.is_none() && p.proto != crate::probes::API_PROTO
    };
    let failing = |p: &&wayline_api::model::ProbeResult| {
        p.skipped.is_none() && p.consecutive_failures >= crate::probes::FAILING_AFTER
    };
    let cluster = src.cluster.as_ref();
    let answers_last_minute = if let Some(c) = cluster {
        Some(c.local_state().queries_last_minute)
    } else {
        let last = (now - now % 60).saturating_sub(60);
        minutes
            .iter()
            .find(|m| m.start_unix_seconds == last)
            .map(|m| u64::from(m.total))
    };
    let me = SelfReport {
        ready: src.readiness.serving(),
        probe_failing: probes.iter().filter(listener).any(|p| failing(&p)),
        answers_last_minute,
        sync_error: cluster.and_then(|c| c.sync_status().error),
    };
    let peers: Vec<PeerReport> = cluster
        .map(|c| {
            c.members()
                .into_iter()
                .take(PART_PEERS)
                .map(|m| PeerReport {
                    up: m.up(now_ms),
                    seen_ago_seconds: now_ms.saturating_sub(m.last_seen_ms) / 1000,
                    ready: m.ready,
                    probe_failing: m.probe_failing,
                    answers_last_minute: m.queries_last_minute,
                    sync_error: (!m.sync_error.is_empty()).then_some(m.sync_error),
                    node_id: m.node_id,
                })
                .collect()
        })
        .unwrap_or_default();
    let info = b.system_info();
    let alerts = {
        let a = src
            .alerts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        a.evaluating.then(|| AlertsBrief {
            firing: u32::try_from(a.firing.len()).unwrap_or(u32::MAX),
            destinations: u32::try_from(a.deliveries.len()).unwrap_or(u32::MAX),
            failing: u32::try_from(a.deliveries.iter().filter(|d| !d.ok).count())
                .unwrap_or(u32::MAX),
        })
    };
    let errs = crate::rollup_errors::global();
    let checks = PartChecks {
        cert_days_left: probes.iter().filter_map(|p| p.cert_days_left).min(),
        cluster_cert_days_left: cluster.and_then(|c| {
            wayline_cluster::pki::validity(&c.identity.reload().cert_pem)
                .ok()
                .map(|(left, _)| days_left(left))
        }),
        disk_used_pct: src
            .host
            .latest()
            .and_then(|s| match (s.disk_total, s.disk_free) {
                #[allow(clippy::cast_precision_loss)] // byte counts as a share
                (Some(t), Some(f)) if t > 0 => Some(t.saturating_sub(f) as f64 * 100.0 / t as f64),
                _ => None,
            }),
        rollup_errors: [
            errs.count(crate::rollup_errors::Op::Open),
            errs.count(crate::rollup_errors::Op::Write),
            errs.count(crate::rollup_errors::Op::Read),
        ],
        probes: u32::try_from(probes.iter().filter(listener).count()).unwrap_or(u32::MAX),
        probes_failing: u32::try_from(probes.iter().filter(listener).filter(failing).count())
            .unwrap_or(u32::MAX),
        filter_snapshot: info.filter_snapshot,
        alerts,
        // The rings' own counters, as a scrape reads them.
        telemetry_dropped: src
            .pipeline
            .telemetry
            .ring_stats()
            .iter()
            .map(|(_, _, dropped)| dropped)
            .sum(),
    };
    let part = OverviewPart {
        node_id: cluster.map_or_else(|| "local".into(), |c| c.identity.meta.node_id.clone()),
        version: crate::build_info::VERSION.into(),
        privacy: src.config.load().telemetry.qlog.privacy_level,
        masked: info.client_ips_masked.is_some(),
        series,
        upstreams: parts::cap_upstreams(ups, PART_UPSTREAMS),
        recent: parts::part_recent(&minutes, now),
        slo_minutes: parts::part_slo_minutes(&minutes),
        reasons: health.reasons.clone(),
        markers,
        unclean_restarts_1h: u32::try_from(unclean).unwrap_or(u32::MAX),
        me,
        peers,
        checks,
    };
    // REQ: CLU-004 (ADR-225) — every list at its cap, as a peer would cut it.
    (part.bounded(plan.buckets()), health)
}

/// REQ: OBS-040 (ADR-225) — this node's own overview: a standalone node's, or a cluster member's
/// alone (`scope=node:local`): its own part and its own health, its row only.
pub(crate) fn own(src: &Sources, b: &dyn Backend, range: Range, detail: Detail) -> HealthOverview {
    let now = b.now_unix_seconds();
    let plan = Plan::new(range, now);
    let (part, health) = part(
        src,
        b,
        &PartQuery {
            plan,
            series: detail == Detail::Full,
        },
    );
    let id = part.node_id.clone();
    let label = crate::maintenance::label(src);
    let in_scope = src
        .cluster
        .as_ref()
        .map(|_| std::iter::once(id.clone()).collect());
    wayline_api::health_overview::assemble(Inputs {
        range,
        detail,
        plan,
        now_s: now,
        this_id: id.clone(),
        this_label: label.clone(),
        parts: vec![LabelledPart { id, label, part }],
        view: b.cluster(),
        health,
        missing: Vec::new(),
        thresholds: thresholds(),
        slo: b.slo_settings(),
        in_scope,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use wayline_api::Backend;
    use wayline_api::health_overview::parts::PartQuery;
    use wayline_api::health_overview::{Detail, Plan, Range, SUMMARY_BYTES};

    // REQ: OBS-040, OBS-045 (ADR-225) — a standalone node answers its overview from its own data:
    // the level its own health has (one model), its row as `standalone`, the checks that have a
    // source, a summary within 4 KB; its part, as a peer's read gets it, has the plan's buckets.
    #[test]
    fn obs_040_a_standalone_node_answers_its_overview() {
        let api = crate::api_backend::ApiBackend {
            src: Arc::new(crate::http::tests::sources()),
        };
        let o = api.health_overview(Range::Hour, Detail::Full).unwrap();
        assert_eq!(o.status.level, api.health().level);
        assert_eq!(o.times.len(), 60);
        assert_eq!(o.nodes.len(), 1);
        assert_eq!(
            (o.nodes[0].role.as_str(), o.nodes[0].this_node),
            ("standalone", true)
        );
        assert_eq!(o.nodes[0].history, "ok");
        assert_eq!(o.missing_nodes, vec![]);
        for key in ["certificates", "blocklists", "storage", "listeners"] {
            assert!(o.checks.iter().any(|c| c.key == key), "{key}");
        }
        let s = api.health_overview(Range::Week, Detail::Summary).unwrap();
        assert!(serde_json::to_vec(&s).unwrap().len() <= SUMMARY_BYTES);
        assert!(s.series.is_none());
        let now = api.now_unix_seconds();
        let part = api
            .health_overview_part(&PartQuery {
                plan: Plan::new(Range::Week, now),
                series: true,
            })
            .unwrap();
        assert_eq!(part.series.answers.len(), 168);
        assert_eq!(part.node_id, "local");
    }
}
