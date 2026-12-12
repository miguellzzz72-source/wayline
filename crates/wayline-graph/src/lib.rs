//! Dependency graph, blast radius, and evidence-first incident correlation.
//!
//! Part of Wayline. See `spec/14-network-dependency-intelligence.md` and ADR-270.
//!
//! REQ: NDI-001..NDI-010 — the graph is a per-request projection built from bounded
//! observations. Nothing here performs I/O, and nothing here runs on the DNS query path.

// REQ: NFR-003 — no unsafe outside wayline-net.
#![forbid(unsafe_code)]

mod error;
mod graph;
mod investigate;
mod model;

pub use error::GraphError;
pub use graph::{
    AffectedNode, BlastRadius, Graph, MAX_BLAST_NODES, MAX_DEPTH, MAX_EDGES, MAX_NODES,
};
pub use investigate::{
    ChangeEvent, ChangeLine, Evidence, EvidenceKind, FailingNode, FailureSignal, Hypothesis,
    Investigation, InvestigationRequest, MAX_CHANGES, MAX_HYPOTHESES, MAX_SIGNALS, Report,
    Severity, investigate,
};
pub use model::{Confidence, Edge, EdgeKind, MAX_NODE_ID_LEN, Node, NodeId, NodeKind, Provenance};
