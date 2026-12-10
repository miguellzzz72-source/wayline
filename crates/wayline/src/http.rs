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
use wayline_filter::fetch::{Fetcher, ListMeta};

use crate::lists::ListsShared;
use wayline_net::{DohStats, TcpStats, WorkerStats};
use wayline_telemetry::Metrics;
use wayline_telemetry::prom::{CONTENT_TYPE, PromWriter};
use wayline_upstream::Router;
use wayline_upstream::health::{Breaker, OpenCause, Outcome};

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
    /// The list fetcher and compiler, when this node handles lists.
    pub(crate) lists: ArcSwapOption<ListsShared>,
    /// Query-log write counters, when the query log is on.
    pub(crate) qlog: Option<Arc<wayline_store::qlog::Stats>>,
    /// The running configuration (replaced on reload), for the API.
    pub(crate) config: ArcSwap<wayline_config::Config>,
    /// REQ: UPS-011, CLU-003 (ADR-251) — the running configuration together with the shared part
    /// of it as this node received it (see [`Running`]): one value, so whoever reads it reads a
    /// consistent pair. Written only by [`Sources::set_running`]; `None` until then (a `Sources`
    /// built by hand), when [`Sources::running`] answers with `config` alone.
    pub(crate) running: ArcSwapOption<Running>,
    /// The config files alone (what the API's entries are merged onto; ADR-040).
    pub(crate) file_config: ArcSwap<wayline_config::Config>,
    /// REQ: API-002, API-010, CLU-003 (ADR-040, ADR-051, ADR-191; GitHub issue #113) — what the
    /// last reload merged the API's entries onto when that isn't `file_config` alone: on a primary
    /// promoted from replica, the files plus the cluster version it last applied. What the API
    /// lists reads it; a write's checks read the same merge again when the write is planned
    /// (`api_backend::write_base`), as this copy lags a promotion until its reload. `None`: the
    /// files alone.
    pub(crate) managed_base: ArcSwapOption<wayline_config::Config>,
    /// REQ: OBS-010 (ADR-179) — the files couldn't be read at start-up, so `file_config` holds
    /// the running configuration instead, until a reload reads them: nothing in it counts as this
    /// node's own when alert destinations' credential files are checked.
    pub(crate) files_unread: std::sync::atomic::AtomicBool,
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
    /// REQ: OBS-001, OBS-004 (ADR-218) — the node's client-ID history as this process holds it:
    /// which `client_ref` was which device when, the key to naming this node's own query-log rows.
    pub(crate) client_history: Arc<crate::client_ids::History>,
}

/// REQ: UPS-011, CLU-003 (ADR-251) — what a node runs and what it publishes, as one value: the
/// configuration in effect, and the shared part of the configuration as the node received it when
/// it runs less of it (it leaves out plugin upstreams its own configuration doesn't allow; `None`:
/// what runs is what the node holds). A primary publishes the received one, so a replica promoted
/// to primary keeps publishing what it inherited. The two are replaced together, so a reader never
/// sees the new configuration with the old shared part, or the other way round.
#[derive(Debug)]
pub(crate) struct Running {
    pub(crate) config: Arc<wayline_config::Config>,
    pub(crate) received_shared: Option<serde_json::Value>,
}

impl Sources {
    /// REQ: UPS-011, CLU-003 (ADR-251) — puts `config` into effect with the shared part `received`
    /// (see [`Running`]): the pair first, then the plain configuration that the other readers load.
    pub(crate) fn set_running(
        &self,
        config: Arc<wayline_config::Config>,
        received: Option<serde_json::Value>,
    ) {
        self.running.store(Some(Arc::new(Running {
            config: Arc::clone(&config),
            received_shared: received,
        })));
        self.config.store(config);
    }

    /// REQ: UPS-011, CLU-003 (ADR-251) — the configuration in effect and its shared part as
    /// received, from one load: what the primary's publisher reads.
    pub(crate) fn running(&self) -> Arc<Running> {
        self.running.load_full().unwrap_or_else(|| {
            Arc::new(Running {
                config: self.config.load_full(),
                received_shared: None,
            })
        })
    }

    /// REQ: OBS-010 (ADR-179), API-002, API-010, CLU-003 (ADR-040, ADR-051; GitHub issue #113) —
    /// keeps the config files a reload read, and what it merged the API's entries onto with them
    /// ([`crate::replication::managed_base`]).
    pub(crate) fn store_files(&self, file: wayline_config::Config) {
        self.managed_base
            .store(crate::replication::managed_base(&file).map(Arc::new));
        self.file_config.store(Arc::new(file));
    }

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
    // REQ: OPS-009 — the running configuration's list, read on every request, so a reload of
    // `[access]` reaches this listener as it reaches DNS (one atomic load; no copy kept here).
    if wayline_policy::is_allowed(&src.config.load().access.allowed_networks, peer.ip()) {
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

/// REQ: CLU-009 (ADR-233, ADR-234) — `WAYLINE_CLUSTER_SITE` is empty, or unset where required.
fn render_site_env(w: &mut PromWriter, env: wayline_config::SiteEnv) {
    w.family(
        "wayline_cluster_site_empty",
        "gauge",
        "1 while WAYLINE_CLUSTER_SITE is empty (or unset where a site is required): this node uses its [cluster] site.",
    )
    .sample("wayline_cluster_site_empty", &[], u8::from(env.fell_back()));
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

/// REQ: CLU-004 (ADR-174), CLU-009, CLU-001, OBS-005 — what this node refused, by reason: the
/// federated reads (`wayline_federated_refused_total`) and the joins
/// (`wayline_cluster_join_refused_total`); and the cluster port's connections, open and ended.
fn refusal_metrics(c: &wayline_cluster::net::Cluster, w: &mut PromWriter) {
    crate::federated::render_metrics(w);
    join_refusal_metrics(&c.join_refusals(), w);
    rpc_busy_metrics(&c.rpc_busy(), w);
    port_metrics(c, w);
}

/// REQ: CLU-004, OBS-005 (ADR-252) — `wayline_cluster_rpc_busy_total{lane}`: the requests this
/// node answered "busy" since it started, every lane (zeros included).
fn rpc_busy_metrics(counts: &[(&str, u64)], w: &mut PromWriter) {
    let name = "wayline_cluster_rpc_busy_total";
    w.family(
        name,
        "counter",
        "Requests from cluster peers this node answered busy since it started, by lane: reads (everything but the next two: reads, forwarded writes, shipped segments, drills; a peer's read lists this node as one that didn't answer), control (votes, lease renewals, handovers, certificate renewals), leave (a resolver pod leaving; the registry drops the pod after its time to live instead).",
    );
    for &(lane, n) in counts {
        w.sample(name, &[("lane", lane)], n);
    }
}

/// REQ: CLU-001, OBS-005 — `wayline_cluster_port_connections{kind}` (open now) and
/// `wayline_cluster_port_ended_total{reason}` (ended by the port since this node started), every
/// kind and reason (zeros included).
fn port_metrics(c: &wayline_cluster::net::Cluster, w: &mut PromWriter) {
    let name = "wayline_cluster_port_connections";
    w.family(
        name,
        "gauge",
        "Connections open on the cluster port, by kind: handshake (its TLS handshake isn't done), unauthenticated (without a member certificate: a node joining or asking for the CA, a removed node, anything else), member (a cluster member's).",
    );
    for (kind, n) in c.port_connections() {
        w.sample(name, &[("kind", kind)], n);
    }
    let name = "wayline_cluster_port_ended_total";
    w.family(
        name,
        "counter",
        "Connections the cluster port ended since this node started, by reason: handshake (its TLS handshake didn't finish in time), unauthenticated_lifetime (a connection without a member certificate reached its time limit: no request within 5 s of its TLS handshake, or 10 s since it), request_budget (such a connection made its 2 requests), unauthenticated_limit (a connection without a member certificate, or one whose TLS handshake isn't done, was closed for lack of room: to make room for a newer one, or a new one when no room could be made).",
    );
    for (reason, n) in c.port_ended() {
        w.sample(name, &[("reason", reason)], n);
    }
}

/// REQ: CLU-009, OBS-005 — `wayline_cluster_join_refused_total{reason}`: the joins this node
/// refused since it started, every reason (zeros included).
fn join_refusal_metrics(counts: &[(&str, u64)], w: &mut PromWriter) {
    let name = "wayline_cluster_join_refused_total";
    w.family(
        name,
        "counter",
        "Joins this node refused since it started, by reason: secret (the secret is no join token still valid and isn't the bootstrap secret; these don't count toward the joins accepted per minute), limit (the minute's accepted joins were all taken), request (too large, unreadable, asking for more than its join token allows, or a certificate request that can't be signed).",
    );
    for &(reason, n) in counts {
        w.sample(name, &[("reason", reason)], n);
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
        // REQ: CLU-004 (ADR-174), CLU-009 — the federated reads and the joins this node refused.
        refusal_metrics(c, w);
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
    render_exported(&mut w, src);
    if let Some(l) = src.lists.load_full() {
        render_lists(&mut w, &l.fetcher, &src.config.load());
        render_filter(&mut w, &l);
    }
    // REQ: FLT-004, OBS-005 (ADR-206) — Check now and Refresh now run on this node.
    crate::list_now::render_metrics(&mut w);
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
    render_mac_table(&mut w, &src.pipeline.neighbors);
    // REQ: OBS-013 — device anomaly findings (alert rules count their increase).
    if let Some(a) = &src.anomalies {
        let (totals, devices, evicted) = a.counters();
        w.family(
            "wayline_anomalies_total",
            "counter",
            "Device anomaly findings by kind (rate_spike, domain_volume, drift, beacon, nxdomain_storm, reverse_sweep, dga, chatty_loop).",
        );
        for (k, n) in totals {
            w.sample("wayline_anomalies_total", &[("kind", k.label())], n);
        }
        render_anomalies_muted(&mut w, a);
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
    render_site_env(&mut w, crate::site_scope::site_env());
    crate::simulate::render(&mut w);
    src.identify.render(&mut w);
    // REQ: FLT-017 — the workload table's size, age, and the watcher's errors.
    src.pipeline.kube.render(&mut w, crate::kubernetes::now_s());
    // REQ: CLU-014 — drills: running, dropped, and the last report's numbers.
    crate::drill::render(src, &mut w);
    // REQ: OBS-005 (ADR-267) — the lease files of `[[dnsmasq_leases]]`: up, leases held, age.
    src.pipeline.lease_files.render(&mut w, Instant::now());
    render_slo(&mut w, &src.config.load().slo);
    render_probes(&mut w, &src.probes);
    crate::watchdog::render(&mut w);
    render_filter_index(src, &mut w);
    render_listeners(&mut w, src);
    w.family("wayline_local_records", "gauge", "Local records loaded.")
        .sample("wayline_local_records", &[], state.policy.local.len());
    w.finish()
}

/// REQ: OBS-038 (ADR-161) — what an anomaly mute matched: recorded and listed, not counted in
/// `wayline_anomalies_total`.
fn render_anomalies_muted(w: &mut PromWriter, a: &crate::anomaly::Anomalies) {
    w.family(
        "wayline_anomalies_muted_total",
        "counter",
        "Device anomaly findings a mute matched when they were created, by kind: they are listed on the Anomalies page, marked muted, and not counted in wayline_anomalies_total.",
    );
    for (k, n) in a.muted_totals() {
        w.sample("wayline_anomalies_muted_total", &[("kind", k.label())], n);
    }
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
    // REQ: OBS-040 (ADR-225) — the history store's errors, by operation.
    crate::rollup_errors::global().render(w);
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

/// REQ: FLT-006, OBS-005 (ADR-183) — the MAC table by source: the kernel's neighbor table, and
/// the bindings the routers report (this node's, other full members'), with the ones withheld.
/// One table for the whole scrape: the counts are of one table, not of two swapped between them.
fn render_mac_table(w: &mut PromWriter, neighbors: &wayline_policy::Neighbors) {
    let macs = neighbors.table();
    w.family(
        "wayline_neighbors",
        "gauge",
        "Entries from the kernel's neighbor table (ARP/NDP), read every neighbor_refresh_secs while [clients] neighbor_table is on.",
    )
    .sample("wayline_neighbors", &[], macs.kernel());
    w.family(
        "wayline_router_macs",
        "gauge",
        "Address-to-MAC bindings in use that routers report, by whose router (router: this node's, peer: other full cluster members'). They enter the table only while a [[client]] matches by MAC address and [clients] router_macs is on.",
    )
    .sample("wayline_router_macs", &[("source", "router")], macs.router())
    .sample("wayline_router_macs", &[("source", "peer")], macs.peer());
    w.family(
        "wayline_router_macs_unsure",
        "gauge",
        "Router bindings withheld from identifying a device: this node's own that are not sure, addresses other members withdrew or disagree on, and MACs reported at more than one address.",
    )
    .sample("wayline_router_macs_unsure", &[], macs.unsure());
}

/// REQ: DNS-011 — DNSSEC verdicts on forwarded answers (`spec/06` §5).
fn render_dnssec(w: &mut PromWriter, s: &wayline_upstream::dnssec::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::QuestionKind;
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
    // REQ: DNS-011, UPS-006 (ADR-201) — bogus answers validated again at another member.
    let name = "wayline_dnssec_retries_total";
    let f = w.family(
        name,
        "counter",
        "Bogus answers validated once more through another upstream of the group, by what that gave: served (its secure or insecure answer replaced the bogus one), bogus (bogus there too), failed (nothing to serve: no answer in time, an indeterminate verdict, or an upstream failure).",
    );
    for (result, v) in [
        ("served", &s.retry_served),
        ("bogus", &s.retry_bogus),
        ("failed", &s.retry_failed),
    ] {
        f.sample(name, &[("result", result)], v.load(Relaxed));
    }
    // REQ: OBS-001, DNS-011 (ADR-216) — the validator's own questions, by what they are for.
    let name = "wayline_dnssec_questions_total";
    let f = w.family(
        name,
        "counter",
        "Questions the DNSSEC validator sent to the upstream group, by type: question (the query's own), ns, ds, dnskey and soa (lookups the proof of its answer needs, and link-by-link questions of those types), other (any other type: link-by-link validation's CNAME and end questions). Each counts once however many attempts the group makes, also when its validation ends after the client's wait.",
    );
    for k in QuestionKind::ALL {
        f.sample(name, &[("type", k.label())], s.questions_of(k));
    }
    let name = "wayline_dnssec_question_seconds_total";
    let f = w.family(
        name,
        "counter",
        "Time the DNSSEC validator's questions waited on the upstream group, by type (as wayline_dnssec_questions_total). Rate over that family's rate: the average wait per question.",
    );
    for k in QuestionKind::ALL {
        f.sample(name, &[("type", k.label())], s.question_seconds_of(k));
    }
    render_question_cache(w, s);
    render_prefetch(w, s);
}

/// REQ: OBS-001, NFR-001 (ADR-230) — the questions the DNSSEC validator's plan claimed ahead of the
/// validation library, by type and by what became of them, the validations that made a plan, and the
/// questions of the plans in flight now.
fn render_prefetch(w: &mut PromWriter, s: &wayline_upstream::dnssec::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::{PrefetchResult, PrefetchType};
    let name = "wayline_dnssec_prefetch_total";
    let f = w.family(
        name,
        "counter",
        "The questions the DNSSEC validator asked ahead of its validation library, by type and result: asked (sent to the upstream group), used (taken by the validation that planned them), skipped (planned, not asked: already held by the question cache, or no room in the window, the plan's keys, the pool or the deadline), late (answered after their validation ended). Questions, not packets: a question to a recursive upstream is several.",
    );
    for t in PrefetchType::ALL {
        for r in PrefetchResult::ALL {
            f.sample(
                name,
                &[("type", t.label()), ("result", r.label())],
                s.prefetch_of(t, r),
            );
        }
    }
    w.family(
        "wayline_dnssec_prefetch_plans_total",
        "counter",
        "Validations that started a prefetch plan: claimed at least one question ahead of the validation library.",
    )
    .sample(
        "wayline_dnssec_prefetch_plans_total",
        &[],
        s.prefetch_plans.load(Relaxed),
    );
    w.family(
        "wayline_dnssec_prefetch_in_flight",
        "gauge",
        "Questions of the DNSSEC validators' prefetch plans in flight now (a validator that a reload replaced still holds its own).",
    )
    .sample(
        "wayline_dnssec_prefetch_in_flight",
        &[],
        s.prefetch_in_flight.load(Relaxed),
    );
}

/// REQ: DNS-011, NFR-001 (ADR-217) — the DNSSEC validator's question cache: its answers and misses
/// by type, and what it keeps.
fn render_question_cache(w: &mut PromWriter, s: &wayline_upstream::dnssec::Stats) {
    use std::sync::atomic::Ordering::Relaxed;
    use wayline_upstream::dnssec::QuestionKind;
    let name = "wayline_dnssec_question_cache_total";
    let f = w.family(
        name,
        "counter",
        "The DNSSEC validator's own NS, DS, DNSKEY and SOA questions, by type and by whether the validator's question cache answered them (hit: a kept answer, or the outcome of the same question another validation was asking) or they went to the upstream group (miss).",
    );
    for k in [
        QuestionKind::Ns,
        QuestionKind::Ds,
        QuestionKind::Dnskey,
        QuestionKind::Soa,
    ] {
        for (result, hit) in [("hit", true), ("miss", false)] {
            f.sample(
                name,
                &[("type", k.label()), ("result", result)],
                s.question_cache_of(k, hit),
            );
        }
    }
    w.family(
        "wayline_dnssec_question_cache_entries",
        "gauge",
        "Answers kept in the DNSSEC validator's question caches (one per upstream group, and one per group and upstream a bogus answer's second validation leaves out).",
    )
    .sample(
        "wayline_dnssec_question_cache_entries",
        &[],
        s.question_cache_entries.load(Relaxed),
    );
    w.family(
        "wayline_dnssec_question_cache_bytes",
        "gauge",
        "Bytes of the answers kept in the DNSSEC validator's question caches.",
    )
    .sample(
        "wayline_dnssec_question_cache_bytes",
        &[],
        s.question_cache_bytes.load(Relaxed),
    );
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

/// REQ: FLT-004, OBS-005 (the chart's list alerts, `spec/06` §8): per-list fetch state, for the
/// lists the configuration enables. The fetcher keeps a disabled list's state (re-enabling it
/// needs no download), but a frozen failure count or last success would keep the list alerts
/// firing for a list nobody is fetching, so it is left out here, at export time. A list the
/// configuration doesn't hold (a blocked service's) has no `enabled = false` and stays.
fn render_lists(w: &mut PromWriter, fetcher: &Fetcher, cfg: &wayline_config::Config) {
    let mut status = fetcher.status();
    status.retain(|(name, _)| {
        !cfg.list
            .iter()
            .any(|l| !l.enabled && l.name.as_str() == name)
    });
    render_list_status(w, &status);
}

/// REQ: FLT-004 — inline rules are never fetched, so they have no last-success time: one would
/// stay at the last config change and trip the "> 48 h" alert two days after every edit.
fn render_list_status(w: &mut PromWriter, status: &[(String, ListMeta)]) {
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
            "When the list was last confirmed current (download, 304, or unchanged file). Not \
             reported for inline rules, which are never fetched.",
            |m| m.last_success.filter(|_| !m.is_inline()),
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
        for (list, meta) in status {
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
    // REQ: OBS-011 (ADR-244) — queries whose winning answer came from each upstream.
    w.family(
        "wayline_upstream_won_total",
        "counter",
        "Queries whose winning answer came from this upstream (excluding lost hedged/raced attempts).",
    );
    for (name, s) in &snaps {
        w.sample("wayline_upstream_won_total", &[("upstream", name)], s.won);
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
    // REQ: UPS-006, OBS-011 (ADR-232) — how often a breaker opened, by cause, over every
    // upstream (the log line of an opening names the upstream). Both series are always there.
    w.family(
        "wayline_upstream_breaker_opens_total",
        "counter",
        "Times an upstream's circuit breaker opened, by cause: consecutive (failures in a row that its answers don't explain) or rate (more than half of its recent attempts failed).",
    );
    for (i, cause) in OpenCause::ALL.iter().enumerate() {
        let n: u64 = snaps.iter().map(|(_, s)| s.opens[i]).sum();
        w.sample(
            "wayline_upstream_breaker_opens_total",
            &[("cause", cause.label())],
            n,
        );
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
    render_backup_groups(w, router);
    render_upstream_connections(w, router);
}

/// REQ: UPS-013, OBS-011 (ADR-264) — the groups that have backups: whether each runs on them now (1
/// while no regular member's breaker is closed), and how many queries a backup has answered. Only
/// groups with backups are listed, so the series are bounded by the configured groups, and none
/// appears while no group has a backup. Read at scrape time from breaker snapshots, never by a query.
fn render_backup_groups(w: &mut PromWriter, router: &Router) {
    let groups: Vec<_> = router
        .groups()
        .iter()
        .filter(|g| !g.backups().is_empty())
        .collect();
    if groups.is_empty() {
        return;
    }
    w.family(
        "wayline_upstream_group_on_backup",
        "gauge",
        "1 while a group with backup upstreams has no regular member with a closed circuit breaker (its backups are asked), else 0.",
    );
    for g in &groups {
        w.sample(
            "wayline_upstream_group_on_backup",
            &[("group", g.name.as_str())],
            u64::from(g.on_backup()),
        );
    }
    w.family(
        "wayline_upstream_group_backup_answers_total",
        "counter",
        "Queries whose winning answer came from a backup upstream of the group.",
    );
    for g in &groups {
        w.sample(
            "wayline_upstream_group_backup_answers_total",
            &[("group", g.name.as_str())],
            g.backup_answers(),
        );
    }
}

/// REQ: UPS-008, OBS-011 — connections to stream upstreams (TCP, DoT, DoH, UDP's TCP
/// fallback) and (ADR-213) DoQ upstreams: how often they open, how long that takes, TLS
/// resumption, and why they end. Upstreams that never opened one (UDP-only so far, plugins)
/// are left out.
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
        "Time spent opening connections (TCP and TLS, or the QUIC handshake for DoQ): divide by the ok opens for the mean.",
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
        "Pooled connections and DoQ connections ended, by reason: idle (for DoQ, QUIC's idle timeout), server (closed or reset by it), write_failed, unanswered (queries waited 3 s with nothing coming back), unused.",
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
        "Queries sent again on a fresh connection because the pooled one closed first, or the reused DoQ connection was gone.",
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
        "Open pooled connections (TCP and DoT) and DoQ connections (at most one in use per upstream); DoH keeps one HTTP/2 connection outside the pool.",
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
/// REQ: FLT-005 (ADR-050) — queries per group and status (bounded: the first 64 groups by
/// name, then one shared row).
///
/// REQ: OBS-005 (ADR-050) — the shared row (every group past the 64th, and a row whose number
/// the group table no longer has: a query counted just before a reload) is written once as
/// `group="other"` with `shared="true"`. The mark tells it apart from a group named `other`,
/// as the Flow page's folded node is told apart by its mark, not by its name: that group keeps
/// its own series, and no series is written twice.
fn render_groups(
    w: &mut PromWriter,
    counts: &[[u64; wayline_telemetry::N_STATUS]],
    groups: &[wayline_policy::Group],
) {
    w.family(
        "wayline_group_queries_total",
        "counter",
        "Queries by the client's primary group and how they were answered (group=\"other\" with shared=\"true\": queries of no group in the table).",
    );
    let mut shared = [0u64; wayline_telemetry::N_STATUS];
    for (g, row) in counts.iter().enumerate() {
        let Some(group) = groups
            .get(g)
            .filter(|_| g < wayline_telemetry::export::NAMED_GROUP_ROWS)
        else {
            for (n, add) in shared.iter_mut().zip(row) {
                *n = n.saturating_add(*add);
            }
            continue;
        };
        for (si, n) in row.iter().enumerate() {
            if *n > 0
                && let Some(st) = wayline_telemetry::Status::ALL.get(si)
            {
                w.sample(
                    "wayline_group_queries_total",
                    &[("group", &*group.name), ("status", st.label())],
                    *n,
                );
            }
        }
    }
    for (si, n) in shared.iter().enumerate() {
        if *n > 0
            && let Some(st) = wayline_telemetry::Status::ALL.get(si)
        {
            w.sample(
                "wayline_group_queries_total",
                &[
                    ("group", "other"),
                    ("shared", "true"),
                    ("status", st.label()),
                ],
                *n,
            );
        }
    }
}

/// The pipeline stages' histograms.
fn render_stages(w: &mut PromWriter, ex: &wayline_telemetry::export::Exported) {
    w.family(
        "wayline_stage_duration_seconds",
        "histogram",
        "Time spent in a pipeline stage, per query that went through it (stage=upstream: waiting for upstreams; stage=dnssec: the DNSSEC validation's own time for the query's own miss, after its answer arrived, within the upstream stage).",
    )
    .histogram(
        "wayline_stage_duration_seconds",
        &[("stage", "upstream")],
        &ex.stage_upstream,
    )
    // REQ: OBS-001, DNS-011 (ADR-202) — the validation's own time, built the same way.
    .histogram(
        "wayline_stage_duration_seconds",
        &[("stage", "dnssec")],
        &ex.stage_dnssec,
    );
}

fn render_exported(w: &mut PromWriter, src: &Sources) {
    // REQ: OBS-005 (issue #108) — the rows and the group table they are numbered by, read
    // together: a reload moves the rows and swaps the table under this lock.
    let (ex, state) = {
        let agg = src.pipeline.telemetry.aggregates();
        (agg.exported.clone(), src.pipeline.current())
    };
    render_stages(w, &ex);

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
    // REQ: OBS-005 (ADR-050) — one sample per label set. Blocks under group numbers the table no
    // longer has (`unknown`, a reload shrank it while they were on their way), under list
    // numbers no list has (`unknown`), and past the pair cap (`other`, which a group and a list
    // both named `other` share) are summed, never written as the same series twice. Scrape time
    // only, off the query path.
    let mut blocked: std::collections::BTreeMap<(&str, &str), u64> =
        std::collections::BTreeMap::new();
    for ((g, l), n) in &ex.blocked {
        let group = groups.get(usize::from(*g)).map_or("unknown", |g| &*g.name);
        let list = wayline_telemetry::export::blocked_label(*l, &lists);
        let total = blocked.entry((group, list)).or_insert(0);
        *total = total.saturating_add(*n);
    }
    if ex.blocked_other > 0 {
        let total = blocked.entry(("other", "other")).or_insert(0);
        *total = total.saturating_add(ex.blocked_other);
    }
    for ((group, list), n) in blocked {
        w.sample(
            "wayline_blocked_total",
            &[("group", group), ("list", list)],
            n,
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
        // REQ: OBS-005, OBS-001 (ADR-218) — a client-ID device by its name, never its key; a key
        // no device has now (renamed, removed) counts in `other`.
        let ids = crate::client_ids::Names::of(&src.pipeline.current().policy.clients);
        let mut other = ex.clients_other;
        for (ip, n) in clients {
            let Some((client, _)) = crate::api_backend::shown_client(&ids, *ip) else {
                other = other.saturating_add(*n);
                continue;
            };
            w.sample(
                "wayline_client_queries_total",
                &[("client", client.as_str())],
                *n,
            );
        }
        w.sample(
            "wayline_client_queries_total",
            &[("client", "other")],
            other,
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
        // REQ: DNS-004, OBS-005 (ADR-259) — the life of a QUIC connection: handshakes given up,
        // idle connections closed, and address validation.
        (
            "wayline_doq_handshake_timeouts_total",
            "DoQ handshakes given up because they took longer than the handshake time limit.",
            qsum(|s| s.handshake_timeouts.load(Relaxed)),
        ),
        (
            "wayline_doq_idle_closed_total",
            "DoQ connections closed after the idle limit with no stream open on them (PINGs included).",
            qsum(|s| s.idle_closed.load(Relaxed)),
        ),
        (
            "wayline_doq_retries_total",
            "DoQ connections from an address not yet validated that were answered with a QUIC Retry (while at least half of the pending handshake places were in use).",
            qsum(|s| s.retries.load(Relaxed)),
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
    // REQ: DNS-020, OBS-005 (ADR-039) — connections whose PROXY header named no client address
    // and kept the socket's peer, by kind; summed over the `tcp`, `dot` and `doh` listeners like
    // the refusals above.
    let doh = src.doh.load();
    let name = "wayline_proxy_protocol_no_address_total";
    let f = w.family(
        name,
        "counter",
        "Connections whose PROXY protocol v2 header named no client address (LOCAL, AF_UNSPEC, AF_UNIX), answered as the socket's peer, by kind.",
    );
    for kind in wayline_net::proxy::NoAddress::ALL {
        let n = tcp
            .iter()
            .map(|s| s.proxy_no_address.counter(kind).load(Relaxed))
            .chain(
                doh.iter()
                    .map(|s| s.proxy_no_address.counter(kind).load(Relaxed)),
            )
            .sum::<u64>();
        f.sample(name, &[("kind", kind.label())], n);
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
            "DoH requests refused with a 4xx status (path, method, media type, message, a POST body over the deadline).",
            dsum(|s| s.bad_requests.load(Relaxed)),
        ),
        // REQ: DNS-003, OBS-005 (ADR-215) — slow and silent DoH clients, like the TCP counters.
        (
            "wayline_doh_stalled_closed_total",
            "DoH connections closed because an answer waited past the deadline for room for its next part.",
            dsum(|s| s.stalled_closed.load(Relaxed)),
        ),
        (
            "wayline_doh_idle_closed_total",
            "DoH connections closed after the idle limit with no open request on them.",
            dsum(|s| s.idle_closed.load(Relaxed)),
        ),
        // REQ: DNS-004, OBS-005 (ADR-259) — HTTP/3 only.
        (
            "wayline_doh_retries_total",
            "DoH over HTTP/3: connections from an address not yet validated that were answered with a QUIC Retry (while at least half of the pending handshake places were in use).",
            dsum(|s| s.retries.load(Relaxed)),
        ),
    ] {
        w.family(name, "counter", help).sample(name, &[], v);
    }
    // REQ: DNS-003, DNS-020 (ADR-194) — `doh` listeners behind listed proxies.
    let name = "wayline_doh_forwarded_refused_total";
    w.family(
        name,
        "counter",
        "Refusals by doh listeners with plain_http, trusted_proxies, or x_forwarded_for, by reason: unlisted_peer (a connection from an address trusted_proxies doesn't list, closed at accept), no_client_address (a PROXY header or an X-Forwarded-For that names no usable client).",
    );
    for (reason, v) in [
        ("unlisted_peer", dsum(|s| s.unlisted_peer.load(Relaxed))),
        (
            "no_client_address",
            dsum(|s| s.no_client_address.load(Relaxed)),
        ),
    ] {
        w.sample(name, &[("reason", reason)], v);
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
pub(crate) mod tests;
