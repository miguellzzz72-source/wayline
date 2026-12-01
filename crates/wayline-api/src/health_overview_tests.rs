//! REQ: OBS-040, OBS-045 (ADR-225) — the Service health overview over HTTP: parameters, access,
//! and what an answer carries. A child of `tests.rs`, for its fake backend and helpers.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::health_overview::{Coded, Detail, HealthOverview, OverviewEvent, OverviewStatus, Range};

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
            events: vec![OverviewEvent {
                t: "2026-12-01T02:17:13.123Z".into(),
                t_unix_ms: 1_796_091_433_123,
                kind: "config.applied".into(),
                level: "info".into(),
                text: Coded::new("config.applied", "configuration 7 applied")
                    .with("seq", 7_u64),
                node: Some("pi".into()),
                href: Some("#/settings?tab=history".into()),
            }],
            status: OverviewStatus {
                level: "degraded".into(),
                headline: Coded::new(
                    "list_failing",
                    "pi: list x fails to update: not a usable list: 0 rules, 3 invalid lines (first: `bad!line-7f3a`: invalid character in name)",
                ),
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
    let headline = v["status"]["headline"]["text"].as_str().unwrap();
    assert!(!headline.contains("bad!line-7f3a"), "{headline}");
    let other = agent_token(&app, "config-reader", &["config:read"]).await;
    let (status, _, v) = get_as(&app, &other, path).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "agent without analytics:read: {v}"
    );
}

// REQ: OBS-045, AGT-006, AGT-004 (ADR-225) — the MCP tool `health_overview` reads
// the summary (at most 4 KB) for an agent with `analytics:read`, and not for one without; a range
// that isn't one of the four is the caller's mistake.
#[tokio::test]
async fn obs_045_the_mcp_tool_reads_the_summary() {
    let backend = Arc::new(Overviewing::default());
    let app = app_over(Arc::clone(&backend) as Shared);
    let reader = agent_token(&app, "health-reader", &["analytics:read"]).await;
    let v = mcp_call(&app, &reader, "health_overview", serde_json::json!({})).await;
    assert_eq!(v["result"]["isError"], false, "{v}");
    let o = &v["result"]["structuredContent"]["overview"];
    assert_eq!(
        (o["detail"].as_str(), o["range"].as_str()),
        (Some("summary"), Some("1h"))
    );
    assert!(serde_json::to_vec(o).unwrap().len() <= crate::health_overview::SUMMARY_BYTES);
    let v = mcp_call(
        &app,
        &reader,
        "health_overview",
        serde_json::json!({"range": "7d"}),
    )
    .await;
    assert_eq!(
        v["result"]["structuredContent"]["overview"]["range"], "7d",
        "{v}"
    );
    let v = mcp_call(
        &app,
        &reader,
        "health_overview",
        serde_json::json!({"range": "2h"}),
    )
    .await;
    assert!(v.to_string().contains("`range`"), "{v}");
    let other = agent_token(&app, "config-reader", &["config:read"]).await;
    let v = mcp_call(&app, &other, "health_overview", serde_json::json!({})).await;
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert!(v.to_string().contains("analytics:read"), "{v}");
}

// REQ: OBS-045 (ADR-225) — over HTTP, `detail=summary` is sent as its own type: each event has its
// kind, level, node, time in milliseconds, and English sentence, and no RFC 3339 time, code,
// parameters, or link; the full answer keeps all of them, so every event has its time and every
// sentence its code.
#[tokio::test]
async fn obs_045_a_summary_is_sent_as_its_own_type() {
    let backend = Arc::new(Overviewing::default());
    let app = app_over(Arc::clone(&backend) as Shared);
    let keys = |v: &serde_json::Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort_unstable();
        k
    };
    let (status, _, v) = get_as(
        &app,
        &app.bearer,
        "/api/v1/health/overview?range=1h&detail=summary",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let e = &v["events"][0];
    assert_eq!(keys(e), ["kind", "level", "node", "tUnixMs", "text"], "{e}");
    assert_eq!(keys(&e["text"]), ["text"], "{e}");
    assert_eq!(e["text"]["text"], "configuration 7 applied");
    for field in [
        "times",
        "series",
        "nodes",
        "upstreams",
        "checks",
        "nodesOmitted",
    ] {
        assert!(v.get(field).is_none(), "a summary has no {field}");
    }
    let summary: crate::health_overview::HealthSummary = serde_json::from_value(v).unwrap();
    assert_eq!(summary.events[0].node, "pi");
    let (status, _, v) = get_as(&app, &app.bearer, "/api/v1/health/overview?range=1h").await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let e = &v["events"][0];
    assert_eq!(
        keys(e),
        ["href", "kind", "level", "node", "t", "tUnixMs", "text"],
        "{e}"
    );
    assert_eq!(e["text"]["code"], "config.applied");
    assert_eq!(v["status"]["headline"]["code"], "list_failing");
    assert!(v.get("truncated").is_none(), "only a summary can be cut");
}

// REQ: OBS-045, API-001 (ADR-225) — the schema says what is there: an event of the full answer
// always has its time and a sentence its code; a summary's event is its own type with its five
// fields, all required (nothing optional that is never there); the route's 200 is the overview
// or the summary.
#[test]
fn obs_045_the_schema_says_what_an_event_and_a_summary_have() {
    let doc: serde_json::Value =
        serde_json::from_str(&crate::generated_openapi_document()).unwrap();
    let schema = |name: &str| doc["components"]["schemas"][name].clone();
    let names = |v: &serde_json::Value| -> Vec<String> {
        let mut k: Vec<String> = v
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        k.sort_unstable();
        k
    };
    let properties = |name: &str| -> Vec<String> {
        let mut k: Vec<String> = schema(name)["properties"]
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        k.sort_unstable();
        k
    };
    let required = |name: &str| names(&schema(name)["required"]);
    let five = ["kind", "level", "node", "tUnixMs", "text"];
    assert_eq!(properties("SummaryEvent"), five);
    assert_eq!(
        required("SummaryEvent"),
        five,
        "every field is always there"
    );
    assert_eq!(properties("SummaryText"), ["text"]);
    assert_eq!(required("SummaryText"), ["text"]);
    for needed in ["t", "tUnixMs", "kind", "level", "text"] {
        assert!(
            required("OverviewEvent").iter().any(|r| r == needed),
            "{needed}"
        );
    }
    assert!(
        required("Coded").iter().any(|r| r == "code"),
        "a code is always there"
    );
    assert!(
        !properties("HealthOverview")
            .iter()
            .any(|p| p == "truncated"),
        "a full answer is never cut"
    );
    assert!(properties("HealthSummary").iter().any(|p| p == "truncated"));
    assert!(
        !properties("HealthSummary")
            .iter()
            .any(|p| p == "series" || p == "nodes")
    );
    let ok = &doc["paths"]["/api/v1/health/overview"]["get"]["responses"]["200"]["content"]["application/json"]
        ["schema"];
    assert_eq!(ok["$ref"], "#/components/schemas/OverviewAnswer", "{ok}");
    let one_of = schema("OverviewAnswer")["oneOf"].to_string();
    assert!(
        one_of.contains("HealthOverview") && one_of.contains("HealthSummary"),
        "{one_of}"
    );
}

/// How long a read is held, at most, by a test that releases every read itself.
const HELD_FOR: std::time::Duration = std::time::Duration::from_secs(5);
/// The same for a test whose assertions come after a stuck read has kept its turn for a while: long
/// enough that a loaded machine can't end a stuck read by itself in the middle of them.
const HELD_LONG: std::time::Duration = std::time::Duration::from_secs(20);

/// The fake backend, holding each overview until the test lets it go (or `hold` passes), counting
/// the calls.
struct Held {
    inner: Fake,
    calls: AtomicUsize,
    gate: Mutex<std::sync::mpsc::Receiver<()>>,
    hold: std::time::Duration,
}

impl Held {
    fn holding(gate: std::sync::mpsc::Receiver<()>, hold: std::time::Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: Fake::default(),
            calls: AtomicUsize::new(0),
            gate: Mutex::new(gate),
            hold,
        })
    }
}

impl Backend for Held {
    fake_reads!();
    fn health_overview(&self, range: Range, detail: Detail) -> Result<HealthOverview, Problem> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.gate.lock().unwrap().recv_timeout(self.hold);
        Ok(HealthOverview {
            range: range.label().into(),
            detail: detail.label().into(),
            ..HealthOverview::default()
        })
    }
}

// REQ: OBS-045, CLU-004 (ADR-225) — a single flight: ten requests at once for the
// same range, detail, and scope cost one cluster read, and every one gets its answer; for 10 s the
// answer is kept; another range is its own read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obs_045_ten_requests_at_once_are_one_cluster_read() {
    let (tx, rx) = std::sync::mpsc::channel();
    let backend = Held::holding(rx, HELD_FOR);
    let memo = Arc::new(crate::health_overview::Memo::default());
    let router =
        crate::health_overview::routes_with(Arc::clone(&backend) as Shared, Arc::clone(&memo));
    let ask = |uri: &'static str| {
        let r = router.clone();
        tokio::spawn(async move {
            r.oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        })
    };
    let tasks: Vec<_> = (0..10)
        .map(|_| ask("/api/v1/health/overview?range=1h"))
        .collect();
    // Bounded wait until all ten wait on the one answer being worked out.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while memo.waiting.load(Ordering::SeqCst) < 10 {
        assert!(
            std::time::Instant::now() < until,
            "only {} requests waiting",
            memo.waiting.load(Ordering::SeqCst)
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tx.send(()).unwrap();
    for t in tasks {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1, "one cluster read");
    // Kept: the same question again is answered without a read.
    assert_eq!(
        ask("/api/v1/health/overview?range=1h").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1, "kept for 10 s");
    // Another range is another read.
    tx.send(()).unwrap();
    assert_eq!(
        ask("/api/v1/health/overview?range=7d").await.unwrap(),
        StatusCode::OK
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
}

// REQ: OBS-045, CLU-004 (ADR-225) — the work is detached from the request that started
// it: callers that go away while it runs (a tab closed, a connect-and-drop loop) start no second
// cluster read, and the answer is kept for the next caller; a scope that names the same nodes in
// other words shares it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn obs_045_callers_that_go_away_start_no_second_read() {
    let (tx, rx) = std::sync::mpsc::channel();
    let backend = Held::holding(rx, HELD_FOR);
    let memo = Arc::new(crate::health_overview::Memo::default());
    let router =
        crate::health_overview::routes_with(Arc::clone(&backend) as Shared, Arc::clone(&memo));
    let ask = |uri: &str| {
        router
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
    };
    for _ in 0..5 {
        let gave_up = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            ask("/api/v1/health/overview?range=1h"),
        )
        .await;
        assert!(gave_up.is_err(), "the answer is still being worked out");
    }
    // Bounded wait until the one computation runs.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while backend.calls.load(Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < until, "no computation started");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    tx.send(()).unwrap();
    let r = ask("/api/v1/health/overview?range=1h&scope=cluster")
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        1,
        "five callers gone, one cluster read, kept for the next"
    );
}

/// Waits (bounded) until `what` holds.
async fn wait_until(what: &str, mut holds: impl FnMut() -> bool) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !holds() {
        assert!(std::time::Instant::now() < until, "gave up waiting: {what}");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

// REQ: OBS-045, CLU-004 (ADR-225) — at most two overviews are worked out at once on a node, however
// many different questions are asked: three ranges at once with every read held start two, and
// the third starts only when one of them ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obs_045_at_most_two_overviews_are_worked_out_at_once() {
    let (tx, rx) = std::sync::mpsc::channel();
    let backend = Held::holding(rx, HELD_LONG);
    let memo = Arc::new(crate::health_overview::Memo::default());
    let router =
        crate::health_overview::routes_with(Arc::clone(&backend) as Shared, Arc::clone(&memo));
    let ask = |uri: &'static str| {
        let r = router.clone();
        tokio::spawn(async move {
            r.oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        })
    };
    let tasks = [
        ask("/api/v1/health/overview?range=1h"),
        ask("/api/v1/health/overview?range=6h"),
        ask("/api/v1/health/overview?range=24h"),
    ];
    let calls = || backend.calls.load(Ordering::SeqCst);
    wait_until("two reads started", || calls() >= 2).await;
    wait_until("all three callers waiting", || {
        memo.waiting.load(Ordering::SeqCst) == 3
    })
    .await;
    // A third would have started by now (a bounded look: it can only fail one way).
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(calls(), 2, "two at once, the third waits for a turn");
    tx.send(()).unwrap();
    wait_until("the third starts when one ends", || calls() == 3).await;
    tx.send(()).unwrap();
    tx.send(()).unwrap();
    for t in tasks {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(calls(), 3);
}

// REQ: OBS-045, CLU-004 (ADR-225) — an overview that takes longer than its limit (a stalled disk)
// answers its callers 503 instead of keeping them for as long as the read takes, and the read,
// which can't be stopped, keeps its turn: reads that are stuck never pile up past two, and a later
// question waits for a turn only while they last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obs_045_an_overview_past_its_limit_answers_503_and_keeps_its_turn() {
    let (tx, rx) = std::sync::mpsc::channel();
    let backend = Held::holding(rx, HELD_LONG);
    let memo = Arc::new(crate::health_overview::Memo::with_limit(
        std::time::Duration::from_millis(400),
    ));
    let router =
        crate::health_overview::routes_with(Arc::clone(&backend) as Shared, Arc::clone(&memo));
    let ask = |uri: &str| {
        let r = router.clone();
        let uri = uri.to_owned();
        async move {
            r.oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        }
    };
    let calls = || backend.calls.load(Ordering::SeqCst);
    // Two reads stall: both callers get 503.
    assert_eq!(
        ask("/api/v1/health/overview?range=1h").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    wait_until("the first read started", || calls() == 1).await;
    assert_eq!(
        ask("/api/v1/health/overview?range=6h").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    wait_until("the second read started", || calls() == 2).await;
    // A third question has no turn while they are stuck: 503, and no third read.
    assert_eq!(
        ask("/api/v1/health/overview?range=24h").await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(calls(), 2, "the stuck reads keep their turns");
    // They end: the turns come back, and a new question is answered.
    tx.send(()).unwrap();
    tx.send(()).unwrap();
    wait_until("both turns are back", || memo.idle_turns() == 2).await;
    tx.send(()).unwrap();
    assert_eq!(
        ask("/api/v1/health/overview?range=7d").await,
        StatusCode::OK
    );
    assert_eq!(calls(), 3);
}

// REQ: OBS-045, CLU-004 (ADR-225) — a read that is still running is not forgotten when the time an
// answer is kept passes: a question asked after that time, while the first read is still held,
// waits for that read instead of starting a second one on a disk that is already slow, and the
// answer is kept for that time from the moment it arrives (not from the moment it was asked for).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn obs_045_a_read_still_running_is_waited_for_past_the_time_an_answer_is_kept() {
    let (tx, rx) = std::sync::mpsc::channel();
    let backend = Held::holding(rx, HELD_LONG);
    let ttl = std::time::Duration::from_millis(500);
    let memo = Arc::new(crate::health_overview::Memo::with_ttl(ttl));
    let router =
        crate::health_overview::routes_with(Arc::clone(&backend) as Shared, Arc::clone(&memo));
    let ask = |uri: &'static str| {
        let r = router.clone();
        tokio::spawn(async move {
            r.oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap()
                .status()
        })
    };
    let calls = || backend.calls.load(Ordering::SeqCst);
    let one_hour = "/api/v1/health/overview?range=1h";
    let first = ask(one_hour);
    wait_until("the read started", || calls() == 1).await;
    // The time an answer is kept passes, and the read is still held.
    tokio::time::sleep(ttl * 3).await;
    let second = ask(one_hour);
    wait_until("both callers wait", || {
        memo.waiting.load(Ordering::SeqCst) == 2
    })
    .await;
    // A second read would have started by now (a bounded look: it can only fail one way).
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(calls(), 1, "the read in progress is waited for");
    let released = std::time::Instant::now();
    tx.send(()).unwrap();
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    assert_eq!(second.await.unwrap(), StatusCode::OK);
    // Kept from the moment it arrived: the read began more than the time ago.
    assert_eq!(ask(one_hour).await.unwrap(), StatusCode::OK);
    if released.elapsed() < ttl {
        // (On a machine that stalled for longer than that, the answer may really have expired.)
        assert_eq!(calls(), 1, "the answer is kept from the moment it arrived");
    }
    // Past that time it is worked out again.
    tokio::time::sleep(ttl + std::time::Duration::from_millis(100)).await;
    tx.send(()).unwrap();
    assert_eq!(ask(one_hour).await.unwrap(), StatusCode::OK);
    assert_eq!(calls(), 2);
}

// REQ: OBS-045, OBS-035 (ADR-225) — a wall display's session reads the
// overview over HTTP, and nothing outside the wall's allow-list.
#[tokio::test]
async fn obs_045_a_wall_display_reads_the_overview() {
    let backend = Arc::new(Overviewing::default());
    let app = app_over(Arc::clone(&backend) as Shared);
    let code = bearer_for(&app, "wall-owner", auth::Role::Admin, "read");
    app.auth
        .state()
        .set_token_display(&code[3..19], None)
        .unwrap();
    let (s, name) = app
        .auth
        .open_display(&code, "127.0.0.1".parse().unwrap(), auth_now())
        .unwrap();
    assert_eq!(name, "tests");
    let as_wall = |uri: &str| {
        Request::get(uri)
            .header("cookie", format!("{}={}", auth::routes::COOKIE, s.cookie))
            .body(Body::empty())
            .unwrap()
    };
    let (status, _, v) = send(&app, as_wall("/api/v1/health/overview?range=6h")).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["range"], "6h");
    let (status, _, v) = send(&app, as_wall("/api/v1/tokens")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
}
