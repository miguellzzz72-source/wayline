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
        ups[i].configured = true;
    }
    // Answers by an upstream no longer configured keep their name; its state is unknown (and
    // it isn't counted among the upstreams).
    for u in ups.iter_mut().filter(|u| !u.configured) {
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
    let privacy = src.config.load().telemetry.qlog.privacy_level;
    // REQ: OBS-041 (ADR-227) — live serve gate: at privacy level 2+, never read client sets.
    let clients = if privacy >= 2 {
        None
    } else {
        let in_cluster = src.cluster.is_some();
        b.client_sets(&parts::ClientSetsQuery {
            step: plan.read_step(),
            from_s: plan.from_s,
            to_s: plan.to_s,
            series_sets: in_cluster && q.series && plan.read_step() != Step::Hour,
            last_set: in_cluster,
        })
    };
    let part = OverviewPart {
        node_id: cluster.map_or_else(|| "local".into(), |c| c.identity.meta.node_id.clone()),
        version: crate::build_info::VERSION.into(),
        privacy,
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
        clients,
    };
    // REQ: CLU-004, OBS-041 (ADR-225, ADR-227) — every list at its cap, with `last.slot_s`
    // bounded against `now`, as a peer would cut it.
    (part.bounded_at(plan.buckets(), now), health)
}

/// REQ: CLU-007, OBS-040 (ADR-225) — the minutes other nodes shipped here that no node answering
/// now holds (a resolver pod a rollout replaced, a shipping node that is down), as one more part
/// without a node: in the series, the last 5 minutes, and the SLO counts, as the Dashboard and
/// `GET /system/health` count them. `live` is this node and the peers whose parts arrived (their
/// own minutes are in their parts). `None` when there are none.
pub(crate) fn shipped(
    b: &dyn Backend,
    q: &PartQuery,
    now: u64,
    live: &[String],
) -> Option<OverviewPart> {
    let plan = q.plan;
    let six_hours_ago = now.saturating_sub(wayline_api::slo::MINUTE_SPAN_S);
    let buckets = if q.series {
        b.shipped_timeseries(plan.read_step(), plan.from_s, plan.to_s, live)
    } else {
        Vec::new()
    };
    let minutes = if q.series && plan.read_step() == Step::Minute && plan.from_s <= six_hours_ago {
        buckets
            .iter()
            .filter(|x| x.start_unix_seconds >= six_hours_ago)
            .cloned()
            .collect()
    } else {
        b.shipped_timeseries(Step::Minute, six_hours_ago, now + 1, live)
    };
    if buckets.is_empty() && minutes.is_empty() {
        return None;
    }
    let (series, mut ups) = parts::part_series(&buckets, &plan);
    // Named as they were; whether they are still configured is the live nodes' to say.
    for u in &mut ups {
        "other".clone_into(&mut u.transport);
    }
    let part = OverviewPart {
        series,
        upstreams: parts::cap_upstreams(ups, PART_UPSTREAMS),
        recent: parts::part_recent(&minutes, now),
        slo_minutes: parts::part_slo_minutes(&minutes),
        ..OverviewPart::default()
    };
    Some(part.bounded(plan.buckets()))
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

    // REQ: CLU-007, OBS-040 (ADR-225) — minutes shipped here by a node that didn't
    // answer count as the Dashboard counts them: in the series, the last 5 minutes, and the SLO
    // counts; a node that answers holds its own minutes and isn't counted twice.
    #[test]
    fn obs_040_minutes_shipped_by_a_node_that_is_gone_still_count() {
        let mut src = crate::http::tests::sources();
        let db = Arc::new(wayline_store::rollup::Rollups::in_memory().unwrap());
        src.rollups = Some(Arc::clone(&db));
        let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
        let now = api.now_unix_seconds();
        let minute = now - now % 60 - 60;
        let counts = wayline_telemetry::agg::Counts {
            total: 7,
            ..Default::default()
        };
        db.put_shipped(
            "gone-pod",
            &[(minute, wayline_store::rollup::encode(&counts))],
        )
        .unwrap();
        let query = PartQuery {
            plan: Plan::new(Range::Hour, now),
            series: true,
        };
        let part = super::shipped(&api, &query, now, &["me".to_owned()]).unwrap();
        let at = query.plan.index(minute).unwrap();
        assert_eq!(part.series.answers[at], Some(7));
        assert_eq!(part.series.queries[at], 7);
        assert_eq!(part.recent.queries, 7, "in the last 5 minutes");
        assert!(
            part.slo_minutes
                .iter()
                .any(|row| row[0] == minute && row[3] == 7)
        );
        // A summary has no series, but the last minutes and the SLO counts.
        let brief = PartQuery {
            series: false,
            ..query
        };
        let part = super::shipped(&api, &brief, now, &["me".to_owned()]).unwrap();
        assert_eq!(part.recent.queries, 7);
        // The node answers: its part has them.
        assert!(super::shipped(&api, &query, now, &["gone-pod".to_owned()]).is_none());
    }

    // REQ: OBS-040, OBS-015 (ADR-225) — the Resolution tile and the banner come from the same data
    // and the tile is never healthier than the banner: two nodes' minutes (one failing a share of
    // its queries, one busier and clean) go through each node's own health judgement
    // (`local_reasons`, which judges SERVFAIL per node) and then the overview's assembly, the way
    // `Federated::overview` builds them. Every node together may be under the thresholds while one
    // node is not.
    #[test]
    fn obs_040_the_tile_and_the_banner_come_from_the_same_data() {
        use wayline_api::health_overview::parts::{self, OverviewPart, SelfReport};
        use wayline_api::health_overview::{Inputs, LabelledPart, assemble};
        use wayline_api::model::TimeBucket;

        let api = crate::api_backend::ApiBackend {
            src: Arc::new(crate::http::tests::sources()),
        };
        let now = api.now_unix_seconds();
        // Five minutes of `per_minute` queries, `servfail` of them SERVFAIL.
        let minutes = |per_minute: u32, servfail: u32| -> Vec<TimeBucket> {
            (1..=5)
                .map(|k| {
                    let mut b = TimeBucket {
                        start_unix_seconds: now - now % 60 - 60 * k,
                        total: per_minute,
                        ..TimeBucket::default()
                    };
                    b.by_rcode.insert("SERVFAIL".into(), servfail);
                    b.by_rcode.insert("NOERROR".into(), per_minute - servfail);
                    b
                })
                .collect()
        };
        let rank = |level: &str| {
            ["healthy", "degraded", "severe"]
                .iter()
                .position(|l| *l == level)
        };
        // (what node `a` does a minute, its SERVFAIL, the same for `b`), and the levels expected.
        for ((a, a_servfail, b), expect) in [
            ((200, 60, 1_800), "severe"),   // a: 30 % of 1,000; all: 3 %
            ((200, 20, 1_800), "degraded"), // a: 10 % of 1,000; all: 1 %
            ((200, 0, 1_800), "healthy"),   // nobody fails
        ] {
            let mine = [("a", minutes(a, a_servfail)), ("b", minutes(b, 0))];
            let mut reasons = Vec::new();
            let mut labelled = Vec::new();
            for (id, recent) in &mine {
                let found = crate::health::local_reasons(&crate::health::Local {
                    serving: true,
                    upstreams: &[],
                    recent,
                    lists: None,
                    disk_used_percent: None,
                    probes: &[],
                    cert_warn_days: 14,
                    kubernetes_stale_s: None,
                    kubernetes_missing_s: None,
                    history: None,
                });
                reasons.extend(found.iter().cloned().map(|mut r| {
                    r.node = Some((*id).to_owned());
                    r
                }));
                labelled.push(LabelledPart {
                    id: (*id).to_owned(),
                    label: (*id).to_owned(),
                    part: OverviewPart {
                        node_id: (*id).to_owned(),
                        me: SelfReport {
                            ready: true,
                            ..SelfReport::default()
                        },
                        recent: parts::part_recent(recent, now),
                        reasons: found,
                        ..OverviewPart::default()
                    },
                });
            }
            let view = api.cluster();
            let health = crate::health::cluster_health(
                reasons,
                labelled.len(),
                Vec::new(),
                &view,
                Vec::new(),
                String::new(),
            );
            let o = assemble(Inputs {
                range: Range::Hour,
                detail: Detail::Full,
                plan: Plan::new(Range::Hour, now),
                now_s: now,
                this_id: "a".into(),
                this_label: "a".into(),
                parts: labelled,
                view,
                health,
                missing: Vec::new(),
                thresholds: super::thresholds(),
                slo: api.slo_settings(),
                in_scope: None,
            });
            let tile = o.signals.resolution.level.as_str();
            assert_eq!(o.status.level, expect, "the banner");
            assert!(
                rank(tile) >= rank(&o.status.level),
                "the tile ({tile}) is healthier than the banner ({})",
                o.status.level
            );
            assert_eq!(tile, expect, "the tile");
        }
    }

    // REQ: OBS-045, OBS-011 (ADR-225) — an upstream configured by
    // address, and one by a URL with a path, are named, never addressed: neither address, the
    // path, nor `://` reaches this node's part or its overview; the transport is the scheme's.
    #[test]
    fn obs_045_no_upstream_address_reaches_a_part_or_the_overview() {
        let src = crate::http::tests::sources();
        let toml = "[[upstream]]\nname = \"dot-by-address\"\nurl = \"tls://192.0.2.1:853\"\ntls_server_name = \"dns.example\"\n\
            [[upstream]]\nname = \"doh-with-path\"\nurl = \"https://192.0.2.2/dns-query\"\n\
            [[upstream_group]]\nname = \"default\"\nmembers = [\"dot-by-address\", \"doh-with-path\"]\n";
        let cfg = wayline_config::Loader::new()
            .toml_str("t.toml", toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        src.pipeline.reload(
            Arc::new(wayline_upstream::Router::from_config(&cfg).unwrap()),
            crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
        );
        let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
        let endpoints: Vec<String> = api.upstreams().into_iter().map(|u| u.endpoint).collect();
        assert!(
            endpoints.iter().any(|e| e.contains("192.0.2.2")),
            "the fixture has the addresses: {endpoints:?}"
        );
        let now = api.now_unix_seconds();
        let part = api
            .health_overview_part(&PartQuery {
                plan: Plan::new(Range::Hour, now),
                series: true,
            })
            .unwrap();
        let transport = |name: &str| {
            part.upstreams
                .iter()
                .find(|u| u.name == name)
                .map(|u| u.transport.clone())
        };
        assert_eq!(transport("dot-by-address").as_deref(), Some("dot"));
        assert_eq!(transport("doh-with-path").as_deref(), Some("doh"));
        let overview = api.health_overview(Range::Hour, Detail::Full).unwrap();
        assert_eq!(overview.upstreams.len(), 2);
        for text in [
            serde_json::to_string(&part).unwrap(),
            serde_json::to_string(&overview).unwrap(),
        ] {
            for leak in ["://", "192.0.2.1", "192.0.2.2", "dns-query", "dns.example"] {
                assert!(!text.contains(leak), "{leak} in {text}");
            }
        }
    }
}

#[cfg(test)]
#[path = "health_overview_clients_tests.rs"]
mod clients_tests;
