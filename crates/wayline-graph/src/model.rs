//! The graph's nouns: nodes, edges, provenance, and confidence.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::GraphError;

/// The longest identifier the graph accepts, in bytes.
///
/// REQ: NDI-008 — a bound before allocation, not after.
pub const MAX_NODE_ID_LEN: usize = 256;

/// What a node is.
///
/// REQ: NDI-001.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Device,
    Domain,
    Service,
    Workload,
    Upstream,
    Provider,
}

impl NodeKind {
    /// The prefix used in a [`NodeId`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Domain => "domain",
            Self::Service => "service",
            Self::Workload => "workload",
            Self::Upstream => "upstream",
            Self::Provider => "provider",
        }
    }

    /// Reads the prefix of a [`NodeId`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "device" => Some(Self::Device),
            "domain" => Some(Self::Domain),
            "service" => Some(Self::Service),
            "workload" => Some(Self::Workload),
            "upstream" => Some(Self::Upstream),
            "provider" => Some(Self::Provider),
            _ => None,
        }
    }
}

/// A stable node identifier: `kind:name`.
///
/// REQ: NDI-001 — the identifier is the identity; labels may change.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(String);

impl NodeId {
    /// Builds an identifier from a kind and a name.
    ///
    /// # Errors
    /// Empty names, control characters, and identifiers over [`MAX_NODE_ID_LEN`] are refused.
    pub fn new(kind: NodeKind, name: &str) -> Result<Self, GraphError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(GraphError::EmptyName);
        }
        if name.chars().any(char::is_control) {
            return Err(GraphError::ControlCharacter);
        }
        let id = format!("{}:{name}", kind.as_str());
        if id.len() > MAX_NODE_ID_LEN {
            return Err(GraphError::NameTooLong);
        }
        Ok(Self(id))
    }

    /// Reads an identifier written as `kind:name`.
    ///
    /// # Errors
    /// A missing colon, an unknown kind, an empty name, a control character, or an identifier
    /// over [`MAX_NODE_ID_LEN`] is refused.
    pub fn parse(text: &str) -> Result<Self, GraphError> {
        if text.len() > MAX_NODE_ID_LEN {
            return Err(GraphError::NameTooLong);
        }
        let (kind, name) = text.split_once(':').ok_or(GraphError::InvalidNodeId)?;
        let kind = NodeKind::parse(kind).ok_or_else(|| GraphError::UnknownKind(kind.to_owned()))?;
        if name.trim().is_empty() {
            return Err(GraphError::EmptyName);
        }
        if name.chars().any(char::is_control) {
            return Err(GraphError::ControlCharacter);
        }
        Self::new(kind, name)
    }

    /// The identifier as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The kind encoded in the prefix, when this version knows it.
    #[must_use]
    pub fn kind(&self) -> Option<NodeKind> {
        self.0
            .split_once(':')
            .and_then(|(kind, _)| NodeKind::parse(kind))
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One node in the dependency graph.
///
/// REQ: NDI-001.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub id: NodeId,
    pub kind: NodeKind,
    pub label: String,
}

impl Node {
    /// Builds a node, deriving its identifier from `kind` and `name`.
    ///
    /// # Errors
    /// The same rules as [`NodeId::new`].
    pub fn new(kind: NodeKind, name: &str, label: &str) -> Result<Self, GraphError> {
        let id = NodeId::new(kind, name)?;
        let label = if label.trim().is_empty() {
            name.trim().to_owned()
        } else {
            label.trim().to_owned()
        };
        Ok(Self { id, kind, label })
    }
}

/// How strongly a relationship is known.
///
/// REQ: NDI-002 — declared outranks observed, which outranks inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    Inferred,
    Observed,
    Declared,
}

impl Provenance {
    /// A stable strength: declared 3, observed 2, inferred 1.
    #[must_use]
    pub const fn strength(self) -> u8 {
        match self {
            Self::Inferred => 1,
            Self::Observed => 2,
            Self::Declared => 3,
        }
    }

    /// The word used on the wire and in the UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inferred => "inferred",
            Self::Observed => "observed",
            Self::Declared => "declared",
        }
    }
}

/// An explicit strength from 0 to 100.
///
/// This is not a probability. It is a reviewable number whose floor and ceiling are set by
/// [`Provenance`].
///
/// REQ: NDI-002.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Confidence(u8);

impl Confidence {
    /// Clamps to 100 rather than panicking on a bad caller.
    #[must_use]
    pub const fn new(value: u8) -> Self {
        Self(if value > 100 { 100 } else { value })
    }

    /// The number as written.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

/// What an edge means.
///
/// REQ: NDI-001.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    /// A device or service looks a name up.
    ResolvesTo,
    /// One service calls another.
    Calls,
    /// A generic dependency.
    DependsOn,
    /// A workload runs on a node or provider.
    Hosts,
    /// A name is answered by an upstream.
    AnsweredBy,
    /// A change touched a node.
    ChangedBy,
}

impl EdgeKind {
    /// The word used on the wire and in the UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResolvesTo => "resolves_to",
            Self::Calls => "calls",
            Self::DependsOn => "depends_on",
            Self::Hosts => "hosts",
            Self::AnsweredBy => "answered_by",
            Self::ChangedBy => "changed_by",
        }
    }
}

/// One relationship. Direction is **dependent → dependency**.
///
/// REQ: NDI-002, NDI-003.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edge {
    pub from: NodeId,
    pub to: NodeId,
    pub kind: EdgeKind,
    pub provenance: Provenance,
    pub confidence: Confidence,
    pub valid_from_ms: u64,
    pub valid_to_ms: Option<u64>,
}

impl Edge {
    /// Builds an edge and checks its validity window.
    ///
    /// # Errors
    /// [`GraphError::InvalidValidity`] when `valid_to_ms` is before `valid_from_ms`.
    pub fn new(
        from: NodeId,
        to: NodeId,
        kind: EdgeKind,
        provenance: Provenance,
        confidence: Confidence,
        valid_from_ms: u64,
        valid_to_ms: Option<u64>,
    ) -> Result<Self, GraphError> {
        if valid_to_ms.is_some_and(|end| end < valid_from_ms) {
            return Err(GraphError::InvalidValidity);
        }
        Ok(Self {
            from,
            to,
            kind,
            provenance,
            confidence,
            valid_from_ms,
            valid_to_ms,
        })
    }

    /// Whether this edge is in force at `at_ms`.
    #[must_use]
    pub fn is_valid_at(&self, at_ms: u64) -> bool {
        at_ms >= self.valid_from_ms && self.valid_to_ms.is_none_or(|end| at_ms < end)
    }

    /// The pair used to choose the stronger of two observations of the same relationship.
    #[must_use]
    pub fn rank(&self) -> (u8, u8) {
        (self.provenance.strength(), self.confidence.get())
    }
}
