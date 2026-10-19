//! HTTP endpoints for operators: Prometheus `/metrics` and health probes.
//!
//! REQ: OBS-005 (metrics; the core set for now), OPS-006 (`/healthz`, `/readyz`, `/livez`).
//! The same `allowed_networks` that guard DNS guard this listener until API auth (M3) exists.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use arc_swap::{ArcSwap, ArcSwapOption};
use axum::Router as HttpRouter;
use axum::extract::{ConnectInfo, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use wayline_cache::Cache;
use wayline_config::Cidr;
use wayline_filter::fetch::{Fetcher, ListMeta};

use crate::lists::ListsShared;
use wayline_net::{DohStats, TcpStats, WorkerStats};
use wayline_telemetry::Metrics;
use wayline_telemetry::prom::{CONTENT_TYPE, PromWriter};
use wayline_upstream::Router;
use wayline_upstream::health::{Breaker, Outcome};

/// Everything `/metrics` reads.
#[derive(Debug)]
pub(crate) struct Sources {
    pub(crate) metrics: Arc<Metrics>,
    pub(crate) cache: Arc<Cache>,
    /// Current routing/policy (reloadable) comes from the pipeline.
    pub(crate) pipeline: Arc<crate::pipeline::Pipeline>,
    /// Listener counters; replaced when a reload adds or removes listeners.
    pub(crate) udp: ArcSwap<Vec<Arc<WorkerStats>>>,
    pub(crate) tcp: ArcSwap<Vec<Arc<TcpStats>>>,
    pub(crate) doh: ArcSwap<Vec<Arc<DohStats>>>,
    /// REQ: DNS-004 (T7.7) — DoQ listeners' counters.
    pub(crate) doq: ArcSwap<Vec<Arc<wayline_net::DoqStats>>>,
    /// REQ: OPS-006, OPS-010 — why `/readyz` says what it says: listeners bound, the
    /// cluster's configuration applied (resolver pods), not shutting down, not in maintenance.
    pub(crate) readiness: Arc<crate::readiness::Readiness>,
    /// REQ: OPS-010 — this node's maintenance window.
    pub(crate) maintenance: Arc<crate::maintenance::Maintenance>,
    /// REQ: CLU-014 — this node's failover drills.
    pub(crate) drills: Arc<crate::drill::Drills>,
    /// REQ: OBS-025 — what kind of device each address is.
    pub(crate) identify: Arc<crate::identify::Identifier>,
    /// REQ: CLU-013 — the operator's rollout and pin commands for the publish loop, and what
    /// it last reported.
    pub(crate) rollout: Arc<crate::rollout::Hub>,
    pub(crate) started: Instant,
    pub(crate) allowed: Vec<Cidr>,
    /// The list fetcher and compiler, when this node handles lists.
    pub(crate) lists: ArcSwapOption<ListsShared>,
    /// Query-log write counters, when the query log is on.
    pub(crate) qlog: Option<Arc<wayline_store::qlog::Stats>>,
    /// The running configuration (replaced on reload), for the API.
    pub(crate) config: ArcSwap<wayline_config::Config>,
    /// The config files alone (what the API's entries are merged onto; ADR-040).
    pub(crate) file_config: ArcSwap<wayline_config::Config>,
    /// The config files' paths, for backups (ADR-063).
    pub(crate) config_files: Vec<std::path::PathBuf>,
    /// Update status from the signed release index (ADR-046).
    pub(crate) update: Arc<std::sync::Mutex<wayline_api::model::UpdateStatus>>,
    /// Minute/hour/day rollups on disk (spec/06 §3), when they could be opened.
    pub(crate) rollups: Option<Arc<wayline_store::rollup::Rollups>>,
    /// The live tail (OBS-008), unless the privacy level forbids it.
    pub(crate) tail: Option<Arc<crate::tail::Tail>>,
    /// The device anomaly engine (OBS-013), unless disabled.
    pub(crate) anomalies: Option<Arc<crate::anomaly::Anomalies>>,
    /// The machine this node runs on (T6.11), sampled every 15 s.
    pub(crate) host: Arc<crate::host::HostMonitor>,
    /// The cache's last hour and warm start (T6.15).
    pub(crate) cache_history: Arc<crate::cache_history::CacheHistory>,
    /// Sign-in and the audit log, once the API listener has opened `state.db`.
    pub(crate) auth: std::sync::OnceLock<Arc<wayline_api::auth::Auth>>,
    /// REQ: CLU-003 (T9.1) — the hash of the primary's identities this replica last took in.
    pub(crate) identities_applied: std::sync::Mutex<String>,
    /// REQ: OBS-010 (T9.6) — what the alert task last saw and sent.
    pub(crate) alerts: std::sync::Mutex<wayline_api::model::AlertsStatus>,
    /// Masked-client-IP detector state (OPS-003).
    pub(crate) masking: crate::masking::Detector,
    /// This node's cluster channel, when it's in a cluster (CLU-001).
    pub(crate) cluster: Option<Arc<wayline_cluster::net::Cluster>>,
    /// Query-log shipping, both directions (CLU-007).
    pub(crate) ship: Arc<crate::ship::Stats>,
    /// Wakes the Git source's poll at once (its webhook, ADR-049).
    pub(crate) git_poke: Arc<tokio::sync::Notify>,
    /// Asks the main loop to re-read the config files and state.db and apply them; answers
    /// whether it worked (ADR-040).
    pub(crate) reload: tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<bool>>,
    /// REQ: API-002, API-010 (ADR-040) — configuration changes through the API run one at a
    /// time: a plan is checked against the configuration the store then changes.
    pub(crate) config_writes: tokio::sync::Mutex<()>,
    /// REQ: OBS-020 (T11.3) — the synthetic probes' latest results.
    pub(crate) probes: Arc<crate::probes::Probes>,
    /// REQ: OBS-018 (T11.5) — shadow lists' would-be blocks and over-blocking suspects.
    pub(crate) shadow: Arc<crate::shadow::Shadow>,
    /// REQ: OBS-017 (T11.6) — latency exemplars and the queries waiting to go out as traces.
    pub(crate) traces: Arc<crate::traces::Traces>,
}

impl Sources {
    /// REQ: OPS-003 — whether client IPs appear masked in the latest 10-minute window.
    pub(crate) fn masked_clients(&self) -> Option<crate::masking::Masked> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let cfg = self.config.load();
        // REQ: OPS-003, OBS-009 (review 04-04) — at privacy level 2 the analytics keep no client
        // addresses, so every query looks like one client: nothing to judge.
        if cfg.telemetry.qlog.privacy_level >= 2 {
            return None;
        }
        let window = self.pipeline.telemetry.aggregates().recent_clients(now);
        self.masking
            .check(window.as_ref(), &cfg.clients.infrastructure)
    }
}

pub(crate) fn router(src: Arc<Sources>) -> HttpRouter {
    HttpRouter::new()
        .route("/metrics", get(metrics))
        .route("/livez", get(|| async { "ok\n" }))
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(readyz))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&src),
            only_allowed,
        ))
        .with_state(src)
}

/// The API listener's app: `/api/v1/*`, `/metrics` for signed-in users (a viewer token or
/// opt-in HTTP Basic), and open probes (REQ: API-001, API-003, `spec/06` §5). Everything is
/// still limited to `allowed_networks` (ADR-029).
pub(crate) fn api_router(src: Arc<Sources>, auth: Arc<wayline_api::auth::Auth>) -> HttpRouter {
    use wayline_api::auth::routes::{authenticate, require_viewer};
    let local: wayline_api::Shared = Arc::new(crate::api_backend::ApiBackend {
        src: Arc::clone(&src),
    });
    // REQ: CLU-002 — in a cluster, reads cover every node (peers are answered by the
    // handler `serve_peers` installs, API or not).
    let backend: wayline_api::Shared = match &src.cluster {
        Some(c) => Arc::new(crate::federated::Federated::new(local, Arc::clone(c))),
        None => local,
    };
    let metrics = HttpRouter::new()
        .route("/metrics", get(metrics))
        .with_state(Arc::clone(&src))
        .route_layer(middleware::from_fn(require_viewer))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&auth),
            authenticate,
        ));
    wayline_api::router(backend, auth)
        .merge(metrics)
        .route("/livez", get(|| async { "ok\n" }))
        .route("/healthz", get(|| async { "ok\n" }))
        .route("/readyz", get(readyz).with_state(Arc::clone(&src)))
        .layer(middleware::from_fn_with_state(src, only_allowed))
}

/// Serves `app` until `shutdown` resolves.
pub(crate) async fn serve(
    addr: SocketAddr,
    app: HttpRouter,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await;
    });
    Ok(bound)
}

async fn only_allowed(
    State(src): State<Arc<Sources>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if wayline_policy::is_allowed(&src.allowed, peer.ip()) {
        next.run(req).await
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

/// `/readyz?startup=1`: the Kubernetes startup probe's view.
#[derive(Debug, serde::Deserialize)]
struct ReadyQuery {
    #[serde(default)]
    startup: Option<String>,
}

/// REQ: OPS-006, OPS-010 — 200 when ready for traffic, 503 with the reason otherwise
/// (`{"ready":false,"reason":"maintenance"}`, handy in `kubectl describe`). With `startup=1`
/// maintenance doesn't count: a pod restarted inside its window has started, and the
/// startup probe mustn't kill it for being in maintenance (ADR-118, amended).
async fn readyz(
    State(src): State<Arc<Sources>>,
    axum::extract::Query(q): axum::extract::Query<ReadyQuery>,
) -> Response {
    let r = &src.readiness;
    let startup = q
        .startup
        .as_deref()
        .is_some_and(|v| v != "0" && v != "false");
    let ok = if startup { r.started() } else { r.ready() };
    let reason = (!ok).then(|| r.reason()).flatten();
    let body = match reason {
        None if ok => "{\"ready\":true}\n".to_owned(),
        None => "{\"ready\":false}\n".to_owned(),
        Some(why) => format!("{{\"ready\":false,\"reason\":\"{why}\"}}\n"),
    };
    let status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn metrics(State(src): State<Arc<Sources>>, headers: header::HeaderMap) -> Response {
    let text = render(&src);
    // REQ: OBS-017 (T11.6) — OpenMetrics with exemplars for a scraper that asks for it.
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    if src.config.load().telemetry.metrics.exemplars && crate::traces::wants_openmetrics(accept) {
        let body = crate::traces::openmetrics(&text, &src.traces.exemplars());
        return ([(header::CONTENT_TYPE, crate::traces::OPENMETRICS)], body).into_response();
    }
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], text).into_response()
}

/// The node's name: `[node] name`, or the host name.
pub(crate) fn node_name(cfg: &wayline_config::Config) -> String {
    if cfg.node.name.is_empty() {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|h| h.trim().to_owned())
            .unwrap_or_default()
    } else {
        cfg.node.name.to_string()
    }
}

/// Resident set size from /proc (Linux), for the footprint gates in `spec/00` §5.
fn rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// REQ: CLU-001, CLU-008 — peers this node streams with, by state.
/// REQ: CLU-003 (ADR-049) — the Git source, on the node that polls it.
fn git_metrics(src: &Sources, w: &mut PromWriter) {
    let cfg = src.config.load();
    if cfg.cluster.git.is_none() {
        return;
    }
    let s = crate::gitsource::status(&cfg).unwrap_or_default();
    for (name, help, v) in [
        (
            "wayline_cluster_git_refused",
            "1 when the newest commit was refused (invalid, unsigned, or rewound); the cluster stays on the last good one.",
            u64::from(s.refused),
        ),
        (
            "wayline_cluster_git_failing",
            "1 when the last check of the repository failed (unreachable, auth, ...).",
            u64::from(s.error.is_some() && !s.refused),
        ),
        (
            "wayline_cluster_git_commit_timestamp_seconds",
            "Commit time of the configuration in use.",
            u64::try_from(s.time).unwrap_or(0),
        ),
        (
            "wayline_cluster_git_checked_timestamp_seconds",
            "When the repository was last checked.",
            s.checked_ms / 1000,
        ),
    ] {
        w.family(name, "gauge", help).sample(name, &[], v);
    }
}

/// REQ: CLU-008 (T6.14) — where each peer runs, its load, cache, and restarts (per pod in
/// Kubernetes: one series per member, which the expiry of gone pods bounds).
fn peer_detail_metrics(peers: &[wayline_cluster::net::Member], w: &mut PromWriter) {
    w.family(
        "wayline_cluster_peer_info",
        "gauge",
        "Always 1: the peer's Kubernetes node and pod (empty outside Kubernetes) and version.",
    );
    for p in peers {
        w.sample(
            "wayline_cluster_peer_info",
            &[
                ("node", &p.node_id),
                ("site", &p.site),
                ("kube_node", &p.kube_node),
                ("pod", &p.pod),
                ("version", &p.version),
            ],
            1,
        );
    }
    w.family(
        "wayline_cluster_peer_queries_per_second",
        "gauge",
        "Queries per second the peer answered over the last minute (from its heartbeats).",
    );
    for p in peers {
        w.sample(
            "wayline_cluster_peer_queries_per_second",
            &[("node", &p.node_id), ("site", &p.site)],
            crate::cluster::per_second(p.queries_last_minute),
        );
    }
    w.family(
        "wayline_cluster_peer_cache_hit_ratio",
        "gauge",
        "The share of the peer's forwardable answers that came from its cache (fresh, refreshed, or stale) over the last minute (absent without any).",
    );
    for p in peers {
        if let Some(h) = p.cache_hit_permille {
            w.sample(
                "wayline_cluster_peer_cache_hit_ratio",
                &[("node", &p.node_id), ("site", &p.site)],
                f64::from(h) / 1000.0,
            );
        }
    }
    w.family(
        "wayline_cluster_peer_restarts",
        "gauge",
        "Restarts of the peer this node has seen since it started itself.",
    );
    for p in peers {
        w.sample(
            "wayline_cluster_peer_restarts",
            &[("node", &p.node_id), ("site", &p.site)],
            p.restarts,
        );
    }
}

/// REQ: CLU-005 — role, epoch, and the election (ADR-056).
fn election_metrics(c: &wayline_cluster::net::Cluster, w: &mut PromWriter) {
    // ADR-049 — the Git commit this node serves (every node should show the same one).
    let commit = c.local_state().source_commit;
    if !commit.is_empty() {
        w.family(
            "wayline_cluster_config_commit",
            "gauge",
            "1 for the Git commit of the configuration this node serves.",
        )
        .sample("wayline_cluster_config_commit", &[("commit", &commit)], 1);
    }
    let (_, epoch) = c.role();
    let fv = c.failover_view();
    for (name, help, v) in [
        (
            "wayline_cluster_primary",
            "1 when this node is the primary (or an emergency primary).",
            u64::from(c.is_primary()),
        ),
        ("wayline_cluster_epoch", "This node's epoch.", epoch),
        (
            "wayline_cluster_failover_auto",
            "1 when automatic failover runs on this node (auto mode, 3+ voters).",
            u64::from(fv.active),
        ),
        (
            "wayline_cluster_lease_held",
            "1 when this node is the elected primary and its lease holds (it may publish).",
            u64::from(fv.leading.is_some() && c.may_publish()),
        ),
    ] {
        w.family(name, "gauge", help).sample(name, &[], v);
    }
}

/// REQ: CLU-013 — the staged rollout and the pin (the primary reports them).
fn rollout_metrics(src: &Sources, w: &mut PromWriter) {
    let s = src.rollout.status();
    if !s.primary {
        return;
    }
    w.family(
        "wayline_cluster_rollout_stage",
        "gauge",
        "1 while a staged rollout's canary version bakes, else 0 (the primary reports it).",
    )
    .sample(
        "wayline_cluster_rollout_stage",
        &[],
        u8::from(s.active.is_some()),
    );
    if let Some(a) = &s.active {
        let v = format!("{}.{}", a.version.0, a.version.1);
        let started = (a.started_ms / 1000).to_string();
        w.family(
            "wayline_cluster_rollout_info",
            "gauge",
            "1 for the version baking and when its bake began (Unix seconds).",
        )
        .sample(
            "wayline_cluster_rollout_info",
            &[("version", &v), ("started", &started)],
            1,
        );
    }
    w.family(
        "wayline_cluster_pinned",
        "gauge",
        "1 while the cluster is pinned to an older version (changes wait for the unpin).",
    )
    .sample("wayline_cluster_pinned", &[], u8::from(s.pinned.is_some()));
    if let Some(p) = &s.pinned {
        let v = format!("{}.{}", p.to.0, p.to.1);
        w.family(
            "wayline_cluster_pinned_to",
            "gauge",
            "1 for the version the cluster is pinned to.",
        )
        .sample("wayline_cluster_pinned_to", &[("version", &v)], 1);
    }
    w.family(
        "wayline_cluster_rollouts_total",
        "counter",
        "Staged rollouts since the primary's process started, by outcome (started, promoted, failed, aborted, skipped) and pins (pinned, unpinned).",
    );
    for outcome in [
        "started", "promoted", "failed", "aborted", "skipped", "pinned", "unpinned",
    ] {
        w.sample(
            "wayline_cluster_rollouts_total",
            &[("outcome", outcome)],
            s.counts.get(outcome).copied().unwrap_or(0),
        );
    }
}

/// REQ: OPS-010 — this node's maintenance: whether it's in it, until when, how many windows
/// were started since this process did.
fn render_maintenance(src: &Sources, w: &mut PromWriter) {
    let now = crate::maintenance::now_ms();
    let current = src.maintenance.current(now);
    w.family(
        "wayline_node_maintenance",
        "gauge",
        "1 while this node is in maintenance (not ready for new traffic; still answering).",
    )
    .sample(
        "wayline_node_maintenance",
        &[],
        u8::from(current.is_some()),
    );
    w.family(
        "wayline_node_maintenance_until_seconds",
        "gauge",
        "When this node's maintenance window ends (Unix seconds; 0 when it isn't in maintenance).",
    )
    .sample(
        "wayline_node_maintenance_until_seconds",
        &[],
        current.map_or(0, |m| m.until_ms / 1000),
    );
    w.family(
        "wayline_node_maintenance_total",
        "counter",
        "Maintenance windows started on this node since the process started.",
    )
    .sample(
        "wayline_node_maintenance_total",
        &[],
        src.maintenance.starts(),
    );
}

/// REQ: OPS-010 — peers' maintenance windows (kept while they're silent), so the chart's
/// peer-down alert can stay quiet for a node stopped during its window.
fn peer_maintenance_metrics(
    peers: &[wayline_cluster::net::Member],
    now_ms: u64,
    w: &mut PromWriter,
) {
    w.family(
        "wayline_cluster_peer_maintenance_until_seconds",
        "gauge",
        "When the peer's maintenance window ends (Unix seconds; 0 when it isn't in maintenance).",
    );
    for p in peers {
        w.sample(
            "wayline_cluster_peer_maintenance_until_seconds",
            &[("node", &p.node_id), ("site", &p.site)],
            p.in_maintenance(now_ms).map_or(0, |m| m.until_ms / 1000),
        );
    }
}

fn cluster_metrics(src: &Sources, w: &mut PromWriter) {
    if let Some(c) = &src.cluster {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let peers = c.members();
        let up = peers.iter().filter(|p| p.up(now)).count();
        w.family(
            "wayline_cluster_peers",
            "gauge",
            "Cluster peers this node has heard from, by whether they're up (heard within 15 s).",
        );
        w.sample("wayline_cluster_peers", &[("state", "up")], up);
        w.sample(
            "wayline_cluster_peers",
            &[("state", "down")],
            peers.len() - up,
        );
        // Per peer, labeled by node ID and site (a handful of nodes: bounded cardinality).
        let newest = c.newest_seq();
        w.family(
            "wayline_cluster_peer_up",
            "gauge",
            "1 when the peer was heard from within 15 s.",
        );
        for p in &peers {
            w.sample(
                "wayline_cluster_peer_up",
                &[("node", &p.node_id), ("site", &p.site)],
                u8::from(p.up(now)),
            );
        }
        w.family(
            "wayline_cluster_peer_rtt_seconds",
            "gauge",
            "Round-trip time to the peer over the cluster link (from heartbeat echoes).",
        );
        for p in &peers {
            if let Some(rtt) = p.rtt_ms {
                w.sample(
                    "wayline_cluster_peer_rtt_seconds",
                    &[("node", &p.node_id), ("site", &p.site)],
                    f64::from(rtt) / 1000.0,
                );
            }
        }
        peer_detail_metrics(&peers, w);
        peer_maintenance_metrics(&peers, now, w);
        w.family(
            "wayline_cluster_peer_config_lag",
            "gauge",
            "Configuration versions the peer is behind the newest known.",
        );
        for p in &peers {
            w.sample(
                "wayline_cluster_peer_config_lag",
                &[("node", &p.node_id), ("site", &p.site)],
                newest.saturating_sub(p.stable_seq()),
            );
        }
        let local = c.local_state();
        w.family(
            "wayline_cluster_config_seq",
            "gauge",
            "The configuration version this node published (primary) or applied (replica).",
        )
        .sample("wayline_cluster_config_seq", &[], local.applied_seq);
        election_metrics(c, w);
        rollout_metrics(src, w);
        git_metrics(src, w);
        w.family(
            "wayline_cluster_behind_seconds",
            "gauge",
            "How long this node's configuration has been behind the newest known (0 in sync).",
        )
        .sample(
            "wayline_cluster_behind_seconds",
            &[],
            c.behind_since().map_or(0, |s| now.saturating_sub(s) / 1000),
        );
        w.family(
            "wayline_cluster_sync_error",
            "gauge",
            "1 while this node's last replication attempt failed.",
        )
        .sample(
            "wayline_cluster_sync_error",
            &[],
            u8::from(c.sync_status().error.is_some()),
        );
        w.family(
            "wayline_cluster_cert_expiry_timestamp_seconds",
            "gauge",
            "When this node's cluster certificate expires (Unix seconds).",
        )
        .sample(
            "wayline_cluster_cert_expiry_timestamp_seconds",
            &[],
            crate::cluster::cert_expiry_unix(c),
        );
    }
}

pub(crate) fn render(src: &Sources) -> String {
    let mut w = PromWriter::new();
    render_process(&mut w, src);
    if let Some(h) = src.host.latest() {
        crate::host::render(&mut w, &h);
    }
    w.queries(&src.metrics.snapshot());
    render_cache(&mut w, &src.cache);
    render_telemetry(&mut w, &src.pipeline.telemetry);
    render_dnssec(&mut w, &src.pipeline.dnssec_stats);
    if let Some(q) = &src.qlog {
        render_qlog(&mut w, q);
    }
    if src.cluster.is_some() {
        render_ship(&mut w, &src.ship);
    }
    let state = src.pipeline.current();
    render_upstreams(&mut w, &state.router);
    render_upstream_quality(&mut w, &src.pipeline.quality, &state.router);
    render_exported(&mut w, src, &state);
    if let Some(l) = src.lists.load_full() {
        render_lists(&mut w, &l.fetcher);
        render_filter(&mut w, &l);
    }
    render_shadow(&mut w, &src.shadow);
    render_traces(&mut w, src);
    render_lookup_mode(&mut w, src);
    // REQ: FLT-009 — active pauses (group="*" = everyone).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    w.family(
        "wayline_filter_paused_until_seconds",
        "gauge",
        "Unix time when a pause of blocking ends, per group (\"*\" = everyone).",
    );
    for (group, until) in src.pipeline.pause.active(now) {
        w.sample(
            "wayline_filter_paused_until_seconds",
            &[("group", group.as_deref().unwrap_or("*"))],
            until,
        );
    }
    w.family(
        "wayline_neighbors",
        "gauge",
        "Entries in the IP-to-MAC neighbor table used to recognize clients. It is read only while a [[client]] matches by MAC address, so 0 is normal without one.",
    )
    .sample("wayline_neighbors", &[], src.pipeline.neighbors.len());
    // REQ: OBS-013 — device anomaly findings (alert rules count their increase).
    if let Some(a) = &src.anomalies {
        let (totals, devices, evicted) = a.counters();
        w.family(
            "wayline_anomalies_total",
            "counter",
            "Device anomaly findings by kind (rate_spike, domain_volume, drift, beacon).",
        );
        for (k, n) in totals {
            w.sample("wayline_anomalies_total", &[("kind", k.label())], n);
        }
        w.family(
            "wayline_anomaly_devices",
            "gauge",
            "Devices the anomaly engine keeps baselines for.",
        )
        .sample("wayline_anomaly_devices", &[], devices);
        w.family(
            "wayline_anomaly_evicted_total",
            "counter",
            "Devices whose anomaly baselines were dropped to stay within max_clients.",
        )
        .sample("wayline_anomaly_evicted_total", &[], evicted);
    }
    w.family(
        "wayline_client_ips_masked",
        "gauge",
        "1 when > 90% of the last 10 minutes' queries came from ≤ 3 infrastructure addresses.",
    )
    .sample(
        "wayline_client_ips_masked",
        &[],
        u8::from(src.masked_clients().is_some()),
    );
    cluster_metrics(src, &mut w);
    render_maintenance(src, &mut w);
    crate::simulate::render(&mut w);
    src.identify.render(&mut w);
    // REQ: FLT-017 — the workload table's size, age, and the watcher's errors.
    src.pipeline.kube.render(&mut w, crate::kubernetes::now_s());
    // REQ: CLU-014 — drills: running, dropped, and the last report's numbers.
    crate::drill::render(src, &mut w);
    render_slo(&mut w, &src.config.load().slo);
    render_probes(&mut w, &src.probes);
    render_filter_index(src, &mut w);
    render_listeners(&mut w, src);
    w.family("wayline_local_records", "gauge", "Local records loaded.")
        .sample("wayline_local_records", &[], state.policy.local.len());
    w.finish()
}

fn render_filter_index(src: &Sources, w: &mut PromWriter) {
    if let Some(f) = src.pipeline.filter.load_full() {
        w.family(
            "wayline_filter_lookup_index_bytes",
            "gauge",
            "Memory of the query-time hash index (0 while the FST walk serves lookups).",
        )
        .sample(
            "wayline_filter_lookup_index_bytes",
            &[],
            f.matcher.index_bytes(),
        );
    }
}

/// REQ: OBS-016 (ADR-105) — the objectives as configured, so dashboards and recording rules
/// can show them next to the SLIs they compute from `wayline_responses_total` and
/// `wayline_query_duration_seconds`.
fn render_slo(w: &mut PromWriter, s: &wayline_config::SloConfig) {
    if !s.enabled {
        return;
    }
    // Rounded to the configured precision, so 99.9 reads 0.999 and not 0.9990000000000001.
    let ratio = |pct: f64| (pct * 1000.0).round() / 100_000.0;
    let name = "wayline_slo_objective_ratio";
    w.family(
        name,
        "gauge",
        "Service-level objectives ([slo]): the share of answers that must be good (availability: not SERVFAIL; latency: within wayline_slo_latency_threshold_seconds).",
    );
    w.sample(
        name,
        &[("slo", "availability")],
        ratio(s.availability_target),
    );
    w.sample(name, &[("slo", "latency")], ratio(s.latency_target));
    w.family(
        "wayline_slo_latency_threshold_seconds",
        "gauge",
        "The latency objective's threshold (a wayline_query_duration_seconds bucket bound).",
    )
    .sample(
        "wayline_slo_latency_threshold_seconds",
        &[],
        f64::from(s.latency_ms) / 1000.0,
    );
}

/// REQ: OBS-018 (T11.5, ADR-109) — what the shadow lists would have blocked.
fn render_shadow(w: &mut PromWriter, shadow: &crate::shadow::Shadow) {
    let hits = shadow.hits();
    if hits.is_empty() {
        return;
    }
    w.family(
        "wayline_list_shadow_hits_total",
        "counter",
        "Queries a list in shadow mode would have blocked (it doesn't block; they were answered).",
    );
    for (list, n) in &hits {
        w.sample(
            "wayline_list_shadow_hits_total",
            &[("list", list.as_str())],
            *n,
        );
    }
}

/// REQ: OBS-017 (T11.6, ADR-110) — the trace export, while it's configured.
fn render_traces(w: &mut PromWriter, src: &Sources) {
    let cfg = src.config.load();
    let o = &cfg.telemetry.otlp;
    if o.endpoint.is_none() || (o.traces_sample_every == 0 && o.traces_slow_ms == 0) {
        return;
    }
    w.family(
        "wayline_traces_total",
        "counter",
        "Queries exported as OTLP traces, by result: sent, dropped (the queue was full), failed (the collector didn't take them).",
    );
    let t = &src.traces;
    for (result, n) in [
        ("sent", &t.sent),
        ("dropped", &t.dropped),
        ("failed", &t.failed),
    ] {
        w.sample(
            "wayline_traces_total",
            &[("result", result)],
            n.load(Ordering::Relaxed),
        );
    }
}

/// REQ: OBS-020 (T11.3, ADR-107) — the synthetic probes and the listeners' certificates.
fn render_probes(w: &mut PromWriter, probes: &crate::probes::Probes) {
    let results = probes.results();
    if results.is_empty() {
        return;
    }
    let asked: Vec<_> = results.iter().filter(|r| r.skipped.is_none()).collect();
    w.family(
        "wayline_probe_success",
        "gauge",
        "1 if the last synthetic probe of a listener (or [probe] target) got an answer through its protocol.",
    );
    for r in &asked {
        w.sample(
            "wayline_probe_success",
            &[("target", r.target.as_str()), ("proto", r.proto.as_str())],
            u8::from(r.ok),
        );
    }
    w.family(
        "wayline_probe_duration_seconds",
        "gauge",
        "How long the last successful probe took.",
    );
    for r in asked.iter().filter(|r| r.ok) {
        w.sample(
            "wayline_probe_duration_seconds",
            &[("target", r.target.as_str()), ("proto", r.proto.as_str())],
            r.latency_ms.unwrap_or(0.0) / 1000.0,
        );
    }
    w.family(
        "wayline_probe_failures_total",
        "counter",
        "Probes that got no answer, since start.",
    );
    for r in &asked {
        w.sample(
            "wayline_probe_failures_total",
            &[("target", r.target.as_str()), ("proto", r.proto.as_str())],
            probes.failures_total(&r.target),
        );
    }
    w.family(
        "wayline_listener_cert_expiry_timestamp_seconds",
        "gauge",
        "When a DoT/DoH/DoQ listener's certificate expires (Unix time); proto=\"api\": the web UI and API's ([api] tls).",
    );
    for r in &results {
        if let Some(at) = r.cert_expires_unix_seconds {
            w.sample(
                "wayline_listener_cert_expiry_timestamp_seconds",
                &[("target", r.target.as_str()), ("proto", r.proto.as_str())],
                at,
            );
        }
    }
}

/// REQ: OBS-033 — the configuration sequence and the change markers written.
fn render_annotations(w: &mut PromWriter, src: &Sources) {
    // REQ: OBS-033 — the configuration sequence (the cluster's, else state.db's version):
    // `changes(wayline_config_seq[5m]) > 0` marks a change in Grafana.
    let seq = match &src.cluster {
        Some(c) => c.local_state().applied_seq,
        None => src
            .auth
            .get()
            .and_then(|a| a.state().config_version().ok())
            .unwrap_or(0),
    };
    w.family(
        "wayline_config_seq",
        "gauge",
        "The configuration sequence this node applied (the cluster's; a standalone node's configuration version).",
    )
    .sample("wayline_config_seq", &[], seq);
    if let Some(a) = crate::annotations::get() {
        let f = w.family(
            "wayline_annotations_total",
            "counter",
            "Change markers written to this node's annotations.jsonl since start, by kind.",
        );
        for (kind, n) in a.counts() {
            f.sample("wayline_annotations_total", &[("kind", kind)], n);
        }
        w.family(
            "wayline_annotation_write_failures_total",
            "counter",
            "Change markers that couldn't be written (the data directory full or read-only).",
        )
        .sample(
            "wayline_annotation_write_failures_total",
            &[],
            a.failures().0,
        );
    }
}

fn render_process(w: &mut PromWriter, src: &Sources) {
    w.family("wayline_build_info", "gauge", "Build information.")
        .sample(
            "wayline_build_info",
            &[
                ("version", crate::build_info::VERSION),
                ("commit", crate::build_info::COMMIT),
                ("channel", crate::build_info::CHANNEL),
                ("target", crate::build_info::TARGET),
                ("node", node_name(&src.config.load()).as_str()),
            ],
            1,
        );
    render_annotations(w, src);
    // REQ: OPS-004 (ADR-046) — 1 when the release index lists a newer build on this channel.
    let available = src.update.lock().is_ok_and(|u| u.state == "available");
    w.family(
        "wayline_update_available",
        "gauge",
        "1 if a newer build exists on this build's channel (from the signed release index).",
    )
    .sample("wayline_update_available", &[], u64::from(available));
    // REQ: OBS-010 (T9.19) — events each sink dropped.
    let drops = crate::sinks::drops();
    if !drops.is_empty() {
        let f = w.family(
            "wayline_sink_dropped_total",
            "counter",
            "Query events an event sink dropped: its buffer was full, or its collector refused a batch (and it couldn't be kept on disk).",
        );
        for (name, n) in &drops {
            f.sample(
                "wayline_sink_dropped_total",
                &[("sink", name.as_str())],
                *n,
            );
        }
    }
    // REQ: OBS-007 (review 04-08) — dnstap copies that never reached the reader.
    if let Some(tap) = src.pipeline.dnstap.get() {
        w.family(
            "wayline_dnstap_dropped_total",
            "counter",
            "dnstap copies dropped: the queue was full, the reader couldn't be reached, or it stopped reading.",
        )
        .sample(
            "wayline_dnstap_dropped_total",
            &[],
            tap.dropped.load(std::sync::atomic::Ordering::Relaxed),
        );
    }
    // REQ: OBS-002 (T9.13) — restarts survive restarts: counted in the data directory.
    let runs = crate::datadir::runs();
    w.family(
        "wayline_process_starts_total",
        "counter",
        "Times a node started on this data directory.",
    )
    .sample("wayline_process_starts_total", &[], runs.starts);
    w.family(
        "wayline_process_unclean_starts_total",
        "counter",
        "Starts after a run that didn't stop cleanly (a crash, an OOM kill, a power cut).",
    )
    .sample("wayline_process_unclean_starts_total", &[], runs.unclean);
    w.family("wayline_uptime_seconds", "gauge", "Seconds since start.")
        .sample(
            "wayline_uptime_seconds",
            &[],
            src.started.elapsed().as_secs(),
        );
    if let Some(rss) = rss_bytes() {
        w.family(
            "wayline_resident_memory_bytes",
            "gauge",
            "Resident set size.",
        )
        .sample("wayline_resident_memory_bytes", &[], rss);
    }
}

/// REQ: OBS-002 — event rings: emitted and dropped per producing thread.
fn render_telemetry(w: &mut PromWriter, hub: &wayline_telemetry::Hub) {
    // Tokio's workers all carry the runtime's thread name: one series per name, summed. A
    // label set repeated within a scrape is a duplicate sample, and Prometheus keeps only
    // the first (so the other workers' drops were invisible).
    let mut rings: std::collections::BTreeMap<String, (u64, u64)> =
        std::collections::BTreeMap::new();
    for (ring, emitted, dropped) in hub.ring_stats() {
        let e = rings.entry(ring).or_default();
        e.0 += emitted;
        e.1 += dropped;
    }
    w.family(
        "wayline_telemetry_events_total",
        "counter",
        "Query and upstream events written to the event rings.",
    );
    for (ring, (emitted, _)) in &rings {
        w.sample(
            "wayline_telemetry_events_total",
            &[("ring", ring.as_str())],
            *emitted,
        );
    }
    w.family(
        "wayline_telemetry_dropped_total",
        "counter",
        "Events dropped because a ring was full (counters and histograms never drop).",
    );
    for (ring, (_, dropped)) in &rings {
        w.sample(
            "wayline_telemetry_dropped_total",
            &[("ring", ring.as_str())],
            *dropped,
        );
    }
    // REQ: OBS-022 (T12.1) — queries kept out of the log and analytics by `[exclusions]`.
    w.family(
        "wayline_queries_excluded_total",
        "counter",
        "Queries left out of the query log, analytics, and exports by [exclusions] (still in wayline_queries_total).",
    )
    .sample("wayline_queries_excluded_total", &[], hub.excluded_total());
    // REQ: OBS-001 — clock steps the event clock followed (NTP's first sync on a Pi).
    let (steps, latest_step_us) = hub.clock_steps();
    w.family(
        "wayline_clock_steps_total",
        "counter",
        "Times the event clock was moved to follow a step of the system clock (NTP's first sync after start, a resume from suspend).",
    )
    .sample("wayline_clock_steps_total", &[], steps);
    #[allow(clippy::cast_precision_loss)] // seconds for display
    let latest_step_seconds = latest_step_us as f64 / 1e6;
    w.family(
        "wayline_clock_last_step_seconds",
        "gauge",
        "The latest clock step the event clock followed, in seconds (0 if none).",
    )
    .sample("wayline_clock_last_step_seconds", &[], latest_step_seconds);
}

/// REQ: OBS-003 — query-log writer health.
fn render_qlog(w: &mut PromWriter, q: &wayline_store::qlog::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    for (name, help, v) in [
        (
            "wayline_qlog_rows_written_total",
            "Query-log rows written to segments.",
            &q.rows_written,
        ),
        (
            "wayline_qlog_rows_dropped_total",
            "Query-log rows dropped because the writer fell behind.",
            &q.rows_dropped,
        ),
        (
            "wayline_qlog_bytes_written_total",
            "Query-log bytes written.",
            &q.bytes_written,
        ),
        (
            "wayline_qlog_segments_removed_total",
            "Query-log segments removed by retention.",
            &q.segments_removed,
        ),
        (
            "wayline_qlog_write_errors_total",
            "Query-log write errors.",
            &q.write_errors,
        ),
    ] {
        w.family(name, "counter", help)
            .sample(name, &[], v.load(Relaxed));
    }
    // REQ: NFR-007 — the store's own health: how long block writes take, and how many
    // segments it holds.
    #[allow(clippy::cast_precision_loss)] // microsecond totals far below 2^52
    let secs = q.block_write_micros.load(Relaxed) as f64 / 1e6;
    w.family(
        "wayline_qlog_block_write_seconds",
        "summary",
        "Time spent encoding and writing query-log blocks (rate of sum over count: the average).",
    )
    .sample("wayline_qlog_block_write_seconds_sum", &[], secs)
    .sample(
        "wayline_qlog_block_write_seconds_count",
        &[],
        q.blocks_written.load(Relaxed),
    );
    w.family(
        "wayline_qlog_segments",
        "gauge",
        "Query-log segment files on disk.",
    )
    .sample("wayline_qlog_segments", &[], q.segments.load(Relaxed));
}

/// REQ: DNS-011 — DNSSEC verdicts on forwarded answers (`spec/06` §5).
fn render_dnssec(w: &mut PromWriter, s: &wayline_upstream::dnssec::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    let name = "wayline_dnssec_validation_total";
    let f = w.family(
        name,
        "counter",
        "Forwarded answers DNSSEC-validated, by verdict.",
    );
    for (result, v) in [
        ("secure", &s.secure),
        ("insecure", &s.insecure),
        ("bogus", &s.bogus),
        ("indeterminate", &s.indeterminate),
    ] {
        f.sample(name, &[("result", result)], v.load(Relaxed));
    }
    // REQ: DNS-011 (T9.16) — RFC 8198.
    w.family(
        "wayline_dnssec_synthesized_total",
        "counter",
        "Negative answers made from cached, validated NSEC ranges instead of asking upstream (RFC 8198).",
    )
    .sample("wayline_dnssec_synthesized_total", &[], s.synthesized.load(Relaxed));
}

/// REQ: CLU-007 — query-log ship mode, sending and receiving.
fn render_ship(w: &mut PromWriter, s: &crate::ship::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    for (name, kind, help, v) in [
        (
            "wayline_qlog_ship_segments_total",
            "counter",
            "Query-log parts delivered to the ship target.",
            &s.segments_shipped,
        ),
        (
            "wayline_qlog_ship_bytes_total",
            "counter",
            "Query-log bytes delivered to the ship target.",
            &s.bytes_shipped,
        ),
        (
            "wayline_qlog_ship_errors_total",
            "counter",
            "Failed query-log deliveries (retried).",
            &s.errors,
        ),
        (
            "wayline_qlog_ship_pending_segments",
            "gauge",
            "Closed query-log parts waiting to be delivered.",
            &s.pending,
        ),
        (
            "wayline_qlog_received_segments_total",
            "counter",
            "Query-log parts received from nodes in ship mode.",
            &s.segments_received,
        ),
    ] {
        w.family(name, kind, help)
            .sample(name, &[], v.load(Relaxed));
    }
}

/// Answers peers over the cluster channel (CLU-002, CLU-007): federated reads, forwarded
/// writes, and shipped query logs. Installed whether or not this node runs the API.
pub(crate) fn serve_peers(src: &Arc<Sources>) {
    if let Some(c) = &src.cluster {
        let local: wayline_api::Shared = Arc::new(crate::api_backend::ApiBackend {
            src: Arc::clone(src),
        });
        c.set_rpc_handler(crate::federated::rpc_handler(
            Arc::clone(src),
            local,
            Arc::clone(c),
        ));
    }
}

fn render_cache(w: &mut PromWriter, cache: &Cache) {
    let c = cache.stats();
    for (name, kind, help, v) in [
        (
            "wayline_cache_hits_total",
            "counter",
            "Fresh cache hits.",
            c.hits,
        ),
        (
            "wayline_cache_misses_total",
            "counter",
            "Cache misses (including expired).",
            c.misses,
        ),
        (
            "wayline_cache_stale_served_total",
            "counter",
            "Expired answers served (RFC 8767).",
            c.stale_served,
        ),
        (
            "wayline_cache_inserts_total",
            "counter",
            "Answers stored.",
            c.inserts,
        ),
        (
            "wayline_cache_uncacheable_total",
            "counter",
            "Answers not stored (TTL 0, REFUSED, ...).",
            c.uncacheable,
        ),
        (
            "wayline_cache_evictions_total",
            "counter",
            "Entries evicted to stay within budget.",
            c.evictions,
        ),
        (
            "wayline_cache_prefetch_total",
            "counter",
            "Hot entries refreshed before they expired (DNS-008).",
            c.prefetches,
        ),
        (
            "wayline_cache_entries",
            "gauge",
            "Entries in the cache.",
            c.entries as u64,
        ),
        (
            "wayline_cache_bytes",
            "gauge",
            "Approximate cache memory use.",
            c.bytes as u64,
        ),
    ] {
        w.family(name, kind, help).sample(name, &[], v);
    }
    // REQ: OBS-021 (T11.2, ADR-106) — whether the cache is the right size.
    let name = "wayline_cache_ghost_hits_total";
    w.family(
        name,
        "counter",
        "Estimated extra hits a larger cache would have served (from a 1-in-16 sample of evicted names; cumulative: size=\"1.5x\" includes \"1.25x\").",
    );
    for (size, n) in ["1.25x", "1.5x", "2x"].iter().zip(c.ghost_hits) {
        w.sample(name, &[("size", size)], n);
    }
    w.family(
        "wayline_cache_peak_bytes",
        "gauge",
        "The most memory the cache has held since start.",
    )
    .sample("wayline_cache_peak_bytes", &[], c.peak_bytes as u64);
}

/// Name, type, help, and value of one per-list gauge.
type ListGauge = (
    &'static str,
    &'static str,
    &'static str,
    fn(&ListMeta) -> Option<u64>,
);

/// REQ: FLT-004, `spec/06` §6 alert "list fetch failing for > 48 h": per-list fetch state.
fn render_lists(w: &mut PromWriter, fetcher: &Fetcher) {
    let status = fetcher.status();
    let families: [ListGauge; 4] = [
        (
            "wayline_list_source_bytes",
            "gauge",
            "Size of the stored list source.",
            |m| m.has_content().then_some(m.bytes),
        ),
        (
            "wayline_list_last_success_timestamp_seconds",
            "gauge",
            "When the list was last confirmed current (download, 304, or unchanged file).",
            |m| m.last_success,
        ),
        (
            "wayline_list_last_change_timestamp_seconds",
            "gauge",
            "When the list content last changed.",
            |m| m.last_changed,
        ),
        (
            "wayline_list_fetch_consecutive_failures",
            "gauge",
            "Failed refreshes since the last success (0 = healthy).",
            |m| Some(u64::from(m.consecutive_failures)),
        ),
    ];
    for (name, kind, help, value) in families {
        w.family(name, kind, help);
        for (list, meta) in &status {
            if let Some(v) = value(meta) {
                w.sample(name, &[("list", list)], v);
            }
        }
    }
}

/// REQ: FLT-003, OBS-011 (review 02-09) — which domain lookup the active filter uses: the hash
/// index, or the slower FST walk (before the index is ready, or when the snapshot has more list
/// combinations than the index holds).
fn render_lookup_mode(w: &mut PromWriter, src: &Sources) {
    let filter = src.pipeline.filter.load();
    let Some(f) = filter.as_ref() else { return };
    let indexed = f.matcher.lookup() == wayline_filter::matcher::Lookup::Indexed;
    let name = "wayline_filter_lookup_mode";
    w.family(
        name,
        "gauge",
        "The active filter's domain lookup: 1 for the mode in use (indexed: hash index; walk: FST walk, slower, with its pages resident).",
    );
    w.sample(name, &[("mode", "indexed")], u64::from(indexed));
    w.sample(name, &[("mode", "walk")], u64::from(!indexed));
}

/// REQ: FLT-003, OBS-005 (`spec/06` metric names): the current filter snapshot.
fn render_filter(w: &mut PromWriter, lists: &ListsShared) {
    let compiled = lists
        .compiled
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(c) = compiled else {
        return;
    };
    let st = &c.manifest.stats;
    w.family(
        "wayline_filter_snapshot_version",
        "gauge",
        "Version of the newest compiled filter snapshot.",
    )
    .sample("wayline_filter_snapshot_version", &[], c.manifest.version);
    w.family(
        "wayline_filter_rules",
        "gauge",
        "Names, regexes, and modifier rules in the snapshot.",
    )
    .sample(
        "wayline_filter_rules",
        &[],
        st.subtree_names + st.exact_names + st.subdomains_names + st.regexes + st.modrules,
    );
    w.family(
        "wayline_filter_compile_seconds",
        "gauge",
        "Duration of the last compile (0 when the snapshot was already on disk).",
    )
    .sample("wayline_filter_compile_seconds", &[], c.seconds);
    w.family(
        "wayline_list_entries",
        "gauge",
        "Entries each list contributes to the snapshot.",
    );
    for (i, l) in st.per_list.iter().enumerate() {
        if let Some(m) = c.manifest.lists.get(i) {
            w.sample(
                "wayline_list_entries",
                &[("list", m.name.as_str())],
                l.entries,
            );
        }
    }
    w.family(
        "wayline_list_regex_skipped",
        "gauge",
        "Regex rules each list ships that the snapshot leaves out (over [filter] max_regexes, too large, or invalid).",
    );
    for (i, l) in st.per_list.iter().enumerate() {
        if let Some(m) = c.manifest.lists.get(i) {
            w.sample(
                "wayline_list_regex_skipped",
                &[("list", m.name.as_str())],
                l.regex_skipped,
            );
        }
    }
}

/// REQ: OBS-019 (T11.4, ADR-108) — what the upstreams' answers said: DNSSEC verdicts, EDE
/// codes, and second opinions, per upstream (bounded: upstreams × a few values).
fn render_upstream_quality(
    w: &mut PromWriter,
    q: &crate::upstream_checks::Quality,
    router: &Router,
) {
    let ups = router.upstreams();
    let name = |id: u16| {
        ups.iter()
            .find(|u| u.id == id)
            .map_or("unknown", |u| u.name.as_str())
    };
    w.family(
        "wayline_upstream_dnssec_total",
        "counter",
        "DNSSEC verdicts on each upstream's answers (when validating).",
    );
    for u in ups {
        let c = q.dnssec_counts(u.id);
        if c.iter().sum::<u64>() == 0 {
            continue;
        }
        for (result, n) in ["secure", "insecure", "bogus", "indeterminate"]
            .iter()
            .zip(c)
        {
            w.sample(
                "wayline_upstream_dnssec_total",
                &[("upstream", u.name.as_str()), ("result", result)],
                n,
            );
        }
    }
    w.family(
        "wayline_upstream_ede_total",
        "counter",
        "Answers from each upstream carrying an Extended DNS Error code (RFC 8914; 15 Blocked, 16 Censored, 17 Filtered: the upstream filters).",
    );
    for ((id, code), n) in q.ede_counts() {
        w.sample(
            "wayline_upstream_ede_total",
            &[("upstream", name(id)), ("code", code.to_string().as_str())],
            n,
        );
    }
    let checks = q.check_counts();
    if checks.is_empty() {
        return;
    }
    w.family(
        "wayline_upstream_check_total",
        "counter",
        "Second opinions ([upstream_check]) on each upstream's answers, by how they compared.",
    );
    for (id, counts) in checks {
        for (a, n) in crate::upstream_checks::Agreement::ALL.iter().zip(counts) {
            w.sample(
                "wayline_upstream_check_total",
                &[("upstream", name(id)), ("result", a.label())],
                n,
            );
        }
    }
}

/// REQ: OBS-011 (core): per-upstream health.
fn render_upstreams(w: &mut PromWriter, router: &Router) {
    let ups = router.upstreams();
    let snaps: Vec<_> = ups
        .iter()
        .map(|u| (u.name.as_str(), u.health.snapshot()))
        .collect();
    w.family(
        "wayline_upstream_requests_total",
        "counter",
        "Upstream attempts by outcome (failure: timeout, error, SERVFAIL/REFUSED).",
    );
    for (name, s) in &snaps {
        let ok = s.requests.saturating_sub(s.failures);
        w.sample(
            "wayline_upstream_requests_total",
            &[("upstream", name), ("outcome", "success")],
            ok,
        );
        w.sample(
            "wayline_upstream_requests_total",
            &[("upstream", name), ("outcome", "failure")],
            s.failures,
        );
    }
    // REQ: UPS-006, OBS-011 — the failures by kind, so a failure rate can be read.
    w.family(
        "wayline_upstream_failures_total",
        "counter",
        "Failed upstream attempts by kind: timeout, network, bad_response, unresolved, servfail, refused, other_rcode.",
    );
    for (name, s) in &snaps {
        for (kind, n) in Outcome::FAILURES.iter().zip(s.failures_by_kind) {
            w.sample(
                "wayline_upstream_failures_total",
                &[("upstream", name), ("kind", kind.label())],
                n,
            );
        }
    }
    w.family(
        "wayline_upstream_breaker_state",
        "gauge",
        "Circuit breaker: 0 closed, 1 half-open, 2 open.",
    );
    for (name, s) in &snaps {
        let v = match s.breaker {
            Breaker::Closed => 0,
            Breaker::HalfOpen => 1,
            Breaker::Open => 2,
        };
        w.sample("wayline_upstream_breaker_state", &[("upstream", name)], v);
    }
    w.family(
        "wayline_upstream_latency_ewma_seconds",
        "gauge",
        "Smoothed upstream latency.",
    );
    for (name, s) in &snaps {
        if let Some(e) = s.ewma {
            w.sample(
                "wayline_upstream_latency_ewma_seconds",
                &[("upstream", name)],
                e.as_secs_f64(),
            );
        }
    }
    render_upstream_connections(w, router);
}

/// REQ: UPS-008, OBS-011 — connections to stream upstreams (TCP, DoT, DoH, UDP's TCP
/// fallback): how often they open, how long that takes, TLS resumption, and why they end.
/// Upstreams that never opened one (UDP-only so far, DoQ, plugins) are left out.
fn render_upstream_connections(w: &mut PromWriter, router: &Router) {
    let snaps: Vec<_> = router
        .upstreams()
        .iter()
        .map(|u| (u.name.as_str(), u.connections().snapshot()))
        .filter(|(_, c)| c.opened + c.open_failed > 0)
        .collect();
    w.family(
        "wayline_upstream_connections_opened_total",
        "counter",
        "Connections opened to the upstream (outcome: ok, or failed to connect or handshake).",
    );
    for (name, c) in &snaps {
        for (outcome, n) in [("ok", c.opened), ("failed", c.open_failed)] {
            w.sample(
                "wayline_upstream_connections_opened_total",
                &[("upstream", name), ("outcome", outcome)],
                n,
            );
        }
    }
    w.family(
        "wayline_upstream_connect_seconds_total",
        "counter",
        "Time spent opening connections (TCP and TLS): divide by the ok opens for the mean.",
    );
    for (name, c) in &snaps {
        #[allow(clippy::cast_precision_loss)] // microseconds, far below 2^52
        w.sample(
            "wayline_upstream_connect_seconds_total",
            &[("upstream", name)],
            c.connect_us as f64 / 1e6,
        );
    }
    w.family(
        "wayline_upstream_tls_handshakes_total",
        "counter",
        "TLS handshakes with the upstream: full, or resumed from a stored session (one round trip fewer).",
    );
    for (name, c) in snaps.iter().filter(|(_, c)| c.tls_full + c.tls_resumed > 0) {
        for (kind, n) in [("full", c.tls_full), ("resumed", c.tls_resumed)] {
            w.sample(
                "wayline_upstream_tls_handshakes_total",
                &[("upstream", name), ("kind", kind)],
                n,
            );
        }
    }
    w.family(
        "wayline_upstream_connections_closed_total",
        "counter",
        "Pooled connections ended, by reason: idle, server (closed or reset by it), write_failed, unanswered (queries waited 3 s with nothing coming back), unused.",
    );
    for (name, c) in &snaps {
        for (why, n) in wayline_upstream::Close::ALL.iter().zip(c.closed) {
            w.sample(
                "wayline_upstream_connections_closed_total",
                &[("upstream", name), ("reason", why.label())],
                n,
            );
        }
    }
    w.family(
        "wayline_upstream_connection_retries_total",
        "counter",
        "Queries sent again on a fresh connection because the pooled one closed first.",
    );
    for (name, c) in &snaps {
        w.sample(
            "wayline_upstream_connection_retries_total",
            &[("upstream", name)],
            c.retried,
        );
    }
    w.family(
        "wayline_upstream_connections",
        "gauge",
        "Open pooled connections (TCP and DoT; DoH keeps one HTTP/2 connection outside the pool).",
    );
    for (name, c) in &snaps {
        w.sample(
            "wayline_upstream_connections",
            &[("upstream", name)],
            c.live,
        );
    }
}

/// REQ: OBS-005, OBS-011 — series built from events by the aggregator: upstream latency
/// histograms, the upstream-wait stage, blocks by group and list, opt-in per-client counts.
/// REQ: FLT-005 (ADR-050) — queries per group and status (bounded: at most 64 groups).
fn render_groups(
    w: &mut PromWriter,
    counts: &[[u64; wayline_telemetry::N_STATUS]],
    groups: &[wayline_policy::Group],
) {
    w.family(
        "wayline_group_queries_total",
        "counter",
        "Queries by the client's primary group and how they were answered.",
    );
    for (g, row) in counts.iter().enumerate() {
        let group = groups
            .get(g)
            .map_or_else(|| "other".to_owned(), |g| g.name.to_string());
        for (si, n) in row.iter().enumerate() {
            if *n > 0
                && let Some(st) = wayline_telemetry::Status::ALL.get(si)
            {
                w.sample(
                    "wayline_group_queries_total",
                    &[("group", group.as_str()), ("status", st.label())],
                    *n,
                );
            }
        }
    }
}

fn render_exported(w: &mut PromWriter, src: &Sources, state: &crate::pipeline::Dynamic) {
    let ex = src.pipeline.telemetry.aggregates().exported.clone();
    w.family(
        "wayline_stage_duration_seconds",
        "histogram",
        "Time spent in a pipeline stage, per query that went through it (stage=upstream: waiting for upstreams).",
    )
    .histogram(
        "wayline_stage_duration_seconds",
        &[("stage", "upstream")],
        &ex.stage_upstream,
    );

    w.family(
        "wayline_upstream_duration_seconds",
        "histogram",
        "Upstream exchange time, including prefetches.",
    );
    for u in state.router.upstreams() {
        if let Some(t) = ex.upstreams.get(usize::from(u.id)) {
            let endpoint = u.endpoint.to_string();
            let protocol = endpoint.split_once("://").map_or("udp", |(p, _)| p);
            w.histogram(
                "wayline_upstream_duration_seconds",
                &[("upstream", u.name.as_str()), ("protocol", protocol)],
                &t.latency,
            );
        }
    }

    let groups = state.policy.clients.groups();
    let lists: Vec<String> = src
        .pipeline
        .filter
        .load()
        .as_ref()
        .and_then(|f| f.matcher.snapshot().cloned())
        .map(|s| s.manifest.lists.iter().map(|l| l.name.clone()).collect())
        .unwrap_or_default();
    render_groups(w, &ex.groups, groups);
    w.family(
        "wayline_blocked_total",
        "counter",
        "Blocked queries by the client's primary group and the deciding list (quick, schedule, answer_ip: no list decided).",
    );
    let mut blocked: Vec<_> = ex.blocked.iter().collect();
    blocked.sort();
    for ((g, l), n) in blocked {
        let group = groups
            .get(usize::from(*g))
            .map_or_else(|| "unknown".to_owned(), |g| g.name.to_string());
        let list = wayline_telemetry::export::blocked_label(*l, &lists);
        w.sample(
            "wayline_blocked_total",
            &[("group", group.as_str()), ("list", list)],
            *n,
        );
    }
    if ex.blocked_other > 0 {
        w.sample(
            "wayline_blocked_total",
            &[("group", "other"), ("list", "other")],
            ex.blocked_other,
        );
    }

    if ex.client_cap > 0 {
        w.family(
            "wayline_client_queries_total",
            "counter",
            "Queries per client (opt-in: [telemetry.metrics] per_client; capped, the rest are client=\"other\").",
        );
        let mut clients: Vec<_> = ex.clients.iter().collect();
        clients.sort();
        for (ip, n) in clients {
            let ip = wayline_telemetry::agg::client_text(*ip);
            w.sample(
                "wayline_client_queries_total",
                &[("client", ip.as_str())],
                *n,
            );
        }
        w.sample(
            "wayline_client_queries_total",
            &[("client", "other")],
            ex.clients_other,
        );
    }

    // `spec/06` §5 names this separately; it equals queries_total{status="rate_limited"}.
    let s = src.metrics.snapshot();
    let limited: u64 = s
        .queries
        .iter()
        .map(|row| row[wayline_telemetry::Status::RateLimited as usize])
        .sum();
    w.family(
        "wayline_ratelimited_total",
        "counter",
        "Queries refused or dropped by per-client rate limiting (DNS-014).",
    )
    .sample("wayline_ratelimited_total", &[], limited);
}

/// REQ: DNS-004 (T7.7) — DoQ listener counters.
fn write_doq_metrics(w: &mut PromWriter, src: &Sources) {
    use std::sync::atomic::Ordering::Relaxed;
    // Queries are also in wayline_queries_total{proto="doq"}.
    let doq = src.doq.load();
    let qsum = |f: fn(&wayline_net::DoqStats) -> u64| doq.iter().map(|s| f(s)).sum::<u64>();
    for (name, help, v) in [
        (
            "wayline_doq_connections_total",
            "DoQ connections accepted.",
            qsum(|s| s.connections.load(Relaxed)),
        ),
        (
            "wayline_doq_rejected_total",
            "DoQ connections refused at the connection cap.",
            qsum(|s| s.rejected.load(Relaxed)),
        ),
        (
            "wayline_doq_rejected_per_address_total",
            "DoQ connections closed because their client address held the per-address maximum.",
            qsum(|s| s.rejected_per_address.load(Relaxed)),
        ),
        (
            "wayline_doq_queries_total",
            "DoQ queries received (one per stream).",
            qsum(|s| s.queries.load(Relaxed)),
        ),
        (
            "wayline_doq_protocol_errors_total",
            "DoQ streams that broke RFC 9250 (the connection was closed).",
            qsum(|s| s.protocol_errors.load(Relaxed)),
        ),
    ] {
        w.family(name, "counter", help).sample(name, &[], v);
    }
}

fn render_listeners(w: &mut PromWriter, src: &Sources) {
    use std::sync::atomic::Ordering::Relaxed;
    let udp = src.udp.load();
    let sum = |f: fn(&WorkerStats) -> u64| udp.iter().map(|s| f(s)).sum::<u64>();
    for (name, help, v) in [
        (
            "wayline_udp_received_total",
            "UDP datagrams received.",
            sum(|s| s.received.load(Relaxed)),
        ),
        (
            "wayline_udp_replied_total",
            "UDP replies sent from worker threads.",
            sum(|s| s.replied.load(Relaxed)),
        ),
        (
            "wayline_udp_deferred_replied_total",
            "UDP replies sent after an upstream round trip.",
            sum(|s| s.deferred_replied.load(Relaxed)),
        ),
        (
            "wayline_udp_send_errors_total",
            "UDP send failures.",
            sum(|s| s.send_errors.load(Relaxed)),
        ),
        (
            "wayline_udp_dropped_total",
            "Oversized or unreadable UDP datagrams.",
            sum(|s| s.dropped.load(Relaxed)),
        ),
    ] {
        w.family(name, "counter", help).sample(name, &[], v);
    }
    write_tcp_metrics(w, src);
    write_doq_metrics(w, src);
    write_doh_metrics(w, src);
}

/// REQ: DNS-001, DNS-002 — TCP and DoT listener counters (also DoH's TLS and PROXY failures).
fn write_tcp_metrics(w: &mut PromWriter, src: &Sources) {
    use std::sync::atomic::Ordering::Relaxed;
    let tcp = src.tcp.load();
    let tsum = |f: fn(&TcpStats) -> u64| tcp.iter().map(|s| f(s)).sum::<u64>();
    for (name, help, v) in [
        (
            "wayline_tcp_connections_total",
            "TCP connections accepted.",
            tsum(|s| s.accepted.load(Relaxed)),
        ),
        (
            "wayline_tcp_rejected_total",
            "TCP connections refused at the cap.",
            tsum(|s| s.rejected.load(Relaxed)),
        ),
        (
            "wayline_tcp_rejected_per_address_total",
            "TCP and DoT connections refused because their client address held the per-address maximum.",
            tsum(|s| s.rejected_per_address.load(Relaxed)),
        ),
        (
            "wayline_tcp_idle_closed_total",
            "TCP connections closed for idleness.",
            tsum(|s| s.idle_closed.load(Relaxed)),
        ),
        (
            "wayline_tcp_stalled_closed_total",
            "TCP connections closed because the client stopped reading answers.",
            tsum(|s| s.stalled_closed.load(Relaxed)),
        ),
        (
            "wayline_tls_handshake_failures_total",
            "DoT and DoH connections whose TLS handshake failed or timed out.",
            tsum(|s| s.tls_failed.load(Relaxed))
                + src
                    .doh
                    .load()
                    .iter()
                    .map(|s| s.tls_failed.load(Relaxed))
                    .sum::<u64>(),
        ),
        (
            "wayline_proxy_protocol_rejected_total",
            "Connections closed for a missing or malformed PROXY protocol v2 header.",
            tsum(|s| s.proxy_rejected.load(Relaxed))
                + src
                    .doh
                    .load()
                    .iter()
                    .map(|s| s.proxy_rejected.load(Relaxed))
                    .sum::<u64>(),
        ),
    ] {
        w.family(name, "counter", help).sample(name, &[], v);
    }
}

fn write_doh_metrics(w: &mut PromWriter, src: &Sources) {
    use std::sync::atomic::Ordering::Relaxed;
    // REQ: DNS-003 — DoH requests (queries are also in wayline_queries_total{proto="doh"}).
    let doh = src.doh.load();
    let dsum = |f: fn(&DohStats) -> u64| doh.iter().map(|s| f(s)).sum::<u64>();
    for (name, help, v) in [
        (
            "wayline_doh_connections_total",
            "DoH connections accepted.",
            dsum(|s| s.accepted.load(Relaxed)),
        ),
        (
            "wayline_doh_rejected_total",
            "DoH connections (HTTP/2 and HTTP/3) refused at the connection cap.",
            dsum(|s| s.rejected.load(Relaxed)),
        ),
        (
            "wayline_doh_rejected_per_address_total",
            "DoH connections (HTTP/2 and HTTP/3) refused because their client address held the per-address maximum.",
            dsum(|s| s.rejected_per_address.load(Relaxed)),
        ),
        (
            "wayline_doh_requests_total",
            "DoH HTTP requests received.",
            dsum(|s| s.requests.load(Relaxed)),
        ),
        (
            "wayline_doh_bad_requests_total",
            "DoH requests refused with a 4xx status (path, method, media type, message).",
            dsum(|s| s.bad_requests.load(Relaxed)),
        ),
    ] {
        w.family(name, "counter", help).sample(name, &[], v);
    }
}

#[cfg(test)]
pub(crate) mod tests {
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
            file_config: ArcSwap::from_pointee(wayline_config::Config::default()),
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
            allowed: Vec::new(),
            probes: Arc::default(),
            shadow: Arc::new(crate::shadow::Shadow::new(0, 0)),
            traces: Arc::default(),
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
        src.allowed = vec![wayline_config::Cidr::parse("127.0.0.0/8").unwrap()];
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
        ] {
            assert!(
                text.contains(&format!("# TYPE {family} ")),
                "missing {family}"
            );
        }
        assert!(text.contains("wayline_queries_total{proto=\"udp\",status=\"cached\"} 1"));
        assert!(text.contains("wayline_local_records 0"));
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
        };
        let name = || crate::api_backend::device_name(&src, ip.to_ipv6_mapped().octets());
        assert_eq!(name(), None);
        src.pipeline.peer_names.store(Arc::new(Names {
            routers: [(ip, lease("k8s"))].into(),
            mdns: std::collections::HashMap::new(),
        }));
        assert_eq!(name().as_deref(), Some("k8s"));
        src.pipeline
            .mdns_names
            .store(Arc::new([(ip, lease("k8s-local"))].into()));
        assert_eq!(name().as_deref(), Some("k8s-local"), "own sources first");
    }
}
