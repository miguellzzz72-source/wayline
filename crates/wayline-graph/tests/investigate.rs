//! REQ: NDI-005..NDI-009.

#![allow(clippy::expect_used)] // test helpers

use wayline_graph::{
    ChangeEvent, Confidence, Edge, EdgeKind, FailureSignal, Graph, InvestigationRequest,
    MAX_CHANGES, Node, NodeId, NodeKind, Provenance, Severity, investigate,
};

fn node(kind: NodeKind, name: &str) -> Node {
    Node::new(kind, name, name).expect("a valid node")
}

fn edge(from: &NodeId, to: &NodeId, kind: EdgeKind, confidence: u8) -> Edge {
    Edge::new(
        from.clone(),
        to.clone(),
        kind,
        Provenance::Observed,
        Confidence::new(confidence),
        0,
        None,
    )
    .expect("a valid edge")
}

fn graph() -> (Graph, NodeId, NodeId, NodeId) {
    let database = NodeId::new(NodeKind::Service, "database").expect("database id");
    let api = NodeId::new(NodeKind::Service, "api").expect("api id");
    let device = NodeId::new(NodeKind::Device, "dev-01").expect("device id");
    let mut graph = Graph::new();
    for node in [
        node(NodeKind::Service, "database"),
        node(NodeKind::Service, "api"),
        node(NodeKind::Device, "dev-01"),
    ] {
        graph.add_node(node).expect("node");
    }
    graph
        .add_edge(edge(&api, &database, EdgeKind::DependsOn, 100))
        .expect("api depends on database");
    graph
        .add_edge(edge(&device, &api, EdgeKind::ResolvesTo, 90))
        .expect("device resolves api");
    (graph, database, api, device)
}

fn change(id: &str, at_ms: u64, subject: &NodeId) -> ChangeEvent {
    ChangeEvent {
        id: id.to_owned(),
        at_ms,
        kind: "deploy".to_owned(),
        summary: format!("deploy {id}"),
        actor: Some("ci".to_owned()),
        source: Some("github".to_owned()),
        subjects: vec![subject.clone()],
    }
}

fn signal(at_ms: u64, node: &NodeId) -> FailureSignal {
    FailureSignal {
        id: "sig-1".to_owned(),
        at_ms,
        node: node.clone(),
        kind: "servfail".to_owned(),
        severity: Severity::Error,
        summary: "SERVFAIL after the change".to_owned(),
    }
}

#[test]
fn ndi_005_the_closer_change_wins() {
    let (graph, database, _api, device) = graph();
    let request = InvestigationRequest::new(
        database.clone(),
        0,
        2_100_000,
        vec![
            change("far", 0, &database),
            change("close", 1_999_000, &database),
        ],
        vec![signal(2_000_000, &device)],
    );

    let investigation = investigate(&graph, &request);
    assert_eq!(investigation.hypotheses.len(), 2);
    assert_eq!(investigation.hypotheses[0].change_id, "close");
    assert_eq!(investigation.hypotheses[0].score, 100);
    assert!(investigation.hypotheses[0].score > investigation.hypotheses[1].score);
    assert_eq!(investigation.hypotheses[0].evidence.len(), 2);
}

#[test]
fn ndi_005_an_unrelated_change_loses() {
    let (graph, database, _api, device) = graph();
    let unrelated = NodeId::new(NodeKind::Device, "dev-99").expect("unrelated id");
    let request = InvestigationRequest::new(
        database.clone(),
        0,
        20_000,
        vec![
            change("related", 8_000, &database),
            change("unrelated", 9_900, &unrelated),
        ],
        vec![signal(10_000, &device)],
    );

    let investigation = investigate(&graph, &request);
    assert_eq!(investigation.hypotheses[0].change_id, "related");
    assert_eq!(investigation.hypotheses[1].change_id, "unrelated");
}

#[test]
fn ndi_006_no_signal_means_no_hypothesis() {
    let (graph, database, _api, _device) = graph();
    let request = InvestigationRequest::new(
        database.clone(),
        0,
        20_000,
        vec![change("deploy", 9_000, &database)],
        Vec::new(),
    );

    let investigation = investigate(&graph, &request);
    assert_eq!(investigation.hypotheses.len(), 0);
    assert_eq!(
        investigation.report.note.as_deref(),
        Some("No failure signal in the window.")
    );
}

#[test]
fn ndi_007_the_report_has_the_six_sections() {
    let (graph, database, api, device) = graph();
    let request = InvestigationRequest::new(
        database.clone(),
        0,
        20_000,
        vec![change("deploy", 9_000, &database)],
        vec![signal(10_000, &device)],
    );

    let investigation = investigate(&graph, &request);
    assert_eq!(investigation.report.what_changed.len(), 1);
    assert_eq!(investigation.report.first_failure_ms, Some(10_000));
    assert_eq!(investigation.report.affected.len(), 2);
    assert_eq!(investigation.report.affected[0].node, api);
    assert_eq!(investigation.report.failing.len(), 1);
    assert_eq!(investigation.report.failing[0].node, device);
    assert_eq!(investigation.report.evidence.len(), 2);
    assert_eq!(investigation.report.actions.len(), 2);
    assert!(investigation.report.note.is_none());
}

#[test]
fn ndi_009_the_same_input_serializes_the_same() {
    let (graph, database, _api, device) = graph();
    let request = InvestigationRequest::new(
        database.clone(),
        0,
        20_000,
        vec![change("deploy", 9_000, &database)],
        vec![signal(10_000, &device)],
    );

    let first = serde_json::to_string(&investigate(&graph, &request)).expect("json");
    let second = serde_json::to_string(&investigate(&graph, &request)).expect("json");
    assert_eq!(first, second);
}

#[test]
fn ndi_008_too_many_changes_are_reported_as_truncated() {
    let (graph, database, _api, device) = graph();
    let changes = (0..=MAX_CHANGES)
        .map(|index| change(&format!("deploy-{index}"), 9_000, &database))
        .collect();
    let request =
        InvestigationRequest::new(database, 0, 20_000, changes, vec![signal(10_000, &device)]);

    let investigation = investigate(&graph, &request);
    assert!(investigation.truncated);
}
