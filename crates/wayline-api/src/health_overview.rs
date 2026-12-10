//! REQ: OBS-040, OBS-045 (ADR-225) — the Service health overview: `GET /api/v1/health/overview`,
//! one read for the web UI's Service health page and the MCP tool `health_overview`.
//!
//! It answers "is resolution healthy, are the nodes answering, are the upstreams serving, and
//! what changed" over a range (1 hour to 7 days). It adds no health model of its own: the level
//! and the reasons are OBS-015's (`GET /api/v1/system/health`), and every signal's level comes
//! from an OBS-015 threshold or the `[slo]` objectives. Words travel as codes with parameters
//! ([`Coded`]) beside their English, so the page can put them in the reader's language. Every
//! upstream is named by its configured name, never by its address or URL.
//!
//! Nothing here touches the query path: it reads what the nodes already keep (the minute and
//! hour rollups, the cluster's heartbeats, the change markers, the probes).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::model::{HealthReason, NodeMaintenance, Step};
use crate::problem::Problem;
use crate::{Shared, blocking, pick};

#[path = "health_overview_assemble.rs"]
mod assemble;
#[path = "health_overview_clients.rs"]
pub mod clients;
#[path = "health_overview_links.rs"]
pub mod links;
#[path = "health_overview_parts.rs"]
pub mod parts;
pub use assemble::{Inputs, LabelledPart, Thresholds, assemble, bound_ms, fit_summary};

/// How long an answer is kept for the same range, detail, and scope, counted from the moment it
/// is worked out (a computation that is still running is kept as long as it runs).
pub const MEMO_TTL: Duration = Duration::from_secs(10);
/// The most answers kept at once (the oldest goes first): 16 full answers of a few hundred KiB
/// at most, for 10 s.
const MEMO_SLOTS: usize = 16;

/// The most buckets a series has (7 days of hours is 168, 24 hours of 5 minutes 288).
pub const MAX_BUCKETS: usize = 300;
/// The most node rows an answer lists (the rest are counted in `nodesOmitted`).
pub const MAX_NODES: usize = 32;
/// The most upstream rows an answer lists (the rest are summed into one row named `other`).
pub const MAX_UPSTREAMS: usize = 16;
/// The most events a full answer lists, newest first.
pub const MAX_EVENTS: usize = 50;
/// The most events a summary lists, newest first.
pub const SUMMARY_EVENTS: usize = 10;
/// The most bytes a summary takes as JSON (what the MCP tool hands an agent).
pub const SUMMARY_BYTES: usize = 4096;

/// `GET /api/v1/health/overview` parameters.
#[derive(Debug, Clone, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct OverviewParams {
    /// `1h` (one-minute buckets), `6h` (the default, 5-minute buckets), `24h` (5-minute
    /// buckets), or `7d` (hour buckets).
    #[param(example = "6h")]
    pub range: Option<String>,
    /// `full` (the default: every series, node and upstream row, event, and check) or `summary`
    /// (the level and its reasons, the signals, the nodes that didn't answer, and the 10 newest
    /// events, at most 4 KB as JSON, in its own shape, `HealthSummary`: what the MCP tool
    /// `health_overview` reads).
    #[param(example = "summary")]
    pub detail: Option<String>,
    /// `cluster` (default, every node), `site:<name>`, `node:<name or ID>`, or `node:local`
    /// (this node). Nodes that didn't answer are in `missingNodes`.
    #[param(example = "cluster")]
    pub scope: Option<String>,
}

/// The range an overview covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Range {
    Hour,
    SixHours,
    Day,
    Week,
}

impl Range {
    /// The four ranges.
    pub const ALL: [Self; 4] = [Self::Hour, Self::SixHours, Self::Day, Self::Week];

    /// `None` is the default, 6 hours.
    pub fn parse(text: Option<&str>) -> Result<Self, Problem> {
        match text.map(str::trim) {
            None | Some("" | "6h") => Ok(Self::SixHours),
            Some("1h") => Ok(Self::Hour),
            Some("24h") => Ok(Self::Day),
            Some("7d") => Ok(Self::Week),
            Some(other) => Err(Problem::invalid(format!(
                "`range`: `{other}` isn't 1h, 6h, 24h, or 7d"
            ))
            .hint("Use range=6h (the default) for the last six hours.")),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::SixHours => "6h",
            Self::Day => "24h",
            Self::Week => "7d",
        }
    }

    pub const fn seconds(self) -> u64 {
        match self {
            Self::Hour => 3600,
            Self::SixHours => 6 * 3600,
            Self::Day => 86_400,
            Self::Week => 7 * 86_400,
        }
    }

    /// The bucket width: a minute for an hour, 5 minutes for 6 and 24 hours, an hour for 7 days.
    pub const fn step_seconds(self) -> u64 {
        match self {
            Self::Hour => 60,
            Self::SixHours | Self::Day => 300,
            Self::Week => 3600,
        }
    }
}

/// How much an answer carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Detail {
    Full,
    Summary,
}

impl Detail {
    /// `None` is `full`.
    pub fn parse(text: Option<&str>) -> Result<Self, Problem> {
        match text.map(str::trim) {
            None | Some("" | "full") => Ok(Self::Full),
            Some("summary") => Ok(Self::Summary),
            Some(other) => Err(Problem::invalid(format!(
                "`detail`: `{other}` isn't full or summary"
            ))
            .hint("Use detail=summary for the level, the signals, and the newest events only.")),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
        }
    }
}

/// The buckets of one overview: `[from_s, to_s)` in steps of `step_s`, the last one still
/// filling (it holds now).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub from_s: u64,
    pub to_s: u64,
    pub step_s: u64,
}

impl Plan {
    /// The buckets of `range` that end with the one holding `now_s`.
    pub fn new(range: Range, now_s: u64) -> Self {
        let step_s = range.step_seconds();
        let to_s = now_s - now_s % step_s + step_s;
        Self {
            from_s: to_s.saturating_sub(range.seconds()),
            to_s,
            step_s,
        }
    }

    /// How many buckets (at most [`MAX_BUCKETS`]).
    pub fn buckets(&self) -> usize {
        usize::try_from(self.to_s.saturating_sub(self.from_s) / self.step_s.max(1))
            .unwrap_or(MAX_BUCKETS)
            .min(MAX_BUCKETS)
    }

    /// The bucket a stored bucket starting at `start_s` falls in.
    pub fn index(&self, start_s: u64) -> Option<usize> {
        if start_s < self.from_s || start_s >= self.to_s {
            return None;
        }
        usize::try_from((start_s - self.from_s) / self.step_s.max(1))
            .ok()
            .filter(|i| *i < self.buckets())
    }

    /// Each bucket's start.
    pub fn times(&self) -> Vec<u64> {
        (0..self.buckets() as u64)
            .map(|i| self.from_s + i * self.step_s)
            .collect()
    }

    /// The stored resolution the buckets are summed from: minutes up to 24 hours, hours beyond.
    pub fn read_step(&self) -> Step {
        if self.step_s >= 3600 {
            Step::Hour
        } else {
            Step::Minute
        }
    }
}

/// A sentence as a stable code with its parameters, for the web UI to put in the reader's
/// language, and the same sentence in English (`text`) for agents and logs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Coded {
    /// Stable, e.g. `all_healthy`, `upstream_down`, `servfail_rate`. Always there (a summary's
    /// events don't use this type: see `SummaryEvent`).
    #[schema(example = "upstream_down")]
    pub code: String,
    /// The numbers and names the sentence needs. Names (nodes, upstreams, lists) are data: show
    /// them as written, never as markup.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, CodedParam>,
    /// The sentence in English.
    #[schema(example = "upstream quad9 isn't answering (its circuit breaker is open)")]
    pub text: String,
}

impl Coded {
    /// A sentence without parameters.
    pub fn new(code: &str, text: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            params: BTreeMap::new(),
            text: text.into(),
        }
    }

    /// Adds a parameter.
    #[must_use]
    pub fn with(mut self, key: &str, value: impl Into<CodedParam>) -> Self {
        self.params.insert(key.to_owned(), value.into());
        self
    }
}

/// One parameter of a [`Coded`] sentence: a whole number, a number, or a text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum CodedParam {
    Int(i64),
    Num(f64),
    Text(String),
}

impl From<i64> for CodedParam {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<u64> for CodedParam {
    fn from(v: u64) -> Self {
        Self::Int(i64::try_from(v).unwrap_or(i64::MAX))
    }
}

impl From<u32> for CodedParam {
    fn from(v: u32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f64> for CodedParam {
    fn from(v: f64) -> Self {
        Self::Num(v)
    }
}

impl From<&str> for CodedParam {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}

impl From<String> for CodedParam {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}

/// REQ: OBS-040 — the Service health overview over one range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthOverview {
    /// When it was worked out (RFC 3339). Answers are kept 10 s, so it can be that old.
    pub generated_at: String,
    pub generated_unix_seconds: u64,
    /// `1h`, `6h`, `24h`, or `7d`.
    #[schema(example = "6h")]
    pub range: String,
    /// `full`.
    #[schema(example = "full")]
    pub detail: String,
    /// The first bucket's start and the end of the last (Unix seconds). The last bucket holds
    /// now and is still filling.
    pub from_unix_seconds: u64,
    pub to_unix_seconds: u64,
    pub step_seconds: u64,
    /// Each bucket's start, Unix seconds (`full` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub times: Vec<u64>,
    /// The first bucket any node has data for, when that is after `fromUnixSeconds` (a new
    /// install, or history kept for less than the range): draw nothing before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collecting_since_unix_seconds: Option<u64>,
    pub status: OverviewStatus,
    pub signals: OverviewSignals,
    /// The series over the range (`full` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<OverviewSeries>,
    /// Every node, this node first, then the primary, then by name (`full` only; at most 32).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<NodeRow>,
    /// Nodes past the 32-row cap, left out of `nodes`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub nodes_omitted: u32,
    /// Every upstream by name, busiest first (`full` only; at most 16, the rest summed into one
    /// row named `other`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstreams: Vec<UpstreamRow>,
    /// What changed in the range, newest first: the change markers (at most 50).
    pub events: Vec<OverviewEvent>,
    /// The slow-moving supporting checks (`full` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<OverviewCheck>,
    /// Nodes whose part of the read is missing, and why. What heartbeats say about them (DNS
    /// answering or not) is still in `nodes`: their history is what's missing.
    pub missing_nodes: Vec<MissingNode>,
    /// A summary left something out to stay within 4 KB (the oldest events first, then the
    /// least serious reasons). Carried to `HealthSummary`: a full answer never has it.
    #[serde(skip)]
    pub truncated: bool,
}

// serde's `skip_serializing_if` takes a reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// REQ: OBS-040, OBS-015 — the verdict: OBS-015's level and reasons, put in one sentence.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewStatus {
    /// `healthy`, `degraded`, or `severe`: the OBS-015 level, the same as
    /// `GET /api/v1/system/health` gives for the same nodes.
    #[schema(example = "degraded")]
    pub level: String,
    /// One sentence: the most serious reason, or `all_healthy`.
    pub headline: Coded,
    /// Up to two more reasons after the headline, in order (`full` only: a summary says each
    /// thing once, and `reasons` has them all).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detail: Vec<Coded>,
    /// The newest problem in the range that has since cleared, judged with OBS-015's own
    /// thresholds from the stored minutes or from the change markers (absent when there was
    /// none, or while one is still on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier: Option<OverviewIncident>,
    /// Every OBS-015 reason, the most serious first, each with its node and where to look.
    pub reasons: Vec<HealthReason>,
    /// Nodes in maintenance: left out of the level until their window ends.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maintenance: Vec<NodeMaintenance>,
}

/// A problem that started and cleared within the range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewIncident {
    /// `degraded` or `severe`.
    pub level: String,
    pub from_unix_seconds: u64,
    pub to_unix_seconds: u64,
    pub text: Coded,
}

/// REQ: OBS-040 — the five signals at a glance. Each level comes from OBS-015 or `[slo]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewSignals {
    pub resolution: ResolutionSignal,
    pub latency: LatencySignal,
    pub nodes: NodesSignal,
    pub upstreams: UpstreamsSignal,
    pub clients: ClientsSignal,
}

/// Resolution over the last 5 minutes, every node together.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResolutionSignal {
    /// OBS-015's SERVFAIL thresholds (degraded from 5 %, severe from 25 %, judged once there
    /// are `minAnswers`) over the same 5 minutes, with answers served stale counted against it;
    /// at least `degraded` while the availability objective burns its budget fast
    /// (`slo_burn`).
    #[schema(example = "healthy")]
    pub level: String,
    pub window_seconds: u64,
    /// Queries in the window (OBS-015's denominator).
    pub queries: u64,
    /// Below this many queries the share isn't judged (the level stays healthy).
    pub min_queries: u64,
    /// Queries answered neither SERVFAIL nor stale, percent (null without queries).
    pub success_pct: Option<f64>,
    pub servfail_pct: Option<f64>,
    pub stale_pct: Option<f64>,
    /// `[slo] availability_target`, percent (null when `[slo]` is off).
    pub target_pct: Option<f64>,
    /// The availability objective spends its error budget fast (an `slo_burn` reason).
    pub burning: bool,
}

/// Latency over the last 5 minutes, every node together.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LatencySignal {
    /// `degraded` while the latency objective burns its budget fast (`slo_burn`), else
    /// `healthy`: no threshold of its own.
    #[schema(example = "healthy")]
    pub level: String,
    pub window_seconds: u64,
    /// Estimates (show them with "≈"): the upper edge of the latency bucket the percentile
    /// falls in (buckets end at 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 25, 50, 100, 250, 500 ms
    /// and 1, 2.5, 5 s), so the true value is at or below it; 5000 means 5 s or more. Null
    /// without answers.
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    /// Answers slower than `targetMs`, percent: exact, counted per answer.
    pub slow_pct: Option<f64>,
    /// `[slo] latency_ms` and `latency_target` (null when `[slo]` is off).
    pub target_ms: Option<u32>,
    pub target_pct: Option<f64>,
    /// The latency objective spends its error budget fast (an `slo_burn` reason).
    pub burning: bool,
}

/// Whether the nodes answer DNS, from their own checks carried by heartbeats.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodesSignal {
    /// The worst level among the OBS-015 reasons about nodes answering (`node_down`,
    /// `not_serving`, `probe_failing`): not worked out from the rows, so the two can differ
    /// (`node_down` also fires for a member only the registry knows, which another node hears
    /// and whose row says `answering`): show both.
    #[schema(example = "healthy")]
    pub level: String,
    /// Nodes that answer DNS (witnesses don't, and aren't counted).
    pub total: u32,
    /// Heard from, ready, and their own listener probes pass.
    pub answering: u32,
    /// Heard from, and saying they can't answer (not ready, or their listener probes fail).
    pub not_answering: u32,
    /// Not heard from by any node that could be asked: nothing says whether they answer DNS.
    pub unreachable: u32,
    /// Linked to this node but not heard from here, heard by another node: a link problem,
    /// not a node problem.
    pub no_contact: u32,
    pub maintenance: u32,
}

/// Whether the upstreams serve, by their circuit breakers on every node.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamsSignal {
    /// The worst level among the OBS-015 reasons about upstreams (`upstream_down`,
    /// `upstream_group_down`, `group_on_backup`).
    #[schema(example = "healthy")]
    pub level: String,
    pub total: u32,
    /// Closed on every node that reported it.
    pub healthy: u32,
    /// Open or half-open (benched or probing) on at least one node.
    pub benched: u32,
}

/// REQ: OBS-041 — distinct clients. Informational: no level.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)] // independent API response flags
pub struct ClientsSignal {
    /// Distinct clients over time can be shown. False at query-log privacy level 2 and above
    /// (no client is kept), or where nothing is recorded yet: `note` says which.
    pub available: bool,
    /// Distinct clients in the last closed 5-minute slot, every node together (null when not
    /// available or when the newest recorded slot is older than three 5-minute slots). An
    /// estimate (standard error at most 3.25 %); present as "about N" past a dozen or so.
    pub active: Option<u64>,
    /// The most in any slot of the range.
    pub peak: Option<u64>,
    /// A node's per-client table reached its 4,096-client cap and refused a client in a slot of
    /// the range.
    pub saturated: bool,
    /// Client addresses look masked on some node (a forwarder, a NAT, or a Kubernetes node in
    /// front): the counts are addresses, not devices.
    pub masked: bool,
    /// REQ: OBS-041 (ADR-227) — width of each client-count window in seconds: `300` (5-minute
    /// slots) for 1 h, 6 h, and 24 h; `3600` (hour counts) for 7 d.
    #[serde(default)]
    pub window_seconds: u64,
    /// REQ: OBS-041 (ADR-227) — true when `active` or `peak` is a lower bound ("at least N")
    /// rather than an estimate of the full union (e.g. a capped, partial, or lossy slot, a
    /// missing node or older peer, thinned sets, count-only summary merge, mixed keys, or 7 days
    /// with two or more nodes).
    #[serde(default)]
    pub or_more: bool,
    /// Why the count is missing, partial, masked, or a lower bound, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<Coded>,
}

/// REQ: OBS-040 — the series over the range, one value per bucket of `times`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewSeries {
    /// Answers (queries less those dropped or held back by a drill), every node together; null
    /// before any node has data.
    pub answers: Vec<Option<u64>>,
    /// SERVFAIL answers.
    pub servfail: Vec<Option<u64>>,
    /// Answers served stale because the upstreams failed or were slow (RFC 8767).
    pub stale: Vec<Option<u64>>,
    /// SERVFAIL answers split by what can be told apart from what is stored: `upstream` (an
    /// upstream answered SERVFAIL and it was passed on), `resolver` (this resolver's own: no
    /// upstream answered in time, the answer failed DNSSEC validation, the resolver was
    /// overloaded, or the answer was unusable; not split further yet), and `other` (from the
    /// cache, or stored by builds that didn't split them).
    pub servfail_causes: Vec<CauseSeries>,
    /// Latency percentiles of the bucket's answers, estimated as in `signals.latency` (null
    /// without answers).
    pub p50_ms: Vec<Option<f64>>,
    pub p95_ms: Vec<Option<f64>>,
    pub p99_ms: Vec<Option<f64>>,
    /// REQ: OBS-041 (ADR-227) — distinct clients per bucket (an estimate, standard error at most
    /// 3.25 %): merged across nodes without counting a device twice for ranges of 24 hours or
    /// less (5-minute slots, repeated across the 5 one-minute buckets of a 1-hour view); over
    /// 7 days, hour counts (a lower bound with two or more nodes). Null where nothing is recorded
    /// or for the open slot (see `signals.clients`).
    pub clients: Vec<Option<u64>>,
    /// REQ: OBS-041 (ADR-227) — parallel to `clients`: true where that bucket's count is a lower
    /// bound ("at least N") rather than an estimate of the full union.
    #[serde(default)]
    pub clients_or_more: Vec<bool>,
}

/// One SERVFAIL cause over the range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CauseSeries {
    /// `upstream`, `resolver`, or `other` (see `servfailCauses`).
    #[schema(example = "resolver")]
    pub cause: String,
    /// One per bucket; null before any node has data, as `answers`.
    pub counts: Vec<Option<u64>>,
}

/// REQ: OBS-040, OBS-042 — one node. Whether it answers DNS comes from its own checks, carried
/// by heartbeats; whether its history could be read is separate (`history`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeRow {
    /// Its node ID (`local` for a standalone node).
    pub id: String,
    /// Its pod, else its site, else its ID: as every other page names it. This label is also
    /// how an event's `node`, a reason's `node`, `missingNodes[].node`, and `observer` name a
    /// node: join on `name`, not on `id`. Two nodes of one site that have no pod name share it.
    pub name: String,
    /// `primary`, `replica`, `resolver` (a Kubernetes resolver pod), `witness` (votes only), or
    /// `standalone`.
    #[schema(example = "replica")]
    pub role: String,
    pub site: String,
    pub version: String,
    /// It runs another version than the primary.
    pub version_differs: bool,
    /// The node answering this request.
    pub this_node: bool,
    /// `answering` (heard from, ready, its own probes pass), `not_answering` (heard from, and
    /// it says it can't: not ready, or its listener probes fail), `unreachable` (no node that
    /// could be asked hears it: nothing says whether it answers DNS), `no_contact` (linked to
    /// this node and not heard here, heard by another), `maintenance`, `reachable` (a witness
    /// that is heard), or `left` (a resolver pod that went away). Reachability alone never
    /// makes `not_answering`.
    #[schema(example = "answering")]
    pub state: String,
    /// `heard` (see `observer`), `partial` (linked to this node and not heard here, heard by
    /// another), or `silent` (by none that answered). A member this node has no link to by
    /// design (known from the registry only) isn't judged by this node: another's observation
    /// counts.
    #[schema(example = "heard")]
    pub contact: String,
    /// Whose observation `contact` and `state` come from: this node (it hears it, or its part
    /// of the read arrived over this node's link), or the node that heard it most recently;
    /// absent when no node that answered hears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer: Option<String>,
    /// Since the freshest heartbeat any node had from it; 0 for this node, and for a node whose
    /// part of the read arrived (that shows it answered just now, whatever its last heartbeat's
    /// age).
    pub seen_ago_seconds: Option<u64>,
    /// What its last heartbeat said: answers in the last minute, its listener probes failing,
    /// ready to serve.
    pub answers_last_minute: Option<u64>,
    pub probe_failing: Option<bool>,
    pub ready: Option<bool>,
    /// Answers per second over the last minute.
    pub qps_now: Option<f64>,
    /// How long it has been behind the primary's configuration, and by how many versions.
    pub lag_seconds: Option<u64>,
    pub config_lag: u64,
    /// Why its last attempt to take the primary's configuration failed, until one works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_error: Option<Coded>,
    /// Restarts after a run that didn't stop cleanly, in the last hour (from its own change
    /// markers; null when its part didn't answer).
    pub restarts_unclean_1h: Option<u32>,
    /// Where its main cluster link goes: not available yet (always null).
    pub link: Option<String>,
    /// `ok`, `missing` (its part of the read didn't arrive), `older_version` (it runs a build
    /// without this read: no history), `unavailable` (its history store fails: see
    /// `historyNote`), or `none` (a witness keeps no history).
    #[schema(example = "ok")]
    pub history: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_note: Option<Coded>,
    /// Answers per second, one per bucket (`full` only; null where it has no data).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qps: Vec<Option<f64>>,
    /// Its state over the range, oldest first, from the change markers that record it (empty
    /// until such markers exist in the range).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<NodeRun>,
}

/// One stretch of a node's state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeRun {
    pub from_unix_seconds: u64,
    pub to_unix_seconds: u64,
    /// A [`NodeRow`] `state`.
    pub state: String,
}

/// REQ: OBS-040 — one upstream, by its configured name, every node together.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamRow {
    /// Its configured name (never its address or URL); `other` for the row past the cap (see
    /// `folded`).
    #[schema(example = "quad9")]
    pub name: String,
    /// `udp`, `tcp`, `dot`, `doh`, `doh3`, `doq`, `dnscrypt`, `recursive`, `unix`, `exec`, or
    /// `other`.
    #[schema(example = "dot")]
    pub transport: String,
    pub groups: Vec<String>,
    /// Its worst circuit breaker over the nodes: `closed`, `half_open` (probing), `open`
    /// (benched), or `unknown` (no node is configured with it any more).
    #[schema(example = "closed")]
    pub breaker: String,
    /// Some node is configured with it. False: it answered within the range and was removed
    /// since (it isn't counted in `signals.upstreams`).
    pub configured: bool,
    /// The quietest upstreams past a cap, summed: not one upstream. An upstream really named
    /// `other` is a row of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub folded: bool,
    /// The nodes where it isn't `closed`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub benched_on: Vec<String>,
    /// Answers it was asked for, per bucket. Three states: left out when a node that counted it
    /// didn't send its answers per bucket (each node sends them for its 8 busiest upstreams;
    /// `answersTotal` still holds every answer); an array with null in a bucket no node has
    /// data for (a real 0 is a number); an array of nothing but null when it had no answers in
    /// the range. Draw nothing for the first and the last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Option<u64>>,
    /// Answers it was asked for over the range.
    pub answers_total: u64,
    /// Its share of the answers an upstream was asked for, percent.
    pub share_pct: Option<f64>,
    /// Of the answers it was asked for, those that weren't SERVFAIL, percent.
    pub success_pct: Option<f64>,
    /// The 95th percentile of the answers it gave, estimated as in `signals.latency`.
    pub p95_ms: Option<f64>,
}

/// REQ: OBS-040, OBS-033 — one change in the range.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewEvent {
    /// When, RFC 3339, and Unix milliseconds.
    pub t: String,
    pub t_unix_ms: u64,
    /// The change marker's kind (`config.applied`, `upstream.breaker`, ...).
    #[schema(example = "upstream.breaker")]
    pub kind: String,
    /// `info`, `healthy` (something recovered), `degraded`, or `severe`.
    #[schema(example = "degraded")]
    pub level: String,
    pub text: Coded,
    /// The node it happened on, by its label (see `NodeRow.name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Where the web UI shows more: always a `#/…` path (anything else is left out).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
}

/// REQ: OBS-045 (ADR-225) — one change in a summary: its kind, level, node, time, and English
/// sentence, and nothing else (a summary says each thing once and fits 4 KB).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SummaryEvent {
    /// When, Unix milliseconds: work out "ago" from the answer's `generatedUnixSeconds`.
    pub t_unix_ms: u64,
    /// The change marker's kind (`config.applied`, `upstream.breaker`, ...).
    #[schema(example = "upstream.breaker")]
    pub kind: String,
    /// `info`, `healthy` (something recovered), `degraded`, or `severe`.
    #[schema(example = "degraded")]
    pub level: String,
    /// The sentence in English.
    pub text: SummaryText,
    /// The node it happened on, by its label (see `NodeRow.name` of the full answer).
    pub node: String,
}

/// A summary event's sentence: its English words only (no code, and no parameters).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SummaryText {
    #[schema(example = "upstream quad9 isn't answering (its circuit breaker is open)")]
    pub text: String,
}

/// REQ: OBS-045 (ADR-225) — the overview with `detail=summary`, at most 4 KB as JSON: what the MCP
/// tool `health_overview` reads. The verdict, the signals, the nodes whose part is missing, and
/// the 10 newest changes as plain sentences. No series, node rows, upstream rows, or checks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct HealthSummary {
    /// When it was worked out (RFC 3339). Answers are kept 10 s, so it can be that old.
    pub generated_at: String,
    pub generated_unix_seconds: u64,
    /// `1h`, `6h`, `24h`, or `7d`.
    #[schema(example = "6h")]
    pub range: String,
    /// `summary`.
    #[schema(example = "summary")]
    pub detail: String,
    /// The first bucket's start and the end of the last (Unix seconds).
    pub from_unix_seconds: u64,
    pub to_unix_seconds: u64,
    pub step_seconds: u64,
    pub status: OverviewStatus,
    pub signals: OverviewSignals,
    /// The 10 newest changes, newest first.
    pub events: Vec<SummaryEvent>,
    /// Nodes whose part of the read is missing, and why.
    pub missing_nodes: Vec<MissingNode>,
    /// Something was left out to stay within 4 KB (the oldest events first, then the least
    /// serious reasons).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl From<&HealthOverview> for HealthSummary {
    fn from(o: &HealthOverview) -> Self {
        Self {
            generated_at: o.generated_at.clone(),
            generated_unix_seconds: o.generated_unix_seconds,
            range: o.range.clone(),
            detail: o.detail.clone(),
            from_unix_seconds: o.from_unix_seconds,
            to_unix_seconds: o.to_unix_seconds,
            step_seconds: o.step_seconds,
            status: o.status.clone(),
            signals: o.signals.clone(),
            events: o
                .events
                .iter()
                .map(|e| SummaryEvent {
                    t_unix_ms: e.t_unix_ms,
                    kind: e.kind.clone(),
                    level: e.level.clone(),
                    text: SummaryText {
                        text: e.text.text.clone(),
                    },
                    node: e.node.clone().unwrap_or_default(),
                })
                .collect(),
            missing_nodes: o.missing_nodes.clone(),
            truncated: o.truncated,
        }
    }
}

/// What `GET /api/v1/health/overview` answers: the overview, or with `detail=summary` the
/// summary. Both are serialized from their own types (`Answer::of`); this names the choice for
/// the schema.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(untagged)]
pub enum OverviewAnswer {
    Full(Box<HealthOverview>),
    Summary(Box<HealthSummary>),
}

/// REQ: OBS-040 — one supporting check, only where a source exists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverviewCheck {
    /// `certificates`, `blocklists`, `storage`, `listeners`, `telemetry`, `alerts`, `config`,
    /// `clocks`, or `kubernetes`.
    #[schema(example = "certificates")]
    pub key: String,
    /// `healthy`, `degraded`, or `severe` from the OBS-015 reasons the check covers; `info`
    /// when none covers it.
    #[schema(example = "healthy")]
    pub level: String,
    pub value: Coded,
    /// Where the web UI shows more (a `#/…` path).
    #[schema(example = "#/settings?tab=system")]
    pub href: String,
}

/// A node whose part of the read is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MissingNode {
    /// Its pod, site, or ID.
    pub node: String,
    /// `not_connected`, `timeout` (no answer within 2 s), `refused` (this node had too many
    /// cluster reads waiting), `too_large` (its answer was over what a read may hold),
    /// `older_version` (it runs a build without this read), or `error` (anything else: also a
    /// node that refused the request because its clock differs from this node's by more than a
    /// minute, and a part that couldn't be read).
    #[schema(example = "timeout")]
    pub reason: String,
}

/// The Service health overview.
///
/// One read for the Service health page: the OBS-015 level and its reasons in one sentence
/// (`status`), five signals (`signals`: resolution and latency over the last 5 minutes, nodes
/// answering, upstreams serving, distinct clients), and the evidence over `range`: answers,
/// SERVFAIL by cause, served stale, latency percentiles (estimates from the latency buckets),
/// answers per node, answers per upstream, what changed (the change markers), and the slow-moving
/// checks. It adds no health model: every level comes from OBS-015 or `[slo]`. DNS state comes
/// from the nodes' own checks carried by heartbeats, history from storage, and they are kept
/// apart: a node whose part of the read is missing is in `missingNodes` with why, and its row
/// still says whether it answers. Upstreams are named, never addressed. The answer is worked out
/// at most once every 10 s for each range, detail, and scope (`Cache-Control: private,
/// max-age=10`). `detail=summary` is at most 4 KB, in its own shape (`HealthSummary`, whose
/// events are `SummaryEvent`s). An answer that takes longer than 20 s is a 503. Example:
/// `GET /api/v1/health/overview?range=1h&detail=summary`.
#[utoipa::path(get, path = "/api/v1/health/overview", tag = "system", params(OverviewParams),
    responses(
        (status = 200, body = OverviewAnswer, description = "The overview (`HealthOverview`), or with `detail=summary` the summary (`HealthSummary`)."),
        (status = 400, body = Problem, description = "Invalid request: problem+json says which parameter and how to fix it."),
        (status = 503, body = Problem, description = "The overview isn't available on this node, or took longer than 20 s to work out.")))]
pub(crate) async fn health_overview(
    State((b, memo)): State<(Shared, Arc<Memo>)>,
    Query(p): Query<OverviewParams>,
    ext: axum::http::Extensions,
) -> Result<Response, Problem> {
    let range = Range::parse(p.range.as_deref())?;
    let detail = Detail::parse(p.detail.as_deref())?;
    let b = pick(&b, p.scope.as_deref())?;
    // Kept per the nodes the scope resolves to, not per its spelling; keyed by live privacy
    // level too so raising privacy to 2+ never serves a cached level-0 answer (REQ: OBS-041).
    let scope = b.scope_key();
    let privacy = b.qlog_privacy_level();
    let agent = crate::auth::routes::principal(&ext).is_ok_and(|p| p.agent.is_some());
    // REQ: OBS-045, CLU-004 (ADR-225) — worked out once per range, detail, and nodes every 10 s,
    // however many pages, walls, and agents ask at the same time; serialized once, on the
    // blocking thread that worked it out, so a request kept costs a reference count.
    let a = memo
        .get((range, detail, scope, privacy), move |permit| async move {
            // The permit stays with the thread that works it out, even if the callers have
            // given up: a stalled read keeps its place and never piles up another.
            blocking(move || {
                let _place = permit;
                Answer::of(b.health_overview(range, detail)?)
            })
            .await
        })
        .await?;
    let body = if agent {
        a.agent.clone()
    } else {
        a.user.clone()
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/json"),
            (axum::http::header::CACHE_CONTROL, "private, max-age=10"),
        ],
        body,
    )
        .into_response())
}

/// One overview as JSON: as a user reads it, and as an agent does.
#[derive(Debug)]
pub(crate) struct Answer {
    user: Bytes,
    agent: Bytes,
}

impl Answer {
    fn of(mut o: HealthOverview) -> Result<Self, Problem> {
        // A summary is its own type, so its events carry only what a summary has.
        let json = |o: &HealthOverview| {
            let bytes = if o.detail == Detail::Summary.label() {
                serde_json::to_vec(&HealthSummary::from(o))
            } else {
                serde_json::to_vec(o)
            };
            bytes
                .map(Bytes::from)
                .map_err(|e| Problem::internal(format!("the overview doesn't serialize: {e}")))
        };
        let user = json(&o)?;
        // REQ: AGT-009, FLT-004 (ADR-206) — as `GET /system/health`: an agent reads a failing
        // list's reason without the text of a line it quotes, and the sentences made from it.
        for r in &mut o.status.reasons {
            r.summary = crate::config_api::error_without_text(&r.summary);
        }
        let s = &mut o.status;
        for c in std::iter::once(&mut s.headline).chain(s.detail.iter_mut()) {
            c.text = crate::config_api::error_without_text(&c.text);
        }
        Ok(Self {
            user,
            agent: json(&o)?,
        })
    }
}

/// The route, with its own store of recent answers.
pub(crate) fn routes(backend: Shared) -> Router {
    routes_with(backend, Arc::new(Memo::default()))
}

pub(crate) fn routes_with(backend: Shared, memo: Arc<Memo>) -> Router {
    Router::new()
        .route(
            "/api/v1/health/overview",
            axum::routing::get(health_overview),
        )
        .with_state((backend, memo))
}

type MemoKey = (Range, Detail, String, u8);

/// What a computation ends with (`None` while it runs).
type Outcome = Option<Result<Arc<Answer>, Problem>>;

/// One answer being worked out, or kept.
#[derive(Debug)]
struct Slot {
    /// When it was asked for (the oldest goes first when the store is full).
    made: Instant,
    /// When its outcome arrived, set once just before the outcome is sent. An answer is kept from
    /// then; until then the slot is still running, and the limit is what ends that.
    ended: Arc<OnceLock<Instant>>,
    done: tokio::sync::watch::Receiver<Outcome>,
}

impl Slot {
    /// It ended without an answer: with an error, or its task stopped before it said anything.
    /// Either way the next caller tries again.
    fn failed(&self) -> bool {
        match &*self.done.borrow() {
            Some(r) => r.is_err(),
            None => self.done.has_changed().is_err(),
        }
    }

    /// REQ: OBS-045, CLU-004 (ADR-225) — whether the next caller shares this slot: it is still
    /// being worked out (a second read of the same thing would only take the other turn on a
    /// disk that is already slow), or it came in with an answer less than `ttl` ago.
    fn keeps(&self, ttl: Duration) -> bool {
        !self.failed() && self.ended.get().is_none_or(|t| t.elapsed() < ttl)
    }
}

/// REQ: OBS-045, CLU-004 (ADR-225) — recent answers, by range, detail, and the nodes a scope
/// resolves to, each kept [`MEMO_TTL`] from the moment it arrives: the first caller starts
/// working one out and everyone who asks meanwhile waits for that one (a single flight, however
/// long it takes: one still running is never started again), so a page, several walls, and an
/// agent cost one cluster read. The work is detached from the request that started it: a caller
/// that goes away doesn't stop it, and the next caller waits for it instead of starting another.
/// At most [`MAX_COMPUTING`] are worked out at once on a node, whatever the keys, and one that
/// nobody waits for any more is not started; waiting for a turn and working it out take at most
/// [`COMPUTE_LIMIT`] together, then the callers get a 503. At most [`MEMO_SLOTS`] are kept.
#[derive(Debug)]
pub(crate) struct Memo {
    slots: Mutex<HashMap<MemoKey, Arc<Slot>>>,
    computing: Arc<tokio::sync::Semaphore>,
    limit: Duration,
    /// How long an answer is kept once it is in.
    ttl: Duration,
    /// Callers waiting on an answer now (tests count them).
    #[cfg(test)]
    pub(crate) waiting: std::sync::atomic::AtomicUsize,
}

/// The most overviews a node works out at the same time (others wait their turn).
const MAX_COMPUTING: usize = 2;

/// How long one answer may take from the moment it is asked for, its turn included: after that
/// the callers get a 503 (a stalled disk must not hold every caller for ever).
const COMPUTE_LIMIT: Duration = Duration::from_secs(20);

impl Default for Memo {
    fn default() -> Self {
        Self {
            slots: Mutex::default(),
            computing: Arc::new(tokio::sync::Semaphore::new(MAX_COMPUTING)),
            limit: COMPUTE_LIMIT,
            ttl: MEMO_TTL,
            #[cfg(test)]
            waiting: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// REQ: OBS-045, CLU-004 (ADR-225) — one computation, on a task of its own: it waits its turn,
/// works the answer out unless nobody waits for it any more, and says how it ended. `compute`
/// gets the turn's permit and keeps it until the work is really over. At most `limit` for the
/// wait and the work together: then the callers get a 503, and the work (a blocking thread
/// can't be stopped) goes on holding its place.
async fn compute_into<F, Fut>(
    computing: Arc<tokio::sync::Semaphore>,
    limit: Duration,
    tx: tokio::sync::watch::Sender<Outcome>,
    ended: Arc<OnceLock<Instant>>,
    compute: F,
) where
    F: FnOnce(tokio::sync::OwnedSemaphorePermit) -> Fut,
    Fut: std::future::Future<Output = Result<Answer, Problem>>,
{
    let work = async {
        let permit = computing
            .acquire_owned()
            .await
            .map_err(|_| Problem::unavailable("the overview isn't available now"))?;
        // The callers may have gone while it waited for its turn (and the memo let the slot go):
        // a full computation for nobody is work taken from the others.
        if tx.is_closed() {
            return Err(Problem::unavailable(
                "nobody waits for this answer any more",
            ));
        }
        compute(permit).await.map(Arc::new)
    };
    let r = tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(Problem::unavailable(
            "the overview couldn't be worked out in time: try again in a moment",
        ))
    });
    // The answer's age counts from here, and before anyone can see it.
    let _ = ended.set(Instant::now());
    let _ = tx.send(Some(r));
}

impl Memo {
    /// The same, with another limit (tests).
    #[cfg(test)]
    pub(crate) fn with_limit(limit: Duration) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// The same, keeping an answer for another time (tests).
    #[cfg(test)]
    pub(crate) fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            ..Self::default()
        }
    }

    /// The turns not taken now (tests).
    #[cfg(test)]
    pub(crate) fn idle_turns(&self) -> usize {
        self.computing.available_permits()
    }

    /// The answer for `key`: kept, being worked out (wait for it), or worked out now by
    /// `compute` on a task of its own. A failure isn't kept: the next caller tries again.
    pub(crate) async fn get<F, Fut>(&self, key: MemoKey, compute: F) -> Result<Arc<Answer>, Problem>
    where
        F: FnOnce(tokio::sync::OwnedSemaphorePermit) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Answer, Problem>> + Send + 'static,
    {
        let mut done = {
            let mut m = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            m.retain(|_, s| s.keeps(self.ttl));
            if let Some(s) = m.get(&key) {
                s.done.clone()
            } else {
                if m.len() >= MEMO_SLOTS
                    && let Some(oldest) =
                        m.iter().min_by_key(|(_, s)| s.made).map(|(k, _)| k.clone())
                {
                    m.remove(&oldest);
                }
                let (tx, rx) = tokio::sync::watch::channel(None);
                let ended = Arc::new(OnceLock::new());
                m.insert(
                    key,
                    Arc::new(Slot {
                        made: Instant::now(),
                        ended: Arc::clone(&ended),
                        done: rx.clone(),
                    }),
                );
                tokio::spawn(compute_into(
                    Arc::clone(&self.computing),
                    self.limit,
                    tx,
                    ended,
                    compute,
                ));
                rx
            }
        };
        #[cfg(test)]
        self.waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let got = match done.wait_for(Option::is_some).await {
            Ok(r) => r
                .clone()
                .unwrap_or_else(|| Err(Problem::unavailable("the overview isn't available now"))),
            Err(_) => Err(Problem::unavailable(
                "the overview's computation stopped before it finished",
            )),
        };
        #[cfg(test)]
        self.waiting
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        got
    }
}

#[cfg(test)]
#[path = "health_overview_unit.rs"]
mod unit;
