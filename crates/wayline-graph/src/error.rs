//! What the graph refuses.

use std::fmt;

/// A rejected node, edge, or window.
///
/// REQ: NDI-001, NDI-008 — invalid identifiers and unbounded input fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// A node name was empty after trimming.
    EmptyName,
    /// A node name contained a control character.
    ControlCharacter,
    /// A node identifier was longer than [`crate::MAX_NODE_ID_LEN`].
    NameTooLong,
    /// A node identifier did not have the `kind:name` shape.
    InvalidNodeId,
    /// A node identifier named a kind this version does not know.
    UnknownKind(String),
    /// An edge named a node that is not in the graph.
    UnknownNode(String),
    /// The graph would exceed [`crate::MAX_NODES`].
    TooManyNodes,
    /// The graph would exceed [`crate::MAX_EDGES`].
    TooManyEdges,
    /// An edge expired before it became valid.
    InvalidValidity,
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => f.write_str("a node name is required"),
            Self::ControlCharacter => f.write_str("a node name may not contain control characters"),
            Self::NameTooLong => f.write_str("a node identifier is too long"),
            Self::InvalidNodeId => f.write_str("a node identifier must look like `kind:name`"),
            Self::UnknownKind(kind) => write!(f, "unknown node kind `{kind}`"),
            Self::UnknownNode(node) => write!(f, "node `{node}` is not in the graph"),
            Self::TooManyNodes => f.write_str("the graph has too many nodes"),
            Self::TooManyEdges => f.write_str("the graph has too many edges"),
            Self::InvalidValidity => f.write_str("an edge expires before it becomes valid"),
        }
    }
}

impl std::error::Error for GraphError {}
