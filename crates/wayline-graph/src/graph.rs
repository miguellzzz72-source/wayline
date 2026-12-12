//! The graph and its bounded reverse traversal.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::error::GraphError;
use crate::model::{Edge, EdgeKind, Node, NodeId};

/// The most nodes a graph keeps.
///
/// REQ: NDI-008.
pub const MAX_NODES: usize = 10_000;
/// The most edges a graph keeps.
///
/// REQ: NDI-008.
pub const MAX_EDGES: usize = 50_000;
/// The most dependents a blast radius returns.
///
/// REQ: NDI-004, NDI-008.
pub const MAX_BLAST_NODES: usize = 5_000;
/// The deepest path a blast radius follows.
///
/// REQ: NDI-004 — a cycle or a pathological chain cannot run forever.
pub const MAX_DEPTH: u32 = 32;

type EdgeKey = (NodeId, NodeId, EdgeKind);

/// One dependent reached from a failed node.
///
/// REQ: NDI-004.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedNode {
    pub node: NodeId,
    /// How many edges away from the failed node.
    pub distance: u32,
    /// The path from the failed node to this one, inclusive.
    pub path: Vec<NodeId>,
}

/// What a failure reaches.
///
/// REQ: NDI-004.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlastRadius {
    pub failed: NodeId,
    pub at_ms: u64,
    /// Direct dependents first, then by [`NodeId`].
    pub affected: Vec<AffectedNode>,
    /// The traversal hit [`MAX_BLAST_NODES`] and stopped.
    pub truncated: bool,
}

/// A deterministic dependency graph.
///
/// Edges point from the dependent to the dependency. A blast radius therefore walks incoming
/// edges: everything that can reach the failed node.
///
/// REQ: NDI-001..NDI-004, NDI-008, NDI-009.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graph {
    nodes: BTreeMap<NodeId, Node>,
    edges: BTreeMap<EdgeKey, Edge>,
}

impl Graph {
    /// An empty graph.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a node, or refreshes its label when it is already present.
    ///
    /// # Errors
    /// [`GraphError::TooManyNodes`] when a new node would exceed [`MAX_NODES`].
    pub fn add_node(&mut self, node: Node) -> Result<(), GraphError> {
        if let Some(existing) = self.nodes.get_mut(&node.id) {
            existing.kind = node.kind;
            if !node.label.trim().is_empty() {
                existing.label = node.label;
            }
            return Ok(());
        }
        if self.nodes.len() >= MAX_NODES {
            return Err(GraphError::TooManyNodes);
        }
        self.nodes.insert(node.id.clone(), node);
        Ok(())
    }

    /// Adds an edge, merging repeated observations of the same relationship.
    ///
    /// The strongest provenance wins, then the highest confidence. The validity window grows to
    /// cover every observation: the earliest start and the latest end (or open-ended when any
    /// observation is open-ended).
    ///
    /// # Errors
    /// [`GraphError::UnknownNode`] when either endpoint is absent, or
    /// [`GraphError::TooManyEdges`] when a new edge would exceed [`MAX_EDGES`].
    pub fn add_edge(&mut self, edge: Edge) -> Result<(), GraphError> {
        if !self.nodes.contains_key(&edge.from) {
            return Err(GraphError::UnknownNode(edge.from.to_string()));
        }
        if !self.nodes.contains_key(&edge.to) {
            return Err(GraphError::UnknownNode(edge.to.to_string()));
        }
        let key = (edge.from.clone(), edge.to.clone(), edge.kind);
        if let Some(existing) = self.edges.get_mut(&key) {
            if edge.rank() > existing.rank() {
                existing.provenance = edge.provenance;
                existing.confidence = edge.confidence;
            }
            existing.valid_from_ms = existing.valid_from_ms.min(edge.valid_from_ms);
            existing.valid_to_ms = match (existing.valid_to_ms, edge.valid_to_ms) {
                (Some(left), Some(right)) => Some(left.max(right)),
                _ => None,
            };
            return Ok(());
        }
        if self.edges.len() >= MAX_EDGES {
            return Err(GraphError::TooManyEdges);
        }
        self.edges.insert(key, edge);
        Ok(())
    }

    /// The node with this identifier.
    #[must_use]
    pub fn node(&self, id: &NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    /// Every node, in identifier order.
    pub fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Every edge, in `(from, to, kind)` order.
    pub fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.edges.values()
    }

    /// How many nodes the graph holds.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// How many edges the graph holds.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// The edges in force at `at_ms`, in `(from, to, kind)` order.
    pub fn valid_edges_at(&self, at_ms: u64) -> impl Iterator<Item = &Edge> {
        self.edges
            .values()
            .filter(move |edge| edge.is_valid_at(at_ms))
    }

    /// A graph with every node and only the edges in force at `at_ms`.
    ///
    /// REQ: NDI-003, NDI-009.
    #[must_use]
    pub fn snapshot_at(&self, at_ms: u64) -> Self {
        let mut snapshot = Self {
            nodes: self.nodes.clone(),
            edges: BTreeMap::new(),
        };
        for edge in self.valid_edges_at(at_ms) {
            snapshot.edges.insert(
                (edge.from.clone(), edge.to.clone(), edge.kind),
                edge.clone(),
            );
        }
        snapshot
    }

    /// Everything that depends on `failed`, directly or transitively.
    ///
    /// REQ: NDI-004, NDI-008, NDI-009.
    #[must_use]
    pub fn blast_radius(&self, failed: &NodeId, at_ms: u64) -> BlastRadius {
        let mut reverse: BTreeMap<&NodeId, Vec<&Edge>> = BTreeMap::new();
        for edge in self.valid_edges_at(at_ms) {
            reverse.entry(&edge.to).or_default().push(edge);
        }
        for edges in reverse.values_mut() {
            edges.sort_by(|left, right| left.from.cmp(&right.from));
        }

        let mut affected = Vec::new();
        let mut seen = BTreeSet::new();
        seen.insert(failed.clone());
        let mut queue = VecDeque::new();
        queue.push_back((failed.clone(), 0_u32, vec![failed.clone()]));
        let mut truncated = false;

        'walk: while let Some((current, distance, path)) = queue.pop_front() {
            let Some(edges) = reverse.get(&current) else {
                continue;
            };
            for edge in edges {
                if !seen.insert(edge.from.clone()) {
                    continue;
                }
                let next_distance = distance.saturating_add(1);
                if next_distance > MAX_DEPTH {
                    truncated = true;
                    continue;
                }
                let mut next_path = path.clone();
                next_path.push(edge.from.clone());
                affected.push(AffectedNode {
                    node: edge.from.clone(),
                    distance: next_distance,
                    path: next_path.clone(),
                });
                if affected.len() >= MAX_BLAST_NODES {
                    truncated = true;
                    break 'walk;
                }
                queue.push_back((edge.from.clone(), next_distance, next_path));
            }
        }

        affected.sort_by(|left, right| {
            left.distance
                .cmp(&right.distance)
                .then_with(|| left.node.cmp(&right.node))
        });
        BlastRadius {
            failed: failed.clone(),
            at_ms,
            affected,
            truncated,
        }
    }
}
