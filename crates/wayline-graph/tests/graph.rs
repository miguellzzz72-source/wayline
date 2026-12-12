//! REQ: NDI-001..NDI-004, NDI-008, NDI-009.

#![allow(clippy::expect_used)] // test helpers

use wayline_graph::{
    Confidence, Edge, EdgeKind, Graph, GraphError, Node, NodeId, NodeKind, Provenance,
};

fn node(kind: NodeKind, name: &str) -> Node {
    Node::new(kind, name, name).expect("a valid node")
}

fn edge(
    from: &NodeId,
    to: &NodeId,
    kind: EdgeKind,
    provenance: Provenance,
    confidence: u8,
    valid_from_ms: u64,
    valid_to_ms: Option<u64>,
) -> Edge {
    Edge::new(
        from.clone(),
        to.clone(),
        kind,
        provenance,
        Confidence::new(confidence),
        valid_from_ms,
        valid_to_ms,
    )
    .expect("a valid edge")
}

#[test]
fn ndi_002_the_strongest_provenance_wins() {
    let mut graph = Graph::new();
    let device = NodeId::new(NodeKind::Device, "dev-01").expect("device id");
    let domain = NodeId::new(NodeKind::Domain, "api.example.com").expect("domain id");
    graph
        .add_node(node(NodeKind::Device, "dev-01"))
        .expect("device node");
    graph
        .add_node(node(NodeKind::Domain, "api.example.com"))
        .expect("domain node");

    graph
        .add_edge(edge(
            &device,
            &domain,
            EdgeKind::ResolvesTo,
            Provenance::Observed,
            80,
            0,
            None,
        ))
        .expect("observed edge");
    graph
        .add_edge(edge(
            &device,
            &domain,
            EdgeKind::ResolvesTo,
            Provenance::Declared,
            70,
            0,
            None,
        ))
        .expect("declared edge");
    graph
        .add_edge(edge(
            &device,
            &domain,
            EdgeKind::ResolvesTo,
            Provenance::Inferred,
            99,
            0,
            None,
        ))
        .expect("inferred edge");

    assert_eq!(graph.edge_count(), 1);
    let only = graph.edges().next().expect("the merged edge");
    assert_eq!(only.provenance, Provenance::Declared);
    assert_eq!(only.confidence.get(), 70);
}

#[test]
fn ndi_003_snapshot_keeps_only_edges_in_force() {
    let mut graph = Graph::new();
    let device = NodeId::new(NodeKind::Device, "dev-01").expect("device id");
    let domain = NodeId::new(NodeKind::Domain, "api.example.com").expect("domain id");
    graph
        .add_node(node(NodeKind::Device, "dev-01"))
        .expect("device node");
    graph
        .add_node(node(NodeKind::Domain, "api.example.com"))
        .expect("domain node");
    graph
        .add_edge(edge(
            &device,
            &domain,
            EdgeKind::ResolvesTo,
            Provenance::Observed,
            90,
            100,
            Some(200),
        ))
        .expect("edge");

    assert_eq!(graph.snapshot_at(50).edge_count(), 0);
    assert_eq!(graph.snapshot_at(100).edge_count(), 1);
    assert_eq!(graph.snapshot_at(199).edge_count(), 1);
    assert_eq!(graph.snapshot_at(200).edge_count(), 0);
}

#[test]
fn ndi_004_blast_radius_is_direct_then_transitive() {
    let mut graph = Graph::new();
    let database = NodeId::new(NodeKind::Service, "database").expect("database id");
    let api = NodeId::new(NodeKind::Service, "api").expect("api id");
    let device = NodeId::new(NodeKind::Device, "dev-01").expect("device id");
    let unrelated = NodeId::new(NodeKind::Device, "dev-02").expect("device id");
    for node in [
        node(NodeKind::Service, "database"),
        node(NodeKind::Service, "api"),
        node(NodeKind::Device, "dev-01"),
        node(NodeKind::Device, "dev-02"),
    ] {
        graph.add_node(node).expect("node");
    }
    graph
        .add_edge(edge(
            &api,
            &database,
            EdgeKind::DependsOn,
            Provenance::Declared,
            100,
            0,
            None,
        ))
        .expect("api depends on database");
    graph
        .add_edge(edge(
            &device,
            &api,
            EdgeKind::ResolvesTo,
            Provenance::Observed,
            90,
            0,
            None,
        ))
        .expect("device resolves api");
    graph
        .add_edge(edge(
            &unrelated,
            &database,
            EdgeKind::DependsOn,
            Provenance::Inferred,
            30,
            0,
            Some(50),
        ))
        .expect("expired edge");

    let blast = graph.blast_radius(&database, 100);
    assert_eq!(blast.affected.len(), 2);
    assert_eq!(blast.affected[0].node, api);
    assert_eq!(blast.affected[0].distance, 1);
    assert_eq!(blast.affected[0].path, vec![database.clone(), api.clone()]);
    assert_eq!(blast.affected[1].node, device);
    assert_eq!(blast.affected[1].distance, 2);
    assert!(!blast.truncated);
}

#[test]
fn ndi_004_blast_radius_breaks_cycles() {
    let mut graph = Graph::new();
    let left = NodeId::new(NodeKind::Service, "left").expect("left id");
    let right = NodeId::new(NodeKind::Service, "right").expect("right id");
    graph
        .add_node(node(NodeKind::Service, "left"))
        .expect("left node");
    graph
        .add_node(node(NodeKind::Service, "right"))
        .expect("right node");
    graph
        .add_edge(edge(
            &left,
            &right,
            EdgeKind::Calls,
            Provenance::Observed,
            80,
            0,
            None,
        ))
        .expect("left calls right");
    graph
        .add_edge(edge(
            &right,
            &left,
            EdgeKind::Calls,
            Provenance::Observed,
            80,
            0,
            None,
        ))
        .expect("right calls left");

    let blast = graph.blast_radius(&left, 100);
    assert_eq!(blast.affected.len(), 1);
    assert_eq!(blast.affected[0].node, right);
}

#[test]
fn ndi_001_an_edge_needs_both_endpoints() {
    let mut graph = Graph::new();
    let device = NodeId::new(NodeKind::Device, "dev-01").expect("device id");
    let domain = NodeId::new(NodeKind::Domain, "api.example.com").expect("domain id");
    graph
        .add_node(node(NodeKind::Device, "dev-01"))
        .expect("device node");

    let result = graph.add_edge(edge(
        &device,
        &domain,
        EdgeKind::ResolvesTo,
        Provenance::Observed,
        80,
        0,
        None,
    ));
    assert_eq!(
        result,
        Err(GraphError::UnknownNode("domain:api.example.com".to_owned()))
    );
}

#[test]
fn ndi_002_confidence_is_clamped() {
    assert_eq!(Confidence::new(0).get(), 0);
    assert_eq!(Confidence::new(100).get(), 100);
    assert_eq!(Confidence::new(255).get(), 100);
}
