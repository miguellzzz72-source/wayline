//! REQ: OBS-040, OBS-045 (ADR-225) — the Service health overview over HTTP: parameters, access,
//! and what an answer carries. A child of `tests.rs`, for its fake backend and helpers.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::health_overview::{Coded, Detail, HealthOverview, OverviewStatus, Range};

/// The fake backend, answering the overview with a fixed one, counting the calls.
#[derive(Default)]
struct Overviewing {
    inner: Fake,
    calls: AtomicUsize,
}

impl Backend for Overviewing {
    fake_reads!();
    fn health_overview(&self, range: Range, detail: Detail) -> Result<HealthOverview, Problem> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(HealthOverview {
            range: range.label().into(),
            detail: detail.label().into(),
            status: OverviewStatus {
                level: "degraded".into(),
                headline: Coded::new("list_failing", "list x fails to update"),
                reasons: vec![crate::model::HealthReason {
                    level: "degraded".into(),
                    code: "list_failing".into(),
                    summary: "list x fails to update: not a usable list: 0 rules, 3 invalid lines (first: `bad!line-7f3a`: invalid character in name)".into(),
                    params: BTreeMap::new(),
                    node: None,
                    link: Some("#/lists".into()),
                }],
                ..OverviewStatus::default()
            },
            ..HealthOverview::default()
        })
    }
}

async fn get_as(
    app: &TestApp,
    bearer: &str,
    uri: &str,
) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
    let req = Request::get(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    send(app, req).await
}

// REQ: OBS-045 (ADR-225) — the route exists for every reader; its parameters are checked; a
// backend without an overview says so (503), not 404.
#[tokio::test]
async fn obs_045_overview_route_and_parameters() {
    let (app, _) = app();
    let (status, _, v) = get(&app, "/api/v1/health/overview").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    for (uri, what) in [
        ("/api/v1/health/overview?range=2h", "`range`"),
        ("/api/v1/health/overview?detail=brief", "`detail`"),
        ("/api/v1/health/overview?scope=planet:mars", "scope"),
    ] {
        let (status, _, v) = get(&app, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {v}");
        assert!(
            v["detail"].as_str().unwrap_or("").contains(what),
            "{uri}: {v}"
        );
    }
    let anonymous = Request::get("/api/v1/health/overview")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&app, anonymous).await.0, StatusCode::UNAUTHORIZED);
}

// REQ: OBS-045 (ADR-225) — an answer: the range and detail asked for, camelCase, kept by the
// browser at most 10 s (`private`: it's per user).
#[tokio::test]
async fn obs_045_overview_answer_and_cache_header() {
    let backend = Arc::new(Overviewing::default());
    let app = app_over(Arc::clone(&backend) as Shared);
    let (status, headers, v) = get_as(
        &app,
        &app.bearer,
        "/api/v1/health/overview?range=1h&detail=summary",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        headers.get("cache-control").map(|h| h.to_str().unwrap()),
        Some("private, max-age=10")
    );
    assert_eq!(
        (v["range"].as_str(), v["detail"].as_str()),
        (Some("1h"), Some("summary"))
    );
    assert_eq!(v["status"]["headline"]["code"], "list_failing");
    assert!(v["status"]["reasons"].is_array());
    assert!(v.get("missingNodes").is_some(), "camelCase: {v}");
}

// REQ: OBS-045, AGT-004, OBS-035 (ADR-225) — who may read it: any signed-in viewer, an agent
// with `analytics:read` (the scope of `/system/health` and `/cluster`) and no other, and a wall
// display. An agent reads a failing list's reason without the line it quotes (AGT-009), as on
// `/system/health`.
#[tokio::test]
async fn obs_045_overview_access_viewer_agent_display() {
    use axum::http::Method;
    let path = "/api/v1/health/overview";
    assert_eq!(
        auth::agent::required(&Method::GET, path),
        auth::agent::Need::Scope("analytics:read")
    );
    assert!(auth::display_allows(&Method::GET, path));
    assert!(!auth::display_allows(&Method::POST, path));

    let backend = Arc::new(Overviewing::default());
    let app = app_over(Arc::clone(&backend) as Shared);
    let viewer = bearer_for(&app, "vic", auth::Role::Viewer, "read");
    let (status, _, v) = get_as(&app, &viewer, path).await;
    assert_eq!(status, StatusCode::OK, "viewer: {v}");
    assert!(
        v["status"]["reasons"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("bad!line-7f3a"),
        "a user sees the list's error: {v}"
    );
    let reader = agent_token(&app, "health-reader", &["analytics:read"]).await;
    let (status, _, v) = get_as(&app, &reader, path).await;
    assert_eq!(status, StatusCode::OK, "agent with analytics:read: {v}");
    let summary = v["status"]["reasons"][0]["summary"].as_str().unwrap();
    assert!(!summary.contains("bad!line-7f3a"), "{summary}");
    let other = agent_token(&app, "config-reader", &["config:read"]).await;
    let (status, _, v) = get_as(&app, &other, path).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "agent without analytics:read: {v}"
    );
}
