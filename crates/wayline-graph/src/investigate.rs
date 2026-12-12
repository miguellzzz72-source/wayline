//! Evidence-first correlation of changes and failures.
//!
//! REQ: NDI-005..NDI-009 — the score is a rule, the evidence is a record, and the output is
//! deterministic.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::graph::Graph;
use crate::model::NodeId;

/// The most change events one investigation reads.
///
/// REQ: NDI-008.
pub const MAX_CHANGES: usize = 1_000;
/// The most failure signals one investigation reads.
///
/// REQ: NDI-008.
pub const MAX_SIGNALS: usize = 5_000;
/// The most hypotheses a report keeps.
///
/// REQ: NDI-005, NDI-008.
pub const MAX_HYPOTHESES: usize = 5;
/// A hypothesis below this score is noise, not an answer.
const MIN_SCORE: u8 = 50;
/// The most change lines a report lists.
const MAX_REPORT_CHANGES: usize = 20;

/// How bad a failure signal is.
///
/// REQ: NDI-005.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
    Critical,
}

impl Severity {
    /// The word used on the wire and in the UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

/// Something that changed near the incident.
///
/// REQ: NDI-005, NDI-006.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeEvent {
    pub id: String,
    pub at_ms: u64,
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subjects: Vec<NodeId>,
}

/// A failure observed on a node.
///
/// REQ: NDI-005, NDI-006.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureSignal {
    pub id: String,
    pub at_ms: u64,
    pub node: NodeId,
    pub kind: String,
    pub severity: Severity,
    pub summary: String,
}

/// What an investigation asks.
///
/// REQ: NDI-005.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvestigationRequest {
    pub subject: NodeId,
    pub from_ms: u64,
    pub to_ms: u64,
    pub changes: Vec<ChangeEvent>,
    pub signals: Vec<FailureSignal>,
    pub max_hypotheses: usize,
}

impl InvestigationRequest {
    /// A request with the default hypothesis cap.
    #[must_use]
    pub fn new(
        subject: NodeId,
        from_ms: u64,
        to_ms: u64,
        changes: Vec<ChangeEvent>,
        signals: Vec<FailureSignal>,
    ) -> Self {
        Self {
            subject,
            from_ms,
            to_ms,
            changes,
            signals,
            max_hypotheses: MAX_HYPOTHESES,
        }
    }
}

/// What a piece of evidence is.
///
/// REQ: NDI-006.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Change,
    Signal,
    GraphEdge,
}

impl EvidenceKind {
    /// The word used on the wire and in the UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::Signal => "signal",
            Self::GraphEdge => "graph_edge",
        }
    }
}

/// One citation behind a hypothesis.
///
/// REQ: NDI-006.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    pub id: String,
    pub kind: EvidenceKind,
    pub at_ms: u64,
    pub summary: String,
    /// The change ID, signal ID, or `from->to` the evidence names.
    pub reference: String,
}

/// One ranked explanation.
///
/// REQ: NDI-005, NDI-006.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hypothesis {
    pub change_id: String,
    pub change_at_ms: u64,
    pub score: u8,
    pub statement: String,
    pub affected: Vec<NodeId>,
    pub evidence: Vec<Evidence>,
}

/// A change listed in the report.
///
/// REQ: NDI-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeLine {
    pub id: String,
    pub at_ms: u64,
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A node with failure signals, grouped.
///
/// REQ: NDI-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailingNode {
    pub node: NodeId,
    pub count: usize,
    pub worst: Severity,
    pub first_ms: u64,
    pub last_ms: u64,
    pub summary: String,
}

/// The six sections the owner asked for, in a typed form.
///
/// REQ: NDI-007.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    /// What changed, newest first.
    pub what_changed: Vec<ChangeLine>,
    /// When the first failure was seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_failure_ms: Option<u64>,
    /// Dependencies that can be reached from the failed node.
    pub affected: Vec<crate::graph::AffectedNode>,
    /// Devices and services with failure signals.
    pub failing: Vec<FailingNode>,
    /// The citations behind the hypotheses.
    pub evidence: Vec<Evidence>,
    /// Deterministic next steps.
    pub actions: Vec<String>,
    /// Why the report is empty, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The answer.
///
/// REQ: NDI-005..NDI-009.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Investigation {
    pub subject: NodeId,
    pub from_ms: u64,
    pub to_ms: u64,
    pub hypotheses: Vec<Hypothesis>,
    pub report: Report,
    /// An input limit was reached.
    pub truncated: bool,
}

/// Correlates changes and failures around `request.subject`.
///
/// REQ: NDI-005..NDI-009.
#[must_use]
pub fn investigate(graph: &Graph, request: &InvestigationRequest) -> Investigation {
    let changes: Vec<&ChangeEvent> = request
        .changes
        .iter()
        .filter(|change| change.at_ms >= request.from_ms && change.at_ms <= request.to_ms)
        .take(MAX_CHANGES)
        .collect();
    let signals: Vec<&FailureSignal> = request
        .signals
        .iter()
        .filter(|signal| signal.at_ms >= request.from_ms && signal.at_ms <= request.to_ms)
        .take(MAX_SIGNALS)
        .collect();
    let mut truncated = request.changes.len() > MAX_CHANGES || request.signals.len() > MAX_SIGNALS;

    let first_signal = signals
        .iter()
        .min_by(|left, right| {
            left.at_ms
                .cmp(&right.at_ms)
                .then_with(|| left.id.cmp(&right.id))
        })
        .copied();
    let at_ms = first_signal.map_or(request.to_ms, |signal| signal.at_ms);
    let blast = graph.blast_radius(&request.subject, at_ms);
    truncated |= blast.truncated;

    let affected_set: BTreeSet<NodeId> = blast
        .affected
        .iter()
        .map(|hit| hit.node.clone())
        .chain(std::iter::once(request.subject.clone()))
        .collect();

    let hypotheses = rank_hypotheses(
        &changes,
        &signals,
        first_signal,
        &affected_set,
        request.max_hypotheses,
    );

    let mut what_changed: Vec<ChangeLine> = changes
        .iter()
        .map(|change| ChangeLine {
            id: change.id.clone(),
            at_ms: change.at_ms,
            kind: change.kind.clone(),
            summary: change.summary.clone(),
            actor: change.actor.clone(),
            source: change.source.clone(),
        })
        .collect();
    what_changed.sort_by(|left, right| {
        right
            .at_ms
            .cmp(&left.at_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    what_changed.truncate(MAX_REPORT_CHANGES);

    let failing = group_failures(&signals);
    let evidence = collect_evidence(&hypotheses);
    let actions = actions(&hypotheses);
    let note = if first_signal.is_none() {
        Some("No failure signal in the window.".to_owned())
    } else if hypotheses.is_empty() {
        Some("No change in the window has enough evidence to explain the failure.".to_owned())
    } else {
        None
    };

    Investigation {
        subject: request.subject.clone(),
        from_ms: request.from_ms,
        to_ms: request.to_ms,
        hypotheses,
        report: Report {
            what_changed,
            first_failure_ms: first_signal.map(|signal| signal.at_ms),
            affected: blast.affected,
            failing,
            evidence,
            actions,
            note,
        },
        truncated,
    }
}

fn rank_hypotheses(
    changes: &[&ChangeEvent],
    signals: &[&FailureSignal],
    first_signal: Option<&FailureSignal>,
    affected: &BTreeSet<NodeId>,
    max_hypotheses: usize,
) -> Vec<Hypothesis> {
    let Some(first) = first_signal else {
        return Vec::new();
    };
    let mut hypotheses = Vec::new();
    for change in changes {
        if change.at_ms > first.at_ms {
            continue;
        }
        let delta = first.at_ms.saturating_sub(change.at_ms);
        let temporal = if delta <= 5 * 60 * 1_000 {
            30
        } else if delta <= 30 * 60 * 1_000 {
            15
        } else {
            0
        };
        let graph_relevant = change
            .subjects
            .iter()
            .any(|subject| affected.contains(subject));
        let graph_score = if graph_relevant {
            20
        } else if change.subjects.is_empty() {
            10
        } else {
            0
        };
        let severe = signals
            .iter()
            .any(|signal| signal.severity >= Severity::Error && affected.contains(&signal.node));
        let severity = if severe { 10 } else { 0 };
        let score = u8::try_from((40 + temporal + graph_score + severity).min(100)).unwrap_or(100);
        if score < MIN_SCORE {
            continue;
        }

        let nearest = signals
            .iter()
            .filter(|signal| affected.contains(&signal.node))
            .min_by(|left, right| {
                left.at_ms
                    .abs_diff(change.at_ms)
                    .cmp(&right.at_ms.abs_diff(change.at_ms))
                    .then_with(|| left.id.cmp(&right.id))
            })
            .or_else(|| {
                signals.iter().min_by(|left, right| {
                    left.at_ms
                        .abs_diff(change.at_ms)
                        .cmp(&right.at_ms.abs_diff(change.at_ms))
                        .then_with(|| left.id.cmp(&right.id))
                })
            });
        let mut evidence = vec![Evidence {
            id: format!("change:{}", change.id),
            kind: EvidenceKind::Change,
            at_ms: change.at_ms,
            summary: change.summary.clone(),
            reference: change.id.clone(),
        }];
        if let Some(signal) = nearest {
            evidence.push(Evidence {
                id: format!("signal:{}", signal.id),
                kind: EvidenceKind::Signal,
                at_ms: signal.at_ms,
                summary: signal.summary.clone(),
                reference: signal.id.clone(),
            });
        }
        hypotheses.push(Hypothesis {
            change_id: change.id.clone(),
            change_at_ms: change.at_ms,
            score,
            statement: format!(
                "{} ({}, at {} ms) preceded the first failure by {} ms.",
                change.summary, change.kind, change.at_ms, delta
            ),
            affected: affected.iter().cloned().collect(),
            evidence,
        });
    }

    hypotheses.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.change_at_ms.cmp(&left.change_at_ms))
            .then_with(|| left.change_id.cmp(&right.change_id))
    });
    hypotheses.truncate(max_hypotheses.clamp(1, MAX_HYPOTHESES));
    hypotheses
}

fn group_failures(signals: &[&FailureSignal]) -> Vec<FailingNode> {
    let mut grouped: BTreeMap<NodeId, FailingNode> = BTreeMap::new();
    for signal in signals {
        grouped
            .entry(signal.node.clone())
            .and_modify(|node| {
                node.count = node.count.saturating_add(1);
                node.first_ms = node.first_ms.min(signal.at_ms);
                node.last_ms = node.last_ms.max(signal.at_ms);
                if signal.severity > node.worst {
                    node.worst = signal.severity;
                    node.summary.clone_from(&signal.summary);
                }
            })
            .or_insert_with(|| FailingNode {
                node: signal.node.clone(),
                count: 1,
                worst: signal.severity,
                first_ms: signal.at_ms,
                last_ms: signal.at_ms,
                summary: signal.summary.clone(),
            });
    }
    let mut failing: Vec<FailingNode> = grouped.into_values().collect();
    failing.sort_by(|left, right| {
        right
            .worst
            .cmp(&left.worst)
            .then_with(|| right.count.cmp(&left.count))
            .then_with(|| left.node.cmp(&right.node))
    });
    failing
}

fn collect_evidence(hypotheses: &[Hypothesis]) -> Vec<Evidence> {
    let mut by_id: BTreeMap<String, Evidence> = BTreeMap::new();
    for hypothesis in hypotheses {
        for evidence in &hypothesis.evidence {
            by_id
                .entry(evidence.id.clone())
                .or_insert_with(|| evidence.clone());
        }
    }
    by_id.into_values().collect()
}

fn actions(hypotheses: &[Hypothesis]) -> Vec<String> {
    if hypotheses.is_empty() {
        return vec![
            "Widen the window or add a change source; DNS alone may not name the cause.".to_owned(),
        ];
    }
    let mut actions: Vec<String> = hypotheses
        .iter()
        .take(3)
        .map(|hypothesis| {
            format!(
                "Review change `{}`; if it is not required, roll it back and repeat the same queries.",
                hypothesis.change_id
            )
        })
        .collect();
    actions.push(
        "Add a declared dependency edge for every relationship DNS alone cannot prove.".to_owned(),
    );
    actions
}
