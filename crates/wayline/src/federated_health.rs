//! REQ: OBS-040, OBS-045, CLU-002, CLU-004 (ADR-225) — the Service health overview over the
//! cluster, from one cluster read.
//!
//! Every reachable peer in scope is asked for its part (`Read::MonitoringParts`) at once, with the
//! federated reads' 2 s deadline, while this node makes its own; each part arrives already summed
//! into the overview's buckets and is cut to the caps again here. The level is OBS-015's, rebuilt
//! from the parts exactly as `GET /system/health` builds it (`health::cluster_health`), with the
//! objectives judged over the parts' minutes: no second read of anything. A peer that didn't send
//! a part is listed with a fixed reason, never its own words; what its heartbeats say about it
//! still shows (DNS state comes from heartbeats, history from storage). The caller runs this on a
//! blocking thread (`blocking(..)` around `Backend::health_overview`): the wait is the bridge's,
//! never a runtime worker's (ADR-174).

use std::collections::BTreeSet;

use wayline_api::Backend;
use wayline_api::health_overview::parts::{OverviewPart, PartQuery, slo_buckets};
use wayline_api::health_overview::{
    Detail, HealthOverview, Inputs, LabelledPart, MissingNode, Plan, Range,
};
use wayline_api::problem::Problem;

use super::{DEADLINE, Federated, Read};

/// Why a peer's part is missing: fixed words, never the peer's own.
fn why(error: &str) -> &'static str {
    let e = error.to_ascii_lowercase();
    if e.contains("unknown variant") || e.contains("bad read") || e.contains("unknown call") {
        "older_version"
    } else if e.contains("wasn't kept") || e.contains("too large") {
        "too_large"
    } else if e.contains("wasn't asked") {
        "refused"
    } else if e.contains("timed out") || e.contains("timeout") || e.contains("in time") {
        "timeout"
    } else {
        "error"
    }
}

/// REQ: CLU-007, OBS-040 (ADR-225) — the minutes shipped here by nodes that aren't answering (a
/// pod a rollout replaced, a shipping node that is down), as the Dashboard and `GET /system/health`
/// count them: one more part, without a node, in the series, the last 5 minutes, and the SLO
/// counts. The nodes whose parts arrived (and this node) hold their own minutes: only the others'
/// shipped rows count. Returns how many parts reported, counted before the extra one is added (it
/// is no node: the level's judgement of "nobody serves" must not count it).
fn add_shipped(
    parts: &mut Vec<LabelledPart>,
    local: &dyn Backend,
    q: &PartQuery,
    now: u64,
    me: &str,
    answered: &BTreeSet<String>,
) -> usize {
    let reporting = parts.len();
    let mut live = vec![me.to_owned()];
    live.extend(answered.iter().cloned());
    if let Some(part) = crate::health_overview::shipped(local, q, now, &live) {
        parts.push(LabelledPart {
            id: String::new(),
            label: "shipped".into(),
            part,
        });
    }
    reporting
}

impl Federated {
    /// REQ: OBS-040 (ADR-225) — the overview over the nodes in this backend's scope.
    #[allow(clippy::too_many_lines)] // the read, the parts, the missing nodes, the level, in order
    pub(super) fn overview(&self, range: Range, detail: Detail) -> Result<HealthOverview, Problem> {
        let now = self.local.now_unix_seconds();
        let plan = Plan::new(range, now);
        let q = PartQuery {
            plan,
            series: detail == Detail::Full,
        };
        let peers = self.peers();
        let body = serde_json::to_vec(&Read::MonitoringParts { q })
            .map_err(|e| Problem::internal(format!("the read doesn't serialize: {e}")))?;
        // The peers' calls run as tasks; this (blocking-pool) thread makes its own part, then
        // waits for theirs with the bridge's own deadline.
        let pending = match tokio::runtime::Handle::try_current() {
            Ok(rt) if !peers.is_empty() => Some(self.start_calls(
                &rt,
                peers.iter().map(|p| (p.clone(), body.clone())).collect(),
                DEADLINE,
            )),
            _ => None,
        };
        let own = self
            .with_me()
            .then(|| self.local.health_overview_part(&q))
            .transpose()?;
        let answers = pending
            .map(super::bridge::Pending::wait)
            .unwrap_or_default();

        let me = &self.cluster.identity.meta.node_id;
        let mut parts: Vec<LabelledPart> = Vec::new();
        if let Some(p) = own {
            parts.push(LabelledPart {
                id: me.clone(),
                label: self.own_label(),
                part: p,
            });
        }
        let mut missing: Vec<MissingNode> = Vec::new();
        let mut answered: BTreeSet<String> = BTreeSet::new();
        for (peer, r) in answers {
            let label = self.label_of(&peer);
            match r.map(|b| serde_json::from_slice::<OverviewPart>(&b)) {
                Ok(Ok(p)) => {
                    answered.insert(peer.clone());
                    // REQ: OBS-041, CLU-004 — count and log once per peer any client sets that
                    // fail validation before bounding clears oversized strings.
                    if let Some(c) = &p.clients {
                        let invalid = wayline_api::health_overview::clients::count_invalid_sets(c);
                        if invalid > 0 {
                            crate::rollup_errors::invalid_peer_client_sets(&label, invalid);
                        }
                    }
                    parts.push(LabelledPart {
                        id: peer,
                        label,
                        part: p.bounded_at(plan.buckets(), now),
                    });
                }
                Ok(Err(_)) => missing.push(MissingNode {
                    node: label,
                    reason: "error".into(),
                }),
                Err(e) => missing.push(MissingNode {
                    node: label,
                    reason: why(&e).into(),
                }),
            }
        }
        // Peers asked but not answered (the runtime couldn't run the call in time), and members
        // in scope that aren't connected; witnesses keep no history and are never missing.
        for peer in peers.iter().filter(|p| !answered.contains(*p)) {
            let label = self.label_of(peer);
            if !missing.iter().any(|m| m.node == label) {
                missing.push(MissingNode {
                    node: label,
                    reason: "timeout".into(),
                });
            }
        }
        let witnesses = self.cluster.witnesses();
        for m in self.cluster.members().into_iter().filter(|m| {
            !m.connected && self.in_scope(&m.node_id) && !witnesses.contains(&m.node_id)
        }) {
            let label = self.label_of(&m.node_id);
            if !missing.iter().any(|x| x.node == label) {
                missing.push(MissingNode {
                    node: label,
                    reason: "not_connected".into(),
                });
            }
        }
        missing.sort_by(|a, b| a.node.cmp(&b.node));

        // REQ: OBS-015 — the level from the parts, as `health` builds it from its own reads.
        let mut reasons = Vec::new();
        for p in &parts {
            reasons.extend(p.part.reasons.iter().cloned().map(|mut r| {
                r.node = Some(p.label.clone());
                r
            }));
        }
        // The minutes shipped here by nodes that aren't answering count for the whole cluster's
        // view only (a scoped one is about its own nodes).
        let reporting = if self.only.is_none() {
            add_shipped(&mut parts, self.local.as_ref(), &q, now, me, &answered)
        } else {
            parts.len()
        };
        let view = self.local.cluster();
        let slo_settings = self.local.slo_settings();
        let slo = crate::health::slo_reasons_from(
            &slo_settings,
            now,
            &slo_buckets(parts.iter().map(|p| &p.part)),
        );
        let health = crate::health::cluster_health(
            reasons,
            reporting,
            missing.iter().map(|m| m.node.clone()).collect(),
            &view,
            slo,
            wayline_api::time::format_us(now.saturating_mul(1_000_000)),
        );
        let in_scope = self.only.as_ref().map(|o| {
            let mut s: BTreeSet<String> = o.peers.iter().cloned().collect();
            if o.me {
                s.insert(me.clone());
            }
            s
        });
        Ok(wayline_api::health_overview::assemble(Inputs {
            range,
            detail,
            plan,
            now_s: now,
            this_id: me.clone(),
            this_label: self.own_label(),
            parts,
            view,
            health,
            missing,
            thresholds: crate::health_overview::thresholds(),
            slo: slo_settings,
            in_scope,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use wayline_api::Backend as _;
    use wayline_api::health_overview::parts::{OverviewPart, PartQuery};
    use wayline_api::health_overview::{LabelledPart, Plan, Range};

    use super::{add_shipped, why};

    fn labelled(id: &str) -> LabelledPart {
        LabelledPart {
            id: id.into(),
            label: id.into(),
            part: OverviewPart::default(),
        }
    }

    // REQ: CLU-007, OBS-040 (ADR-225) — the minutes shipped here join the overview as one more part
    // without a node: the nodes whose parts arrived (and this one) hold their own minutes and aren't
    // counted twice, a node that didn't answer is counted from its shipped rows, and the number of
    // parts that reported is taken before the extra one (it is no node).
    #[test]
    fn obs_040_shipped_minutes_join_the_overview_for_the_nodes_that_didnt_answer() {
        let mut src = crate::http::tests::sources();
        let db = Arc::new(wayline_store::rollup::Rollups::in_memory().unwrap());
        src.rollups = Some(Arc::clone(&db));
        let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
        let now = api.now_unix_seconds();
        let minute = now - now % 60 - 60;
        let ship = |node: &str, total: u32| {
            let counts = wayline_telemetry::agg::Counts {
                total,
                ..Default::default()
            };
            db.put_shipped(node, &[(minute, wayline_store::rollup::encode(&counts))])
                .unwrap();
        };
        ship("gone-pod", 7);
        ship("live-pod", 100);
        ship("me", 1_000);
        let q = PartQuery {
            plan: Plan::new(Range::Hour, now),
            series: true,
        };
        let answered: BTreeSet<String> = ["live-pod".to_owned()].into();
        let mut parts = vec![labelled("me"), labelled("live-pod")];
        let reporting = add_shipped(&mut parts, &api, &q, now, "me", &answered);
        assert_eq!(reporting, 2, "counted before the extra part");
        assert_eq!(parts.len(), 3);
        let extra = &parts[2];
        assert_eq!((extra.id.as_str(), extra.label.as_str()), ("", "shipped"));
        let at = q.plan.index(minute).unwrap();
        assert_eq!(
            extra.part.series.queries[at], 7,
            "only the node that didn't answer: not live-pod's 100, not this node's own 1000"
        );
        assert_eq!(extra.part.recent.queries, 7);
        // The same node, asked and not answering: its rows count too.
        let mut parts = vec![labelled("me")];
        let reporting = add_shipped(&mut parts, &api, &q, now, "me", &BTreeSet::new());
        assert_eq!(reporting, 1);
        assert_eq!(
            parts[1].part.series.queries[at], 107,
            "gone-pod and live-pod"
        );
        // Nothing shipped by anyone else: no extra part.
        let mut parts = vec![labelled("me")];
        let all: BTreeSet<String> = ["gone-pod".to_owned(), "live-pod".to_owned()].into();
        assert_eq!(add_shipped(&mut parts, &api, &q, now, "me", &all), 1);
        assert_eq!(parts.len(), 1);
    }

    // REQ: CLU-007, OBS-040 (ADR-225) — through `Federated::overview`: the whole cluster's overview
    // counts the minutes a node that isn't answering shipped here (and not this node's own), and
    // an overview scoped to some nodes counts none of them (it is about those nodes).
    #[test]
    fn obs_040_only_the_whole_clusters_overview_counts_shipped_minutes() {
        use std::collections::HashSet;

        use wayline_api::health_overview::Detail;
        use wayline_cluster::net::Cluster;
        use wayline_cluster::node::Identity;

        let mut src = crate::http::tests::sources();
        let db = Arc::new(wayline_store::rollup::Rollups::in_memory().unwrap());
        src.rollups = Some(Arc::clone(&db));
        let api = crate::api_backend::ApiBackend { src: Arc::new(src) };
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::init(
            dir.path(),
            "home",
            vec!["https://127.0.0.1:1".into()],
            "k8s",
        )
        .unwrap();
        let me = id.meta.node_id.clone();
        let now = api.now_unix_seconds();
        let minute = now - now % 60 - 60;
        let ship = |node: &str, total: u32| {
            let counts = wayline_telemetry::agg::Counts {
                total,
                ..Default::default()
            };
            db.put_shipped(node, &[(minute, wayline_store::rollup::encode(&counts))])
                .unwrap();
        };
        ship("gone-pod", 7);
        ship(&me, 1_000);
        let whole = super::Federated::new(Arc::new(api), Cluster::new(id, "0.1.0"));
        let scoped = whole.excluding(&HashSet::new());
        let queries = |f: &super::Federated| {
            f.overview(Range::Hour, Detail::Full)
                .unwrap()
                .signals
                .resolution
                .queries
        };
        assert_eq!(
            queries(&whole),
            queries(&scoped) + 7,
            "the whole cluster adds the 7 of the node that isn't answering, and not this node's \
             own 1,000; the scoped overview adds nothing"
        );
    }

    // REQ: OBS-040, CLU-002 (ADR-225) — a peer's error becomes one of a few fixed reasons: a peer on
    // an older build that doesn't know the read is "older version", never "history missing".
    #[test]
    fn obs_040_a_peer_without_the_read_is_an_older_version() {
        assert_eq!(
            why("bad read: unknown variant `monitoring_parts`, expected one of `timeseries`"),
            "older_version"
        );
        assert_eq!(why("unknown call `api.read`"), "older_version");
        assert_eq!(why("the call timed out"), "timeout");
        assert_eq!(
            why("wasn't kept: the answers held would pass the bytes cluster reads may hold"),
            "too_large"
        );
        assert_eq!(
            why("wasn't asked: too many cluster reads are already waiting"),
            "refused"
        );
        assert_eq!(why("connection reset"), "error");
    }
}
