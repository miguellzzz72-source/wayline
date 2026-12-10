// REQ: moved out of `http.rs` so the test code is a file of its own (CodeQL ignores test paths).
use std::time::Duration;

use wayline_cache::CachePolicy;
use wayline_telemetry::{Proto, Status};

use super::*;

pub(crate) fn sources() -> Sources {
    let dir = std::env::temp_dir().join(format!(
        "wayline-http-{}-{}",
        std::process::id(),
        crate::maintenance::now_ms()
    ));
    let mut s = sources_in(&dir);
    // Most tests don't care where state goes; keep the default configuration they expect.
    s.config = ArcSwap::from_pointee(wayline_config::Config::default());
    s
}

/// The running configuration with `[access] allowed_networks` set to `nets` (what a reload of
/// `[access]` stores).
fn allow_only(src: &Sources, nets: &[&str]) {
    let mut cfg = wayline_config::Config::clone(&src.config.load());
    cfg.access.allowed_networks = nets
        .iter()
        .map(|n| wayline_config::Cidr::parse(n).unwrap())
        .collect();
    src.config.store(Arc::new(cfg));
}

/// REQ: CLU-014 — sources whose data directory (and configuration's) is `dir`: a second call
/// with the same directory is the node after a restart.
pub(crate) fn sources_in(dir: &std::path::Path) -> Sources {
    let metrics = Arc::new(Metrics::new(2));
    metrics.record(
        Proto::Udp,
        Status::Cached,
        Some(0),
        1,
        Duration::from_micros(80),
    );
    let cache = Arc::new(Cache::new(CachePolicy::default()));
    let readiness = Arc::new(crate::readiness::Readiness::ready_now());
    let _ = std::fs::create_dir_all(dir);
    let mut cfg = wayline_config::Config::default();
    if let Some(d) = dir
        .to_str()
        .and_then(|d| wayline_config::SafeString::new(d).ok())
    {
        cfg.node.data_dir = d;
    }
    Sources {
        identify: Arc::new(crate::identify::Identifier::open(dir)),
        rollout: Arc::default(),
        maintenance: Arc::new(crate::maintenance::Maintenance::open(
            dir,
            Arc::clone(&readiness),
            None,
            0,
        )),
        drills: Arc::default(),
        readiness,
        metrics,
        cache: Arc::clone(&cache),
        pipeline: crate::pipeline::Pipeline::new(
            crate::pipeline::Settings::default(),
            cache,
            Arc::new(Router::default()),
            crate::pipeline::Policy::default(),
        ),
        udp: ArcSwap::from_pointee(Vec::new()),
        tcp: ArcSwap::from_pointee(Vec::new()),
        doh: ArcSwap::from_pointee(Vec::new()),
        doq: ArcSwap::from_pointee(Vec::new()),
        started: Instant::now(),
        lists: ArcSwapOption::empty(),
        qlog: None,
        config: ArcSwap::from_pointee(cfg),
        running: ArcSwapOption::empty(),
        file_config: ArcSwap::from_pointee(wayline_config::Config::default()),
        managed_base: ArcSwapOption::empty(),
        files_unread: std::sync::atomic::AtomicBool::new(false),
        config_files: Vec::new(),
        update: Arc::new(std::sync::Mutex::new(crate::updates::initial(false))),
        rollups: None,
        tail: None,
        anomalies: None,
        host: Arc::default(),
        cache_history: Arc::default(),
        auth: std::sync::OnceLock::new(),
        identities_applied: std::sync::Mutex::default(),
        alerts: std::sync::Mutex::default(),
        masking: crate::masking::Detector::default(),
        cluster: None,
        ship: Arc::default(),
        git_poke: Arc::default(),
        reload: tokio::sync::mpsc::channel(1).0,
        config_writes: tokio::sync::Mutex::new(()),
        probes: Arc::default(),
        shadow: Arc::new(crate::shadow::Shadow::new(0, 0)),
        traces: Arc::default(),
        client_history: Arc::default(),
    }
}

/// REQ: OPS-006 — the health endpoints through the router: `/healthz` and `/livez` answer as
/// long as the process does; `/readyz` is 503 `starting` until every listener is bound and,
/// for a resolver pod, the cluster's configuration is applied, then 200.
#[tokio::test]
async fn ops_006_health_endpoints() {
    use tower::ServiceExt as _;
    let mut src = sources();
    src.readiness = Arc::new(crate::readiness::Readiness::new(true));
    // The listener answers only `allowed_networks`; the test asks from loopback.
    allow_only(&src, &["127.0.0.0/8"]);
    let src = Arc::new(src);
    let get = |path: &'static str| {
        let app = router(Arc::clone(&src));
        async move {
            let req = axum::http::Request::builder()
                .uri(path)
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))))
                .body(axum::body::Body::empty())
                .unwrap();
            let r = app.oneshot(req).await.unwrap();
            let status = r.status().as_u16();
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    assert_eq!(get("/healthz").await, (200, "ok\n".into()));
    assert_eq!(get("/livez").await, (200, "ok\n".into()));
    let (status, body) = get("/readyz").await;
    assert_eq!(status, 503, "nothing bound yet: {body}");
    assert!(body.contains("\"ready\":false"), "{body}");
    src.readiness.set_bound();
    assert_eq!(
        get("/readyz").await.0,
        503,
        "bound, still waiting for the configuration"
    );
    src.readiness.set_synced();
    assert_eq!(get("/readyz").await, (200, "{\"ready\":true}\n".into()));
    assert_eq!(get("/healthz").await.0, 200);
}

/// REQ: OPS-010, OPS-006 — `/readyz` is 503 with the reason during maintenance (and the
/// startup view isn't), 200 again after; the maintenance gauges follow.
#[tokio::test]
async fn ops_010_readyz_reasons_and_metrics() {
    let src = Arc::new(sources());
    let ask = |src: &Arc<Sources>, startup: Option<&str>| {
        let src = Arc::clone(src);
        let q = ReadyQuery {
            startup: startup.map(ToOwned::to_owned),
        };
        async move {
            let r = readyz(State(src), axum::extract::Query(q)).await;
            let status = r.status().as_u16();
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    assert_eq!(ask(&src, None).await, (200, "{\"ready\":true}\n".into()));
    let now = crate::maintenance::now_ms();
    src.maintenance
        .start(crate::maintenance::Window {
            until_ms: now + 60_000,
            since_ms: now,
            reason: "SD card swap".into(),
            by: "alice".into(),
            handover: false,
            drill: None,
        })
        .unwrap();
    assert_eq!(
        ask(&src, None).await,
        (503, "{\"ready\":false,\"reason\":\"maintenance\"}\n".into())
    );
    assert_eq!(
        ask(&src, Some("1")).await.0,
        200,
        "the startup probe passes"
    );
    let text = render(&src);
    assert!(text.contains("wayline_node_maintenance 1"), "{text}");
    assert!(text.contains("wayline_node_maintenance_total 1"));
    src.maintenance.end().unwrap();
    assert_eq!(ask(&src, None).await.0, 200);
    assert!(render(&src).contains("wayline_node_maintenance 0"));
    src.readiness.set_stopping();
    assert_eq!(
        ask(&src, Some("1")).await,
        (
            503,
            "{\"ready\":false,\"reason\":\"shutting_down\"}\n".into()
        )
    );
}

/// REQ: FLT-017, CLU-009, OPS-006 (ADR-249) — `/readyz` over HTTP is 503 `workloads_pending`
/// while a resolver pod waits for the workload table (the startup view ignores it, so the
/// kubelet never restarts the pod for it), and 200 once the wait is cleared.
#[tokio::test]
async fn flt_017_readyz_says_workloads_pending_and_the_startup_view_ignores_it() {
    use tower::ServiceExt as _;
    let mut src = sources();
    src.readiness = Arc::new(crate::readiness::Readiness::new(true));
    allow_only(&src, &["127.0.0.0/8"]);
    let src = Arc::new(src);
    let get = |path: &'static str| {
        let app = router(Arc::clone(&src));
        async move {
            let req = axum::http::Request::builder()
                .uri(path)
                .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    40000,
                ))))
                .body(axum::body::Body::empty())
                .unwrap();
            let r = app.oneshot(req).await.unwrap();
            let status = r.status().as_u16();
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    src.readiness.set_bound();
    src.readiness.set_workloads_pending();
    src.readiness.set_synced();
    assert_eq!(
        get("/readyz").await,
        (
            503,
            "{\"ready\":false,\"reason\":\"workloads_pending\"}\n".into()
        )
    );
    assert_eq!(
        get("/readyz?startup=1").await.0,
        200,
        "the startup probe ignores the wait"
    );
    assert!(src.readiness.clear_workloads_pending());
    assert_eq!(get("/readyz").await, (200, "{\"ready\":true}\n".into()));
}

/// REQ: OPS-009, API-003 (ADR-029) — the metrics listener and the API listener answer the
/// networks of the running `[access] allowed_networks`: a reload that narrows or widens the
/// list changes who they answer from the next request on, as it does for DNS.
#[tokio::test]
async fn ops_009_http_allowed_networks_follows_a_reload() {
    use tower::ServiceExt as _;
    let src = Arc::new(sources());
    let state = Arc::new(wayline_store::state::State::in_memory().unwrap());
    let auth = Arc::new(wayline_api::auth::Auth::new(
        state,
        wayline_api::auth::Settings::default(),
    ));
    // The status of `/livez` on the metrics listener and on the API listener, from `peer`.
    let ask = |peer: [u8; 4]| {
        let metrics = router(Arc::clone(&src));
        let api = api_router(Arc::clone(&src), Arc::clone(&auth));
        async move {
            let mut out = Vec::new();
            for app in [metrics, api] {
                let req = axum::http::Request::builder()
                    .uri("/livez")
                    .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                        peer, 40000,
                    ))))
                    .body(axum::body::Body::empty())
                    .unwrap();
                out.push(app.oneshot(req).await.unwrap().status().as_u16());
            }
            out
        }
    };
    let (here, there) = ([127, 0, 0, 1], [10, 1, 2, 3]);

    allow_only(&src, &["127.0.0.0/8"]);
    assert_eq!(ask(here).await, [200, 200], "the loopback client is listed");
    assert_eq!(ask(there).await, [403, 403], "the other network is not");

    // Reload to a list without the loopback client: refused from the next request on.
    allow_only(&src, &["10.0.0.0/8"]);
    assert_eq!(ask(here).await, [403, 403], "removed from the list");
    assert_eq!(ask(there).await, [200, 200], "added to the list");

    // And back.
    allow_only(&src, &["127.0.0.0/8"]);
    assert_eq!(ask(here).await, [200, 200]);
    assert_eq!(ask(there).await, [403, 403]);
}

/// REQ: OBS-017 (T11.6) — `/metrics` answers OpenMetrics (ending in `# EOF`) to a scraper
/// that asks for it, the Prometheus text format otherwise or with `exemplars = false`.
#[tokio::test]
async fn obs_017_metrics_negotiates_openmetrics() {
    let src = Arc::new(sources());
    let ask = |src: &Arc<Sources>, accept: Option<&'static str>| {
        let src = Arc::clone(src);
        async move {
            let mut h = header::HeaderMap::new();
            if let Some(a) = accept {
                h.insert(header::ACCEPT, header::HeaderValue::from_static(a));
            }
            let r = metrics(State(src), h).await;
            let ct = r.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .to_owned();
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            (ct, String::from_utf8(body.to_vec()).unwrap())
        }
    };
    let om = "application/openmetrics-text;version=1.0.0,text/plain;version=0.0.4;q=0.5";
    let (ct, body) = ask(&src, Some(om)).await;
    assert!(ct.starts_with("application/openmetrics-text"), "{ct}");
    assert!(body.ends_with("# EOF\n"));
    assert!(body.contains("# TYPE wayline_queries counter\n"));
    let (ct, body) = ask(&src, None).await;
    assert_eq!(ct, CONTENT_TYPE);
    assert!(!body.contains("# EOF"));
    let mut cfg = wayline_config::Config::default();
    cfg.telemetry.metrics.exemplars = false;
    src.config.store(Arc::new(cfg));
    assert_eq!(ask(&src, Some(om)).await.0, CONTENT_TYPE);
}

#[test]
fn obs_005_render_includes_core_families() {
    let src = sources();
    let text = render(&src);
    for family in [
        "wayline_build_info",
        "wayline_queries_total",
        "wayline_query_duration_seconds",
        "wayline_cache_hits_total",
        "wayline_upstream_requests_total",
        "wayline_upstream_failures_total",
        "wayline_udp_received_total",
        "wayline_tcp_connections_total",
        "wayline_tcp_stalled_closed_total",
        "wayline_doh_stalled_closed_total",
        "wayline_doh_idle_closed_total",
        "wayline_doh_retries_total",
        "wayline_doq_handshake_timeouts_total",
        "wayline_doq_idle_closed_total",
        "wayline_doq_retries_total",
    ] {
        assert!(
            text.contains(&format!("# TYPE {family} ")),
            "missing {family}"
        );
    }
    assert!(text.contains("wayline_queries_total{proto=\"udp\",status=\"cached\"} 1"));
    assert!(text.contains("wayline_local_records 0"));
}

/// REQ: UPS-006, OBS-011 (ADR-232) — the openings of the upstreams' breakers are one counter by
/// cause, with no upstream label (the log line of an opening names it): both series are there
/// from the start, and each is the sum over the upstreams.
#[test]
fn obs_011_the_breaker_opens_counter_is_one_series_per_cause() {
    use wayline_upstream::{Endpoint, Group, Strategy, Upstream};

    let text = render(&sources());
    assert!(
        text.contains("# TYPE wayline_upstream_breaker_opens_total counter\n"),
        "{text}"
    );
    for cause in ["consecutive", "rate"] {
        let series = format!("wayline_upstream_breaker_opens_total{{cause=\"{cause}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }

    // TEST-NET-1 (RFC 5737): nothing is sent to it.
    let member = |id: u16| {
        let ep = Endpoint::parse("udp://192.0.2.1:53").unwrap();
        Arc::new(Upstream::new(id, format!("u{id}"), ep, Duration::from_millis(400), 1).unwrap())
    };
    let in_a_row = [member(1), member(2)];
    let by_rate = member(3);
    let now = Instant::now();
    let ms = Duration::from_millis(1);
    // Two open on three failures in a row; the third on the rate, with never three in a row.
    for up in &in_a_row {
        for _ in 0..3 {
            up.health.record(false, ms, now);
        }
    }
    for i in 0..12 {
        by_rate.health.record(i % 3 == 0, ms, now);
    }
    let [first, second] = in_a_row;
    let router = Router::from_groups(vec![Arc::new(Group::new(
        "g",
        vec![first, second, by_rate],
        Strategy::Failover,
    ))]);
    let mut w = PromWriter::new();
    render_upstreams(&mut w, &router);
    let text = w.finish();
    assert_eq!(
        sample_value(
            &text,
            "wayline_upstream_breaker_opens_total{cause=\"consecutive\"}"
        ),
        Some(2),
        "{text}"
    );
    assert_eq!(
        sample_value(
            &text,
            "wayline_upstream_breaker_opens_total{cause=\"rate\"}"
        ),
        Some(1),
        "{text}"
    );
    assert_eq!(
        text.matches("wayline_upstream_breaker_opens_total{")
            .count(),
        2,
        "no per-upstream series"
    );
}

/// Two upstreams of TEST-NET-1 (RFC 5737, nothing is sent to it): a member and a backup of `g`.
fn backed_up_group() -> (
    Arc<wayline_upstream::Group>,
    Arc<wayline_upstream::Upstream>,
) {
    use wayline_upstream::{Endpoint, Group, Strategy, Upstream};
    let up = |id: u16| {
        let ep = Endpoint::parse("udp://192.0.2.1:53").unwrap();
        Arc::new(Upstream::new(id, format!("u{id}"), ep, Duration::from_millis(400), 1).unwrap())
    };
    let member = up(1);
    let group = Arc::new(
        Group::new("g", vec![Arc::clone(&member)], Strategy::Failover).with_backups(vec![up(2)]),
    );
    (group, member)
}

/// REQ: UPS-013, OBS-011 (ADR-264) — the group's gauge is 1 only while no regular member's
/// breaker is closed (half-open counts as benched), and a group without backups has no series at
/// all: neither metric appears on a node that sets no `backup`.
#[test]
fn obs_011_group_on_backup_is_one_only_while_every_regular_member_is_benched() {
    use wayline_upstream::{Endpoint, Group, Strategy, Upstream};
    let series = "wayline_upstream_group_on_backup{group=\"g\"}";
    let (group, member) = backed_up_group();
    let router = Router::from_groups(vec![Arc::clone(&group)]);
    let scrape = || {
        let mut w = PromWriter::new();
        render_upstreams(&mut w, &router);
        w.finish()
    };
    assert_eq!(sample_value(&scrape(), series), Some(0), "member closed");
    let now = Instant::now();
    for _ in 0..3 {
        member.health.record(false, Duration::from_millis(1), now);
    }
    assert_eq!(sample_value(&scrape(), series), Some(1), "member benched");

    // No backup anywhere: no series, not even the family.
    let ep = Endpoint::parse("udp://192.0.2.1:53").unwrap();
    let lone = Arc::new(Upstream::new(1, "u1", ep, Duration::from_millis(400), 1).unwrap());
    let plain = Router::from_groups(vec![Arc::new(Group::new(
        "g",
        vec![lone],
        Strategy::Failover,
    ))]);
    let mut w = PromWriter::new();
    render_upstreams(&mut w, &plain);
    let text = w.finish();
    assert!(
        !text.contains("wayline_upstream_group_on_backup"),
        "{text}"
    );
    assert!(
        !text.contains("wayline_upstream_group_backup_answers_total"),
        "{text}"
    );
}

/// REQ: UPS-013, OBS-011 (ADR-264) — a backup's win is counted once, for its group: a member's win
/// is not, and the winner of another group's query isn't either.
#[test]
fn obs_011_backup_answers_are_counted_per_group() {
    let series = "wayline_upstream_group_backup_answers_total{group=\"g\"}";
    let (group, _member) = backed_up_group();
    let router = Router::from_groups(vec![Arc::clone(&group)]);
    let scrape = || {
        let mut w = PromWriter::new();
        render_upstreams(&mut w, &router);
        w.finish()
    };
    assert_eq!(sample_value(&scrape(), series), Some(0));
    group.note_answer(1);
    assert_eq!(sample_value(&scrape(), series), Some(0), "a member's win");
    group.note_answer(2);
    group.note_answer(2);
    assert_eq!(sample_value(&scrape(), series), Some(2), "two backup wins");
    group.note_answer(0);
    group.note_answer(77);
    assert_eq!(sample_value(&scrape(), series), Some(2), "unknown ids");
}

/// REQ: FLT-004, OBS-005 (ADR-206) — Check now and Refresh now are one counter by op and result,
/// every series there from the start, on a node with lists or without.
#[test]
fn flt_004_the_manual_list_counter_is_exported() {
    let text = render(&sources());
    assert!(
        text.contains("# TYPE wayline_list_manual_total counter\n"),
        "{text}"
    );
    for op in ["check", "refresh"] {
        for result in ["updated", "unchanged", "held", "failed", "refused"] {
            let series = format!("wayline_list_manual_total{{op=\"{op}\",result=\"{result}\"}}");
            assert!(sample_value(&text, &series).is_some(), "{series}");
        }
    }
}

/// REQ: OBS-040 (ADR-225) — the history store's errors are one counter by operation, every
/// series there from the start.
#[test]
fn obs_040_the_rollup_error_counter_is_exported() {
    let text = render(&sources());
    assert!(
        text.contains("# TYPE wayline_rollup_errors_total counter\n"),
        "{text}"
    );
    for op in ["open", "write", "read"] {
        let series = format!("wayline_rollup_errors_total{{op=\"{op}\"}}");
        assert!(sample_value(&text, &series).is_some(), "{series}");
    }
}

/// REQ: DNS-020 (ADR-039) — connections whose PROXY header named no client address are one
/// counter with a `kind` label, summed over the `tcp`, `dot` and `doh` listeners; with no such
/// connection every kind is there, at 0.
#[test]
fn dns_020_proxy_headers_without_an_address_are_exported_by_kind() {
    use std::sync::atomic::Ordering::Relaxed;
    let src = sources();
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_proxy_protocol_no_address_total counter\n"),
        "{text}"
    );
    for kind in ["local", "unspec", "unix"] {
        let series = format!("wayline_proxy_protocol_no_address_total{{kind=\"{kind}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }
    let (tcp, dot, doh) = (
        Arc::new(TcpStats::default()),
        Arc::new(TcpStats::default()),
        Arc::new(DohStats::default()),
    );
    tcp.proxy_no_address.local.fetch_add(2, Relaxed);
    dot.proxy_no_address.unix.fetch_add(1, Relaxed);
    doh.proxy_no_address.local.fetch_add(1, Relaxed);
    doh.proxy_no_address.unspec.fetch_add(4, Relaxed);
    src.tcp.store(Arc::new(vec![tcp, dot]));
    src.doh.store(Arc::new(vec![doh]));
    let text = render(&src);
    for (kind, want) in [("local", 3), ("unspec", 4), ("unix", 1)] {
        let series = format!("wayline_proxy_protocol_no_address_total{{kind=\"{kind}\"}}");
        assert_eq!(sample_value(&text, &series), Some(want), "{series}");
    }
    assert_eq!(
        sample_value(&text, "wayline_proxy_protocol_rejected_total"),
        Some(0)
    );
}

/// REQ: DNS-003, OBS-005 (ADR-194) — the refusals of `doh` listeners behind listed proxies are one
/// counter with a `reason` label, summed over the DoH listeners; with none, both reasons are
/// there, at 0. A refusal is never counted as a kept no-address connection.
#[test]
fn dns_003_forwarded_refusals_are_exported_by_reason() {
    use std::sync::atomic::Ordering::Relaxed;
    let src = sources();
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_doh_forwarded_refused_total counter\n"),
        "{text}"
    );
    for reason in ["unlisted_peer", "no_client_address"] {
        let series = format!("wayline_doh_forwarded_refused_total{{reason=\"{reason}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }
    let (a, b) = (Arc::new(DohStats::default()), Arc::new(DohStats::default()));
    a.unlisted_peer.fetch_add(2, Relaxed);
    a.no_client_address.fetch_add(1, Relaxed);
    b.unlisted_peer.fetch_add(5, Relaxed);
    b.no_client_address.fetch_add(3, Relaxed);
    src.doh.store(Arc::new(vec![a, b]));
    let text = render(&src);
    for (reason, want) in [("unlisted_peer", 7), ("no_client_address", 4)] {
        let series = format!("wayline_doh_forwarded_refused_total{{reason=\"{reason}\"}}");
        assert_eq!(sample_value(&text, &series), Some(want), "{series}");
    }
    for kind in ["local", "unspec", "unix"] {
        let series = format!("wayline_proxy_protocol_no_address_total{{kind=\"{kind}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }
}

/// REQ: CLU-009, OBS-005 — the joins a node refused, by reason, in `/metrics`: every reason is there
/// from the start, at 0. Through the cluster listener, a join with a wrong secret counts as
/// `secret`, and one whose join token doesn't allow what it asks for (an eligible node) as
/// `request`; neither as `limit`.
#[tokio::test(flavor = "multi_thread")]
async fn clu_009_join_refusals_are_exported_by_reason() {
    use wayline_cluster::node::{Identity, JoinRequest};
    let dir = tempfile::tempdir().unwrap();
    let addr = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let url = format!("https://{addr}");
    let id = Identity::init(dir.path(), "home", vec![url], "home").unwrap();
    let token = id.create_token(600, None).unwrap();
    let cluster = wayline_cluster::net::Cluster::new(id, "0.1.0");
    let mut src = sources();
    src.cluster = Some(Arc::clone(&cluster));
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_cluster_join_refused_total counter\n"),
        "{text}"
    );
    for reason in ["secret", "limit", "request"] {
        let series = format!("wayline_cluster_join_refused_total{{reason=\"{reason}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }

    let (_stop_tx, stop) = tokio::sync::watch::channel(false);
    tokio::spawn(wayline_cluster::net::serve(
        Arc::clone(&cluster),
        addr,
        stop,
    ));
    let mut up = false;
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(up, "the cluster listener came up");
    let req = |secret: &str, eligible: bool| JoinRequest {
        witness: false,
        ephemeral: false,
        secret: secret.into(),
        csr_pem: wayline_cluster::pki::new_node_key().unwrap().csr_pem,
        advertise: vec![],
        site: "pi".into(),
        eligible,
        version: "0.1.0".into(),
    };
    for _ in 0..2 {
        let e = wayline_cluster::net::join(&token, &req("tt_wrong", false))
            .await
            .unwrap_err();
        assert!(e.contains("unknown or expired"), "{e}");
    }
    let e = wayline_cluster::net::join(&token, &req(&token.secret, true))
        .await
        .unwrap_err();
    assert!(e.contains("can't bring an eligible node"), "{e}");
    let text = render(&src);
    for (reason, want) in [("secret", 2), ("limit", 0), ("request", 1)] {
        let series = format!("wayline_cluster_join_refused_total{{reason=\"{reason}\"}}");
        assert_eq!(sample_value(&text, &series), Some(want), "{series}");
    }
}

/// REQ: CLU-004, OBS-005 (ADR-252) — the requests a node answered busy are in `/metrics` by lane,
/// every lane from the start at 0.
#[test]
fn clu_004_rpc_busy_answers_are_exported_by_lane() {
    use wayline_cluster::node::Identity;
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(
        dir.path(),
        "home",
        vec!["https://127.0.0.1:1".into()],
        "home",
    )
    .unwrap();
    let cluster = wayline_cluster::net::Cluster::new(id, "0.1.0");
    let mut src = sources();
    src.cluster = Some(cluster);
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_cluster_rpc_busy_total counter\n"),
        "{text}"
    );
    for lane in ["reads", "control", "leave"] {
        let series = format!("wayline_cluster_rpc_busy_total{{lane=\"{lane}\"}}");
        assert_eq!(sample_value(&text, &series), Some(0), "{series}");
    }
}

/// REQ: CLU-001, OBS-005 — the cluster port's connections in `/metrics`: open now by kind, and
/// ended by the port by reason, every label from the start at 0. Through a listener with its
/// limits scaled down, a connection that never sends a TLS `ClientHello` is open as `handshake`,
/// then ended by the port as `handshake`.
#[tokio::test(flavor = "multi_thread")]
async fn clu_001_cluster_port_connections_and_endings_are_exported() {
    use wayline_cluster::node::Identity;
    let dir = tempfile::tempdir().unwrap();
    let addr = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let id = Identity::init(dir.path(), "home", vec![format!("https://{addr}")], "home").unwrap();
    let cluster = wayline_cluster::net::Cluster::new(id, "0.1.0");
    let mut src = sources();
    src.cluster = Some(Arc::clone(&cluster));
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_cluster_port_connections gauge\n")
            && text.contains("# TYPE wayline_cluster_port_ended_total counter\n"),
        "{text}"
    );
    let open = |text: &str, kind: &str| {
        sample_value(
            text,
            &format!("wayline_cluster_port_connections{{kind=\"{kind}\"}}"),
        )
    };
    let ended = |text: &str, reason: &str| {
        sample_value(
            text,
            &format!("wayline_cluster_port_ended_total{{reason=\"{reason}\"}}"),
        )
    };
    for kind in ["handshake", "unauthenticated", "member"] {
        assert_eq!(open(&text, kind), Some(0), "{kind}");
    }
    let reasons = [
        "handshake",
        "unauthenticated_lifetime",
        "request_budget",
        "unauthenticated_limit",
    ];
    for reason in reasons {
        assert_eq!(ended(&text, reason), Some(0), "{reason}");
    }

    // 100 ms a second: 0.5 s to the `ClientHello`.
    let limits = wayline_cluster::net::Limits::scaled(Duration::from_millis(100));
    let (_stop_tx, stop) = tokio::sync::watch::channel(false);
    tokio::spawn(wayline_cluster::net::serve_with_limits(
        Arc::clone(&cluster),
        addr,
        stop,
        limits,
    ));
    let mut silent = None;
    for _ in 0..200 {
        if let Ok(s) = tokio::net::TcpStream::connect(addr).await {
            silent = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let _silent = silent.expect("the cluster listener came up");
    let mut seen_open = false;
    for _ in 0..400 {
        let text = render(&src);
        seen_open |= open(&text, "handshake") == Some(1);
        if ended(&text, "handshake") == Some(1) && open(&text, "handshake") == Some(0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let text = render(&src);
    assert!(seen_open, "open as handshake while it sends nothing");
    assert_eq!(ended(&text, "handshake"), Some(1), "{text}");
    assert_eq!(open(&text, "handshake"), Some(0));
    for reason in &reasons[1..] {
        assert_eq!(ended(&text, reason), Some(0), "{reason}");
    }
}

/// REQ: FLT-003, OBS-011 (review 02-09) — the active filter's lookup mode is a gauge: none
/// without a filter, `walk` for a matcher without the index (as before the index is built, or
/// when the snapshot has too many list combinations for it).
#[test]
fn obs_011_lookup_mode_is_exported() {
    let src = sources();
    assert!(!render(&src).contains("wayline_filter_lookup_mode"));
    let matcher = wayline_filter::matcher::Matcher::new(None).unwrap();
    src.pipeline.set_filter(Some(Arc::new(matcher)));
    let text = render(&src);
    assert!(
        text.contains("wayline_filter_lookup_mode{mode=\"walk\"} 1"),
        "{text}"
    );
    assert!(text.contains("wayline_filter_lookup_mode{mode=\"indexed\"} 0"));
}

#[test]
fn ops_003_masked_client_ips_reach_metrics_and_api() {
    use wayline_telemetry::event::{Name, Record};
    let src = sources();
    assert!(render(&src).contains("wayline_client_ips_masked 0"));
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros())
        .try_into()
        .unwrap_or(0);
    let event = |last: u8| wayline_telemetry::QueryEvent {
        ts_us: now_us,
        client_ip: std::net::Ipv4Addr::new(127, 0, 0, last)
            .to_ipv6_mapped()
            .octets(),
        client_ref: 0,
        group: 0,
        qtype: 1,
        qclass: 1,
        rcode: Some(0),
        status: Status::Forwarded,
        proto: Proto::Udp,
        flags: 0x8180,
        rule: None,
        upstream: 1,
        attempts: 1,
        t_total_us: 100,
        t_dnssec_us: 0,
        t_upstream_us: 90,
        resp_size: 60,
        answers: 1,
    };
    {
        let mut agg = src.pipeline.telemetry.aggregates();
        for _ in 0..140 {
            agg.record(&Record::Query(event(1), Name::default()));
        }
        agg.record(&Record::Query(event(2), Name::default()));
    }
    assert!(render(&src).contains("wayline_client_ips_masked 1"));
    let m = src.masked_clients().unwrap();
    assert_eq!((m.share_percent, m.queries), (100, 141));
    assert_eq!(m.sources, ["127.0.0.1", "127.0.0.2"]);
}

/// REQ: OBS-001, OBS-005 (ADR-202) — `/metrics` shows both stage series of
/// `wayline_stage_duration_seconds`: the wait upstream, and within it the DNSSEC validation's own
/// time, each counted from the query events that carry one.
#[test]
fn obs_001_metrics_show_both_stage_series() {
    use wayline_telemetry::event::{Name, Record};
    let src = sources();
    let event = |t_dnssec_us| wayline_telemetry::QueryEvent {
        ts_us: 1,
        client_ip: [0; 16],
        client_ref: 0,
        group: 0,
        qtype: 1,
        qclass: 1,
        rcode: Some(0),
        status: Status::Forwarded,
        proto: Proto::Udp,
        flags: 0x8180,
        rule: None,
        upstream: 1,
        attempts: 1,
        t_total_us: 30_000,
        t_dnssec_us,
        t_upstream_us: 25_000,
        resp_size: 60,
        answers: 1,
    };
    {
        let mut agg = src.pipeline.telemetry.aggregates();
        agg.record(&Record::Query(event(12_000), Name::default()));
        agg.record(&Record::Query(event(0), Name::default()));
    }
    let text = render(&src);
    for (stage, count) in [("upstream", 2), ("dnssec", 1)] {
        let line = format!("wayline_stage_duration_seconds_count{{stage=\"{stage}\"}} {count}");
        assert!(text.contains(&line), "{line}: {text}");
    }
}

/// REQ: OBS-001, OBS-005 (ADR-216) — `/metrics` shows the DNSSEC validator's questions by type, and
/// the time they waited: one series per type in each family, all six types, the counts as counted.
#[test]
fn obs_001_metrics_show_dnssec_question_families() {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::QuestionKind;
    let src = sources();
    let s = &src.pipeline.dnssec_stats;
    s.questions[QuestionKind::Ns.index()].fetch_add(3, Relaxed);
    s.question_us[QuestionKind::Ns.index()].fetch_add(1_500_000, Relaxed);
    s.questions[QuestionKind::Question.index()].fetch_add(1, Relaxed);
    let text = render(&src);
    for family in [
        "wayline_dnssec_questions_total",
        "wayline_dnssec_question_seconds_total",
    ] {
        assert!(
            text.contains(&format!("# TYPE {family} counter")),
            "{family}: {text}"
        );
        let series = text
            .lines()
            .filter(|l| l.starts_with(&format!("{family}{{")))
            .count();
        assert_eq!(series, 6, "{family}: one series per type");
        for k in QuestionKind::ALL {
            let label = format!("{family}{{type=\"{}\"}} ", k.label());
            assert!(text.contains(&label), "{label}: {text}");
        }
    }
    for line in [
        "wayline_dnssec_questions_total{type=\"ns\"} 3",
        "wayline_dnssec_questions_total{type=\"question\"} 1",
        "wayline_dnssec_questions_total{type=\"ds\"} 0",
        "wayline_dnssec_question_seconds_total{type=\"ns\"} 1.5",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}: {text}");
    }
}

/// REQ: OBS-001, NFR-001 (ADR-230) — `/metrics` shows the DNSSEC validator's prefetch: 12 series of
/// `wayline_dnssec_prefetch_total` (3 types, 4 results), the plans, and the questions in flight.
#[test]
fn obs_001_metrics_show_dnssec_prefetch_families() {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::{PrefetchResult, PrefetchType};
    let src = sources();
    let s = &src.pipeline.dnssec_stats;
    s.prefetch[PrefetchType::Ns.index()][PrefetchResult::Asked.index()].fetch_add(5, Relaxed);
    s.prefetch[PrefetchType::Ns.index()][PrefetchResult::Used.index()].fetch_add(4, Relaxed);
    s.prefetch[PrefetchType::Soa.index()][PrefetchResult::Late.index()].fetch_add(1, Relaxed);
    s.prefetch_plans.fetch_add(2, Relaxed);
    s.prefetch_in_flight.fetch_add(3, Relaxed);
    let text = render(&src);
    assert!(
        text.contains("# TYPE wayline_dnssec_prefetch_total counter"),
        "{text}"
    );
    let series = text
        .lines()
        .filter(|l| l.starts_with("wayline_dnssec_prefetch_total{"))
        .count();
    assert_eq!(series, 12, "three types and four results, always");
    for line in [
        "wayline_dnssec_prefetch_total{type=\"ns\",result=\"asked\"} 5",
        "wayline_dnssec_prefetch_total{type=\"ns\",result=\"used\"} 4",
        "wayline_dnssec_prefetch_total{type=\"ds\",result=\"skipped\"} 0",
        "wayline_dnssec_prefetch_total{type=\"soa\",result=\"late\"} 1",
        "wayline_dnssec_prefetch_plans_total 2",
        "wayline_dnssec_prefetch_in_flight 3",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}: {text}");
    }
    assert!(text.contains("# TYPE wayline_dnssec_prefetch_in_flight gauge"));
}

/// REQ: DNS-011, NFR-001, OBS-005 (ADR-217) — `/metrics` shows the DNSSEC validator's question
/// cache: its answers (`hit`) and the questions it could have answered that went upstream (`miss`),
/// for NS, DS, DNSKEY and SOA, and the answers it keeps and their bytes.
#[test]
fn dns_011_metrics_show_the_question_cache() {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::QuestionKind;
    let src = sources();
    let s = &src.pipeline.dnssec_stats;
    s.question_cache_hits[QuestionKind::Ds.index()].fetch_add(3, Relaxed);
    s.question_cache_misses[QuestionKind::Ns.index()].fetch_add(2, Relaxed);
    s.question_cache_entries.fetch_add(7, Relaxed);
    s.question_cache_bytes.fetch_add(4096, Relaxed);
    let text = render(&src);
    let family = "wayline_dnssec_question_cache_total";
    assert!(text.contains(&format!("# TYPE {family} counter")), "{text}");
    let series = text
        .lines()
        .filter(|l| l.starts_with(&format!("{family}{{")))
        .count();
    assert_eq!(series, 8, "four types, hit and miss");
    for line in [
        "wayline_dnssec_question_cache_total{type=\"ds\",result=\"hit\"} 3",
        "wayline_dnssec_question_cache_total{type=\"ns\",result=\"miss\"} 2",
        "wayline_dnssec_question_cache_total{type=\"dnskey\",result=\"hit\"} 0",
        "wayline_dnssec_question_cache_entries 7",
        "wayline_dnssec_question_cache_bytes 4096",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}: {text}");
    }
    assert!(text.contains("# TYPE wayline_dnssec_question_cache_entries gauge"));
}

/// REQ: OBS-002, OBS-005 — rings of threads that share a name (Tokio's workers) are one
/// series each, summed: a label set never repeats within a scrape (Prometheus would keep
/// only the first sample).
#[test]
fn obs_005_ring_series_are_unique_per_thread_name() {
    let hub = wayline_telemetry::Hub::new(1 << 16);
    let ev = wayline_telemetry::QueryEvent {
        ts_us: 1,
        client_ip: [0; 16],
        client_ref: 0,
        group: 0,
        qtype: 1,
        qclass: 1,
        rcode: Some(0),
        status: Status::Cached,
        proto: Proto::Udp,
        flags: 0x8180,
        rule: None,
        upstream: 0,
        attempts: 0,
        t_total_us: 10,
        t_dnssec_us: 0,
        t_upstream_us: 0,
        resp_size: 60,
        answers: 1,
    };
    let workers: Vec<_> = (0..3)
        .map(|_| {
            let hub = Arc::clone(&hub);
            std::thread::Builder::new()
                .name("twin".into())
                .spawn(move || hub.emit_query(&ev, b"\x01a\x00"))
                .unwrap()
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let mut w = PromWriter::new();
    render_telemetry(&mut w, &hub);
    let text = w.finish();
    assert!(
        text.contains("wayline_telemetry_events_total{ring=\"twin\"} 3"),
        "{text}"
    );
    assert!(
        text.contains("wayline_telemetry_dropped_total{ring=\"twin\"} 0"),
        "{text}"
    );
    assert_eq!(text.matches("ring=\"twin\"").count(), 2, "{text}");
}

// REQ: FLT-004 — an inline list is never fetched, so it reports no last-success time (it would
// trip the "> 48 h" list alert two days after every config edit); its other gauges remain.
#[test]
fn flt_004_inline_lists_report_no_last_success() {
    let meta = |source: &str| ListMeta {
        source: source.into(),
        content_hash: Some("h".into()),
        bytes: 10,
        last_success: Some(1_000),
        last_changed: Some(900),
        ..ListMeta::default()
    };
    let status = vec![
        ("remote".to_owned(), meta("https://example.com/l.txt")),
        ("allowed".to_owned(), meta("inline:0123456789abcdef")),
    ];
    let mut w = PromWriter::new();
    render_list_status(&mut w, &status);
    let text = w.finish();
    assert!(
        text.contains("wayline_list_last_success_timestamp_seconds{list=\"remote\"} 1000"),
        "{text}"
    );
    assert!(
        !text.contains("wayline_list_last_success_timestamp_seconds{list=\"allowed\"}"),
        "{text}"
    );
    for family in [
        "wayline_list_source_bytes",
        "wayline_list_last_change_timestamp_seconds",
        "wayline_list_fetch_consecutive_failures",
    ] {
        assert!(
            text.contains(&format!("{family}{{list=\"allowed\"}}")),
            "{text}"
        );
    }
}

// REQ: FLT-004 (ADR-147) — a list the configuration disables is left out of the `wayline_list_*`
// metrics. Its fetch state is kept (re-enabling needs no download), so without this a list that
// was failing when an operator disabled it kept its frozen failure count and last success in
// `/metrics` until the node restarted, and `WaylineListStale` kept firing for it. The test
// drives `render` as `/metrics` does: the fetcher holds the list's state, then the configuration
// turns the list off, then on again.
#[test]
fn flt_004_disabled_lists_are_left_out_of_the_list_metrics() {
    use wayline_filter::fetch::{
        Client, FetchSettings, ListSource, ListSpec, Store, SystemResolver,
    };
    let config = |broken_enabled: bool| {
        let toml = format!(
            "[[list]]\nname = \"broken\"\nurl = \"https://example.com/broken.txt\"\n\
             enabled = {broken_enabled}\n\
             [[list]]\nname = \"other\"\nurl = \"https://example.com/other.txt\"\n\
             [[list]]\nname = \"mine\"\nrules = [\"||inline.example^\"]\n"
        );
        wayline_config::Loader::new()
            .toml_str("t.toml", toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config
    };
    let on = config(true);
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(tmp.path()).unwrap();
    // Two URL lists that have been failing for a long time after a success, as saved on disk.
    for name in ["broken", "other"] {
        store.save_source(name, b"a.example\n").unwrap();
        let meta = ListMeta {
            source: format!("https://example.com/{name}.txt"),
            content_hash: Some("h".into()),
            bytes: 10,
            lines: 1,
            last_attempt: Some(5_000),
            last_success: Some(1_000),
            last_changed: Some(900),
            last_error: Some("connection refused".into()),
            consecutive_failures: 40,
            ..ListMeta::default()
        };
        store.save_meta(name, &meta).unwrap();
    }
    let fetcher = Arc::new(Fetcher::new(
        store,
        Client::new(Arc::new(SystemResolver), &[]).unwrap(),
        FetchSettings::from_config(&on),
    ));
    // `due` loads each enabled list's saved state, as the fetch loop does; the extra spec is a
    // list the configuration doesn't hold, like a blocked service's (`services::expand`).
    let mut specs = ListSpec::from_config(&on);
    specs.push(ListSpec {
        name: "service_x".into(),
        source: ListSource::Inline(vec!["||x.example^".into()]),
        refresh: Duration::from_hours(24),
        max_bytes: 1 << 20,
        enabled: true,
    });
    let _ = fetcher.due(&specs, 1_000_000);
    let src = sources();
    src.lists
        .store(Some(Arc::new(ListsShared::detached(fetcher))));
    let list_lines = |src: &Sources, name: &str| -> Vec<String> {
        render(src)
            .lines()
            .filter(|l| l.starts_with("wayline_list_") && l.contains(&format!("list=\"{name}\"")))
            .map(str::to_owned)
            .collect()
    };

    // Enabled: all four families, with the saved values.
    src.config.store(Arc::new(on.clone()));
    let before = list_lines(&src, "broken");
    assert_eq!(before.len(), 4, "{before:?}");
    assert!(
        before.contains(&"wayline_list_fetch_consecutive_failures{list=\"broken\"} 40".into()),
        "{before:?}"
    );
    assert!(
        before
            .contains(&"wayline_list_last_success_timestamp_seconds{list=\"broken\"} 1000".into()),
        "{before:?}"
    );

    // Disabled: nothing for it; every other list, and the one the config doesn't hold, stays.
    src.config.store(Arc::new(config(false)));
    let off = list_lines(&src, "broken");
    assert!(off.is_empty(), "a disabled list still reports: {off:?}");
    for name in ["other", "mine", "service_x"] {
        assert!(
            !list_lines(&src, name).is_empty(),
            "{name} lost its metrics"
        );
    }
    assert_eq!(list_lines(&src, "other").len(), 4);

    // Enabled again: the state the fetcher kept is back, unchanged.
    src.config.store(Arc::new(on));
    assert_eq!(list_lines(&src, "broken"), before);
}

// REQ: FLT-004 — what a list that has never loaded exports: a failure count and no last-success
// time (the chart's `WaylineListNeverLoaded` reads exactly that pair). A list that succeeded
// once, however long ago, has both.
#[test]
fn flt_004_a_list_that_never_loaded_reports_failures_but_no_last_success() {
    let url = "https://example.com/l.txt".to_owned();
    let status = vec![
        (
            "typo".to_owned(),
            ListMeta {
                source: url.clone(),
                last_attempt: Some(5_000),
                last_error: Some("HTTP 404".into()),
                consecutive_failures: 7,
                ..ListMeta::default()
            },
        ),
        (
            "old".to_owned(),
            ListMeta {
                source: url,
                content_hash: Some("h".into()),
                last_attempt: Some(5_000),
                last_success: Some(10),
                last_error: Some("HTTP 404".into()),
                consecutive_failures: 7,
                ..ListMeta::default()
            },
        ),
    ];
    let mut w = PromWriter::new();
    render_list_status(&mut w, &status);
    let text = w.finish();
    assert!(
        text.contains("wayline_list_fetch_consecutive_failures{list=\"typo\"} 7"),
        "{text}"
    );
    assert!(
        !text.contains("wayline_list_last_success_timestamp_seconds{list=\"typo\"}"),
        "{text}"
    );
    assert!(
        text.contains("wayline_list_fetch_consecutive_failures{list=\"old\"} 7"),
        "{text}"
    );
    assert!(
        text.contains("wayline_list_last_success_timestamp_seconds{list=\"old\"} 10"),
        "{text}"
    );
}

// REQ: CLU-002 (ADR-125) — a node without the router (a resolver pod) names a device by
// what the other nodes' routers know; this node's own sources still come first.
#[test]
fn clu_002_device_names_fall_back_to_the_peers() {
    use crate::devices::{Lease, Names};
    let src = sources();
    let ip = std::net::Ipv4Addr::new(192, 168, 5, 2);
    let lease = |name: &str| Lease {
        mac: String::new(),
        ip,
        hostname: Some(name.into()),
        expires: 0,
        offline: false,
        unsure: false,
        stale: false,
    };
    let name = || crate::api_backend::device_name(&src, ip.to_ipv6_mapped().octets());
    assert_eq!(name(), None);
    src.pipeline.peer_names.store(Arc::new(Names {
        routers: [(ip, lease("k8s"))].into(),
        mdns: std::collections::HashMap::new(),
        vetted: false,
    }));
    assert_eq!(name().as_deref(), Some("k8s"));
    src.pipeline
        .mdns_names
        .store(Arc::new([(ip, lease("k8s-local"))].into()));
    assert_eq!(name().as_deref(), Some("k8s-local"), "own sources first");
}

// REQ: FLT-006, OBS-005 (ADR-183) — `wayline_neighbors` counts the kernel's entries only (the
// routers' and members' are counted apart, by whose router), and the bindings withheld have a
// gauge of their own.
#[test]
fn flt_006_router_macs_metrics() {
    use wayline_policy::MacTable;
    let src = sources();
    let ip = |last: u8| std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, last));
    let mac = |n: u8| [0x02, 0, 0, 0, 0, n];
    let before = render(&src);
    for line in [
        "wayline_neighbors 0\n",
        "wayline_router_macs{source=\"router\"} 0\n",
        "wayline_router_macs{source=\"peer\"} 0\n",
        "wayline_router_macs_unsure 0\n",
    ] {
        assert!(before.contains(line), "{line}: {before}");
    }
    src.pipeline.neighbors.swap(MacTable::from_sources(
        [(ip(1), mac(1)), (ip(2), mac(2)), (ip(3), mac(3))],
        [(ip(4), mac(4)), (ip(5), mac(5))],
        [(ip(6), mac(6))],
        4,
    ));
    let text = render(&src);
    for line in [
        "wayline_neighbors 3\n",
        "wayline_router_macs{source=\"router\"} 2\n",
        "wayline_router_macs{source=\"peer\"} 1\n",
        "wayline_router_macs_unsure 4\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    assert!(
        text.contains("# TYPE wayline_router_macs gauge\n")
            && text.contains("# TYPE wayline_router_macs_unsure gauge\n"),
        "{text}"
    );
    assert!(
        !text.contains("0 is normal"),
        "the neighbor table is read whenever it is on, so 0 is no longer normal: {text}"
    );
}

/// REQ: OBS-005 (issue #108) — a query of group index `group` (the numbering of the policy it
/// was answered under). A block is a quick rule's: its `list` label needs no filter snapshot.
fn group_query(group: u16, status: Status) -> wayline_telemetry::QueryEvent {
    let blocked = status == Status::Blocked;
    wayline_telemetry::QueryEvent {
        ts_us: 1_700_000_000_000_000,
        client_ip: std::net::Ipv4Addr::new(10, 0, 0, 7)
            .to_ipv6_mapped()
            .octets(),
        client_ref: 0,
        group,
        qtype: 1,
        qclass: 1,
        rcode: Some(if blocked { 3 } else { 0 }),
        status,
        proto: Proto::Udp,
        flags: 0x8180,
        rule: blocked.then_some(wayline_telemetry::event::Rule {
            list: 0,
            kind: wayline_telemetry::event::RuleKind::Quick,
            allow: false,
        }),
        upstream: 0,
        attempts: 0,
        t_total_us: 100,
        t_dnssec_us: 0,
        t_upstream_us: 0,
        resp_size: 60,
        answers: 0,
    }
}

/// Folds `n` queries of the group named `group` (by its index in the current policy, as the
/// query path numbers it) into the aggregates.
fn fold_group(src: &Sources, group: &str, status: Status, n: usize) {
    use wayline_telemetry::event::{Name, Record};
    let g = src
        .pipeline
        .current()
        .policy
        .clients
        .group_id(group)
        .unwrap();
    let mut agg = src.pipeline.telemetry.aggregates();
    for _ in 0..n {
        agg.record(&Record::Query(group_query(g, status), Name::default()));
    }
}

/// Reloads `src`'s pipeline with the configuration `toml` (its groups).
fn reload_groups(src: &Sources, toml: &str) {
    let cfg = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    src.pipeline.reload(
        Arc::new(Router::default()),
        crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
    );
}

/// The value of `series` (its name and labels as `/metrics` writes them) in `text`.
fn sample_value(text: &str, series: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' ')?.parse().ok())
}

/// REQ: OBS-005 (issue #108) — `wayline_group_queries_total` stays with its group's name across
/// a reload. A group added while `default` is implicit takes `default`'s index (0; `default` moves
/// to 1): it starts at zero, and `default` keeps its count and goes on from it.
#[test]
fn obs_005_group_counters_keep_their_name_across_a_reload() {
    let src = sources();
    let default = "wayline_group_queries_total{group=\"default\",status=\"forwarded\"}";
    fold_group(&src, "default", Status::Forwarded, 5);
    assert_eq!(sample_value(&render(&src), default), Some(5));
    reload_groups(&src, "[[group]]\nname = \"aaa-test\"\n");
    let names: Vec<String> = src
        .pipeline
        .current()
        .policy
        .clients
        .groups()
        .iter()
        .map(|g| g.name.to_string())
        .collect();
    assert_eq!(
        names,
        ["aaa-test", "default"],
        "the new group takes index 0"
    );
    let text = render(&src);
    assert_eq!(sample_value(&text, default), Some(5), "{text}");
    assert!(
        !text.contains("wayline_group_queries_total{group=\"aaa-test\""),
        "a new group starts at zero: {text}"
    );
    fold_group(&src, "default", Status::Forwarded, 1);
    let text = render(&src);
    assert_eq!(sample_value(&text, default), Some(6), "{text}");
    assert!(
        !text.contains("wayline_group_queries_total{group=\"aaa-test\""),
        "{text}"
    );
}

/// REQ: OBS-005 (issue #108) — a group a reload removes takes its counts with it: the groups
/// after it keep their own (none gets another group's total), nothing is left under `other`,
/// and a group of that name added back starts at zero.
#[test]
fn obs_005_a_removed_group_lends_no_count() {
    let src = sources();
    let q = |g: &str| format!("wayline_group_queries_total{{group=\"{g}\",status=\"forwarded\"}}");
    reload_groups(
        &src,
        "[[group]]\nname = \"aaa\"\n[[group]]\nname = \"bbb\"\n",
    );
    fold_group(&src, "aaa", Status::Forwarded, 2);
    fold_group(&src, "bbb", Status::Forwarded, 3);
    fold_group(&src, "default", Status::Forwarded, 4);
    reload_groups(&src, "[[group]]\nname = \"bbb\"\n");
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("bbb")), Some(3), "{text}");
    assert_eq!(sample_value(&text, &q("default")), Some(4), "{text}");
    assert!(
        !text.contains("wayline_group_queries_total{group=\"aaa\""),
        "{text}"
    );
    assert!(
        !text.contains("wayline_group_queries_total{group=\"other\""),
        "{text}"
    );
    fold_group(&src, "bbb", Status::Forwarded, 1);
    reload_groups(
        &src,
        "[[group]]\nname = \"aaa\"\n[[group]]\nname = \"bbb\"\n",
    );
    let text = render(&src);
    assert!(
        !text.contains("wayline_group_queries_total{group=\"aaa\""),
        "added back, it starts at zero: {text}"
    );
    assert_eq!(sample_value(&text, &q("bbb")), Some(4), "{text}");
    assert_eq!(sample_value(&text, &q("default")), Some(4), "{text}");
}

/// REQ: OBS-005 (issue #108) — `wayline_blocked_total` (and the `blocked` status of
/// `wayline_group_queries_total`) follows its group to its new index, and ends with a group
/// a reload removes.
#[test]
fn obs_005_blocked_counters_follow_their_group() {
    let src = sources();
    let b = |g: &str| format!("wayline_blocked_total{{group=\"{g}\",list=\"quick\"}}");
    let q = |g: &str| format!("wayline_group_queries_total{{group=\"{g}\",status=\"blocked\"}}");
    reload_groups(&src, "[[group]]\nname = \"kids\"\n");
    fold_group(&src, "kids", Status::Blocked, 2);
    fold_group(&src, "default", Status::Blocked, 3);
    reload_groups(
        &src,
        "[[group]]\nname = \"aaa-test\"\n[[group]]\nname = \"kids\"\n",
    );
    let text = render(&src);
    assert_eq!(sample_value(&text, &b("kids")), Some(2), "{text}");
    assert_eq!(sample_value(&text, &b("default")), Some(3), "{text}");
    assert_eq!(sample_value(&text, &q("kids")), Some(2), "{text}");
    assert_eq!(sample_value(&text, &q("default")), Some(3), "{text}");
    assert!(
        !text.contains("wayline_blocked_total{group=\"aaa-test\""),
        "{text}"
    );
    fold_group(&src, "kids", Status::Blocked, 1);
    assert_eq!(sample_value(&render(&src), &b("kids")), Some(3));
    reload_groups(&src, "[[group]]\nname = \"aaa-test\"\n");
    let text = render(&src);
    assert!(
        !text.contains("wayline_blocked_total{group=\"kids\""),
        "{text}"
    );
    assert!(
        !text.contains("wayline_blocked_total{group=\"aaa-test\""),
        "{text}"
    );
    assert!(
        !text.contains("wayline_blocked_total{group=\"unknown\""),
        "{text}"
    );
    assert_eq!(sample_value(&text, &b("default")), Some(3), "{text}");
}

/// REQ: OBS-005 (issue #108) — `wayline_upstream_duration_seconds` stays with its upstream's
/// name when a reload renumbers the upstreams (an ID is the upstream's place in the
/// configuration, from 1): one added in front starts empty, the others keep their histograms,
/// and one removed takes its histogram along.
#[test]
fn obs_005_upstream_histograms_keep_their_name_across_a_reload() {
    use wayline_telemetry::event::{Record, UpstreamEvent};
    let src = sources();
    let reload = |names: &[&str]| {
        let upstreams: Vec<String> = names
            .iter()
            .map(|n| format!("[[upstream]]\nname = \"{n}\"\nurl = \"udp://192.0.2.1:53\"\n"))
            .collect();
        let members: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
        let toml = format!(
            "{}[[upstream_group]]\nname = \"default\"\nmembers = [{}]\n",
            upstreams.concat(),
            members.join(", ")
        );
        let cfg = wayline_config::Loader::new()
            .toml_str("t.toml", &toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        src.pipeline.reload(
            Arc::new(Router::from_config(&cfg).unwrap()),
            crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
        );
    };
    let fold = |name: &str, n: usize| {
        let id = src
            .pipeline
            .current()
            .router
            .upstreams()
            .iter()
            .find(|u| u.name == name)
            .unwrap()
            .id;
        let mut agg = src.pipeline.telemetry.aggregates();
        for _ in 0..n {
            agg.record(&Record::Upstream(UpstreamEvent {
                ts_us: 1_700_000_000_000_000,
                upstream: id,
                latency_us: 1_500,
                ok: true,
                attempts: 1,
            }));
        }
    };
    let count = |text: &str, u: &str| {
        sample_value(
            text,
            &format!(
                "wayline_upstream_duration_seconds_count{{upstream=\"{u}\",protocol=\"udp\"}}"
            ),
        )
    };
    reload(&["a", "b"]);
    fold("a", 2);
    fold("b", 3);
    assert_eq!(count(&render(&src), "a"), Some(2));
    reload(&["c", "a", "b"]);
    let text = render(&src);
    assert_eq!(count(&text, "a"), Some(2), "{text}");
    assert_eq!(count(&text, "b"), Some(3), "{text}");
    assert_eq!(
        count(&text, "c").unwrap_or(0),
        0,
        "a new upstream starts empty: {text}"
    );
    reload(&["c", "b"]);
    let text = render(&src);
    assert_eq!(count(&text, "a"), None, "{text}");
    assert_eq!(count(&text, "b"), Some(3), "{text}");
    assert_eq!(count(&text, "c").unwrap_or(0), 0, "{text}");
    fold("b", 1);
    assert_eq!(count(&render(&src), "b"), Some(4));
}

/// REQ: OBS-005 (issue #108) — a reload that keeps every group's name and place moves no
/// counter, also when the groups' settings change.
#[test]
fn obs_005_unchanged_groups_keep_every_counter() {
    let src = sources();
    let groups = "[[group]]\nname = \"kids\"\n[[group]]\nname = \"default\"\n";
    reload_groups(&src, groups);
    fold_group(&src, "kids", Status::Forwarded, 2);
    fold_group(&src, "kids", Status::Blocked, 1);
    fold_group(&src, "default", Status::Forwarded, 3);
    fold_group(&src, "default", Status::Blocked, 4);
    let series = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| {
                l.starts_with("wayline_group_queries_total{")
                    || l.starts_with("wayline_blocked_total{")
            })
            .map(str::to_owned)
            .collect()
    };
    let before = series(&render(&src));
    assert_eq!(before.len(), 6, "{before:?}");
    reload_groups(&src, groups);
    assert_eq!(series(&render(&src)), before, "the same configuration");
    reload_groups(
        &src,
        "[[group]]\nname = \"kids\"\nblock_mode = \"nxdomain\"\npriority = 10\n[[group]]\nname = \"default\"\n",
    );
    assert_eq!(
        series(&render(&src)),
        before,
        "the same groups, other settings"
    );
}

/// `n` `[[group]]` entries named `g0`, `g1`, ...: with the implicit `default` (always last), a
/// table of `n + 1` groups.
fn many_groups(n: usize) -> String {
    (0..n)
        .map(|i| format!("[[group]]\nname = \"g{i}\"\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// The `wayline_group_queries_total` samples of `text`, checked to be each written once (two
/// samples with the same labels would be one series written twice).
fn group_samples(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("wayline_group_queries_total{"))
        .collect();
    let mut keys: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.rsplit_once(' ').map(|(k, _)| k))
        .collect();
    keys.sort_unstable();
    let n = keys.len();
    keys.dedup();
    assert_eq!(keys.len(), n, "a series written twice: {lines:?}");
    lines
}

/// REQ: OBS-005, FLT-005 (ADR-050) — a checked configuration holds at most 63 groups plus
/// `default`, so the 64 rows the per-group counters keep give every group a series of its own:
/// at the cap the 64th group (`default`) has its own count, nothing is `other`, and a reload
/// that renumbers the groups moves no total to another name. A 64th `[[group]]` is refused (a
/// guard: if the cap is ever raised, this fails first, and the 64-row rule needs a decision).
#[test]
fn obs_005_the_group_cap_gives_every_group_its_own_series() {
    let q = |g: &str| format!("wayline_group_queries_total{{group=\"{g}\",status=\"forwarded\"}}");
    let src = sources();
    reload_groups(&src, &many_groups(63));
    assert_eq!(src.pipeline.current().policy.clients.groups().len(), 64);
    fold_group(&src, "g0", Status::Forwarded, 1);
    fold_group(&src, "g62", Status::Forwarded, 2);
    fold_group(&src, "default", Status::Forwarded, 3);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g0")), Some(1), "{text}");
    assert_eq!(sample_value(&text, &q("g62")), Some(2), "{text}");
    assert_eq!(
        sample_value(&text, &q("default")),
        Some(3),
        "the 64th: {text}"
    );
    assert!(
        !text.contains("wayline_group_queries_total{group=\"other\""),
        "{text}"
    );
    group_samples(&text);

    let renumbered = format!(
        "{}[[group]]\nname = \"zzz\"\n",
        many_groups(63).replacen("[[group]]\nname = \"g0\"\n", "", 1)
    );
    reload_groups(&src, &renumbered);
    assert_eq!(src.pipeline.current().policy.clients.groups().len(), 64);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g62")), Some(2), "{text}");
    assert_eq!(sample_value(&text, &q("default")), Some(3), "{text}");
    for gone in ["g0", "zzz", "other"] {
        assert!(
            !text.contains(&format!("wayline_group_queries_total{{group=\"{gone}\"")),
            "{gone}: {text}"
        );
    }
    group_samples(&text);

    let refused = wayline_config::Loader::new()
        .toml_str("t.toml", many_groups(64))
        .env(Vec::<(String, String)>::new())
        .load();
    let errors = refused.err().unwrap_or_default();
    assert!(
        errors
            .iter()
            .any(|e| e.to_string() == "group: at most 63 groups (plus `default`)"),
        "a 64th group is refused: {errors:?}"
    );
}

/// Reloads `src`'s pipeline with the groups `first` (if any), then `g0` to `g{n-1}`, then the
/// implicit `default`, without the configuration check: past the 63 groups a checked
/// configuration allows, for the table the shared row is for (ADR-050).
fn reload_unchecked(src: &Sources, first: Option<&str>, n: usize) {
    let mut cfg = wayline_config::Loader::new()
        .toml_str("t.toml", "[[group]]\nname = \"g0\"\n")
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let template = cfg.group[0].clone();
    cfg.group = first
        .map(str::to_owned)
        .into_iter()
        .chain((0..n).map(|i| format!("g{i}")))
        .map(|name| wayline_config::GroupConfig {
            name: wayline_config::SafeString::new(name).unwrap(),
            ..template.clone()
        })
        .collect();
    src.pipeline.reload(
        Arc::new(Router::default()),
        crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
    );
}

/// `wayline_group_queries_total{group="other",shared="true"}` for `status`: the row of the
/// groups past the 64th, and of queries counted under a group number the table no longer has.
fn shared_row(status: &str) -> String {
    format!("wayline_group_queries_total{{group=\"other\",shared=\"true\",status=\"{status}\"}}")
}

/// REQ: OBS-005, FLT-005 (ADR-050) — with more than 64 groups (65 and 70 here, past the cap of
/// a checked configuration) the 64th keeps a series of its own, and every group after it
/// counts under `group="other"` (marked `shared="true"`): no group's series holds another
/// group's queries. `wayline_blocked_total` keeps every group's own name.
#[test]
fn obs_005_the_64th_group_keeps_its_series_past_64_groups() {
    let q = |g: &str| format!("wayline_group_queries_total{{group=\"{g}\",status=\"forwarded\"}}");
    let src = sources();
    reload_unchecked(&src, None, 64);
    fold_group(&src, "g62", Status::Forwarded, 1);
    fold_group(&src, "g63", Status::Forwarded, 2);
    fold_group(&src, "default", Status::Forwarded, 3);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g62")), Some(1), "{text}");
    assert_eq!(sample_value(&text, &q("g63")), Some(2), "the 64th: {text}");
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(3),
        "{text}"
    );
    assert_eq!(sample_value(&text, &q("default")), None, "{text}");
    group_samples(&text);

    let src = sources();
    reload_unchecked(&src, None, 69);
    fold_group(&src, "g63", Status::Forwarded, 2);
    fold_group(&src, "g64", Status::Forwarded, 3);
    fold_group(&src, "g68", Status::Forwarded, 4);
    fold_group(&src, "g68", Status::Blocked, 1);
    fold_group(&src, "default", Status::Forwarded, 5);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g63")), Some(2), "{text}");
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(12),
        "{text}"
    );
    assert_eq!(
        sample_value(&text, &shared_row("blocked")),
        Some(1),
        "{text}"
    );
    for g in ["g64", "g68", "default"] {
        assert!(
            !text.contains(&format!("wayline_group_queries_total{{group=\"{g}\"")),
            "{g}: {text}"
        );
    }
    assert_eq!(
        sample_value(
            &text,
            "wayline_blocked_total{group=\"g68\",list=\"quick\"}"
        ),
        Some(1),
        "{text}"
    );
    group_samples(&text);
}

/// REQ: OBS-005 (ADR-050) — past 64 groups, a reload that adds a group moves no total to another
/// name. Added after the 64th, every series stays as it was. Added in front, the 63rd group
/// becomes the 64th with its own count, the old 64th has its series end and its count go on
/// under `other`, and `other` keeps what it had.
#[test]
fn obs_005_a_group_added_past_64_moves_no_total() {
    let q = |g: &str| format!("wayline_group_queries_total{{group=\"{g}\",status=\"forwarded\"}}");
    let src = sources();
    reload_unchecked(&src, None, 64);
    fold_group(&src, "g62", Status::Forwarded, 1);
    fold_group(&src, "g63", Status::Forwarded, 2);
    fold_group(&src, "default", Status::Forwarded, 3);
    reload_unchecked(&src, None, 65);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g62")), Some(1), "{text}");
    assert_eq!(sample_value(&text, &q("g63")), Some(2), "{text}");
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(3),
        "{text}"
    );
    group_samples(&text);

    reload_unchecked(&src, Some("aaa"), 65);
    let text = render(&src);
    assert_eq!(
        sample_value(&text, &q("g62")),
        Some(1),
        "now the 64th: {text}"
    );
    assert_eq!(
        sample_value(&text, &q("g63")),
        None,
        "past the 64th: {text}"
    );
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(5),
        "{text}"
    );
    assert!(
        !text.contains("wayline_group_queries_total{group=\"aaa\""),
        "{text}"
    );
    group_samples(&text);
    fold_group(&src, "g62", Status::Forwarded, 1);
    fold_group(&src, "g63", Status::Forwarded, 1);
    let text = render(&src);
    assert_eq!(sample_value(&text, &q("g62")), Some(2), "{text}");
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(6),
        "{text}"
    );
}

/// REQ: OBS-005 (ADR-050) — a group you named `other` is itself, as on the Flow page (the folded
/// node is told apart by its mark, not by its name): past 64 groups it keeps its own series by
/// its name, without the mark, and never takes the shared row's queries.
#[test]
fn obs_005_a_group_named_other_keeps_its_own_series() {
    let src = sources();
    reload_unchecked(&src, Some("other"), 64);
    fold_group(&src, "other", Status::Forwarded, 2);
    fold_group(&src, "g62", Status::Forwarded, 1);
    fold_group(&src, "g63", Status::Forwarded, 3);
    fold_group(&src, "default", Status::Forwarded, 4);
    let text = render(&src);
    assert_eq!(
        sample_value(
            &text,
            "wayline_group_queries_total{group=\"other\",status=\"forwarded\"}"
        ),
        Some(2),
        "{text}"
    );
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(7),
        "{text}"
    );
    group_samples(&text);
}

/// REQ: OBS-005 (ADR-050) — queries counted under a group number the new table doesn't have (a
/// reload shrank it while they were on their way) are written once, as the shared row, with its
/// mark: never as one `group="other"` sample per number (the same series written twice), and
/// never as a group of yours named `other`. A configuration a check accepts reaches this.
#[test]
fn obs_005_rows_without_a_group_are_one_marked_series() {
    use wayline_telemetry::event::{Name, Record};
    let src = sources();
    reload_groups(
        &src,
        "[[group]]\nname = \"other\"\n[[group]]\nname = \"a\"\n[[group]]\nname = \"b\"\n[[group]]\nname = \"c\"\n",
    );
    reload_groups(&src, "[[group]]\nname = \"other\"\n");
    fold_group(&src, "other", Status::Forwarded, 2);
    {
        // Counted with the previous numbering: `b` (2) and `c` (3), past the new table's end.
        let mut agg = src.pipeline.telemetry.aggregates();
        for g in [2, 3, 3] {
            agg.record(&Record::Query(
                group_query(g, Status::Forwarded),
                Name::default(),
            ));
        }
    }
    let text = render(&src);
    group_samples(&text);
    assert_eq!(
        sample_value(
            &text,
            "wayline_group_queries_total{group=\"other\",status=\"forwarded\"}"
        ),
        Some(2),
        "your group `other`: {text}"
    );
    assert_eq!(
        sample_value(&text, &shared_row("forwarded")),
        Some(3),
        "{text}"
    );
}

/// The series of a sample line (its name and labels, without the value or an exemplar).
fn series_of(line: &str) -> &str {
    match line.find("} ") {
        Some(i) => &line[..=i],
        None => line.split_once(' ').map_or(line, |(k, _)| k),
    }
}

/// REQ: OBS-005 (ADR-050) — one render writes each series once, in every family, also after a
/// reload that shrank the group table while blocks were on their way: blocks counted under group
/// numbers the new table doesn't have (`group="unknown"`), and under list numbers no list has
/// (`list="unknown"`), are summed into one sample per label set, as is the pair cap's
/// `{group="other",list="other"}` with a group and a list of yours both named `other`.
#[test]
fn obs_005_no_series_is_written_twice_after_a_shrinking_reload() {
    use wayline_telemetry::event::{Name, Record, Rule, RuleKind};
    let src = sources();
    reload_groups(
        &src,
        "[[group]]\nname = \"a\"\n[[group]]\nname = \"b\"\n[[group]]\nname = \"c\"\n",
    );
    reload_groups(&src, "[[group]]\nname = \"a\"\n");
    {
        let mut agg = src.pipeline.telemetry.aggregates();
        // Quick-rule blocks counted with the previous numbering: `c` (2) and `default` (3), past
        // the new table's end (`a`, `default`).
        for g in [2, 3, 3] {
            agg.record(&Record::Query(
                group_query(g, Status::Blocked),
                Name::default(),
            ));
        }
        // Blocks of `a` by two list numbers this node has no list for (no snapshot here).
        for list in [3, 5] {
            let mut q = group_query(0, Status::Blocked);
            q.rule = Some(Rule {
                list,
                kind: RuleKind::Domain,
                allow: false,
            });
            agg.record(&Record::Query(q, Name::default()));
        }
    }
    let text = render(&src);
    let mut seen = std::collections::HashSet::new();
    let twice: Vec<&str> = text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(series_of)
        .filter(|s| !seen.insert(*s))
        .collect();
    assert!(twice.is_empty(), "written twice: {twice:?}");
    assert_eq!(
        sample_value(
            &text,
            "wayline_blocked_total{group=\"unknown\",list=\"quick\"}"
        ),
        Some(3),
        "{text}"
    );
    assert_eq!(
        sample_value(
            &text,
            "wayline_blocked_total{group=\"a\",list=\"unknown\"}"
        ),
        Some(2),
        "{text}"
    );
}

/// REQ: CLU-009 (ADR-233) — `wayline_cluster_site_empty` is 1 only while the variable is empty.
#[test]
fn clu_009_the_site_fallback_is_a_metric() {
    use wayline_config::SiteEnv;
    let text = |env: SiteEnv| {
        let mut w = PromWriter::new();
        render_site_env(&mut w, env);
        w.finish()
    };
    assert!(text(SiteEnv::default()).contains("wayline_cluster_site_empty 0"));
    let empty = SiteEnv::from_vars([("WAYLINE_CLUSTER_SITE", "")]);
    assert!(text(empty).contains("wayline_cluster_site_empty 1"));
    let missing = SiteEnv::from_vars([("WAYLINE_CLUSTER_SITE_REQUIRED", "true")]);
    assert!(text(missing).contains("wayline_cluster_site_empty 1"));
    assert!(
        render(&sources()).contains("wayline_cluster_site_empty "),
        "rendered with the rest"
    );
}

/// REQ: OBS-011 (ADR-244) — `wayline_upstream_won_total` counts winning answers per upstream.
#[test]
fn obs_011_metrics_include_upstream_won_total() {
    let src = sources();
    let cfg = wayline_config::Loader::new()
        .toml_str(
            "t.toml",
            "[[upstream]]\nname = \"quad9\"\nurl = \"udp://192.0.2.9:53\"\n\
             [[upstream]]\nname = \"cloudflare\"\nurl = \"udp://192.0.2.1:53\"\n\
             [[upstream_group]]\nname = \"default\"\nmembers = [\"quad9\", \"cloudflare\"]\n",
        )
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    src.pipeline.reload(
        Arc::new(Router::from_config(&cfg).unwrap()),
        crate::pipeline::Policy::from_config(&cfg, wayline_policy::LocalData::default()),
    );
    let router = std::sync::Arc::clone(&src.pipeline.current().router);
    let q9 = router
        .upstreams()
        .iter()
        .find(|u| u.name == "quad9")
        .unwrap()
        .id;
    let cf = router
        .upstreams()
        .iter()
        .find(|u| u.name == "cloudflare")
        .unwrap()
        .id;
    router.record_win(q9);
    router.record_win(q9);
    router.record_win(cf);
    router.record_win(0); // ignored
    let text = render(&src);
    assert_eq!(
        sample_value(&text, "wayline_upstream_won_total{upstream=\"quad9\"}"),
        Some(2),
        "{text}"
    );
    assert_eq!(
        sample_value(
            &text,
            "wayline_upstream_won_total{upstream=\"cloudflare\"}"
        ),
        Some(1),
        "{text}"
    );
}
