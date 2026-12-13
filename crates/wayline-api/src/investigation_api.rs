//! REQ: NDI-005..NDI-009 (ADR-270) — `GET /api/v1/investigations`.
//!
//! The graph is a projection of the query log and the change markers. It is built per request,
//! never on the DNS path, and every hypothesis carries its evidence.

use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use wayline_graph::{
    ChangeEvent, Evidence, FailureSignal, Graph, Hypothesis, Investigation, InvestigationRequest,
    Node, NodeId, NodeKind, Report, Severity, investigate,
};

use crate::model::{Annotation, AnnotationFilter, QueryParams, QueryRow};
use crate::problem::Problem;
use crate::{Shared, blocking, pick, time_param};

/// The most rows an investigation reads.
const MAX_ROWS: usize = 5_000;
/// The most change markers an investigation reads.
const MAX_ANNOTATIONS: usize = 2_000;
/// The most failure signals derived from one read.
const MAX_SIGNALS: usize = 500;
/// A query slower than this is a warning signal, in milliseconds.
const SLOW_MS: f64 = 500.0;
/// The most affected nodes one response lists.
const MAX_VIEW_AFFECTED: usize = 200;
/// The most failing nodes one response lists.
const MAX_VIEW_FAILING: usize = 200;

pub(crate) fn routes(backend: Shared) -> Router {
    Router::new()
        .route("/api/v1/investigations", get(investigate_incident))
        .with_state(backend)
}

/// Parameters for `GET /api/v1/investigations`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct InvestigationParams {
    /// Start: RFC 3339 or relative (default 6 hours ago).
    #[param(example = "-6h")]
    pub from: Option<String>,
    /// End (default now).
    pub to: Option<String>,
    /// `kind:name`, a client address, or a device name. Default: the node with the most failure
    /// signals in the window.
    #[param(example = "service:database")]
    pub subject: Option<String>,
    /// Rows to read from the query log (1–5000, default 1000).
    pub limit: Option<usize>,
    /// `cluster` (default), `site:<name>`, `node:<name or ID>`, or `node:local`.
    pub scope: Option<String>,
}

/// The wire form of one investigation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct InvestigationView {
    pub subject: String,
    pub from_ms: u64,
    pub to_ms: u64,
    pub hypotheses: Vec<HypothesisView>,
    pub report: ReportView,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_nodes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HypothesisView {
    pub change_id: String,
    pub change_at_ms: u64,
    pub score: u8,
    pub statement: String,
    pub affected: Vec<String>,
    pub evidence: Vec<EvidenceView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceView {
    pub id: String,
    pub kind: String,
    pub at_ms: u64,
    pub summary: String,
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReportView {
    pub what_changed: Vec<ChangeLineView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failure_ms: Option<u64>,
    pub affected: Vec<AffectedView>,
    pub failing: Vec<FailingView>,
    pub evidence: Vec<EvidenceView>,
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChangeLineView {
    pub id: String,
    pub at_ms: u64,
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AffectedView {
    pub node: String,
    pub distance: u32,
    pub path: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailingView {
    pub node: String,
    pub count: usize,
    pub worst: String,
    pub first_ms: u64,
    pub last_ms: u64,
    pub summary: String,
}

/// Correlates changes and failures around one subject.
///
/// REQ: NDI-005..NDI-009 (ADR-270). Read-only; needs `viewer`.
#[utoipa::path(get, path = "/api/v1/investigations", tag = "queries",
    params(InvestigationParams),
    responses(
        (status = 200, body = InvestigationView, description = "The ranked hypotheses and the six-section report."),
        (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 503, body = Problem, description = "The query log is off.")
    ))]
pub(crate) async fn investigate_incident(
    State(backend): State<Shared>,
    Query(params): Query<InvestigationParams>,
) -> Result<Json<InvestigationView>, Problem> {
    let backend = pick(&backend, params.scope.as_deref())?;
    let now = backend.now_unix_seconds();
    let from_seconds = time_param(
        params.from.as_deref(),
        now.saturating_sub(6 * 3_600),
        now,
        "from",
    )?;
    let to_seconds = time_param(params.to.as_deref(), now, now, "to")?;
    if from_seconds >= to_seconds {
        return Err(Problem::invalid("`from` must be before `to`")
            .hint("Use a window such as from=-6h&to=now."));
    }
    let limit = params.limit.unwrap_or(1_000).clamp(1, MAX_ROWS);
    let query = QueryParams {
        from: Some(from_seconds.to_string()),
        to: Some(to_seconds.to_string()),
        limit: Some(limit),
        ..QueryParams::default()
    };
    let from_millis = from_seconds.saturating_mul(1_000);
    let to_millis = to_seconds.saturating_mul(1_000);
    let (page, annotations) = blocking(move || {
        let page = backend.queries(
            &query,
            from_millis.saturating_mul(1_000),
            to_millis.saturating_mul(1_000),
            limit,
        )?;
        let filter = AnnotationFilter {
            from_ms: from_millis,
            to_ms: to_millis,
            kinds: Vec::new(),
            limit: MAX_ANNOTATIONS,
        };
        Ok((page, backend.annotations(&filter)))
    })
    .await?;

    let (graph, graph_truncated) = build_graph(&page.items, from_millis);
    let signals = build_signals(&page.items);
    let changes = build_changes(&annotations, from_millis);
    let subject = resolve_subject(params.subject.as_deref(), &signals, &page.items)?;
    let request = InvestigationRequest::new(subject, from_millis, to_millis, changes, signals);
    let investigation = investigate(&graph, &request);
    Ok(Json(view(
        &investigation,
        page.missing_nodes,
        graph_truncated,
    )))
}

pub(crate) fn build_graph(rows: &[QueryRow], from_ms: u64) -> (Graph, bool) {
    let mut graph = Graph::new();
    let mut truncated = false;
    for row in rows {
        let Some((device, device_kind, device_label)) = device(row) else {
            continue;
        };
        let domain = row.name.trim();
        if domain.is_empty() {
            continue;
        }
        let Ok(domain_id) = NodeId::new(NodeKind::Domain, domain) else {
            continue;
        };
        if graph
            .add_node(Node {
                id: device.clone(),
                kind: device_kind,
                label: device_label,
            })
            .is_err()
            || graph
                .add_node(Node {
                    id: domain_id.clone(),
                    kind: NodeKind::Domain,
                    label: domain.to_owned(),
                })
                .is_err()
        {
            truncated = true;
            continue;
        }
        if graph
            .add_edge(wayline_graph::Edge {
                from: device,
                to: domain_id.clone(),
                kind: wayline_graph::EdgeKind::ResolvesTo,
                provenance: wayline_graph::Provenance::Observed,
                confidence: wayline_graph::Confidence::new(90),
                valid_from_ms: from_ms,
                valid_to_ms: None,
            })
            .is_err()
        {
            truncated = true;
        }
        let Some(upstream) = row
            .upstream
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let Ok(upstream_id) = NodeId::new(NodeKind::Upstream, upstream) else {
            continue;
        };
        if graph
            .add_node(Node {
                id: upstream_id.clone(),
                kind: NodeKind::Upstream,
                label: upstream.to_owned(),
            })
            .is_err()
            || graph
                .add_edge(wayline_graph::Edge {
                    from: domain_id,
                    to: upstream_id,
                    kind: wayline_graph::EdgeKind::AnsweredBy,
                    provenance: wayline_graph::Provenance::Observed,
                    confidence: wayline_graph::Confidence::new(80),
                    valid_from_ms: from_ms,
                    valid_to_ms: None,
                })
                .is_err()
        {
            truncated = true;
        }
    }
    (graph, truncated)
}

fn device(row: &QueryRow) -> Option<(NodeId, NodeKind, String)> {
    let label = row
        .client_name
        .as_deref()
        .unwrap_or(row.client.as_str())
        .trim();
    if label.is_empty() {
        return None;
    }
    let kind = if label.contains('/') {
        NodeKind::Workload
    } else {
        NodeKind::Device
    };
    NodeId::new(kind, label)
        .ok()
        .map(|id| (id, kind, label.to_owned()))
}

fn build_signals(rows: &[QueryRow]) -> Vec<FailureSignal> {
    let mut signals = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(severity) = failure_severity(row) else {
            continue;
        };
        let Some((node, _, _)) = device(row) else {
            continue;
        };
        signals.push(FailureSignal {
            id: format!("query:{index}"),
            at_ms: row.ts_unix_micros / 1_000,
            node,
            kind: row.rcode.clone().unwrap_or_else(|| "slow".to_owned()),
            severity,
            summary: format!(
                "{} {} ({} ms)",
                row.name,
                row.rcode.as_deref().unwrap_or("slow"),
                row.total_ms
            ),
        });
        if signals.len() >= MAX_SIGNALS {
            break;
        }
    }
    signals
}

fn failure_severity(row: &QueryRow) -> Option<Severity> {
    let rcode = row.rcode.as_deref().unwrap_or_default();
    if ["SERVFAIL", "REFUSED", "FORMERR", "NOTIMP"]
        .iter()
        .any(|code| rcode.eq_ignore_ascii_case(code))
    {
        return Some(Severity::Error);
    }
    (row.total_ms >= SLOW_MS).then_some(Severity::Warning)
}

fn build_changes(annotations: &[Annotation], from_ms: u64) -> Vec<ChangeEvent> {
    annotations
        .iter()
        .filter(|annotation| annotation.t_unix_ms >= from_ms)
        .map(|annotation| {
            let mut subjects = Vec::new();
            if let Some(upstream) = annotation
                .upstream
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                && let Ok(id) = NodeId::new(NodeKind::Upstream, upstream)
            {
                subjects.push(id);
            }
            ChangeEvent {
                id: format!("annotation:{}:{}", annotation.t_unix_ms, annotation.kind),
                at_ms: annotation.t_unix_ms,
                kind: annotation.kind.clone(),
                summary: annotation.summary.clone(),
                actor: annotation.actor.clone(),
                source: annotation.source.clone(),
                subjects,
            }
        })
        .collect()
}

fn resolve_subject(
    requested: Option<&str>,
    signals: &[FailureSignal],
    rows: &[QueryRow],
) -> Result<NodeId, Problem> {
    if let Some(text) = requested.map(str::trim).filter(|text| !text.is_empty()) {
        if let Ok(id) = NodeId::parse(text) {
            return Ok(id);
        }
        return NodeId::new(NodeKind::Device, text).map_err(|error| {
            Problem::invalid(format!("`subject`: {error}"))
                .hint("Use `kind:name`, a client address, or a device name.")
        });
    }
    let mut counts: BTreeMap<NodeId, usize> = BTreeMap::new();
    for signal in signals {
        *counts.entry(signal.node.clone()).or_default() += 1;
    }
    if let Some((node, _)) = counts
        .into_iter()
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| right.0.cmp(&left.0)))
    {
        return Ok(node);
    }
    for row in rows {
        if let Some((node, _, _)) = device(row) {
            return Ok(node);
        }
    }
    Err(
        Problem::invalid("`subject`: no failure signal or query in the window")
            .hint("Widen the window or name a subject explicitly."),
    )
}

fn view(
    investigation: &Investigation,
    missing_nodes: Vec<String>,
    graph_truncated: bool,
) -> InvestigationView {
    let mut truncated = investigation.truncated || graph_truncated;
    let mut report = report_view(&investigation.report);
    if report.affected.len() > MAX_VIEW_AFFECTED {
        report.affected.truncate(MAX_VIEW_AFFECTED);
        truncated = true;
    }
    if report.failing.len() > MAX_VIEW_FAILING {
        report.failing.truncate(MAX_VIEW_FAILING);
        truncated = true;
    }
    InvestigationView {
        subject: investigation.subject.to_string(),
        from_ms: investigation.from_ms,
        to_ms: investigation.to_ms,
        hypotheses: investigation
            .hypotheses
            .iter()
            .map(hypothesis_view)
            .collect(),
        report,
        truncated,
        missing_nodes,
    }
}

fn hypothesis_view(hypothesis: &Hypothesis) -> HypothesisView {
    HypothesisView {
        change_id: hypothesis.change_id.clone(),
        change_at_ms: hypothesis.change_at_ms,
        score: hypothesis.score,
        statement: hypothesis.statement.clone(),
        affected: hypothesis
            .affected
            .iter()
            .map(ToString::to_string)
            .collect(),
        evidence: hypothesis.evidence.iter().map(evidence_view).collect(),
    }
}

fn evidence_view(evidence: &Evidence) -> EvidenceView {
    EvidenceView {
        id: evidence.id.clone(),
        kind: evidence.kind.as_str().to_owned(),
        at_ms: evidence.at_ms,
        summary: evidence.summary.clone(),
        reference: evidence.reference.clone(),
    }
}

fn report_view(report: &Report) -> ReportView {
    ReportView {
        what_changed: report
            .what_changed
            .iter()
            .map(|change| ChangeLineView {
                id: change.id.clone(),
                at_ms: change.at_ms,
                kind: change.kind.clone(),
                summary: change.summary.clone(),
                actor: change.actor.clone(),
                source: change.source.clone(),
            })
            .collect(),
        first_failure_ms: report.first_failure_ms,
        affected: report
            .affected
            .iter()
            .map(|hit| AffectedView {
                node: hit.node.to_string(),
                distance: hit.distance,
                path: hit.path.iter().map(ToString::to_string).collect(),
            })
            .collect(),
        failing: report
            .failing
            .iter()
            .map(|node| FailingView {
                node: node.node.to_string(),
                count: node.count,
                worst: node.worst.as_str().to_owned(),
                first_ms: node.first_ms,
                last_ms: node.last_ms,
                summary: node.summary.clone(),
            })
            .collect(),
        evidence: report.evidence.iter().map(evidence_view).collect(),
        actions: report.actions.clone(),
        note: report.note.clone(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)] // test helpers

    use super::*;

    const FROM_MS: u64 = 1_000_000;

    fn row(name: &str, rcode: &str, total_ms: f64) -> QueryRow {
        QueryRow {
            time: "2026-12-11T21:00:00.000Z".to_owned(),
            ts_unix_micros: FROM_MS.saturating_mul(1_000).saturating_add(500_000),
            client: "192.168.1.10".to_owned(),
            client_name: None,
            by_client_id: false,
            group: None,
            name: name.to_owned(),
            qtype: "A".to_owned(),
            status: "forwarded".to_owned(),
            rcode: Some(rcode.to_owned()),
            proto: "udp".to_owned(),
            list: None,
            rule: None,
            upstream: Some("cloudflare".to_owned()),
            total_ms,
            upstream_ms: total_ms,
            response_bytes: 60,
            answers: 1,
            node: None,
        }
    }

    fn annotation() -> Annotation {
        Annotation {
            t: "2026-12-11T21:00:00.000Z".to_owned(),
            t_unix_ms: FROM_MS.saturating_add(100),
            kind: "config.applied".to_owned(),
            summary: "configuration 7 applied (gitops)".to_owned(),
            upstream: Some("cloudflare".to_owned()),
            ..Annotation::default()
        }
    }

    #[test]
    fn ndi_007_the_api_builds_a_report_from_rows_and_markers() {
        let rows = vec![
            row("api.example.com", "SERVFAIL", 12.0),
            row("cdn.example.com", "NOERROR", 900.0),
        ];
        let (graph, truncated) = build_graph(&rows, FROM_MS);
        assert!(!truncated);
        assert_eq!(graph.node_count(), 4);
        assert_eq!(graph.edge_count(), 4);

        let signals = build_signals(&rows);
        assert_eq!(signals.len(), 2);
        assert_eq!(signals[0].severity, Severity::Error);
        assert_eq!(signals[1].severity, Severity::Warning);

        let changes = build_changes(&[annotation()], FROM_MS);
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].subjects,
            vec![NodeId::new(NodeKind::Upstream, "cloudflare").expect("upstream")]
        );

        let subject =
            resolve_subject(Some("upstream:cloudflare"), &signals, &rows).expect("subject");
        let request =
            InvestigationRequest::new(subject, FROM_MS, FROM_MS + 2_000_000, changes, signals);
        let investigation = investigate(&graph, &request);
        let view = view(&investigation, Vec::new(), truncated);

        assert_eq!(view.subject, "upstream:cloudflare");
        assert_eq!(view.hypotheses.len(), 1);
        assert_eq!(view.hypotheses[0].score, 100);
        assert_eq!(view.report.failing.len(), 1);
        assert_eq!(view.report.affected.len(), 3);
        assert_eq!(view.report.evidence.len(), 2);
    }

    #[test]
    fn ndi_005_the_default_subject_is_the_failing_node() {
        let rows = vec![row("api.example.com", "SERVFAIL", 12.0)];
        let signals = build_signals(&rows);
        let subject = resolve_subject(None, &signals, &rows).expect("subject");
        assert_eq!(
            subject,
            NodeId::new(NodeKind::Device, "192.168.1.10").expect("device")
        );
    }

    #[test]
    fn ndi_005_an_empty_window_names_what_is_missing() {
        let error = resolve_subject(None, &[], &[]).expect_err("no subject");
        assert!(error.detail.contains("no failure signal or query"));
    }
}
