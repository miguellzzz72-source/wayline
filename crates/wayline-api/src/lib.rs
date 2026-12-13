//! REST API, auth, OpenAPI, live tail, and embedded UI.
//!
//! Part of Wayline. See `spec/02-architecture.md` §2 and `spec/07`.
//!
//! This crate owns the HTTP surface: routes under `/api/v1`, request/response types,
//! problem+json errors, pagination, and the OpenAPI 3.1 document (REQ: API-001). It reaches
//! the server only through [`Backend`], which the `wayline` binary implements, so the API
//! never depends on pipeline internals.

// REQ: NFR-003 — no unsafe outside wayline-net.
#![forbid(unsafe_code)]

pub mod annotations_api;
pub mod anomaly_api;
pub mod attribution;
pub mod auth;
pub mod blocking_api;
pub mod cache_api;
pub mod change_events_api;
pub mod client_ids;
pub mod cluster_nodes_api;
pub mod compare;
pub mod config_api;
pub mod dhcp_api;
pub mod drill_api;
pub mod federation;
pub mod flow;
pub mod graph_api;
pub mod health_overview;
pub mod heatmap;
pub mod identify_api;
pub mod investigation_api;
pub mod kubernetes_api;
pub mod latency_heatmap;
pub mod lists_api;
pub mod maintenance_api;
pub mod mcp;
pub mod model;
pub mod plans;
pub mod problem;
pub mod rhythm_api;
pub mod rollout_api;
pub mod secret_fields;
pub mod settings_api;
pub mod simulate_api;
pub mod slo;
pub mod support_api;
pub mod time;
pub mod timeline;
pub mod ui;
pub mod update_api;
pub mod vqlog;

use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use utoipa::OpenApi;

use crate::model::{
    AnomalyFinding, AnomalyParams, ClientChange, ClientInfo, ClientInput, ClusterCheck,
    ClusterConflict, ClusterEvent, ClusterFailover, ClusterInfo, ClusterNode, ClusterPeer,
    ClusterSource, ClusterView, ConfigChange, ConfigEntry, DhcpLease, EntriesQuery, ExplainBlock,
    ExplainClient, ExplainFilter, ExplainLine, ExplainParams, ExplainRoute, ExplainRule,
    Explanation, ForwardInfo, ForwardInput, GroupInfo, HostInfo, HostPoint, HostReport, Hour,
    Items, LatencyBy, LatencyParams, LatencyRow, ListInfo, ListShare, LocalName, MaskedClients,
    NameMatch, NewDomain, NewDomainParams, PromoteRequest, QueryPage, QueryParams, QueryRow,
    RecordInput, RecordsInput, ScanStats, Step, Summary, SummaryParams, SystemInfo, TailDropped,
    TailItem, TailParams, TimeBucket, TimeseriesParams, TopItem, TopKind, TopParams, UpstreamInfo,
    VqlogCost, VqlogParams, VqlogResult, ZoneInfo,
};
use crate::problem::Problem;

/// What the API needs from the server. Implemented by the `wayline` binary; calls may block
/// (query-log search reads files) and run on a blocking thread.
pub trait Backend: Send + Sync + 'static {
    /// Seconds since the Unix epoch (overridable for tests).
    fn now_unix_seconds(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
    fn system_info(&self) -> SystemInfo;
    /// This node's own data only, for `scope=node:local` (CLU-002); `None` when reads aren't
    /// federated (a standalone node).
    fn local(&self) -> Option<Shared> {
        None
    }
    /// Cluster nodes that couldn't be read just now (shown as `missingNodes`).
    fn missing_nodes(&self) -> Vec<String> {
        Vec::new()
    }
    /// REQ: AGT-011, CLU-002 (T7.3) — the same reads over the nodes `scope` names
    /// (`site:<name>`, `node:<id, site, or pod>`). A standalone node has no other nodes.
    fn scoped(&self, scope: &str) -> Result<Shared, Problem> {
        Err(Problem::new(
            problem::Code::UnsupportedScope,
            format!("scope `{scope}`: this node isn't in a cluster"),
        )
        .hint("Use scope=cluster (or omit it): on a standalone node that's this node."))
    }
    /// Makes this node the cluster's primary (ADR-051).
    fn promote(&self, req: PromoteRequest, by: String) -> Result<ClusterView, Problem> {
        let _ = (req, by);
        Err(Problem::unavailable("this node isn't in a cluster"))
    }
    /// What [`Backend::promote`] would do, without doing it (AGT-002).
    fn promote_plan(&self, req: &PromoteRequest) -> Result<model::PromotePlan, Problem> {
        let _ = req;
        Err(Problem::unavailable("this node isn't in a cluster"))
    }
    /// A backup of this node (ADR-063) without the query log: a file name and the archive.
    /// May take a moment (it copies the databases); called on a blocking thread.
    fn backup(&self) -> Result<(String, Vec<u8>), Problem> {
        Err(Problem::unavailable(
            "backups aren't available on this node",
        ))
    }
    /// REQ: API-014 (ADR-268) — the settings made by hand on this node, as a settings file, for
    /// the kinds named (`kinds` empty: the default ones). Reads the entries stored on this node
    /// (not the readers' view), changes nothing and takes no configuration lock; a replica refuses
    /// (`Conflict`, naming the primary) and an unknown kind is `InvalidParameter`. Reads the config
    /// files, so it is called on a blocking thread.
    fn settings_export(&self, kinds: &[String]) -> Result<model::SettingsExport, Problem> {
        let _ = kinds;
        Err(Problem::unavailable(
            "exporting settings isn't available on this node",
        ))
    }
    /// REQ: API-014 (ADR-268) — reads a settings file back: with `req.apply` false, the preview
    /// (nothing is stored); with it true, ONE change of every entry that is new, or none (an entry
    /// that cannot be imported stops it), then one reload. Only a primary or a standalone node (a
    /// replica refuses with `Conflict`, naming the primary); an agent never reaches it (the route
    /// refuses an agent token before this is called).
    fn settings_import(
        &self,
        req: model::SettingsImportRequest,
    ) -> BoxFuture<Result<model::SettingsImport, Problem>> {
        let _ = req;
        Box::pin(async {
            Err(Problem::unavailable(
                "importing settings isn't available on this node",
            ))
        })
    }
    /// REQ: OPS-011 (ADR-156) — a support package: the archive (or, with `dry_run`, only its
    /// manifest). May take a few seconds (each part has a deadline); called on a blocking thread.
    fn support_package(
        &self,
        req: &model::SupportPackageRequest,
        dry_run: bool,
    ) -> Result<SupportPackageOutput, Problem> {
        let _ = (req, dry_run);
        Err(Problem::unavailable(
            "support packages aren't available on this node",
        ))
    }
    /// REQ: OPS-011 (ADR-172) — this node's part of a cluster support package, made and redacted
    /// here under the asking node's key: gzip-compressed JSON that fits one cluster answer
    /// (about a mebibyte). May take a few seconds; called on a blocking thread.
    fn support_part(&self, req: &model::SupportCollectRequest) -> Result<Vec<u8>, Problem> {
        let _ = req;
        Err(Problem::unavailable(
            "support packages aren't available on this node",
        ))
    }
    /// REQ: OPS-011 — the pseudonym map of the package `id`, once, if it is still held.
    fn support_map(&self, id: &str) -> Option<String> {
        let _ = id;
        None
    }
    /// A Git push webhook (ADR-049): checks the signature, then the ref at once.
    fn git_hook(&self, signature: Option<String>, body: Vec<u8>) -> Result<(), Problem> {
        let _ = (signature, body);
        Err(Problem::not_found(
            "this node has no Git configuration source",
        ))
    }
    /// The cluster as this node sees it (CLU-008).
    fn cluster(&self) -> ClusterView {
        ClusterView {
            enabled: false,
            cluster_id: None,
            name: None,
            this_node: None,
            newest_config_seq: 0,
            healthy: true,
            checks: Vec::new(),
            nodes: Vec::new(),
            events: Vec::new(),
            authority: None,
            conflicts: Vec::new(),
            failover: None,
            source: None,
            host: None,
            rollout: None,
        }
    }
    /// Buckets with start in `[from_s, to_s)`, oldest first.
    fn timeseries(&self, step: Step, from_s: u64, to_s: u64) -> Vec<TimeBucket>;
    /// Live queries matching `p` as they happen (REQ: OBS-008). The stream ends when the
    /// receiver is dropped. `Err` when the tail is unavailable (privacy level 3, too many
    /// subscribers) or a filter is invalid.
    fn tail(&self, p: &TailParams) -> Result<tokio::sync::mpsc::Receiver<TailItem>, Problem> {
        let _ = p;
        Err(Problem::unavailable(
            "the live tail isn't available on this node",
        ))
    }
    /// Heaviest items, heaviest first; `client` narrows `domains` to one client.
    fn top(&self, kind: TopKind, hour: Hour, limit: usize, client: Option<IpAddr>) -> Vec<TopItem>;
    /// REQ: OBS-004 (ADR-160) — heaviest items over the hours `[from_s, to_s)` overlaps: the
    /// stored hours plus the ones still in memory, summed per key.
    fn top_range(&self, kind: TopKind, from_s: u64, to_s: u64, limit: usize) -> Vec<TopItem> {
        let _ = (kind, from_s, to_s, limit);
        Vec::new()
    }
    /// Top items among one group's queries (ADR-050).
    fn top_in_group(
        &self,
        kind: TopKind,
        hour: Hour,
        limit: usize,
        group: &str,
    ) -> Result<Vec<TopItem>, Problem> {
        let _ = (kind, hour, limit, group);
        Err(Problem::unavailable(
            "per-group lists aren't available on this node",
        ))
    }
    /// REQ: API-005 (ADR-158) — the clients with the most queries in the last hour (60–65
    /// minutes, whole 5-minute slots), most first, exact counts; with `group`, only clients
    /// whose settings come from it (their first group). A client whose group depends on the
    /// site of the node that answers (groups with `nodes`) is in a group's list only when every
    /// site gives it that group (REQ: FLT-005, AGT-004; ADR-220).
    fn top_clients_rolling(
        &self,
        limit: usize,
        group: Option<&str>,
    ) -> Result<Vec<TopItem>, Problem> {
        let _ = (limit, group);
        Err(Problem::unavailable(
            "the last-hour client list isn't available on this node",
        ))
    }
    fn latency(&self, by: LatencyBy, hour: Hour) -> Vec<LatencyRow>;
    /// REQ: OBS-010 (T9.6) — alerts firing now and the last delivery per destination.
    fn alerts_status(&self) -> model::AlertsStatus {
        model::AlertsStatus::default()
    }
    /// REQ: OBS-010 (T9.6) — sends a test alert to destination `name` from this node.
    /// REQ: OBS-010 (ADR-180) — `by_admin`: the caller is an administrator, who alone is told what
    /// went wrong reading the destination's private CA file.
    fn alert_test(
        &self,
        name: &str,
        by_admin: bool,
    ) -> BoxFuture<Result<model::AlertTest, Problem>> {
        let _ = (name, by_admin);
        Box::pin(async { Err(Problem::unavailable("alerts aren't available on this node")) })
    }
    /// REQ: API-002 (T9.12) — a draft upstream (the `PUT /upstreams/{name}` body) asked a
    /// probe from this node, before it's saved.
    /// REQ: API-002 (ADR-180) — `by_admin`: the caller is an administrator, who alone is told
    /// what went wrong reading a TLS file the draft names.
    fn check_upstream(
        &self,
        body: serde_json::Value,
        by_admin: bool,
    ) -> BoxFuture<Result<model::CheckResult, Problem>> {
        let _ = (body, by_admin);
        Box::pin(async { Err(Problem::unavailable("checks aren't available on this node")) })
    }
    /// REQ: API-002 (T9.12) — a draft list (the `PUT /lists/{name}` body) downloaded and
    /// parsed on this node, before it's saved.
    fn check_list(
        &self,
        body: serde_json::Value,
    ) -> BoxFuture<Result<model::CheckResult, Problem>> {
        let _ = body;
        Box::pin(async { Err(Problem::unavailable("checks aren't available on this node")) })
    }
    /// REQ: FLT-004, API-002 (ADR-206) — Check now (`w.refresh` false: download the configured
    /// list's saved source once and say what a refresh would do, changing nothing) or Refresh now
    /// (the refresh of that one list), where lists are downloaded: this node, or in a cluster the
    /// primary (a replica sends it there). The answer names the node that ran it.
    fn list_now(&self, w: ListNowWrite) -> BoxFuture<Result<model::ListNowResult, Problem>> {
        let _ = w;
        Box::pin(async { Err(Problem::unavailable("lists aren't downloaded on this node")) })
    }
    /// REQ: FLT-004 (ADR-206) — the longest a Check now or Refresh now takes: one download's time
    /// limit and a margin. A replica waits this long for the primary's answer (`[filter]` is
    /// shared, so a replica's limit is the primary's).
    fn list_now_deadline(&self) -> std::time::Duration {
        std::time::Duration::from_secs(180)
    }
    /// REQ: CLU-002 (ADR-125) — what this node calls the device at `ip` (its configured name,
    /// else what a router or mDNS knows), for rows a peer sent without one.
    fn client_name(&self, ip: std::net::IpAddr) -> Option<String> {
        let _ = ip;
        None
    }
    /// REQ: OBS-010 (T9.5) — devices first seen since `since_s` (every node, in a cluster).
    fn new_devices(&self, since_s: u64) -> Vec<model::NewDevice> {
        let _ = since_s;
        Vec::new()
    }
    /// REQ: CLU-007 (T9.3) — counts other nodes shipped here, except those of `live` nodes.
    fn shipped_timeseries(
        &self,
        step: Step,
        from_s: u64,
        to_s: u64,
        live: &[String],
    ) -> Vec<TimeBucket> {
        let _ = (step, from_s, to_s, live);
        Vec::new()
    }
    /// REQ: CLU-002 (T9.2) — the histograms behind `latency`, for an exact cluster merge.
    fn latency_hists(&self, by: LatencyBy, hour: Hour) -> Vec<model::LatencyHist> {
        let _ = (by, hour);
        Vec::new()
    }
    /// One page of the query log; `from_us`/`to_us` are already parsed.
    fn queries(
        &self,
        q: &QueryParams,
        from_us: u64,
        to_us: u64,
        limit: usize,
    ) -> Result<QueryPage, Problem>;
    /// REQ: OBS-028, CLU-007 (ADR-219) — `GET /queries?scope=node:<…>`: one node's rows, wherever
    /// they are kept, with `missingNodes` filled in. `None` where reads aren't federated: the scoped
    /// read answers then.
    fn node_queries(
        &self,
        scope: &str,
        q: &QueryParams,
        from_us: u64,
        to_us: u64,
        limit: usize,
    ) -> Option<Result<QueryPage, Problem>> {
        let _ = (scope, q, from_us, to_us, limit);
        None
    }
    /// REQ: OBS-028, CLU-007 (ADR-219) — the query-log rows `node` (a node ID) shipped to this node
    /// in ship mode, and no others: an empty page when it shipped nothing here.
    fn shipped_queries(
        &self,
        node: &str,
        q: &QueryParams,
        from_us: u64,
        to_us: u64,
        limit: usize,
    ) -> Result<QueryPage, Problem> {
        let _ = (node, q, from_us, to_us, limit);
        Ok(QueryPage::default())
    }
    fn explain(&self, p: &ExplainParams) -> Result<Explanation, Problem>;
    /// Configured lists; `GET /api/v1/lists` fills each one's `hits` from
    /// [`Backend::list_hits`].
    fn lists(&self) -> Vec<ListInfo>;
    /// REQ: OBS-009 (T7.14) — queries each list blocked or allowed since start, by list name:
    /// this node's, and in a cluster every node's added up (the nodes serving DNS needn't be
    /// the one serving the API).
    fn list_hits(&self) -> std::collections::BTreeMap<String, u64> {
        self.lists().into_iter().map(|l| (l.name, l.hits)).collect()
    }
    fn groups(&self) -> Vec<GroupInfo>;
    fn clients(&self) -> Vec<ClientInfo>;
    /// REQ: OBS-025, FLT-006, CLU-002 (ADR-211, ADR-229) — [`Backend::clients`] with, for each device
    /// named only by its MAC that has no identity at the addresses this node looks it up at by name,
    /// those addresses (as the query log shows them, in the order [`Backend::identity`] takes them):
    /// what the cluster's page asks the other nodes about, so it does not look every such device up
    /// again. `None` when the backend does not say (the page then looks a device up with
    /// `identity`).
    fn clients_and_lookups(
        &self,
    ) -> (
        Vec<ClientInfo>,
        Option<std::collections::HashMap<String, Vec<String>>>,
    ) {
        (self.clients(), None)
    }
    fn upstreams(&self) -> Vec<UpstreamInfo>;
    /// The configuration version (bumped by every change made through the API; ADR-040).
    /// Device anomaly findings whose window started at or after `since_s`, newest first.
    fn anomalies(&self, since_s: u64) -> Vec<AnomalyFinding> {
        let _ = since_s;
        Vec::new()
    }
    /// REQ: OBS-014 — sets each finding's `acknowledged` from this node's acknowledgements.
    fn annotate_acks(&self, items: &mut [AnomalyFinding]) {
        let _ = items;
    }
    /// REQ: OBS-014 (ADR-103) — acknowledges findings, or takes acknowledgements back. In a
    /// cluster the primary records them (a replica forwards) and every node takes the set with
    /// the next configuration version.
    fn anomaly_ack(
        &self,
        w: AnomalyAckWrite,
    ) -> BoxFuture<Result<model::AnomalyAckResult, Problem>> {
        let _ = w;
        Box::pin(async {
            Err(Problem::unavailable(
                "acknowledging anomalies isn't available on this node",
            ))
        })
    }
    /// REQ: OBS-020 (ADR-107) — the synthetic probes' latest results (every node, in a
    /// cluster).
    fn probes(&self) -> Vec<model::ProbeResult> {
        Vec::new()
    }
    /// REQ: DNS-001 (ADR-236) — this node's network interfaces and their current addresses.
    fn network_interfaces(&self) -> Vec<model::NetworkInterface> {
        Vec::new()
    }
    /// REQ: OBS-033 (ADR-133) — change markers in `f`'s window, newest first, at most
    /// `f.limit` (every node's, each with its `node`, in a cluster).
    fn annotations(&self, f: &model::AnnotationFilter) -> Vec<model::Annotation> {
        let _ = f;
        Vec::new()
    }
    /// REQ: OBS-033 — appends `a` to this node's markers (a note, or a pause or flush asked
    /// here) and returns it as written. Never forwarded: each node keeps its own.
    fn annotate(&self, a: model::Annotation) -> Result<model::Annotation, Problem> {
        let _ = a;
        Err(Problem::unavailable(
            "change markers aren't available on this node",
        ))
    }
    /// REQ: OBS-018 (ADR-109) — what the shadow lists would have blocked (every node, merged).
    fn shadow_lists(&self) -> Vec<model::ShadowListStats> {
        Vec::new()
    }
    /// REQ: OBS-018 (ADR-109) — blocked names that look like over-blocking, best first.
    fn overblocking(&self, limit: usize) -> Vec<model::OverblockSuspect> {
        let _ = limit;
        Vec::new()
    }
    /// REQ: OBS-019 (ADR-108) — each node's upstream answer quality and second opinions.
    fn upstream_checks(&self) -> Vec<model::UpstreamChecks> {
        Vec::new()
    }
    /// REQ: OBS-016 (ADR-105) — the objectives as configured (`[slo]`). The status itself is
    /// worked out from [`Backend::timeseries`] ([`slo::status`]), so it covers what that
    /// covers (every node, in a cluster).
    /// REQ: OBS-027 (ADR-127) — the error-budget attribution's data: this node's (and, on the
    /// node that keeps shipped minutes, the shipping pods' not in `q.live`), one part per node.
    fn slo_parts(&self, q: &attribution::PartQuery) -> Vec<attribution::Part> {
        let _ = q;
        Vec::new()
    }
    /// REQ: OBS-030 (ADR-130) — recent exemplars in `[from_us, to_us)` (of one path, when
    /// given), every node's.
    fn exemplars(
        &self,
        from_us: u64,
        to_us: u64,
        path: Option<&str>,
    ) -> Vec<latency_heatmap::LatencyExemplar> {
        let _ = (from_us, to_us, path);
        Vec::new()
    }
    /// REQ: OBS-032 — the query log's privacy level (0 to 3; a device's flow needs 1 or lower).
    fn qlog_privacy_level(&self) -> u8 {
        0
    }
    /// REQ: OBS-029 (ADR-129) — the network's queries (or blocked queries) per slot, from the
    /// time buckets (every node's, summed; each node sums its own).
    fn heatmap_network(&self, q: &heatmap::NetworkQuery) -> Vec<u64> {
        q.slots_of(&self.timeseries(q.step(), q.from_s, q.to_s))
    }
    /// REQ: OBS-029 (ADR-129) — a device's or a name's hours from the hourly top lists (every
    /// node's, summed); `privacy_level` when the privacy level hides them.
    fn heatmap_key(&self, q: &heatmap::KeyQuery) -> Result<heatmap::KeyPart, Problem> {
        let _ = q;
        Err(Problem::unavailable(
            "heatmaps aren't available on this node",
        ))
    }
    fn slo_settings(&self) -> slo::Settings {
        slo::Settings::default()
    }
    /// REQ: OBS-015 (ADR-104) — healthy, degraded, or severe, with the reasons (every node, in
    /// a cluster).
    fn health(&self) -> model::Health {
        model::Health {
            level: "healthy".into(),
            reasons: Vec::new(),
            checked_at: String::new(),
            missing_nodes: Vec::new(),
            maintenance: Vec::new(),
        }
    }
    /// REQ: OBS-040, OBS-045 (ADR-225) — the Service health overview over `range` (every node,
    /// in a cluster: one cluster read, each node sending what it has already summed). Called on a
    /// blocking thread.
    fn health_overview(
        &self,
        range: health_overview::Range,
        detail: health_overview::Detail,
    ) -> Result<health_overview::HealthOverview, Problem> {
        let _ = (range, detail);
        Err(Problem::unavailable(
            "the Service health overview isn't available on this node",
        ))
    }
    /// REQ: OBS-040, CLU-002 (ADR-225) — this node's own part of the overview: what it has already
    /// summed into the overview's buckets (never its time buckets). Called on a blocking thread,
    /// also for a peer's cluster read.
    fn health_overview_part(
        &self,
        q: &health_overview::parts::PartQuery,
    ) -> Result<health_overview::parts::OverviewPart, Problem> {
        let _ = q;
        Err(Problem::unavailable(
            "the Service health overview isn't available on this node",
        ))
    }
    /// REQ: OBS-041 (ADR-225, ADR-227) — this node's distinct-clients counts (and, when
    /// `q.series_sets` is true and `q.step` is not `Step::Hour`, keyed sketches) for `[q.from_s,
    /// q.to_s)`, plus the newest closed 5-minute slot. `None` at live privacy level 2 and above,
    /// or when this backend does not record them. Never federates.
    fn client_sets(
        &self,
        q: &health_overview::parts::ClientSetsQuery,
    ) -> Option<health_overview::parts::PartClients> {
        let _ = q;
        None
    }
    /// REQ: OBS-045 (ADR-225) — the nodes this backend's reads cover, as a key: two scopes that
    /// name the same nodes in other words have the same key (empty: this node's own data).
    fn scope_key(&self) -> String {
        String::new()
    }
    /// REQ: API-010 (T8.2, T8.3) — devices named by the routers' DHCP and by mDNS.
    fn dhcp_leases(&self) -> Vec<DhcpLease> {
        Vec::new()
    }
    /// REQ: T8.2 (issue 150) — replaces the leases a source pushed (a DHCP server on another host).
    fn dhcp_leases_push(
        &self,
        push: crate::model::DhcpLeasePush,
    ) -> Result<crate::model::DhcpLeasePushed, Problem> {
        let _ = push;
        Err(Problem::unavailable("pushing leases isn't available here"))
    }
    /// REQ: AGT-012 — runs a parsed `vqlog` query over `[from_us, to_us)` (or only
    /// estimates its cost).
    fn vqlog(
        &self,
        q: &vqlog::Query,
        from_us: u64,
        to_us: u64,
        dry_run: bool,
    ) -> Result<VqlogResult, Problem> {
        let _ = (q, from_us, to_us, dry_run);
        Err(Problem::unavailable("vqlog isn't available on this node"))
    }
    /// REQ: OBS-009 — domains devices contacted for the first time since `since_s`, newest
    /// first, optionally for one device, at most `limit`.
    fn new_domains(&self, since_s: u64, client: Option<&str>, limit: usize) -> Vec<NewDomain> {
        let _ = (since_s, client, limit);
        Vec::new()
    }
    /// Names Wayline answers itself (files and API), by name.
    fn local_names(&self) -> Vec<LocalName> {
        Vec::new()
    }
    /// REQ: DNS-018 — the authoritative zones (`[[zone]]`), by name.
    fn zones(&self) -> Vec<ZoneInfo> {
        Vec::new()
    }
    /// Domains sent to other servers (files and API).
    fn forwards(&self) -> Vec<ForwardInfo> {
        Vec::new()
    }
    /// Quick rules (files and API), by ID (T6.12).
    fn rules(&self) -> Vec<crate::model::RuleInfo> {
        Vec::new()
    }
    /// Cache counters, one row per node (T6.13).
    fn cache_stats(&self) -> Vec<crate::model::CacheNodeStats> {
        Vec::new()
    }
    /// REQ: DNS-006, OBS-003 (T6.15) — each node's `limit` top entries by `sort` (`hits`,
    /// `bytes`, `expiring`) and what its cache holds by kind; `node` limits it to one node.
    fn cache_entries(
        &self,
        sort: &str,
        limit: usize,
        node: Option<&str>,
    ) -> Result<Vec<crate::model::CacheNodeEntries>, Problem> {
        let _ = (sort, limit, node);
        Ok(Vec::new())
    }
    /// REQ: API-002 (T7.5, ADR-069) — upstreams, upstream groups, lists, and groups: each
    /// definition in effect and its source (`kind` limits it to one kind).
    fn config_entries(&self, kind: Option<&str>) -> Vec<crate::model::ConfigEntry> {
        let _ = kind;
        Vec::new()
    }
    /// REQ: FLT-009 (T7.1) — each node's active pauses.
    fn blocking_state(&self) -> Vec<crate::model::BlockingNode> {
        Vec::new()
    }
    /// Pauses blocking for `minutes` (everyone, or `group`), on every node or `node`.
    fn blocking_pause(
        &self,
        group: Option<&str>,
        minutes: u32,
        node: Option<&str>,
    ) -> Result<Vec<crate::model::BlockingNode>, Problem> {
        let _ = (group, minutes, node);
        Err(Problem::unavailable("pausing isn't available here"))
    }
    /// Ends `group`'s pause, or every pause, on every node or `node`.
    fn blocking_resume(
        &self,
        group: Option<&str>,
        node: Option<&str>,
    ) -> Result<Vec<crate::model::BlockingNode>, Problem> {
        let _ = (group, node);
        Err(Problem::unavailable("pausing isn't available here"))
    }
    /// What the cache holds for `name`, on every node (T6.13).
    fn cache_lookup(&self, name: &str) -> Result<Vec<crate::model::CacheEntry>, Problem> {
        let _ = name;
        Ok(Vec::new())
    }
    /// Flushes `name` (with `subtree`, everything under it; `None`: everything) on every
    /// node, or on `node` only (T6.13).
    fn cache_flush(
        &self,
        name: Option<&str>,
        subtree: bool,
        node: Option<&str>,
    ) -> Result<Vec<crate::model::CacheFlushNode>, Problem> {
        let _ = (name, subtree, node);
        Ok(Vec::new())
    }
    /// Sets (`body` set) or removes (`body` None) a local name or a forwarded domain made
    /// through the API (ADR-042). Validates the resulting configuration and, unless `dry_run`,
    /// stores and applies it.
    fn write_managed(&self, w: ManagedWrite) -> BoxFuture<Result<ConfigChange, Problem>> {
        let _ = w;
        Box::pin(async {
            Err(Problem::unavailable(
                "configuration changes aren't available on this node",
            ))
        })
    }
    fn config_version(&self) -> u64 {
        0
    }
    /// REQ: OBS-025 (T13.3) — what each device seen lately looks like.
    fn identities(&self) -> Vec<model::DeviceIdentity> {
        Vec::new()
    }
    /// REQ: FLT-017 — the Kubernetes workload `client` names (its text form
    /// `media/deploy/jellyfin` or its analytics key `100::…`): (text form, analytics key).
    fn workload(&self, client: &str) -> Option<(String, String)> {
        let _ = client;
        None
    }
    /// REQ: API-010, OBS-001 (ADR-218) — the device recognized by client ID that `client` names
    /// (its configured name, in any case): (its analytics key, as an address; its configured
    /// name). `None` for anything else. Never matches an ID: `client_ids::analytics` refuses an
    /// `id:` value before it asks.
    fn client_id_device(&self, client: &str) -> Option<(IpAddr, String)> {
        let _ = client;
        None
    }
    /// REQ: FLT-017 — the Kubernetes workloads, from the table this node holds (every node
    /// gets the watcher's), with this node's counts (a cluster sums every node's).
    fn kubernetes_workloads(&self) -> Result<Vec<model::WorkloadInfo>, Problem> {
        Err(kubernetes_api::disabled())
    }
    /// REQ: FLT-017 — this node's per-workload counts over the last day, by analytics key.
    fn workload_counts(&self) -> Vec<model::WorkloadCount> {
        Vec::new()
    }
    /// REQ: FLT-017 — the watcher's (or the peer side's) status.
    fn kubernetes_status(&self) -> model::KubernetesStatus {
        model::KubernetesStatus::default()
    }
    /// REQ: OBS-034 (T14.8) — days the query log keeps (`[telemetry.qlog] retention_days`; 0:
    /// unknown).
    fn qlog_retention_days(&self) -> u32 {
        0
    }
    /// REQ: OBS-031 (T14.5) — one device's rhythm per tracked domain (by address, or a named
    /// device's name), unfinished: `rhythm_api::finish` adds the dominant bin and the words.
    fn client_rhythm(&self, client: &str) -> Result<rhythm_api::ClientRhythm, Problem> {
        Ok(rhythm_api::ClientRhythm {
            client: client.to_owned(),
            reason: Some("disabled".into()),
            ..rhythm_api::ClientRhythm::default()
        })
    }
    /// REQ: OBS-025 — one device's identity (by address, or a named device's name), with the
    /// evidence.
    fn identity(&self, client: &str) -> Result<model::DeviceIdentity, Problem> {
        let _ = client;
        Err(Problem::unavailable(
            "device identification isn't available on this node",
        ))
    }
    /// REQ: FLT-006, CLU-002 (ADR-183) — this node's identity of a device as it answers another
    /// node's read: [`Backend::identity`] without `recognition`, which only the entry node's own
    /// view uses (it is not computed for a peer, nor are this node's MACs sent to it). A backend
    /// that answers peers overrides it (the local one answers for itself, the federating one asks
    /// its local backend and never every node); the default answers nothing, so a backend that
    /// forgets cannot start a fan-out on a peer's behalf.
    fn identity_for_peer(&self, client: &str) -> Result<model::DeviceIdentity, Problem> {
        let _ = client;
        Err(Problem::unavailable(
            "device identification isn't available on this node",
        ))
    }
    /// REQ: OBS-024 (T13.1) — what the shared configuration `config` (JSON) would have done to
    /// the logged queries over `opts`' window, compared with the configuration in effect
    /// (`POST /api/v1/simulate`).
    /// REQ: OBS-024 (ADR-180) — `by_admin`: the caller is an administrator; anyone else's
    /// candidate names no local file, program or socket the configuration in effect doesn't.
    fn simulate(
        &self,
        config: serde_json::Value,
        opts: SimulateOpts,
        by_admin: bool,
    ) -> BoxFuture<Result<model::Simulation, Problem>> {
        let _ = (config, opts, by_admin);
        Box::pin(async {
            Err(Problem::unavailable(
                "simulation isn't available on this node",
            ))
        })
    }
    /// REQ: FLT-012 (T7.9) — the blockable services catalog.
    fn services(&self) -> Vec<crate::model::ServiceInfo> {
        Vec::new()
    }
    /// REQ: OPS-004 (ADR-046) — checks the signed release index now instead of waiting for the
    /// daily check, and returns the new status. At most one check a minute: sooner, the
    /// current status comes back without a fetch.
    fn check_updates(&self) -> BoxFuture<Result<crate::model::UpdateStatus, Problem>> {
        Box::pin(async {
            Err(Problem::unavailable(
                "update checks aren't available on this node",
            ))
        })
    }
    /// Creates, renames, changes (`input` set), or deletes (`input` None) a device made
    /// through the API (API-010). Validates the resulting configuration and, unless
    /// `dry_run`, stores and applies it.
    fn write_client(&self, w: ClientWrite) -> BoxFuture<Result<ClientChange, Problem>> {
        let _ = w;
        Box::pin(async {
            Err(Problem::unavailable(
                "configuration changes aren't available on this node",
            ))
        })
    }
    /// REQ: OPS-010 (ADR-118) — starts or ends maintenance on `node` (`local`, or a cluster
    /// node's ID, site, or pod name). It's the node's own state, so a cluster sends it to that
    /// node, not to the primary; an unreachable node is `node_unreachable`.
    fn maintenance(
        &self,
        node: &str,
        w: MaintenanceWrite,
    ) -> BoxFuture<Result<model::MaintenanceResult, Problem>> {
        let _ = (node, w);
        Box::pin(async {
            Err(Problem::unavailable(
                "maintenance isn't available on this node",
            ))
        })
    }
    /// REQ: OPS-014 (ADR-182) — asks `node` (`local`, or a cluster node's ID, site, or pod name)
    /// to install a version, or reads its update state. A native node hands the request to its
    /// root update service; it's the node's own business, so a cluster sends it to that node.
    fn node_update(
        &self,
        node: &str,
        call: NodeUpdateCall,
    ) -> BoxFuture<Result<model::NodeUpdate, Problem>> {
        let _ = (node, call);
        Box::pin(async {
            Err(Problem::unavailable(
                "updates from the cluster aren't available on this node",
            ))
        })
    }
    /// REQ: CLU-014 (ADR-151) — starts (or dry-runs) or ends a failover drill on `node`
    /// (`local`, or a cluster node's ID, site, or pod name), sent to that node like maintenance.
    fn drill(&self, node: &str, w: DrillWrite) -> BoxFuture<Result<model::DrillStart, Problem>> {
        let _ = (node, w);
        Box::pin(async { Err(drill_api::no_drills()) })
    }
    /// REQ: CLU-014 — the drill running on `node`, if any.
    fn drill_active(&self, node: &str) -> BoxFuture<Result<Option<model::ActiveDrill>, Problem>> {
        let _ = node;
        Box::pin(async { Err(drill_api::no_drills()) })
    }
    /// REQ: CLU-014 — drill reports, newest first, from every node (federated).
    fn drills(&self, limit: usize, offset: usize) -> BoxFuture<Result<model::DrillPage, Problem>> {
        let _ = (limit, offset);
        Box::pin(async { Err(drill_api::no_drills()) })
    }
    /// REQ: CLU-014 — one drill's full report (from the node that ran it).
    fn drill_report(&self, id: &str) -> BoxFuture<Result<model::DrillReport, Problem>> {
        let _ = id;
        Box::pin(async { Err(drill_api::no_drills()) })
    }
    /// REQ: CLU-014 — how each device's queries spread over the nodes (federated over the seen
    /// tables).
    fn affinity(&self, days: u32) -> BoxFuture<Result<model::AffinityPage, Problem>> {
        let _ = days;
        Box::pin(async { Err(drill_api::no_drills()) })
    }
    /// REQ: CLU-013 (T13.2) — the staged rollout in progress, the guard, and the pin (from the
    /// primary).
    fn rollout_status(&self) -> BoxFuture<Result<model::RolloutStatus, Problem>> {
        Box::pin(async { Err(rollout_api::no_cluster()) })
    }
    /// REQ: CLU-013 — the versions the primary keeps for pinning back to, newest first.
    fn cluster_versions(&self) -> BoxFuture<Result<model::ClusterVersions, Problem>> {
        Box::pin(async { Err(rollout_api::no_cluster()) })
    }
    /// REQ: CLU-013 — promote, abort, pin, or unpin, on the primary's publisher.
    fn rollout_command(&self, w: RolloutWrite) -> BoxFuture<Result<model::RolloutAction, Problem>> {
        let _ = w;
        Box::pin(async { Err(rollout_api::no_cluster()) })
    }
    /// REQ: CLU-001 (ADR-155, GitHub issue #5) — removes a node from the cluster, on the primary
    /// (a replica sends the request there).
    fn remove_node(&self, w: NodeRemoveWrite) -> BoxFuture<Result<model::NodeRemoval, Problem>> {
        let _ = w;
        Box::pin(async { Err(cluster_nodes_api::no_cluster()) })
    }
}

/// REQ: FLT-004, API-002 (ADR-206) — Check now or Refresh now of one configured list, as the API
/// took it (and as it crosses the cluster channel to the primary).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ListNowWrite {
    /// The list's name.
    pub name: String,
    /// Refresh now; `false`: Check now.
    pub refresh: bool,
    /// Who: the actor's name.
    pub by: String,
    /// REQ: FLT-004 (ADR-180) — the caller is an administrator, who alone is told what went wrong
    /// reading a list's local file and sees its lines.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_admin: bool,
}

/// REQ: CLU-001 (ADR-155) — a request to remove a node, as the API checked it (and as it crosses
/// the cluster channel to the primary).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeRemoveWrite {
    /// The node's ID, as the Cluster page lists it.
    pub node: String,
    /// Remove it although it is up (its connection is closed and it is refused afterwards).
    pub force: bool,
    /// Only check, and say what would happen.
    pub dry_run: bool,
    /// Who: the actor's name.
    pub by: String,
}

/// REQ: CLU-013 — a rollout or pin command, as the API checked it (and as it crosses the
/// cluster channel to the primary).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RolloutWrite {
    Promote {
        by: String,
    },
    Abort {
        by: String,
    },
    Pin {
        epoch: u64,
        seq: u64,
        reason: String,
        dry_run: bool,
        /// `If-Match`: the configuration version the request was made against.
        expect: Option<u64>,
        by: String,
    },
    Unpin {
        dry_run: bool,
        expect: Option<u64>,
        by: String,
    },
}

impl RolloutWrite {
    /// Whether it only checks.
    pub fn dry_run(&self) -> bool {
        matches!(
            self,
            Self::Pin { dry_run: true, .. } | Self::Unpin { dry_run: true, .. }
        )
    }

    /// The same, made by `who`.
    #[must_use]
    pub fn with_by(mut self, who: String) -> Self {
        match &mut self {
            Self::Promote { by }
            | Self::Abort { by }
            | Self::Pin { by, .. }
            | Self::Unpin { by, .. } => {
                *by = who;
            }
        }
        self
    }
}

/// REQ: OPS-010 — a maintenance start or end, as the API checked it (and as it crosses the
/// cluster channel to the node it's for).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MaintenanceWrite {
    Start {
        /// Seconds; `None` takes the node's default.
        for_secs: Option<u32>,
        /// The longest allowed for whoever asked (a day; two hours for agents).
        max_secs: u32,
        reason: String,
        handover: bool,
        /// Who: the actor's name.
        by: String,
    },
    End {
        by: String,
    },
}

/// REQ: OPS-014 — an update request or a read of a node's update state, as the API checked it
/// (and as it crosses the cluster channel to the node it's for).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum NodeUpdateCall {
    Request {
        /// The version, checked to be a release or edge build version.
        to: String,
        /// Who: the actor's name.
        by: String,
    },
    Status,
    /// REQ: OPS-014, AGT-002 (ADR-182) — every check a request gets, and what it would do, with
    /// nothing written. Its own variant, so a node that doesn't know it refuses it rather than
    /// taking it for a request.
    DryRun {
        /// The version, as for a request.
        to: String,
    },
}

/// REQ: CLU-014 — a drill start or end, as the API checked it (and as it crosses the cluster
/// channel to the node it's for).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DrillWrite {
    Start {
        /// Seconds, checked (15 to 300).
        for_secs: u32,
        targets: model::DrillTargets,
        reason: String,
        handover: bool,
        /// Who: the actor's name.
        by: String,
        /// Only check the preconditions and resolve the targets.
        dry_run: bool,
        /// REFUSED instead of no answer (absent from older nodes: drop).
        #[serde(default)]
        mode: model::DrillMode,
    },
    End {
        by: String,
    },
}

pub type Shared = Arc<dyn Backend>;

/// REQ: OPS-011 — a support package made by the backend.
#[derive(Debug)]
pub struct SupportPackageOutput {
    /// `wayline-support-<node>-<time>.tar.gz`: letters, digits, `-`, and `.`.
    pub file_name: String,
    /// Set when the pseudonym map is being held (`keepMap`): the ID that fetches it.
    pub id: Option<String>,
    /// `MANIFEST.json`'s content.
    pub manifest: serde_json::Value,
    /// The archive (empty for a dry run).
    pub archive: Vec<u8>,
}

/// A boxed future returned by backend writes.
pub type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'static>>;

/// What kind of entry a [`ManagedWrite`] changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedKind {
    /// A local name and its records (`/records/{name}`).
    Record,
    /// A domain sent to other servers (`/forwards/{domain}`).
    Forward,
    /// A quick rule (`/rules/{id}`, T6.12).
    Rule,
    /// REQ: API-002 (T7.5, ADR-069) — an upstream (`/upstreams/{name}`): may override or hide
    /// the files' entry of the same name.
    Upstream,
    /// An upstream group (`/upstream-groups/{name}`).
    UpstreamGroup,
    /// A filter list (`/lists/{name}`).
    List,
    /// A client group (`/groups/{name}`).
    Group,
    /// REQ: OBS-010 (T9.6) — an alert destination (`/alerts/destinations/{name}`).
    AlertDestination,
    /// An alert rule (`/alerts/rules/{name}`).
    AlertRule,
    /// REQ: FLT-010 (T9.7) — a schedule (`/schedules/{name}`).
    Schedule,
    /// REQ: OBS-038 (ADR-161) — an anomaly mute (`/anomaly-mutes/{name}`): kinds of finding that
    /// stop counting for some devices or groups.
    AnomalyMute,
    /// REQ: DNS-014 (review 01 q1) — the per-client rate limit, `[ratelimit]` (`/ratelimit/default`):
    /// one entry, named `default`, that replaces the files' section until it's reverted.
    RateLimit,
    /// REQ: OBS-022 (T12.1) — `[exclusions]` (`/exclusions/default`): names and devices kept
    /// out of the query log and analytics; one entry, like the rate limit.
    Exclusions,
    /// REQ: OBS-024 (T13.1) — `[simulate]` (`/simulate-settings/default`): change simulation's
    /// switches and bounds; one entry, like the rate limit.
    Simulate,
    /// REQ: CLU-013 (T13.2) — `[cluster.rollout]` (`/cluster/rollout-settings/default`): staged
    /// rollouts' canaries, bake, and guard; one entry, like the rate limit. Admins only.
    Rollout,
    /// REQ: FLT-017 (T15.1) — a `[[kubernetes.map]]` rule (`/kubernetes/map/{namespace}/{kind}/{name}`,
    /// `*` for any): the group of the workloads it matches. API rules come before the files'.
    KubernetesMap,
    /// REQ: T8.2, API-002 — a router integration (`/routers/{name}`): a UniFi console, an
    /// OPNsense box, a MikroTik router, or a FRITZ!Box that signs in (ADR-208), whose clients name
    /// devices. Its key, secret, or password may come in the body; they're written to files in the
    /// data directory, never stored or returned (ADR-181).
    Router,
    /// REQ: DNS-001 (ADR-236) — node-local DNS listening interfaces (`/listen-interfaces/default`):
    /// restricts this node's wildcard DNS listeners (`0.0.0.0` / `[::]`) to the named network
    /// interfaces (empty = all interfaces). Admins only; never replicated across a cluster.
    ListenInterfaces,
    /// REQ: OPS-004, FLT-004 (ADR-240) — `[outbound]` (`/outbound-proxy/default`): carries update
    /// checks and URL blocklist downloads through an HTTP CONNECT or SOCKS5 proxy. Credentials are
    /// never shown back through the API or UI. Admins only.
    OutboundProxy,
}

impl ManagedKind {
    /// REQ: API-002, FLT-004 (ADR-261) — the name [`secret_fields`] knows this kind of entry by, if
    /// its definition can hold a credential that is not shown back: an upstream, a list, a forward,
    /// an alert destination.
    #[must_use]
    pub fn credential_kind(self) -> Option<&'static str> {
        match self {
            Self::Upstream => Some("upstream"),
            Self::List => Some("list"),
            Self::Forward => Some("forward"),
            Self::AlertDestination => Some("alert_destination"),
            _ => None,
        }
    }
}

/// REQ: T8.2, API-002 (ADR-181) — the credentials of a router, as a body pastes them, and the
/// `[[router]]` field naming the file each is saved to: the one list the API layer (hashing a
/// pasted value for the idempotency record, what a caller below admin is shown) and the backend
/// (saving, using and removing the files) both use.
pub const ROUTER_CREDENTIALS: [(&str, &str); 3] = [
    ("api_key", "api_key_file"),
    ("api_secret", "api_secret_file"),
    ("password", "password_file"),
];

/// A write to a local name or a forwarded domain.
#[derive(Debug, Clone)]
pub struct ManagedWrite {
    pub kind: ManagedKind,
    /// The name or domain in the path.
    pub name: String,
    /// The new definition ([`model::RecordsInput`] or [`model::ForwardInput`] as JSON); `None`
    /// deletes.
    pub body: Option<serde_json::Value>,
    pub dry_run: bool,
    pub expect: Option<u64>,
    pub by: String,
    /// REQ: OBS-024 — with `dry_run`: also replay the query log (`simulation`).
    pub simulate: Option<SimulateOpts>,
    /// REQ: OBS-010, API-002 (ADR-179) — the caller is an administrator: an admin's own sign-in,
    /// HTTP Basic, or API token, not an agent token. Only an administrator adds or changes an
    /// alert destination that names a credential file, or writes a router (ADR-181). Writes the
    /// server makes itself, and a forwarded write that doesn't say (from an older node), are not
    /// an administrator's.
    pub by_admin: bool,
}

/// REQ: OBS-024 (T13.1) — a dry run's `simulate` and `simulateUntil` parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SimulateOpts {
    /// `24h`, `7d`, ...; `None`: `[simulate] default_window`.
    pub window: Option<String>,
    /// `simulate=auto`: only when `[simulate] plans_by_default` is on (what the MCP plan
    /// tools send by default); otherwise no `simulation`.
    pub auto: bool,
    /// The window ends here (Unix seconds); `None`: now.
    pub until_s: Option<u64>,
}

/// REQ: OBS-014 — an acknowledge (`ack`) or unacknowledge of findings by ID.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AnomalyAckWrite {
    /// Valid finding IDs ([`model::anomaly_id`]).
    pub ids: Vec<String>,
    pub note: Option<String>,
    pub ack: bool,
    /// Who (stored with each acknowledgement).
    pub by: String,
}

/// A device write (`PUT`/`DELETE /api/v1/clients/{name}`).
#[derive(Debug, Clone)]
pub struct ClientWrite {
    /// The name in the path: the device's current name, or the new device's name.
    pub name: String,
    /// The new definition; `None` deletes.
    pub input: Option<ClientInput>,
    pub dry_run: bool,
    /// `If-Match`: refuse unless the config version is still this.
    pub expect: Option<u64>,
    /// Who made the change (stored with the entry).
    pub by: String,
    /// REQ: OBS-024 — with `dry_run`: also replay the query log (`simulation`).
    pub simulate: Option<SimulateOpts>,
}

/// The `/api/v1` routes (REQ: API-001, API-003). Everything except sign-in, first-run setup,
/// and the OpenAPI document needs authentication; reads need `viewer`, user management
/// `admin`.
#[allow(clippy::needless_pass_by_value)] // shared by every route
pub fn router(backend: Shared, auth: Arc<auth::Auth>) -> Router {
    // REQ: AGT-006 (ADR-065) — MCP at /mcp, calling the REST routes with the caller's
    // credentials.
    let api = rest_router(Arc::clone(&backend), Arc::clone(&auth));
    let mcp = mcp::Mcp {
        api: api.clone(),
        sessions: Arc::new(mcp::Sessions::default()),
        auth: Arc::clone(&auth),
        on_behalf_of: None,
        forwarded_https: false,
    };
    // REQ: AGT-008 (T7.4) — RFC 9728 protected-resource metadata (public), for OAuth sign-in
    // from MCP clients.
    let well_known = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .with_state(Arc::clone(&auth));
    let mcp_routes = Router::new()
        .route("/mcp", axum::routing::post(mcp::post).get(mcp::get))
        .with_state(mcp)
        .layer(axum::middleware::from_fn_with_state(
            auth,
            auth::routes::authenticate,
        ));
    api.merge(mcp_routes).merge(well_known)
}

/// RFC 9728 metadata for `/mcp`: the resource, its authorization server (the configured OIDC
/// provider), and the scopes agents may ask for. 404 when OAuth for MCP isn't configured.
async fn resource_metadata(State(auth): State<Arc<auth::Auth>>) -> Response {
    match auth.oidc().and_then(|o| o.resource_metadata()) {
        Some(v) => Json(v).into_response(),
        None => Problem::not_found("OAuth sign-in for MCP isn't configured on this node")
            .hint("Use an agent token, or set [auth.oidc] mcp_provider.")
            .into_response(),
    }
}

/// The `/api/v1` routes without MCP.
#[allow(clippy::needless_pass_by_value, clippy::too_many_lines)] // the route table
fn rest_router(backend: Shared, auth: Arc<auth::Auth>) -> Router {
    use axum::middleware::{from_fn, from_fn_with_state};
    let data = Router::new()
        .route("/api/v1/system/info", get(system_info))
        .route("/api/v1/system/health", get(system_health))
        .route("/api/v1/system/probes", get(system_probes))
        .route("/api/v1/system/interfaces", get(system_interfaces))
        .route("/api/v1/cluster", get(cluster))
        .route("/api/v1/cluster/compare", get(compare::cluster_compare))
        .route("/api/v1/stats/summary", get(stats_summary))
        .route("/api/v1/stats/timeseries", get(stats_timeseries))
        .route("/api/v1/stats/top", get(stats_top))
        .route("/api/v1/stats/latency", get(stats_latency))
        .route("/api/v1/stats/slo", get(stats_slo))
        .route(
            "/api/v1/stats/slo/attribution",
            get(attribution::slo_attribution),
        )
        .route("/api/v1/stats/heatmap", get(heatmap::stats_heatmap))
        .route("/api/v1/stats/flow", get(flow::stats_flow))
        .route(
            "/api/v1/stats/latency/heatmap",
            get(latency_heatmap::latency_heatmap),
        )
        .route(
            "/api/v1/stats/latency/exemplars",
            get(latency_heatmap::latency_exemplars),
        )
        .route("/api/v1/queries", get(queries))
        .route("/api/v1/queries/stream", get(queries_stream))
        .route("/api/v1/explain", get(explain))
        .route("/api/v1/presets/lists", get(list_presets))
        .route("/api/v1/lists", get(lists))
        .route("/api/v1/groups", get(groups))
        .route("/api/v1/services", get(services))
        .route("/api/v1/clients", get(clients))
        .route("/api/v1/analytics/anomalies", get(anomalies))
        .route("/api/v1/analytics/new-domains", get(new_domains))
        .route("/api/v1/analytics/vqlog", get(vqlog_query))
        .route("/api/v1/analytics/upstream-checks", get(upstream_checks))
        .route("/api/v1/analytics/shadow-lists", get(shadow_lists))
        .route("/api/v1/analytics/overblocking", get(overblocking))
        .route("/api/v1/dhcp/leases", get(dhcp_leases))
        .route("/api/v1/records", get(local_names))
        .route("/api/v1/zones", get(zones))
        .route("/api/v1/alerts", get(alerts_status))
        .route("/api/v1/forwards", get(forwards))
        .route("/api/v1/rules", get(rules))
        .route("/api/v1/config/entries", get(config_entries))
        .route("/api/v1/upstreams", get(upstreams))
        .with_state(Arc::clone(&backend))
        // REQ: OBS-040, OBS-045 (ADR-225) — the Service health overview, with its 10 s memo.
        .merge(health_overview::routes(Arc::clone(&backend)))
        .merge(cache_api::read_routes(Arc::clone(&backend)))
        .merge(blocking_api::read_routes(Arc::clone(&backend)))
        .merge(plans::read_routes(Arc::clone(&auth)))
        // REQ: OBS-024 — a simulation changes nothing: viewers may run one.
        .merge(simulate_api::routes(Arc::clone(&backend)))
        // REQ: OBS-025 — what kind of device each address is.
        .merge(identify_api::routes(Arc::clone(&backend)))
        // REQ: FLT-017 — Kubernetes workloads and the watcher's status.
        .merge(kubernetes_api::routes(Arc::clone(&backend)))
        // REQ: CLU-014 — the running drill, reports, and the affinity view.
        .merge(drill_api::read_routes(Arc::clone(&backend)))
        // REQ: OPS-014 — a node's version, update service, and latest update.
        .merge(update_api::read_routes(Arc::clone(&backend)))
        .merge(rhythm_api::routes(Arc::clone(&backend)))
        .merge(timeline::routes(Arc::clone(&backend)))
        // REQ: NDI-005..NDI-009 (ADR-270) — the evidence-first investigation report.
        .merge(investigation_api::routes(Arc::clone(&backend)))
        // REQ: NDI-001..NDI-004 (ADR-270) — the bounded graph around one subject.
        .merge(graph_api::routes(Arc::clone(&backend)))
        // REQ: CLU-013 — the rollout in progress and the kept versions.
        .merge(rollout_api::read_routes(Arc::clone(&backend)))
        .route_layer(from_fn(auth::routes::require_viewer));
    let protected = data
        .merge(auth::routes::self_service(Arc::clone(&auth)))
        // REQ: API-002, API-010 — configuration changes need operator (or a `write` token).
        .merge(
            config_api::routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: DNS-006 (T6.13) — flushing the cache needs operator (agents: ops:cache).
        .merge(
            cache_api::flush_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: FLT-004, API-002 (ADR-206) — Check now and Refresh now of one list need operator
        // (agents: Check now with config:write:lists; Refresh now is refused).
        .merge(
            lists_api::routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: API-014, AGT-004 (ADR-268; GitHub issue #196) — the settings export names every device
        // and local name: operator (agents: `config:read` and an operator-level role, and never a
        // token restricted to a group).
        .merge(
            settings_api::routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: AGT-007 (T7.1) — operators approve or reject agents' plans.
        .merge(
            plans::decide_routes(Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: OBS-014 — acknowledging anomalies needs operator (agents: ops:anomalies).
        .merge(
            anomaly_api::routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: OBS-033 — change markers: viewers read, operators add notes (agents:
        // ops:annotate).
        .merge(annotations_api::routes(
            Arc::clone(&backend),
            Arc::clone(&auth),
        ))
        // REQ: NDI-005 (ADR-270) — external changes become change markers.
        .merge(
            change_events_api::routes(Arc::clone(&backend))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: FLT-009 (T7.1) — pausing blocking needs operator (agents: ops:pause).
        .merge(
            blocking_api::write_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: T8.2 (ADR-248) — a DHCP server on another host pushes its leases: operator, or an
        // agent-kind token with the `dhcp:push` scope (which allows nothing else).
        .merge(
            dhcp_api::write_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: T8.2 (ADR-181) — routers hold credentials and say where they're sent: admin.
        .merge(
            config_api::router_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: DNS-001 (ADR-236) — binding DNS listeners to specific interfaces is node-local and
        // admin-only (never for agents).
        .merge(
            config_api::listen_interfaces_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: OPS-004, FLT-004 (ADR-240) — `[outbound] proxy` carries update checks and URL
        // blocklist downloads (and may hold proxy credentials): admin-only, never for agents.
        .merge(
            config_api::outbound_proxy_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: CLU-013 — the rollout settings decide what every node serves: admin (agents:
        // cluster:admin).
        .merge(
            config_api::rollout_settings_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: CLU-013 — promoting, aborting, pinning, and unpinning change what every node
        // serves: admin (agents: cluster:admin).
        .merge(
            rollout_api::admin_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: CLU-001 (ADR-155) — removing a node changes who is in the cluster: admin (agents:
        // cluster:admin).
        .merge(
            cluster_nodes_api::admin_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: OPS-010 — maintenance needs operator (agents: ops:maintenance).
        .merge(
            maintenance_api::routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        // REQ: OPS-014 — installing a version replaces a node's binary: admin (agents:
        // cluster:upgrade).
        .merge(
            update_api::admin_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: CLU-014 — drills need operator (agents: ops:drill).
        .merge(
            drill_api::write_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_operator)),
        )
        .merge(
            auth::routes::admin(Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: OPS-004 — "Check now" for updates is an admin action.
        .merge(
            Router::new()
                .route(
                    "/api/v1/system/update-check",
                    axum::routing::post(update_check),
                )
                .with_state(Arc::clone(&backend))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: CLU-005 — promotion is an admin action (ADR-051).
        .merge(
            config_api::admin_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        // REQ: OPS-011 (ADR-156) — a support package reads logs and state: admin, no agent scope.
        .merge(
            support_api::admin_routes(Arc::clone(&backend), Arc::clone(&auth))
                .route_layer(from_fn(auth::routes::require_admin)),
        )
        .layer(from_fn_with_state(
            Arc::clone(&auth),
            auth::routes::authenticate,
        ));
    Router::new()
        .route("/api/v1/openapi.json", get(openapi_json))
        // REQ: CLU-003 (ADR-049) — authenticated by its HMAC signature, not a session.
        .route(
            "/api/v1/hooks/git",
            axum::routing::post(git_hook).with_state(Arc::clone(&backend)),
        )
        .merge(auth::routes::public(auth))
        .merge(protected)
        .fallback(fallback)
}

/// `/api/*` misses are problem+json; everything else is the web UI (REQ: API-005).
async fn fallback(
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> Response {
    if uri.path() == "/api" || uri.path().starts_with("/api/") {
        not_found(&uri).into_response()
    } else {
        ui::serve(&method, &uri, &headers)
    }
}
/// The OpenAPI 3.1 document for every route above.
#[derive(Debug, OpenApi)]
#[openapi(
    info(
        title = "Wayline API",
        description = "Read and control a Wayline resolver. JSON is camelCase; field names \
            carry units (`totalMs`, `ttlSeconds`). Errors are RFC 9457 problem+json with a stable \
            `code` and a `hint`. Time parameters take RFC 3339 or a relative offset (`-24h`). \
            Collections page with `cursor`/`limit`. Analytics calls take `scope` (`cluster` or \
            `node:local`; both mean this node until clustering is available).",
        license(name = "Apache-2.0 OR MIT")
    ),
    paths(
        system_info, system_health, health_overview::health_overview, system_probes, system_interfaces, maintenance_api::start, maintenance_api::end, update_api::node_update_status, update_api::node_update_request, drill_api::start, drill_api::end, drill_api::active, drill_api::list, drill_api::report, drill_api::affinity, upstream_checks, shadow_lists, overblocking, update_check, plans::list, plans::approve, plans::reject, cluster, compare::cluster_compare, rhythm_api::client_rhythm, timeline::client_timeline, investigation_api::investigate_incident, graph_api::graph_view, config_api::cluster_promote, config_api::backup_download, support_api::make, support_api::map, git_hook, stats_summary, stats_timeseries, stats_top, stats_latency, stats_slo, attribution::slo_attribution, heatmap::stats_heatmap, flow::stats_flow, latency_heatmap::latency_heatmap, latency_heatmap::latency_exemplars, queries,
        queries_stream,
        explain, lists, list_presets, groups, services, clients, upstreams,
        auth::routes::status, auth::routes::setup, auth::routes::login, auth::routes::logout,
        auth::routes::get_me, auth::routes::change_password, auth::routes::totp_setup,
        auth::routes::totp_enable, auth::routes::totp_disable, auth::routes::list_tokens,
        auth::routes::create_token, auth::routes::delete_token, auth::routes::open_display, auth::routes::list_displays, auth::routes::create_display, auth::routes::revoke_display, auth::routes::list_users,
        auth::routes::create_user, auth::routes::update_user, auth::routes::delete_user,
        auth::routes::user_tokens, auth::routes::revoke_user_token,
        auth::routes::audit_log, auth::routes::audit_verify, auth::routes::oidc_start,
        auth::routes::oidc_callback, config_api::put_client, config_api::delete_client,
        local_names, zones, alerts_status, config_api::put_alert_destination, config_api::delete_alert_destination, config_api::put_alert_rule, config_api::delete_alert_rule, config_api::test_alert_destination, config_api::check_upstream, config_api::check_list, lists_api::check_now, lists_api::refresh_now, settings_api::settings_export, settings_api::settings_import, config_api::put_schedule, config_api::delete_schedule, config_api::put_router, config_api::delete_router, config_api::put_anomaly_mute, config_api::delete_anomaly_mute, config_api::put_ratelimit, config_api::delete_ratelimit, config_api::put_exclusions, config_api::delete_exclusions, config_api::put_simulate_settings, config_api::delete_simulate_settings, config_api::put_rollout_settings, config_api::delete_rollout_settings, config_api::put_listen_interfaces, config_api::delete_listen_interfaces, config_api::put_outbound_proxy, config_api::delete_outbound_proxy, rollout_api::rollout_status, rollout_api::cluster_versions, rollout_api::rollout_promote, rollout_api::rollout_abort, rollout_api::pin_version, rollout_api::unpin_cluster, cluster_nodes_api::remove_node, simulate_api::simulate, identify_api::identities, identify_api::identity, kubernetes_api::workloads, kubernetes_api::status, config_api::put_kubernetes_map, config_api::delete_kubernetes_map, forwards, rules, anomalies, annotations_api::list_annotations, annotations_api::add_note, change_events_api::add_change_event, anomaly_api::acknowledge, anomaly_api::unacknowledge, new_domains, vqlog_query, dhcp_leases, dhcp_api::push, cache_api::stats, cache_api::lookup, cache_api::entries, cache_api::flush, blocking_api::state, blocking_api::pause, blocking_api::resume, config_entries, config_api::put_upstream, config_api::delete_upstream, config_api::put_upstream_group, config_api::delete_upstream_group, config_api::put_list, config_api::delete_list, config_api::put_group, config_api::delete_group, config_api::put_records, config_api::delete_records, config_api::put_rule, config_api::delete_rule,
        config_api::put_forward, config_api::delete_forward
    ),
    components(schemas(
        Problem, problem::Code, model::NodeUpdate, model::NodeUpdateRequest, model::NodeUpdatePending, model::NodeUpdateRun, model::NodeUpdateHeld, SystemInfo, MaskedClients, ClusterInfo, ClusterPeer, ClusterView, ClusterNode, ClusterEvent, ClusterCheck, ClusterConflict, ClusterFailover, ClusterSource, HostReport, HostInfo, HostPoint, model::RuleInput, model::RuleInfo, model::CacheNodeStats, model::AnswerRecord, model::CacheEntry, model::CacheLookup, model::CacheFlushRequest, model::CacheFlushNode, model::CacheFlushResult, model::CacheSettings, model::CacheWarmStart, model::CachePoint, model::CacheSizing, model::CacheSizingStep, model::CacheMakeup, model::CacheTopEntry, model::CacheNodeEntries, model::BlockingRequest, model::BlockingNode, model::PauseInfo, model::ConfigEntry, plans::Plan, model::ServiceInfo, PromoteRequest, model::PromotePlan, Summary, TimeBucket, TopItem, model::ClientStatusCounts, LatencyRow, QueryPage, QueryRow,
        TailDropped,
        ScanStats, Explanation, ExplainClient, ExplainBlock, ExplainFilter, ExplainRule,
        ExplainLine, ExplainRoute, ListPreset, ListInfo, GroupInfo, ClientInfo, ClientInput, ClientChange, LocalName, RecordInput, RecordsInput, ForwardInfo, ForwardInput, ConfigChange, model::SettingsImport, model::SettingsImportEntry, AnomalyFinding, model::AnomalyAckInfo, model::AnomalyAckRequest, model::AnomalyAckResult, model::Annotation, model::AnnotationPage, model::NoteRequest, model::Health, model::HealthReason, health_overview::OverviewAnswer, health_overview::HealthOverview, health_overview::HealthSummary, health_overview::SummaryEvent, health_overview::SummaryText, health_overview::Coded, health_overview::CodedParam, health_overview::OverviewStatus, health_overview::OverviewIncident, health_overview::OverviewSignals, health_overview::ResolutionSignal, health_overview::LatencySignal, health_overview::NodesSignal, health_overview::UpstreamsSignal, health_overview::ClientsSignal, health_overview::OverviewSeries, health_overview::CauseSeries, health_overview::NodeRow, health_overview::NodeRun, health_overview::UpstreamRow, health_overview::OverviewEvent, health_overview::OverviewCheck, health_overview::MissingNode, model::NodeMaintenance, model::MaintenanceRequest, model::MaintenanceResult, model::DrillAll, model::DrillTargets, model::DrillRequest, model::DrillMode, model::DrillCheck, model::DrillTargetDevice, model::DrillStart, model::ActiveDrill, model::DrillDevice, model::DrillNodeCount, model::DrillSummary, model::DrillReport, model::DrillPage, model::AffinityNode, model::AffinityRow, model::AffinityPage, model::GuardReadings, model::ClusterPin, model::ClusterRollout, model::RolloutFailure, model::RolloutNode, model::RolloutStatus, model::ClusterVersion, model::ClusterVersions, model::PinRequest, model::RolloutAction, model::NodeRemoval, model::SupportPackageRequest, model::DeviceIdentity, model::IdentityEvidence, model::WorkloadEvidence, model::ExplainWorkload, model::WorkloadInfo, model::WorkloadPod, model::WorkloadPage, model::KubernetesStatus, model::MatchedDomain, model::IdentityRunnerUp, model::Simulation, model::SimulatedClass, model::SimulatedName, model::SimulatedDevice, model::SimulatedGroup, model::SimulateRequest, model::SloStatus, attribution::SloAttribution, attribution::AttributionBudget, attribution::AttributionPoint, attribution::AttributionRow, attribution::AttributionCoverage, heatmap::Heatmap, flow::QueryFlow, flow::FlowNode, flow::FlowLink, compare::NodeCompare, compare::NodeNumbers, compare::NodeSeries, compare::NodeFinding, rhythm_api::ClientRhythm, rhythm_api::RhythmDomain, timeline::DeviceTimeline, timeline::TimelineLane, timeline::TimelineEvent, investigation_api::InvestigationView, investigation_api::HypothesisView, investigation_api::EvidenceView, investigation_api::ReportView, investigation_api::ChangeLineView, investigation_api::AffectedView, investigation_api::FailingView, graph_api::GraphView, graph_api::GraphNodeView, graph_api::GraphEdgeView, change_events_api::ChangeEventRequest, change_events_api::ChangeEventResponse, latency_heatmap::LatencyHeatmap, latency_heatmap::LatencyExemplar, latency_heatmap::LatencyExemplars, model::SloObjective, model::SloBurn, model::ProbeResult, model::NetworkInterface, model::UpstreamChecks, model::UpstreamQuality, model::EdeCount, model::UpstreamDisagreement, model::ShadowListStats, model::NameCount, model::OverblockSuspect, NewDomain, VqlogResult, VqlogCost, ZoneInfo, model::RewriteInfo, model::AlertsStatus, model::FiringAlert, model::AlertDelivery, model::AlertTest, model::CheckResult, model::ListNowResult, ListShare, DhcpLease, model::DhcpLeasePush, model::DhcpLeaseIn, model::DhcpLeasePushed, UpstreamInfo, Step, TopKind,
        Hour, model::TopHour, LatencyBy, NameMatch, auth::Role, auth::Scope, auth::routes::Me,
        auth::routes::AuthStatus, auth::routes::SetupRequest, auth::routes::LoginRequest,
        auth::routes::LoginResponse, auth::routes::PasswordChange, auth::routes::TotpSetup,
        auth::routes::TotpCode, auth::routes::PasswordConfirm, auth::routes::RecoveryCodes,
        auth::routes::TokenInfo, auth::routes::TokenKind, auth::routes::CreateToken, auth::routes::NewToken, auth::routes::DisplayInfo, auth::routes::CreateDisplay, auth::routes::NewDisplay, auth::routes::OpenDisplay, auth::routes::DisplayOpened,
        auth::routes::UserInfo, auth::routes::UserList, auth::PasswordLogin,
        auth::routes::CreateUser, auth::routes::UpdateUser,
        auth::routes::AuditInfo, auth::routes::AuditPage, auth::routes::AuditVerify,
        auth::routes::OidcButton, auth::routes::LogoutResult
    )),
    modifiers(&Security),
    security(("session" = []), ("bearer" = []), ("basic" = [])),
    tags(
        (name = "system", description = "Node information."),
        (name = "stats", description = "Counters, top lists, and latency percentiles. Live \
            windows in memory (15 minutes per second, 48 hours per minute) plus rollups on disk \
            (7 days per minute, 400 days per hour, days forever)."),
        (name = "queries", description = "The query log and explanations of decisions."),
        (name = "config", description = "Lists, groups, clients, and upstreams as running."),
        (name = "agents", description = "Changes AI agents planned through MCP, and their approval."),
        (name = "auth", description = "Sign-in, two-factor, API tokens, and users. Everything \
            else needs one of: the session cookie from POST /auth/login (plus X-CSRF-Token on \
            changes), Authorization: Bearer <token>, or HTTP Basic for users who allow it.")
    )
)]
pub struct ApiDoc;

/// Declares the three ways to authenticate.
struct Security;

impl utoipa::Modify for Security {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{
            ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme,
        };
        let c = api.components.get_or_insert_with(Default::default);
        c.add_security_scheme(
            "session",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(auth::routes::COOKIE))),
        );
        c.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("tt_<id>_<secret>")
                    .build(),
            ),
        );
        c.add_security_scheme(
            "basic",
            SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Basic).build()),
        );
    }
}

/// The document as pretty JSON, what `GET /api/v1/openapi.json` serves. REQ: API-001, NFR-001
/// (ADR-168) — it is the committed `docs/api/openapi.json`, compiled in, and not built from
/// [`ApiDoc`] while running: building it linked utoipa's whole document builder (about 0.6 MiB
/// of the compressed image) and made a 677 KB document on every request. The test
/// `api_001_committed_openapi_matches_the_code` keeps the file equal to what the code generates.
pub fn openapi_document() -> &'static str {
    include_str!("../../../docs/api/openapi.json").trim_end()
}

/// What the code generates (tests only: the drift check, and `UPDATE_OPENAPI=1`).
#[cfg(test)]
pub(crate) fn generated_openapi_document() -> String {
    ApiDoc::openapi().to_pretty_json().unwrap_or_default()
}

async fn openapi_json() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        openapi_document(),
    )
        .into_response()
}

fn not_found(uri: &axum::http::Uri) -> Problem {
    Problem::not_found(format!("no API route `{}`", uri.path()))
        .hint("See /api/v1/openapi.json for every route.")
}

/// The backend a read's `scope` selects (`spec/12` §6, CLU-002, AGT-011): the whole cluster by
/// default (federated when this node is in one), `node:local` for this node alone, or
/// `site:<name>` / `node:<id, site, or pod>` for some of the nodes.
pub(crate) fn pick(b: &Shared, scope: Option<&str>) -> Result<Shared, Problem> {
    check_scope(scope)?;
    Ok(match (scope, b.local()) {
        (None | Some("" | "cluster"), _) | (Some("node:local"), None) => Arc::clone(b),
        (Some("node:local"), Some(local)) => local,
        (Some(s), _) => b.scoped(s)?,
    })
}

/// `scope` is `cluster` (default), `node:local`, `site:<name>`, or `node:<name>`.
fn check_scope(scope: Option<&str>) -> Result<(), Problem> {
    match scope {
        None | Some("" | "cluster" | "node:local") => Ok(()),
        Some(s)
            if (s.starts_with("site:") || s.starts_with("node:"))
                && s.len() > 5
                && s.len() <= 128 =>
        {
            Ok(())
        }
        Some(s) => Err(Problem::new(
            problem::Code::UnsupportedScope,
            format!("scope `{s}` isn't supported"),
        )
        .hint("Use cluster (the default), site:<name>, node:<name or ID>, or node:local.")),
    }
}

fn time_param(text: Option<&str>, default_s: u64, now_s: u64, name: &str) -> Result<u64, Problem> {
    match text {
        None => Ok(default_s),
        Some(t) => time::parse_time(t, now_s).map_err(|e| {
            Problem::invalid(format!("`{name}`: {e}")).hint(
                "Use a relative offset such as -24h, or RFC 3339 such as 2026-10-03T00:00:00Z.",
            )
        }),
    }
}

/// Runs a blocking backend call off the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Problem> + Send + 'static,
) -> Result<T, Problem> {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(Problem::internal(format!("request worker failed: {e}"))))
}

/// Node and build information.
///
/// Version, role, uptime, listeners, whether the query log is on, and the active filter
/// snapshot. Cheap; suitable for health dashboards.
#[utoipa::path(get, path = "/api/v1/system/info", tag = "system",
    responses((status = 200, body = SystemInfo, description = "The result.")))]
async fn system_info(State(b): State<Shared>) -> Json<SystemInfo> {
    Json(b.system_info())
}

/// How Wayline is doing: healthy, degraded, or severe, and why.
///
/// `severe`: DNS is failing for some devices (every upstream of a group down, no node serving,
/// SERVFAIL for 25% or more of the last 5 minutes' queries). `degraded`: DNS answers, but
/// something needs a look (one upstream down, a cluster node unreachable or behind, a list
/// failing to download, devices rate-limited in the last 5 minutes, SERVFAIL for 5% or more, a
/// data disk over 90% full). Each reason names its node and where to look in the web UI. In a
/// cluster every node is asked; one that doesn't answer is listed in `missingNodes`. Each
/// condition is judged over its own window (the circuit breaker, the last 5 minutes, the
/// cluster heartbeat), so a brief blip doesn't change the level. Device anomalies don't count.
/// An agent reads a failing list's reason without the text of a line it quotes (AGT-009).
#[utoipa::path(get, path = "/api/v1/system/health", tag = "system",
    responses((status = 200, body = model::Health, description = "The level and its reasons.")))]
async fn system_health(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
) -> Result<Json<model::Health>, Problem> {
    let agent = auth::routes::principal(&ext).is_ok_and(|p| p.agent.is_some());
    let mut health = tokio::task::spawn_blocking(move || b.health())
        .await
        .map_err(|e| Problem::internal(format!("health: {e}")))?;
    if agent {
        // REQ: AGT-009, FLT-004 (ADR-206) — `list_failing` says why the list fails: an agent
        // (the MCP tool `health` reads this route too) gets it without line text.
        for r in &mut health.reasons {
            r.summary = config_api::error_without_text(&r.summary);
        }
    }
    Ok(Json(health))
}

/// Synthetic probes of the DNS listeners.
///
/// Every `[probe] interval_secs` (30), each node asks each of its own DNS listeners a question
/// (`probe.wayline.invalid`, answered NXDOMAIN locally) through the listener's protocol (UDP,
/// TCP, DoT, DoH, DoH3, DoQ), plus any extra `[probe] targets` (a load balancer's address). Per
/// probe: whether the last one answered, how long it took, the error, failures in a row, and for
/// TLS listeners the certificate's expiry. Two failures in a row, or a certificate within
/// `cert_warn_days`, degrade the health level (an expired one is severe). Every node, in a
/// cluster; one that doesn't answer is in `missingNodes`.
#[utoipa::path(get, path = "/api/v1/system/probes", tag = "system",
    responses((status = 200, body = Items<model::ProbeResult>, description = "Every probe, by node.")))]
async fn system_probes(
    State(b): State<Shared>,
) -> Result<Json<Items<model::ProbeResult>>, Problem> {
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.probes())).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Network interfaces on this node.
///
/// Lists this node's network interfaces (`name`, `up`, `loopback`, and assigned IPv4/IPv6
/// addresses) so an administrator can pick which interfaces DNS listeners bind to.
#[utoipa::path(get, path = "/api/v1/system/interfaces", tag = "system",
    responses((status = 200, body = Items<model::NetworkInterface>, description = "This node's network interfaces.")))]
async fn system_interfaces(
    State(b): State<Shared>,
) -> Result<Json<Items<model::NetworkInterface>>, Problem> {
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.network_interfaces())).await?;
    Ok(Json(Items {
        missing_nodes: Vec::new(),
        items,
    }))
}

/// What the shadow lists would have blocked.
///
/// A list with `mode = "shadow"` is compiled and checked but never blocks. For each query
/// answered normally, the telemetry thread checks it against the device's group's shadow lists
/// too; this is what they would have blocked since start: queries, devices, the names most
/// often, the last one. Every list in shadow mode is listed (with zero until it would block
/// something). Use it to judge a new list before turning it on. In a cluster, every node's
/// counts add up. Names follow the query-log privacy level.
#[utoipa::path(get, path = "/api/v1/analytics/shadow-lists", tag = "stats",
    responses((status = 200, body = Items<model::ShadowListStats>, description = "One entry per list in shadow mode.")))]
async fn shadow_lists(
    State(b): State<Shared>,
) -> Result<Json<Items<model::ShadowListStats>>, Problem> {
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.shadow_lists())).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Likely over-blocking.
///
/// Blocked names that look like they shouldn't be, best first (at most `limit`, default 50):
/// `allowedAfterBlock` counts devices that got the name answered normally within 10 minutes of
/// a block (someone paused blocking or allowed it: the strongest sign), `retryBursts` the times
/// a device asked for it 10 or more times within a minute while blocked (apps that break retry;
/// ad libraries do too, so weigh it lower). With the lists that blocked it. Since start; every
/// node's, merged by name. Names follow the query-log privacy level.
#[utoipa::path(get, path = "/api/v1/analytics/overblocking", tag = "stats", params(model::LimitParam),
    responses((status = 200, body = Items<model::OverblockSuspect>, description = "The suspects, best first.")))]
async fn overblocking(
    State(b): State<Shared>,
    Query(p): Query<model::LimitParam>,
) -> Result<Json<Items<model::OverblockSuspect>>, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 500);
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.overblocking(limit))).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Upstream answer quality and second opinions.
///
/// Per node, per upstream since start: the DNSSEC verdicts on its answers (when validating),
/// the Extended DNS Error codes it returned (EDE 15 Blocked, 16 Censored, 17 Filtered mean the
/// upstream filters), and, when `[upstream_check] sample_every` is set, how sampled answers
/// compared with a second upstream's: `same`, `differentAddresses` (CDNs and geo-DNS answer per
/// resolver, usually harmless), `differentRcode`, `filtered` (one side had addresses, the other
/// none or only 0.0.0.0/loopback), or `unanswered`. `recent` lists the latest disagreements with
/// both answers. Names follow the query-log privacy level.
#[utoipa::path(get, path = "/api/v1/analytics/upstream-checks", tag = "stats",
    responses((status = 200, body = Items<model::UpstreamChecks>, description = "One entry per node.")))]
async fn upstream_checks(
    State(b): State<Shared>,
) -> Result<Json<Items<model::UpstreamChecks>>, Problem> {
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.upstream_checks())).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Check for updates now.
///
/// Reads this node's channel's signed release index (`releases.json`) at once instead of at
/// the next daily check, and returns the update status (the same as `update` in
/// `GET /api/v1/system/info`). At most one check a minute: a sooner request returns the
/// current status without fetching. Nothing is installed. With `[updates] check = false` the
/// status stays `off` and nothing leaves the node. Needs the admin role.
#[utoipa::path(post, path = "/api/v1/system/update-check", tag = "system",
    responses((status = 200, body = crate::model::UpdateStatus, description = "The update status after the check."),
        (status = 403, body = Problem, description = "Needs the admin role.")))]
async fn update_check(
    State(b): State<Shared>,
) -> Result<Json<crate::model::UpdateStatus>, Problem> {
    b.check_updates().await.map(Json)
}

/// Git push webhook.
///
/// Point the repository's push webhook here (content type JSON, with the secret from
/// `[cluster.git] webhook_secret_file`): the primary checks the ref at once instead of at
/// the next poll. Authenticated by the `X-Hub-Signature-256` HMAC, not a session.
#[utoipa::path(post, path = "/api/v1/hooks/git", tag = "system",
    responses((status = 202, description = "The ref will be checked now."),
        (status = 401, body = Problem, description = "Not signed in, or the credentials are wrong."), (status = 404, body = Problem, description = "Not found.")))]
async fn git_hook(
    State(b): State<Shared>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<axum::http::StatusCode, Problem> {
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    b.git_hook(sig, body.to_vec())?;
    Ok(axum::http::StatusCode::ACCEPTED)
}

/// The cluster's health.
///
/// Every node this node knows: role, link state and round-trip time, configuration version
/// and lag, and whether it's serving DNS (queries per second, SERVFAIL share, upstream p90).
/// Plus `checks` (each with a plain-language fix when failing) and recent `events`. On a
/// standalone node, `enabled` is false. Use it to answer "is the cluster healthy and serving?".
#[utoipa::path(get, path = "/api/v1/cluster", tag = "system",
    responses((status = 200, body = ClusterView, description = "The result.")))]
async fn cluster(State(b): State<Shared>) -> Result<Json<ClusterView>, Problem> {
    blocking(move || Ok(b.cluster())).await.map(Json)
}

/// Totals over a time range.
///
/// Queries, blocked (count and percent), cache hits, forwarded, NXDOMAIN and SERVFAIL counts
/// over the range (per-minute data up to 48 hours back, hourly rollups beyond), the devices
/// seen in the hours the range overlaps (active clients), and this hour's latency
/// percentiles by answer path. Example:
/// `GET /api/v1/stats/summary?from=-24h` or `?from=-30d`.
#[utoipa::path(get, path = "/api/v1/stats/summary", tag = "stats", params(SummaryParams),
    responses((status = 200, body = Summary, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it.")))]
async fn stats_summary(
    State(b): State<Shared>,
    Query(p): Query<SummaryParams>,
) -> Result<Json<Summary>, Problem> {
    let b = pick(&b, p.scope.as_deref())?;
    let now = b.now_unix_seconds();
    let from = time_param(p.from.as_deref(), now.saturating_sub(86_400), now, "from")?;
    let to = time_param(p.to.as_deref(), now + 1, now, "to")?;
    let mut s = Summary {
        from_unix_seconds: from,
        to_unix_seconds: to,
        ..Summary::default()
    };
    let step = if now.saturating_sub(from) > 48 * 3600 {
        Step::Hour
    } else {
        Step::Minute
    };
    let bk = Arc::clone(&b);
    let buckets = blocking(move || Ok(bk.timeseries(step, from, to))).await?;
    for bucket in buckets {
        let st = |k: &str| u64::from(bucket.by_status.get(k).copied().unwrap_or(0));
        s.queries += u64::from(bucket.total);
        s.blocked += st("blocked");
        s.cached += st("cached") + st("stale") + st("refreshed");
        s.refreshed += st("refreshed");
        s.forwarded += st("forwarded");
        s.servfail += st("servfail");
        s.nxdomain += u64::from(bucket.by_rcode.get("NXDOMAIN").copied().unwrap_or(0));
    }
    #[allow(clippy::cast_precision_loss)]
    let pct = |a: u64, b: u64| {
        if b == 0 {
            0.0
        } else {
            (a as f64 * 1000.0 / b as f64).round() / 10.0
        }
    };
    s.blocked_percent = pct(s.blocked, s.queries);
    s.cache_hit_percent = pct(s.cached, s.cached + s.forwarded);
    let bk = Arc::clone(&b);
    let (clients, latency) = blocking(move || {
        Ok((
            // REQ: OBS-004 (ADR-160) — devices seen in the range's hours.
            bk.top_range(TopKind::Clients, from, to, 1000).len() as u64,
            bk.latency(LatencyBy::Path, Hour::Current),
        ))
    })
    .await?;
    s.active_clients = clients;
    s.latency = latency;
    s.missing_nodes = b.missing_nodes();
    Ok(Json(s))
}

/// Service-level objectives and error budgets.
///
/// Two objectives over every node's answers (`[slo]`): `availability`, the share of answers
/// that aren't SERVFAIL (default target 99.9%), and `latency`, the share sent within
/// `latency_ms` (default 99% within 250 ms). For each: the SLI and error budget left over
/// `window_days` (default 30), burn rates over 5m, 30m, 1h, 6h, and 3d (1 = spending exactly
/// the budget), and `alert`: `fast` (14.4× over 1h and 5m) or `slow` (6× over 6h and 30m)
/// degrade the health level and fire `slo_burn` alert rules; `ticket` (1× over 3d and 6h) is
/// shown only. Queries dropped without an answer count for neither. Example:
/// `GET /api/v1/stats/slo`.
#[utoipa::path(get, path = "/api/v1/stats/slo", tag = "stats", params(model::ScopeParam),
    responses((status = 200, body = model::SloStatus, description = "The objectives."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it.")))]
async fn stats_slo(
    State(b): State<Shared>,
    Query(p): Query<model::ScopeParam>,
) -> Result<Json<model::SloStatus>, Problem> {
    let b = pick(&b, p.scope.as_deref())?;
    let now = b.now_unix_seconds();
    let s = b.slo_settings();
    if !s.enabled {
        return Ok(Json(slo::status(&s, now, &[], &[])));
    }
    // The window's hours, from the hour it starts in (as `slo::status` counts them).
    let from = now.saturating_sub(u64::from(s.window_days) * 86_400);
    let bk = Arc::clone(&b);
    let (minutes, hours) = blocking(move || {
        Ok((
            bk.timeseries(
                Step::Minute,
                now.saturating_sub(slo::MINUTE_SPAN_S),
                now + 1,
            ),
            bk.timeseries(Step::Hour, from - from % 3600, now + 1),
        ))
    })
    .await?;
    let mut st = slo::status(&s, now, &minutes, &hours);
    st.missing_nodes = b.missing_nodes();
    Ok(Json(st))
}

/// Query counts over time.
///
/// Buckets by status, query type, and response code, plus upstream exchanges. `step=second`
/// covers the last 15 minutes, `step=minute` 7 days (48 hours live), `step=hour` 400 days,
/// `step=day` everything. On a cluster the longest ranges can come back partial: the nodes
/// whose answers were left out are in `missingNodes`. Buckets without queries are omitted.
/// Example:
/// `GET /api/v1/stats/timeseries?from=-30d&step=hour`.
#[utoipa::path(get, path = "/api/v1/stats/timeseries", tag = "stats", params(TimeseriesParams),
    responses((status = 200, body = Items<TimeBucket>, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it.")))]
async fn stats_timeseries(
    State(b): State<Shared>,
    Query(p): Query<TimeseriesParams>,
) -> Result<Json<Items<TimeBucket>>, Problem> {
    let b = pick(&b, p.scope.as_deref())?;
    let now = b.now_unix_seconds();
    let step = p.step.unwrap_or(Step::Minute);
    let default_from = now.saturating_sub(match step {
        Step::Second => 300,
        Step::Minute => 3600,
        Step::Hour => 7 * 86_400,
        Step::Day => 90 * 86_400,
    });
    let from = time_param(p.from.as_deref(), default_from, now, "from")?;
    let to = time_param(p.to.as_deref(), now + 1, now, "to")?;
    let bk = Arc::clone(&b);
    let items = blocking(move || Ok(bk.timeseries(step, from, to))).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Live query stream.
///
/// Server-Sent Events, newest as they happen: `event: query` carries a `QueryRow` (same
/// fields as GET /queries), `event: dropped` a `TailDropped` when matching queries were
/// skipped (over `rate`, or this client fell behind). A comment comes as soon as the stream
/// opens, so a browser reports it open at once, and again after 15 s without an event, to
/// keep the connection open. Filters, and their `…Not` forms (`status=blocked&statusNot=true`),
/// are applied on the server. In a browser:
/// `new EventSource('/api/v1/queries/stream?status=blocked')` (the session cookie signs it
/// in). Honors the query-log privacy level; at most 16 streams per node.
#[utoipa::path(get, path = "/api/v1/queries/stream", tag = "queries", params(TailParams),
    responses(
        (status = 200, description = "`text/event-stream` of `query` (QueryRow) and `dropped` (TailDropped) events.",
            content_type = "text/event-stream", body = String),
        (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 422, body = Problem, description = "`client_id_device_unsupported`: `client` names a device recognized by client ID (the stream shows the addresses its queries came from, not the device's name); `client_id_given`: a client ID was given."),
        (status = 503, body = Problem, description = "Not available on this node right now.")))]
async fn queries_stream(
    State(b): State<Shared>,
    Query(p): Query<TailParams>,
) -> Result<Response, Problem> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures_util::StreamExt as _;
    check_scope(p.scope.as_deref())?;
    if p.rate.is_some_and(|r| !(1..=2000).contains(&r)) {
        return Err(Problem::invalid("`rate`: 1 to 2000 events per second"));
    }
    check_negations(&[
        ("nameNot", p.name_not, "name", p.name.is_some()),
        ("clientNot", p.client_not, "client", p.client.is_some()),
        (
            "statusNot",
            p.status_not,
            "status",
            listed(p.status.as_ref()),
        ),
        ("qtypeNot", p.qtype_not, "qtype", listed(p.qtype.as_ref())),
    ])?;
    // REQ: API-010, OBS-008 (ADR-218, condition 9) — the live tail shows the address each query
    // came from, so it can't follow a device recognized by client ID yet: refused with the
    // reason. An ID names nothing.
    if let Some(c) = &p.client {
        client_ids::query_log(b.as_ref(), c)?;
    }
    let rx = b.tail(&p)?;
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        let event = match rx.recv().await? {
            TailItem::Query(q) => Event::default()
                .event("query")
                .id(q.ts_unix_micros.to_string())
                .json_data(&q),
            TailItem::Dropped(d) => Event::default().event("dropped").json_data(&d),
        }
        .unwrap_or_else(|_| Event::default().comment("encode error"));
        Some((Ok::<_, std::convert::Infallible>(event), rx))
    });
    // Firefox fires `open` only once a byte arrives, and an idle log can stay silent until the
    // 15 s keep-alive: say hello at once, so the Live view reads "streaming" in every browser.
    let hello = futures_util::stream::once(async {
        Ok::<_, std::convert::Infallible>(Event::default().comment("connected"))
    });
    let stream = hello.chain(stream);
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response())
}

/// Top domains, blocked domains, NXDOMAIN names, or clients.
///
/// Ranked by a Space-Saving sketch per hour: `count` is an upper bound and `errorBound` how
/// far it may be over. Example: `GET /api/v1/stats/top?kind=blocked&limit=10`. With
/// `kind=domains&client=192.168.1.20`, one client's top domains (recently active clients only).
/// With `kind=clients&hour=rolling`, the clients of the last hour (60–65 minutes, whole
/// 5-minute slots) rather than of the clock hour, with exact counts (`errorBound` 0); with
/// `group`, the clients whose settings come from that group.
/// With `from=-24h`, the hours the window overlaps, summed per key (stored hours and the
/// current one). A device recognized by client ID is one client row under its name
/// (`byClientId`), whatever addresses its queries came from, and is given by that name as
/// `client` (REQ: OBS-001, API-010; ADR-218).
#[utoipa::path(get, path = "/api/v1/stats/top", tag = "stats", params(TopParams),
    responses((status = 200, body = Items<TopItem>, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 422, body = Problem, description = "`client_id_given`: a client ID was given as `client` (a device recognized by client ID is given by its name).")))]
async fn stats_top(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
    Query(p): Query<TopParams>,
) -> Result<Json<Items<TopItem>>, Problem> {
    let devices = Arc::clone(&b);
    let b = pick(&b, p.scope.as_deref())?;
    let limit = p.limit.unwrap_or(10).clamp(1, 100);
    // REQ: API-010, AGT-004 (ADR-218; ADR-231) — an address, or a device recognized by client ID by its
    // name (its key: the analytics keep its domains under it); an ID never. A group-restricted
    // principal is given a device only if `/clients` shows it to them: any other name answers as a
    // string that is no device does (the list is read only for that principal).
    let client = match &p.client {
        None => None,
        Some(c) => {
            let found = match restricted_group(&ext) {
                None => client_ids::analytics(b.as_ref(), c)?,
                Some(g) => {
                    let (bk, c) = (Arc::clone(&b), c.clone());
                    blocking(move || {
                        let list = || devices.clients();
                        let shown: &dyn Fn() -> Vec<model::ClientInfo> = &list;
                        client_ids::analytics_for(bk.as_ref(), &c, Some((g.as_str(), shown)))
                    })
                    .await?
                }
            };
            Some(match found {
                Some((key, _)) => key,
                None => c.parse::<IpAddr>().map_err(|_| {
                    Problem::invalid(format!("`client`: `{c}` is not an IP address")).hint(
                        "Give an address, or the name of a device recognized by client ID (Clients page).",
                    )
                })?,
            })
        }
    };
    if client.is_some() && p.kind != TopKind::Domains {
        return Err(Problem::invalid("`client` only applies to kind=domains"));
    }
    if p.group.is_some() {
        if client.is_some() {
            return Err(Problem::invalid("use either `client` or `group`"));
        }
        if p.kind == TopKind::Nxdomain {
            return Err(Problem::invalid(
                "`group` isn't available for kind=nxdomain",
            ));
        }
    }
    // REQ: OBS-004 (ADR-160) — a window of hours.
    if p.to.is_some() && p.from.is_none() {
        return Err(Problem::invalid("`to` needs `from`"));
    }
    let window = match p.from.as_deref() {
        None => None,
        Some(f) => {
            if p.hour.is_some() || client.is_some() || p.group.is_some() {
                return Err(Problem::invalid(
                    "`from` doesn't combine with `hour`, `client`, or `group`",
                )
                .hint(
                    "Group and per-device lists are kept for the current and previous hour only.",
                ));
            }
            let now = b.now_unix_seconds();
            let from = time_param(Some(f), 0, now, "from")?;
            let to = time_param(p.to.as_deref(), now + 1, now, "to")?;
            if from >= to {
                return Err(Problem::invalid("`from` must be before `to`"));
            }
            Some((from, to))
        }
    };
    // REQ: API-005 (ADR-158) — the rolling hour is kept for clients only. `group` works with
    // it, so a group-restricted agent (AGT-004 adds its group) can read it too.
    let hour = p.hour.unwrap_or_default();
    if hour == model::TopHour::Rolling && p.kind != TopKind::Clients {
        return Err(
            Problem::invalid("`hour=rolling` only applies to kind=clients")
                .hint("Use hour=current or hour=previous for the other lists."),
        );
    }
    let bk = Arc::clone(&b);
    let (kind, group) = (p.kind, p.group);
    let items = blocking(move || match (window, hour.hour(), group) {
        (Some((from, to)), _, _) => Ok(bk.top_range(kind, from, to, limit)),
        (None, None, g) => bk.top_clients_rolling(limit, g.as_deref()),
        (None, Some(h), Some(g)) => bk.top_in_group(kind, h, limit, &g),
        (None, Some(h), None) => Ok(bk.top(kind, h, limit, client)),
    })
    .await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// Latency percentiles.
///
/// By answer path and transport, query type, upstream server, or the upstream stage, for the
/// current or previous hour, in milliseconds (HDR histograms, 2 significant digits).
#[utoipa::path(get, path = "/api/v1/stats/latency", tag = "stats", params(LatencyParams),
    responses((status = 200, body = Items<LatencyRow>, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it.")))]
async fn stats_latency(
    State(b): State<Shared>,
    Query(p): Query<LatencyParams>,
) -> Result<Json<Items<LatencyRow>>, Problem> {
    let b = pick(&b, p.scope.as_deref())?;
    let bk = Arc::clone(&b);
    let (by, hour) = (p.by, p.hour.unwrap_or_default());
    let items = blocking(move || Ok(bk.latency(by, hour))).await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// REQ: OBS-003 (ADR-171) — a `…Not` flag keeps what its filter does not match, so it needs
/// that filter.
fn check_negations(flags: &[(&str, Option<bool>, &str, bool)]) -> Result<(), Problem> {
    for &(flag, on, filter, given) in flags {
        if on == Some(true) && !given {
            return Err(Problem::invalid(format!("`{flag}` needs `{filter}`")).hint(format!(
                "`{flag}=true` keeps the rows that do not match `{filter}`: give `{filter}` too, or drop `{flag}`."
            )));
        }
    }
    Ok(())
}

/// Whether a comma-separated filter names anything.
fn listed(v: Option<&String>) -> bool {
    v.is_some_and(|s| s.split(',').any(|x| !x.trim().is_empty()))
}

/// REQ: OBS-003 — the most rows one query-log page has (`GET /api/v1/queries`' `limit`). A node
/// answers another node's query-log read with at most this many too: the API never asks for more.
pub const MAX_QUERY_PAGE: usize = 1_000;

/// Search the query log.
///
/// Newest first. Filters combine with AND: name (substring by default; `match=exact|suffix|
/// glob|regex`), client, status, query type, response code, upstream, minimum latency, and
/// time range. Pass `nextCursor` back as `cursor` for older rows. Example:
/// `GET /api/v1/queries?name=doubleclick&status=blocked&from=-1h&limit=50`. `client` is an address,
/// or the name of a configured device (the query log is searched at every address the device has,
/// up to 64: `?client=living-room-tv`), or a Kubernetes workload. To keep what a
/// filter does NOT match, add `nameNot`, `clientNot`, `statusNot`, `qtypeNot`, or `rcodeNot`
/// (`=true`): `?name=doubleclick&nameNot=true&from=-1h` is every query in the last hour whose
/// name does not contain `doubleclick`. A negated search reads every block the time range and
/// the other filters leave, so give a time range or another filter on a long log. A row of a
/// device recognized by client ID shows the device's name as `clientName`, with `byClientId`
/// true, and the address the query came from as `client`: only for a row this node wrote (not
/// one another node shipped here), and not at query-log privacy level 2 and above; searching
/// by such a device's name isn't available yet.
#[utoipa::path(get, path = "/api/v1/queries", tag = "queries", params(QueryParams),
    responses((status = 200, body = QueryPage, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 404, body = Problem, description = "`client` names a device that no node has an address to search at (named by a network alone, or by a MAC recognized nowhere now)."),
        (status = 422, body = Problem, description = "`client_id_device_unsupported`: `client` names a device recognized by client ID (the query log can't be read by such a name yet: its rows show the device's name, and the address each query came from); `client_id_given`: a client ID was given; `privacy_level`: `client` names a device and the query log's privacy level (2 and above) hides clients, where no row is named."),
        (status = 503, body = Problem, description = "The query log is off.")))]
async fn queries(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
    Query(p): Query<QueryParams>,
) -> Result<Json<QueryPage>, Problem> {
    let group = restricted_group(&ext);
    // REQ: OBS-028, CLU-007 (ADR-219) — a node's scope is read by the whole backend, which finds the
    // node's rows wherever they are kept (the parts a node in ship mode delivered are on another node).
    let whole = Arc::clone(&b);
    let devices = Arc::clone(&b);
    let node_scope = p.scope.clone().filter(|s| s.starts_with("node:"));
    let b = pick(&b, p.scope.as_deref())?;
    let now = b.now_unix_seconds();
    let from = time_param(p.from.as_deref(), 0, now, "from")?;
    let to = time_param(p.to.as_deref(), 0, now, "to")?;
    let limit = p.limit.unwrap_or(100).clamp(1, MAX_QUERY_PAGE);
    if p.name_match.is_some_and(|m| m != NameMatch::Substring) && p.name.is_none() {
        return Err(Problem::invalid("`match` needs `name`"));
    }
    check_negations(&[
        ("nameNot", p.name_not, "name", p.name.is_some()),
        ("clientNot", p.client_not, "client", p.client.is_some()),
        (
            "statusNot",
            p.status_not,
            "status",
            listed(p.status.as_ref()),
        ),
        ("qtypeNot", p.qtype_not, "qtype", listed(p.qtype.as_ref())),
        ("rcodeNot", p.rcode_not, "rcode", listed(p.rcode.as_ref())),
    ])?;
    // REQ: API-010, OBS-003, AGT-004 (ADR-218, condition 9; ADR-229, ADR-231) — the query log can't be
    // searched by a device recognized by client ID's name yet (its rows show the name): refused with
    // the reason, or `privacy_level` at level 2 and above. An ID names nothing. This check comes
    // before the backend, which finds any other device by its name (ADR-229: all of its address keys).
    // A group-restricted principal is told this only of a device `/clients` shows it: any other name
    // answers as a string that is no device does, so the answer doesn't say that the device exists
    // (the list is read only in that case).
    if let Some(c) = &p.client {
        match group {
            None => client_ids::queries(b.as_ref(), c, None)?,
            Some(g) => {
                let (bk, c) = (Arc::clone(&b), c.clone());
                blocking(move || {
                    let list = || devices.clients();
                    let shown: &dyn Fn() -> Vec<model::ClientInfo> = &list;
                    client_ids::queries(bk.as_ref(), &c, Some((g.as_str(), shown)))
                })
                .await?;
            }
        }
    }
    let named = p.client.clone();
    // REQ: OBS-017 (ADR-110) — a trace ID names the microsecond its query started; of the rows
    // logged then, the one whose fields give the same ID. Checked here, after every node
    // answered, so nodes that don't know `trace` still help.
    let trace = match p.trace.as_deref() {
        None => None,
        Some(t) => Some(wayline_telemetry::event::parse_trace(t).ok_or_else(|| {
            Problem::invalid("`trace`: 32 hex digits")
                .hint("A trace ID from an exemplar on /metrics or from an exported trace.")
        })?),
    };
    let (from_us, to_us) = match trace {
        Some(id) => {
            let ts = wayline_telemetry::event::trace_time_us(&id);
            (ts, ts.saturating_add(1))
        }
        None => (from.saturating_mul(1_000_000), to.saturating_mul(1_000_000)),
    };
    let bk = Arc::clone(&b);
    let (mut page, by_node) = blocking(move || {
        if let Some(s) = node_scope.as_deref()
            && let Some(page) = whole.node_queries(s, &p, from_us, to_us, limit)
        {
            return Ok((page?, true));
        }
        Ok((bk.queries(&p, from_us, to_us, limit)?, false))
    })
    .await?;
    if let Some(id) = trace {
        page.items.retain(|r| {
            wayline_telemetry::event::trace_id(r.ts_unix_micros, &r.client, &r.qtype, &r.name)
                == id
        });
        page.next_cursor = None;
    }
    // A node's read names the nodes it missed itself.
    if !by_node {
        page.missing_nodes = b.missing_nodes();
    }
    // REQ: OBS-003, CLU-002 (ADR-229) — a device no node that answered has an address for: the one
    // 404 of a name search, raised here from what every node said (a node that does not see a MAC
    // is not a node that failed). With nodes missing the page is the empty page, with the flag.
    if page.client_unresolved
        && page.missing_nodes.is_empty()
        && let Some(name) = named
    {
        return Err(Problem::not_found(format!(
            "`{name}` has no address to search the query log at"
        ))
        .hint("Search by one of the device's IP addresses."));
    }
    Ok(Json(page))
}

/// Explain a decision.
///
/// Why `name` is or isn't blocked for a client: how the client is identified, its groups,
/// every matching rule in every list (with the list line), which rule decides, and where the
/// query would be forwarded. Example: `GET /api/v1/explain?name=ads.example.com&client=192.168.1.20`.
#[utoipa::path(get, path = "/api/v1/explain", tag = "queries", params(ExplainParams),
    responses((status = 200, body = Explanation, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 422, body = Problem, description = "`client_id_device_unsupported`: `client` names a device recognized by client ID (an explanation is asked as if from an address); `client_id_given`: a client ID was given.")))]
async fn explain(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
    Query(p): Query<ExplainParams>,
) -> Result<Json<Explanation>, Problem> {
    // REQ: AGT-004, FLT-013 (ADR-183) — the kernel's neighbor table is read on every node, so the
    // MAC of the client is known whether or not a device is named by its MAC: it goes only to a
    // caller who may read the devices, or who gave it themselves.
    let shows_macs =
        auth::routes::principal(&ext).is_ok_and(|who| auth::agent::may_read_clients(&who));
    let gave_mac = p.mac.is_some();
    let mut e = blocking(move || b.explain(&p)).await?;
    if !shows_macs && !gave_mac {
        e.client.mac = None;
        e.client.mac_from = None;
    }
    Ok(Json(e))
}

#[derive(serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
struct ListPreset {
    name: String,
    title: String,
    url: String,
    description: String,
}

/// Suggested blocklists.
///
/// The curated starter lists with their source URLs and memory notes. Add a list by
/// sending its name and URL through the normal list configuration endpoint.
#[utoipa::path(get, path = "/api/v1/presets/lists", tag = "config",
    responses((status = 200, body = [ListPreset], description = "Suggested lists.")))]
async fn list_presets() -> Result<Json<Vec<ListPreset>>, Problem> {
    #[derive(serde::Deserialize)]
    struct Catalog {
        list: Vec<ListPreset>,
    }
    toml::from_str::<Catalog>(include_str!("../../../presets/lists.toml"))
        .map(|c| Json(c.list))
        .map_err(|e| Problem::internal(format!("invalid built-in list catalog: {e}")))
}

/// Filter lists and their download state.
///
/// Every configured list with its kind (block/allow), source, download state (`ok`, `failed`,
/// `pending`) and last error, size, and how many names it contributes to the active snapshot.
/// `hits` adds up every node's in a cluster. For a list read from a local file, the error is
/// shown in full to an administrator; anyone else sees a generic reason (ADR-180). An agent
/// reads any other list's error without the text of a line it quotes (AGT-009): why a body was
/// refused keeps only the reason, as the parser names it.
#[utoipa::path(get, path = "/api/v1/lists", tag = "config",
    responses((status = 200, body = Items<ListInfo>, description = "The result.")))]
async fn lists(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
) -> Result<Json<Items<ListInfo>>, Problem> {
    let who = auth::routes::principal(&ext).ok();
    let admin = who.as_ref().is_some_and(config_api::by_admin);
    let agent = who.as_ref().is_some_and(|p| p.agent.is_some());
    let bk = Arc::clone(&b);
    // REQ: OBS-009 (T7.14) — hits from every node: in a cluster the API's node may answer
    // few or no queries itself.
    let items = blocking(move || {
        let hits = bk.list_hits();
        let mut items = bk.lists();
        for l in &mut items {
            l.hits = hits.get(&l.name).copied().unwrap_or(0);
            // REQ: API-002, FLT-004 (ADR-261) — a list's address without the credentials in it.
            l.source = secret_fields::hide_url_credentials(&l.source);
            // REQ: FLT-004, API-002 (ADR-180) — what went wrong reading a local file (a line of
            // it, whether it is there) is an administrator's to see; the node's log has it too.
            if !admin && l.error.is_some() && l.local {
                l.error = Some(LOCAL_LIST_ERROR.to_owned());
            } else if agent && let Some(e) = &l.error {
                // REQ: AGT-009, FLT-004 (ADR-206) — a list's lines are its content: an agent
                // (the MCP tool `list_effectiveness` reads this route too) learns why a download
                // was refused, never text of the line the reason quotes. People keep the whole
                // message, to put the list right.
                l.error = Some(config_api::error_without_text(e));
            }
        }
        Ok(items)
    })
    .await?;
    Ok(Json(Items {
        missing_nodes: b.missing_nodes(),
        items,
    }))
}

/// REQ: FLT-004 (ADR-180) — what a caller below admin sees of a failing list read from a local
/// file (here, and in Check now and Refresh now: ADR-206).
pub const LOCAL_LIST_ERROR: &str = "the list's local file couldn't be used; an administrator sees why here, and the node's log says";

/// Blockable services.
///
/// The catalog of services a group can block with one switch (`blocked_services` in a group:
/// `tiktok`, `fortnite`, `netflix`, ...), each with the domains it blocks. Compiled into the
/// binary; a service blocks its domains and everything under them for that group only.
#[utoipa::path(get, path = "/api/v1/services", tag = "config",
    responses((status = 200, body = Items<model::ServiceInfo>, description = "Every service, by category.")))]
async fn services(State(b): State<Shared>) -> Json<Items<model::ServiceInfo>> {
    Json(Items {
        missing_nodes: Vec::new(),
        items: b.services(),
    })
}

/// Client groups, their lists, block mode, and pause state.
///
/// Groups decide which lists apply to a device and how blocked queries are answered. `lists`
/// null means every enabled list; `pausedUntilUnixSeconds` is set while blocking is paused.
#[utoipa::path(get, path = "/api/v1/groups", tag = "config",
    responses((status = 200, body = Items<GroupInfo>, description = "The result.")))]
async fn groups(State(b): State<Shared>) -> Json<Items<GroupInfo>> {
    Json(Items {
        missing_nodes: Vec::new(),
        items: b.groups(),
    })
}

/// REQ: AGT-004 — the group a group-restricted agent is limited to (`None`: no such limit).
fn restricted_group(ext: &axum::http::Extensions) -> Option<String> {
    ext.get::<auth::Principal>()
        .and_then(|p| p.agent.as_ref())
        .and_then(|a| a.group.clone())
}

/// Configured clients (devices) and how they're recognized.
///
/// Each device's name, the IPs, CIDRs, MACs, or client IDs that identify it, and its groups in
/// priority order (the first group's settings apply). Unknown devices use the `default` group.
#[utoipa::path(get, path = "/api/v1/clients", tag = "config",
    responses((status = 200, body = Items<ClientInfo>, description = "The result.")))]
async fn clients(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
) -> Result<impl IntoResponse, Problem> {
    // REQ: AGT-004 — a group-restricted agent sees its group's devices only.
    let group = restricted_group(&ext);
    // REQ: CLU-004 (ADR-174) — both reads can wait for the cluster (a replica asks the primary
    // for the version, and every node for the identities): off the runtime's worker, in one
    // closure so they hold one pool thread.
    let (version, items) = blocking(move || {
        // The config version for `If-Match` on writes (ADR-040).
        let version = b.config_version();
        let mut items = b.clients();
        if let Some(g) = &group {
            items.retain(|c| c.in_group(g));
        }
        Ok((version, items))
    })
    .await?;
    Ok((
        [(axum::http::header::ETAG, format!("\"{version}\""))],
        Json(Items {
            missing_nodes: Vec::new(),
            items,
        }),
    ))
}

/// Device anomalies: rate spikes, heavy volume to one domain, drift, beaconing (OBS-013).
///
/// Each finding compares a device with its own learned baseline (after a learning period,
/// 7 days by default) and carries the evidence: observed value, usual value ± spread, the
/// threshold, and the window. Findings are alert-only; Wayline never blocks on them.
/// Newest first. In a cluster every node's findings are included (each node learns from the
/// queries it answers), with `nodes` saying which found each. Each has a stable `id` for
/// acknowledging it (OBS-014); `acknowledged` says who did and when, and `acknowledged=false`
/// returns only the ones nobody has. A finding an anomaly mute matched (OBS-038) is left out
/// unless `muted=true`; it then carries `mutedBy`, the mute's name.
#[utoipa::path(get, path = "/api/v1/analytics/anomalies", tag = "stats",
    params(AnomalyParams),
    responses((status = 200, body = Items<AnomalyFinding>, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it.")))]
async fn anomalies(
    State(b): State<Shared>,
    Query(p): Query<AnomalyParams>,
) -> Result<Json<Items<AnomalyFinding>>, Problem> {
    let now = b.now_unix_seconds();
    let since = time_param(
        p.since.as_deref(),
        now.saturating_sub(7 * 86_400),
        now,
        "since",
    )?;
    let want = p.acknowledged;
    let (mut items, missing_nodes) = tokio::task::spawn_blocking(move || {
        let items = b.anomalies(since);
        (items, b.missing_nodes())
    })
    .await
    .map_err(|e| Problem::internal(format!("anomalies: {e}")))?;
    if let Some(w) = want {
        items.retain(|f| f.acknowledged.is_some() == w);
    }
    // REQ: OBS-038 — muted findings are kept, but only listed when asked for.
    if !p.muted.unwrap_or(false) {
        items.retain(|f| f.muted_by.is_none());
    }
    Ok(Json(Items {
        items,
        missing_nodes,
    }))
}

/// Devices found on the network (API-010; T8.2, T8.3).
///
/// The DHCP clients of the routers Wayline reads (`[[router]]`: UniFi, OPNsense, MikroTik,
/// FRITZ!Box), then the names devices announce over mDNS (`[clients] mdns`), each with the name
/// the device has in Wayline. Wayline doesn't run a DHCP server itself (ADR-091); the
/// path keeps its name because these are the router's DHCP leases.
#[utoipa::path(get, path = "/api/v1/dhcp/leases", tag = "config",
    responses((status = 200, body = Items<DhcpLease>, description = "The result.")))]
async fn dhcp_leases(State(b): State<Shared>) -> Json<Items<DhcpLease>> {
    Json(Items {
        missing_nodes: Vec::new(),
        items: b.dhcp_leases(),
    })
}

/// Domains devices contacted for the first time (OBS-009).
///
/// Each device's first-seen registrable domains (after its first day, so the initial learning
/// doesn't flood the feed), with a score for how machine-generated the name looks (DGA
/// likelihood, 0 to 1). Newest first. A device that contacts several high-scoring new domains
/// in an hour also shows up in `/analytics/anomalies` as `dga`.
#[utoipa::path(get, path = "/api/v1/analytics/new-domains", tag = "stats",
    params(NewDomainParams),
    responses((status = 200, body = Items<NewDomain>, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 422, body = Problem, description = "`client_id_given`: a client ID was given as `client` (a device recognized by client ID is given by its name).")))]
async fn new_domains(
    State(b): State<Shared>,
    Query(p): Query<NewDomainParams>,
) -> Result<Json<Items<NewDomain>>, Problem> {
    let now = b.now_unix_seconds();
    let since = time_param(p.since.as_deref(), now.saturating_sub(86_400), now, "since")?;
    // REQ: API-010 (ADR-218) — `client` is an address or a device recognized by client ID by its
    // name (as the rows show it); an ID names nothing.
    if let Some(c) = &p.client {
        client_ids::no_id(c)?;
    }
    Ok(Json(Items {
        missing_nodes: Vec::new(),
        items: b.new_domains(
            since,
            p.client.as_deref(),
            p.limit.unwrap_or(200).clamp(1, 2000),
        ),
    }))
}

/// Analytics over the query log in one query (`vqlog`, AGT-012).
///
/// A small pipe language: `from -24h | where status = blocked and group = kids | top 10 name`,
/// `from -7d | where client = 192.168.1.20 | bucket 1h | stats count, p95(latency)`,
/// `where name under roku.com | by client | stats count, distinct(name)`. Stages: `from TIME
/// [to TIME]`, `where FIELD OP VALUE [and …]` (fields name, client, group, status, qtype,
/// rcode, upstream, proto, latency, `upstream_latency`; ops =, !=, in (…), not in (…), and for
/// names ~ glob, has, under; for latencies >, >=, <, <= in ms), `bucket 5m|1h|1d`, `by KEY,
/// …` (name, domain, client, group, status, qtype, rcode, upstream, proto), `stats count,
/// distinct(KEY), avg|min|max|p50|p90|p95|p99(latency|upstream_latency|answers|bytes)`, `top N
/// KEY`, `sort COLUMN [asc|desc]`, `limit N` (≤ 200). The answer is a table, the query as
/// understood, and its cost; `dryRun=true` only estimates. Never SQL; read-only. A query that
/// would read more than 100 million logged queries is refused with a 400 (narrow the time or
/// filter).
#[utoipa::path(get, path = "/api/v1/analytics/vqlog", tag = "queries",
    params(VqlogParams),
    responses((status = 200, body = VqlogResult, description = "The result."), (status = 400, body = Problem, description = "Invalid request: problem+json says what's wrong in the query and how to fix it."),
        (status = 422, body = Problem, description = "`client_id_device_unsupported`: a `client` condition names a device recognized by client ID (the query log can't be read by such a name yet); `client_id_given`: a client ID was given."),
        (status = 503, body = Problem, description = "The query log is off.")))]
async fn vqlog_query(
    State(b): State<Shared>,
    Query(p): Query<VqlogParams>,
) -> Result<Json<VqlogResult>, Problem> {
    let q = vqlog::parse(&p.q).map_err(|e| {
        let p = Problem::invalid(format!("`q`: {}", e.message));
        if e.hint.is_empty() { p } else { p.hint(e.hint) }
    })?;
    // REQ: API-010, AGT-012 (ADR-218, condition 9) — the query log keeps the address each query
    // came from, so a `client` condition can't name a device recognized by client ID yet: refused
    // with the reason. An ID names nothing.
    for c in q.conds.iter().chain(q.any_of.iter().flatten().flatten()) {
        if c.field == vqlog::Field::Client {
            for v in &c.values {
                client_ids::query_log(b.as_ref(), v)?;
            }
        }
    }
    let now = b.now_unix_seconds();
    let from = time_param(Some(q.from.as_deref().unwrap_or("-24h")), 0, now, "from")?;
    let to = time_param(q.to.as_deref(), 0, now, "to")?;
    let (from_us, to_us) = (from.saturating_mul(1_000_000), to.saturating_mul(1_000_000));
    let dry = p.dry_run.unwrap_or(false);
    let bk = Arc::clone(&b);
    let mut r = blocking(move || bk.vqlog(&q, from_us, to_us, dry)).await?;
    r.missing_nodes = b.missing_nodes();
    Ok(Json(r))
}

/// Alerts now (OBS-010).
///
/// The alerts firing at this moment and the last delivery to each destination (with its
/// error, if it failed). Rules are checked on the cluster's primary; on another node
/// `evaluating` is false. The destinations and rules themselves are configuration:
/// `GET /api/v1/config/entries?kind=alert_destination` and `kind=alert_rule`. An agent reads a
/// failing list's alert without the text of a line it quotes (AGT-009), and a failed delivery as
/// "not delivered" without the error (ADR-255); the messages sent to the destinations are
/// unchanged.
#[utoipa::path(get, path = "/api/v1/alerts", tag = "stats",
    responses((status = 200, body = model::AlertsStatus, description = "The result.")))]
async fn alerts_status(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
) -> Json<model::AlertsStatus> {
    let mut status = b.alerts_status();
    // REQ: API-002, OBS-010 (ADR-261) — a delivery's error can quote the address it sent to: the
    // credentials in it (a token in the query, a login) are not shown, to anyone.
    for d in &mut status.deliveries {
        if let Some(e) = d.error.as_mut() {
            *e = secret_fields::hide_urls_in_text(e);
        }
    }
    if auth::routes::principal(&ext).is_ok_and(|p| p.agent.is_some()) {
        // REQ: AGT-009, FLT-004 (ADR-206) — `list_failing` carries the list's error.
        for f in &mut status.firing {
            f.summary = config_api::error_without_text(&f.summary);
        }
        // REQ: AGT-009, OBS-010 (ADR-255) — the last send's error is what a server or the
        // network said: an agent is told only that it wasn't delivered, as for the test send.
        for d in &mut status.deliveries {
            if d.error.is_some() {
                d.error = Some(config_api::AGENT_ALERT_DELIVERY_ERROR.to_owned());
            }
        }
    }
    Json(status)
}

/// Authoritative zones (DNS-018).
///
/// The zones from `[[zone]]` in the configuration files: Wayline answers everything under
/// each one itself (NXDOMAIN for names it doesn't have), for the listed groups only when
/// `groups` is set (split horizon). Read-only here; zones live in the files.
#[utoipa::path(get, path = "/api/v1/zones", tag = "config",
    responses((status = 200, body = Items<ZoneInfo>, description = "The result.")))]
async fn zones(State(b): State<Shared>) -> Json<Items<ZoneInfo>> {
    Json(Items {
        missing_nodes: Vec::new(),
        items: b.zones(),
    })
}

/// Names on my network: the names Wayline answers itself.
///
/// Every local name with its records and where it's defined (`file`: read-only here; `api`:
/// editable with `PUT /records/{name}`). The `ETag` is the config version for `If-Match`.
#[utoipa::path(get, path = "/api/v1/records", tag = "config",
    responses((status = 200, body = Items<LocalName>, description = "The result.")))]
async fn local_names(State(b): State<Shared>) -> Result<impl IntoResponse, Problem> {
    // REQ: CLU-004 (ADR-174) — the version can wait for the primary: off the worker.
    let (version, items) = blocking(move || Ok((b.config_version(), b.local_names()))).await?;
    Ok((
        [(axum::http::header::ETAG, format!("\"{version}\""))],
        Json(Items {
            missing_nodes: Vec::new(),
            items,
        }),
    ))
}

/// Domains sent to other DNS servers (conditional forwarding).
///
/// Each domain whose names are asked of specific servers instead of the public upstreams,
/// with where it's defined (`file` or `api`). The `ETag` is the config version for `If-Match`.
#[utoipa::path(get, path = "/api/v1/forwards", tag = "config",
    responses((status = 200, body = Items<ForwardInfo>, description = "The result.")))]
async fn forwards(State(b): State<Shared>) -> Result<impl IntoResponse, Problem> {
    // REQ: CLU-004 (ADR-174) — the version can wait for the primary: off the worker.
    let (version, mut items) = blocking(move || Ok((b.config_version(), b.forwards()))).await?;
    // REQ: API-002, FLT-004 (ADR-261) — a server's address without the credentials in it.
    for f in &mut items {
        for s in &mut f.servers {
            *s = secret_fields::hide_url_credentials(s);
        }
    }
    Ok((
        [(axum::http::header::ETAG, format!("\"{version}\""))],
        Json(Items {
            missing_nodes: Vec::new(),
            items,
        }),
    ))
}

/// The configuration's upstreams, upstream groups, lists, and groups, with their sources.
///
/// Each definition in effect, with the same fields as in `wayline.toml`, and where it comes
/// from (ADR-069): `file`, `added` (made through the UI or API), `override` (replaces the
/// config files' entry of the same name), or `hidden` (the files' entry is left out; listed so
/// it can be brought back). `DELETE` on an override's or a hidden entry's path brings the
/// files' version back. Credentials in a definition are not shown back, to anyone, an
/// administrator included: an upstream's `headers` values and `args` read `(hidden)` (the names
/// and the number of arguments stay), and the password of the user part and every query value of
/// an upstream's `url`, `proxy` and `relay`, of a list's or an alert destination's `url` and of a
/// forwarded domain's servers read `(hidden)` (scheme, host, port and path stay). Writing a
/// definition back as it was read keeps the stored value of each, while the definition still goes
/// where the stored one went (each address keeps its scheme, host, port and path, and every field
/// that only tunes it, such as a weight or a timeout, may change; the resolver, proxy, relay and
/// TLS fields may not; the headers that name the site on a server stay as stored, and a header is
/// added or renamed by writing the hidden values again); a `(hidden)` with nothing stored to keep, or in a definition that moved, is
/// refused (422) and the answer names the field. A
/// router's key-file paths and `username` are shown to an administrator only (their own sign-in or
/// an admin API token); everyone gets each router's `credentials` status.
#[utoipa::path(get, path = "/api/v1/config/entries", tag = "config",
    params(EntriesQuery),
    responses((status = 200, body = Items<ConfigEntry>, description = "The entries, by kind and name.")))]
async fn config_entries(
    State(b): State<Shared>,
    Query(q): Query<EntriesQuery>,
    ext: axum::http::Extensions,
) -> Result<Json<Items<ConfigEntry>>, Problem> {
    // REQ: API-002, T8.2 (ADR-181) — F7: who may see where a router's keys are.
    let admin = auth::routes::principal(&ext).is_ok_and(|p| config_api::by_admin(&p));
    // REQ: CLU-004 (ADR-174) — a replica asks the primary for the entries: off the worker.
    let mut items = blocking(move || Ok(b.config_entries(q.kind.as_deref()))).await?;
    if !admin {
        items.iter_mut().for_each(redact_router);
    }
    // REQ: OPS-004, FLT-004 (ADR-240) — proxy credentials are never shown back through the API or UI.
    items.iter_mut().for_each(redact_outbound_entry);
    // REQ: API-002, FLT-004 (ADR-261) — nor those of an upstream's, a list's or a forwarded
    // domain's definition, whoever reads (applied here, where the answer leaves the node, so a
    // replica's copy of the primary's entries is hidden too).
    for e in &mut items {
        if let Some(def) = e.definition.as_mut() {
            secret_fields::hide_credentials(&e.kind, def);
        }
    }
    Ok(Json(Items {
        missing_nodes: Vec::new(),
        items,
    }))
}

/// The router fields a caller below admin isn't shown: where its keys are, who it signs in as.
fn router_hidden(field: &str) -> bool {
    field == "username" || ROUTER_CREDENTIALS.iter().any(|(_, f)| *f == field)
}

/// REQ: API-002, T8.2 (ADR-181) — security F3: a pin's diff (JSON Patch over the shared
/// configuration) as a caller below admin sees it. A router's key-file paths and `username` read
/// "(hidden)", in an operation on one of those fields and inside an added or replaced router (or
/// list of routers); every other operation is as it was. Before this change the same diff showed
/// them for routers in the config files.
pub(crate) fn mask_router_diff(ops: &mut [serde_json::Value]) {
    fn hide_in(v: &mut serde_json::Value) {
        if let Some(o) = v.as_object_mut() {
            for (k, x) in o.iter_mut() {
                if router_hidden(k) {
                    *x = "(hidden)".into();
                }
            }
        }
    }
    for op in ops {
        let path = op
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if parts.first() != Some(&"router") {
            continue;
        }
        let Some(value) = op.get_mut("value") else {
            continue;
        };
        match parts.get(2) {
            None if parts.len() == 1 => match value.as_array_mut() {
                Some(a) => a.iter_mut().for_each(hide_in),
                None => hide_in(value),
            },
            None => hide_in(value),
            Some(field) if router_hidden(field) => *value = "(hidden)".into(),
            Some(_) => {}
        }
    }
}

/// REQ: API-002, T8.2 (ADR-181) — F7: a router as a caller below admin sees it (a viewer, an
/// operator, any agent token, an MCP resource read): without where its keys are (the `*_file`
/// fields) and who it signs in as (`username`). Its `credentials` status stays. Applied where
/// the answer leaves the node, so a replica's copy of the primary's entries is redacted too.
/// REQ: OPS-004, FLT-004 (ADR-240) — strips `user:password@` from a proxy URL so credentials
/// never appear in API responses, diffs, audit logs, or the UI.
pub fn redact_proxy_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let Some((_, hostport)) = rest.rsplit_once('@') else {
        return url.to_owned();
    };
    format!("{scheme}://***@{hostport}")
}

/// REQ: OPS-004, FLT-004 (ADR-240) — redacts `proxy` credentials inside an `[outbound]` JSON object.
pub fn redact_outbound_value(v: &mut serde_json::Value) {
    if let Some(masked) = v
        .get("proxy")
        .and_then(serde_json::Value::as_str)
        .map(redact_proxy_url)
        && let Some(slot) = v.get_mut("proxy")
    {
        *slot = serde_json::Value::String(masked);
    }
}

fn redact_outbound_entry(e: &mut ConfigEntry) {
    if e.kind == "outbound_proxy"
        && let Some(def) = e.definition.as_mut()
    {
        redact_outbound_value(def);
    }
}

/// REQ: OPS-004, FLT-004 (ADR-240) — masks proxy credentials in JSON Patch diffs (rollouts, pins,
/// `409 cluster_pinned`) regardless of caller role.
pub(crate) fn mask_outbound_diff(ops: &mut [serde_json::Value]) {
    for op in ops {
        let path = op
            .get("path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if parts.first() != Some(&"outbound") {
            continue;
        }
        let Some(value) = op.get_mut("value") else {
            continue;
        };
        match parts.get(1) {
            None => redact_outbound_value(value),
            Some(&"proxy") => {
                if let Some(s) = value.as_str() {
                    *value = serde_json::Value::String(redact_proxy_url(s));
                }
            }
            Some(_) => {}
        }
    }
}

fn redact_router(e: &mut ConfigEntry) {
    if e.kind != "router" {
        return;
    }
    if let Some(o) = e
        .definition
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        for (_, file_field) in ROUTER_CREDENTIALS {
            o.remove(file_field);
        }
        o.remove("username");
    }
}

/// Quick rules: per-device and per-group allow and block (T6.12, ADR-067).
///
/// Every rule with whom it applies to, its expiry and how long it has left, its note, who made
/// it, and where it's defined (`file` or `api`). Quick rules decide before any list: a device
/// rule beats a group rule beats an everyone rule. The `ETag` is the config version for
/// `If-Match`.
#[utoipa::path(get, path = "/api/v1/rules", tag = "config",
    responses((status = 200, body = Items<crate::model::RuleInfo>, description = "The result.")))]
async fn rules(State(b): State<Shared>) -> Result<impl IntoResponse, Problem> {
    // REQ: CLU-004 (ADR-174) — the version can wait for the primary: off the worker.
    let (version, items) = blocking(move || Ok((b.config_version(), b.rules()))).await?;
    Ok((
        [(axum::http::header::ETAG, format!("\"{version}\""))],
        Json(Items {
            missing_nodes: Vec::new(),
            items,
        }),
    ))
}

/// Upstream servers with health and latency.
///
/// Every upstream with its stable ID, endpoint, groups, circuit-breaker state (`closed` means
/// healthy), request and failure counts, and smoothed answer time in milliseconds.
#[utoipa::path(get, path = "/api/v1/upstreams", tag = "config",
    responses((status = 200, body = Items<UpstreamInfo>, description = "The result.")))]
async fn upstreams(State(b): State<Shared>) -> Json<Items<UpstreamInfo>> {
    let mut items = b.upstreams();
    // REQ: API-002, FLT-004 (ADR-261) — an endpoint without the credentials in its address.
    for u in &mut items {
        u.endpoint = secret_fields::hide_url_credentials(&u.endpoint);
    }
    Json(Items {
        missing_nodes: Vec::new(),
        items,
    })
}

#[cfg(test)]
mod tests;
