//! REQ: NDI-001..NDI-004, NDI-008, NDI-009 (ADR-270) — `GET /api/v1/graph`.
//!
//! The same observed graph the investigation reads, exposed for the UI's context panel and for
//! agents. Read-only, bounded, and deterministic; nothing here runs on the DNS path.

use std::collections::{BTreeSet, VecDeque};

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use wayline_graph::{Graph, NodeId, NodeKind};

use crate::investigation_api::build_graph;
use crate::model::QueryParams;
use crate::problem::Problem;
use crate::{Shared, blocking, pick, time_param};

/// The most rows a graph read uses.
const MAX_ROWS: usize = 5_000;
/// The most nodes one response lists.
const MAX_VIEW_NODES: usize = 500;
/// The deepest neighborhood a request may ask for.
const MAX_DEPTH: u32 = 5;

pub(crate) fn routes(backend: Shared) -> Router {
    Router::new()
        .route("/api/v1/graph", get(graph_view))
        .with_state(backend)
}

/// Parameters for `GET /api/v1/graph`.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GraphParams {
    /// Start of the window the graph is built from: RFC 3339 or relative (default 6 hours ago).
    #[param(example = "-6h")]
    pub from: Option<String>,
    /// End of the window (default now).
    pub to: Option<String>,
    /// `kind:name`, a client address, or a device name. Without one, the whole graph is returned.
    #[param(example = "service:database")]
    pub subject: Option<String>,
    /// How many hops around the subject (1–5, default 2).
    pub depth: Option<u32>,
    /// Rows to read from the query log (1–5000, default 1000).
    pub limit: Option<usize>,
    /// `cluster` (default), `site:<name>`, `node:<name or ID>`, or `node:local`.
    pub scope: Option<String>,
    /// Reconstruct the graph as it stood at this instant (default: the end of the window).
    #[param(example = "-30m")]
    pub at: Option<String>,
}

/// One node on the wire.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GraphNodeView {
    pub id: String,
    pub kind: String,
    pub label: String,
}

/// One edge on the wire. Direction is dependent → dependency.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdgeView {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub provenance: String,
    pub confidence: u8,
    pub valid_from_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to_ms: Option<u64>,
}

/// The graph around one subject, or the whole bounded graph.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct GraphView {
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub nodes: Vec<GraphNodeView>,
    pub edges: Vec<GraphEdgeView>,
    pub truncated: bool,
}

/// The observed graph around one subject, or the whole bounded graph.
///
/// REQ: NDI-001..NDI-004, NDI-008, NDI-009 (ADR-270). Read-only; needs `viewer`.
#[utoipa::path(get, path = "/api/v1/graph", tag = "queries",
    params(GraphParams),
    responses(
        (status = 200, body = GraphView, description = "Nodes and edges at the requested instant."),
        (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 404, body = Problem, description = "The subject is not in the graph for this window."),
        (status = 503, body = Problem, description = "The query log is off.")
    ))]
pub async fn graph_view(
    State(backend): State<Shared>,
    Query(params): Query<GraphParams>,
) -> Result<Json<GraphView>, Problem> {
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
    let at_seconds = time_param(params.at.as_deref(), to_seconds, now, "at")?;
    if at_seconds < from_seconds || at_seconds > to_seconds {
        return Err(Problem::invalid("`at` must be inside the window")
            .hint("Use an instant between `from` and `to`."));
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
    let at_millis = at_seconds.saturating_mul(1_000);
    let page = blocking(move || {
        backend.queries(
            &query,
            from_millis.saturating_mul(1_000),
            to_millis.saturating_mul(1_000),
            limit,
        )
    })
    .await?;

    let (graph, graph_truncated) = build_graph(&page.items, from_millis);
    let graph = graph.snapshot_at(at_millis);
    let depth = params.depth.unwrap_or(2).clamp(1, MAX_DEPTH);
    let (keep, subject) = subject_scope(&graph, params.subject.as_deref(), depth)?;
    let (nodes, nodes_truncated) = nodes_view(&graph, keep.as_ref());
    let (edges, edges_truncated) = edges_view(&graph, keep.as_ref());

    Ok(Json(GraphView {
        at_ms: at_millis,
        subject,
        nodes,
        edges,
        truncated: graph_truncated || nodes_truncated || edges_truncated,
    }))
}

fn subject_scope(
    graph: &Graph,
    requested: Option<&str>,
    depth: u32,
) -> Result<(Option<BTreeSet<NodeId>>, Option<String>), Problem> {
    let Some(text) = requested.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok((None, None));
    };
    let id = parse_subject(text)?;
    if graph.node(&id).is_none() {
        return Err(
            Problem::not_found(format!("`subject`: {id} is not in the graph"))
                .hint("Widen the window, or use a subject that queried a name in it."),
        );
    }
    Ok((Some(neighborhood(graph, &id, depth)), Some(id.to_string())))
}

fn nodes_view(graph: &Graph, keep: Option<&BTreeSet<NodeId>>) -> (Vec<GraphNodeView>, bool) {
    let mut nodes = Vec::new();
    for node in graph.nodes() {
        if keep.is_some_and(|set| !set.contains(&node.id)) {
            continue;
        }
        if nodes.len() == MAX_VIEW_NODES {
            return (nodes, true);
        }
        nodes.push(GraphNodeView {
            id: node.id.to_string(),
            kind: node.kind.as_str().to_owned(),
            label: node.label.clone(),
        });
    }
    (nodes, false)
}

fn edges_view(graph: &Graph, keep: Option<&BTreeSet<NodeId>>) -> (Vec<GraphEdgeView>, bool) {
    let mut edges = Vec::new();
    for edge in graph.edges() {
        if keep.is_some_and(|set| !set.contains(&edge.from) || !set.contains(&edge.to)) {
            continue;
        }
        if edges.len() == MAX_VIEW_NODES {
            return (edges, true);
        }
        edges.push(GraphEdgeView {
            from: edge.from.to_string(),
            to: edge.to.to_string(),
            kind: edge.kind.as_str().to_owned(),
            provenance: edge.provenance.as_str().to_owned(),
            confidence: edge.confidence.get(),
            valid_from_ms: edge.valid_from_ms,
            valid_to_ms: edge.valid_to_ms,
        });
    }
    (edges, false)
}

fn parse_subject(text: &str) -> Result<NodeId, Problem> {
    if let Ok(id) = NodeId::parse(text) {
        return Ok(id);
    }
    NodeId::new(NodeKind::Device, text).map_err(|error| {
        Problem::invalid(format!("`subject`: {error}"))
            .hint("Use `kind:name`, a client address, or a device name.")
    })
}

/// Every node within `depth` hops of `subject`, in both directions.
fn neighborhood(graph: &Graph, subject: &NodeId, depth: u32) -> BTreeSet<NodeId> {
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from([(subject.clone(), 0_u32)]);
    seen.insert(subject.clone());
    while let Some((node, distance)) = queue.pop_front() {
        if distance == depth {
            continue;
        }
        for edge in graph.edges() {
            let next = if edge.from == node {
                Some(&edge.to)
            } else if edge.to == node {
                Some(&edge.from)
            } else {
                None
            };
            if let Some(next) = next
                && seen.insert(next.clone())
            {
                queue.push_back((next.clone(), distance + 1));
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)] // test helpers

    use super::*;
    use wayline_graph::{Confidence, Edge, EdgeKind, Node, Provenance};

    fn node(kind: NodeKind, name: &str) -> NodeId {
        NodeId::new(kind, name).expect("node")
    }

    fn graph() -> Graph {
        let mut graph = Graph::new();
        let device = node(NodeKind::Device, "192.168.1.10");
        let service = node(NodeKind::Service, "database");
        let domain = node(NodeKind::Domain, "api.example.com");
        for (id, kind) in [
            (device.clone(), NodeKind::Device),
            (service.clone(), NodeKind::Service),
            (domain.clone(), NodeKind::Domain),
        ] {
            graph
                .add_node(Node {
                    label: id.to_string(),
                    id,
                    kind,
                })
                .expect("node");
        }
        graph
            .add_edge(Edge {
                from: device,
                to: domain.clone(),
                kind: EdgeKind::ResolvesTo,
                provenance: Provenance::Observed,
                confidence: Confidence::new(90),
                valid_from_ms: 1_000,
                valid_to_ms: None,
            })
            .expect("edge");
        graph
            .add_edge(Edge {
                from: service,
                to: domain,
                kind: EdgeKind::Calls,
                provenance: Provenance::Declared,
                confidence: Confidence::new(100),
                valid_from_ms: 1_000,
                valid_to_ms: None,
            })
            .expect("edge");
        graph
    }

    #[test]
    fn ndi_004_the_neighborhood_walks_both_directions() {
        let graph = graph();
        let seen = neighborhood(&graph, &node(NodeKind::Domain, "api.example.com"), 1);
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn ndi_004_depth_zero_keeps_only_the_subject() {
        let graph = graph();
        let seen = neighborhood(&graph, &node(NodeKind::Service, "database"), 0);
        assert_eq!(seen.len(), 1);
    }

    #[test]
    fn ndi_003_a_snapshot_hides_edges_that_start_later() {
        let mut graph = graph();
        let later = node(NodeKind::Device, "192.168.1.20");
        graph
            .add_node(Node {
                label: "later".to_owned(),
                id: later.clone(),
                kind: NodeKind::Device,
            })
            .expect("node");
        graph
            .add_edge(Edge {
                from: later,
                to: node(NodeKind::Domain, "api.example.com"),
                kind: EdgeKind::ResolvesTo,
                provenance: Provenance::Observed,
                confidence: Confidence::new(90),
                valid_from_ms: 5_000,
                valid_to_ms: None,
            })
            .expect("edge");
        assert_eq!(graph.snapshot_at(2_000).edge_count(), 2);
        assert_eq!(graph.snapshot_at(6_000).edge_count(), 3);
    }
}
