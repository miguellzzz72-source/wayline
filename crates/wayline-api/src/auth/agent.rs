//! Agent principals (REQ: AGT-004, AGT-005, AGT-009; ADR-064).
//!
//! An agent token is an API token with `kind = agent`: fine-grained scopes instead of a role,
//! an optional client-group restriction, and a request rate limit. Agents may use only the
//! routes listed in [`required`] (deny by default), must say why on every change
//! (`X-Wayline-Reason`), and are refused cluster-wide while `[agents] enabled = false`.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};

use axum::http::Method;

use super::{Principal, Role};
use crate::problem::{Code, Problem};

/// Every scope an agent token can hold, with what it allows.
pub const SCOPES: &[(&str, &str)] = &[
    (
        "analytics:read",
        "statistics, top lists, latency, anomalies, explain, cluster status",
    ),
    (
        "querylog:read",
        "the query log and live tail (who asked for what)",
    ),
    (
        "config:read",
        "lists, groups, devices, upstreams, local names, forwarded domains",
    ),
    (
        "config:write:clients",
        "create, rename, regroup, and delete devices",
    ),
    (
        "config:write:records",
        "add, change, and remove local names",
    ),
    ("config:write:forwards", "send domains to other servers"),
    (
        "config:write:rules",
        "allow or block a domain for some devices or groups (quick rules)",
    ),
    (
        "config:write:upstreams",
        "add, change, and remove upstreams and upstream groups",
    ),
    ("config:write:lists", "add, change, and remove filter lists"),
    (
        "config:write:alerts",
        "add, change, test, and remove alert destinations and rules",
    ),
    (
        "config:write:groups",
        "add, change, and remove client groups",
    ),
    // REQ: T8.2, API-002 (ADR-181) — no scope for routers: they hold credentials and say where
    // they're sent, so only an administrator's own sign-in or admin API token writes one (as for
    // a credential file, ADR-179).
    (
        "config:write:ratelimit",
        "change the per-client rate limit, or go back to the config file's",
    ),
    (
        "config:write:anomalies",
        "mute kinds of device anomaly for devices or groups (they stop counting in the badge and alerts)",
    ),
    (
        "config:write:exclusions",
        "change which names and devices are kept out of the query log and analytics",
    ),
    (
        "config:write:simulate",
        "change the change-simulation settings (on/off, bounds, plans simulating by default)",
    ),
    // REQ: API-015 (T48.1)
    (
        "config:write:reverse_dns",
        "turn device names from reverse DNS on or off, and choose which networks are looked up",
    ),
    // REQ: T8.2, API-010, AGT-004 (ADR-248) — the credential of a DHCP host: one route, nothing else.
    (
        "dhcp:push",
        "push the leases of a DHCP server on another host (POST /api/v1/dhcp/leases), and nothing else",
    ),
    ("ops:pause", "pause and resume blocking"),
    ("ops:cache", "flush the cache"),
    (
        "ops:anomalies",
        "acknowledge device anomalies (and take it back)",
    ),
    (
        "ops:maintenance",
        "start and end node maintenance (at most two hours)",
    ),
    (
        "ops:annotate",
        "leave notes on the time charts (change markers)",
    ),
    (
        "ops:drill",
        "start and end failover drills (a node stops answering chosen devices for up to five minutes)",
    ),
    (
        "cluster:admin",
        "promote a node to primary; change the staged-rollout settings; promote or abort a rollout; pin and unpin the cluster",
    ),
    (
        "cluster:upgrade",
        "ask native nodes to install a newer Wayline release or edge build (their update service verifies and installs it, then restarts them)",
    ),
];

/// What an agent token gets when none are named: read-only, without the query log.
pub const DEFAULT_SCOPES: &[&str] = &["analytics:read", "config:read"];

/// REQ: OPS-014, AGT-008 (ADR-182) — scopes an agent API token may hold but an OAuth access
/// token for MCP may not: they are neither advertised (`scopes_supported`) nor taken from an
/// identity provider's token. `cluster:upgrade` makes a root service install a build on the
/// native nodes; it is for a token an admin made for that job (the chart's upgrade hook), not
/// for an assistant signed in through a provider. `dhcp:push` (ADR-248) is the credential of a
/// DHCP host that pushes its leases: machine ingest, no assistant's business either.
pub const NOT_FOR_OAUTH: &[&str] = &["cluster:upgrade", "dhcp:push"];

/// REQ: AGT-008 (ADR-182) — whether an OAuth access token for MCP may carry `scope`.
pub fn oauth_scope(scope: &str) -> bool {
    !NOT_FOR_OAUTH.contains(&scope)
}

/// The role a scope needs from the token's owner (a token never exceeds its owner).
fn scope_role(scope: &str) -> Role {
    if scope == "cluster:admin" || scope == "cluster:upgrade" {
        Role::Admin
    } else if scope.starts_with("config:write:")
        || scope.starts_with("ops:")
        || scope == "dhcp:push"
    {
        Role::Operator
    } else {
        Role::Viewer
    }
}

/// Parses requested scopes: known names only; `config:write:*` means every write area.
pub fn parse_scopes(list: &[String]) -> Result<BTreeSet<String>, Problem> {
    let mut out = BTreeSet::new();
    for s in list {
        let s = s.trim();
        if s == "config:write:*" {
            out.extend(
                SCOPES
                    .iter()
                    .filter(|(n, _)| n.starts_with("config:write:"))
                    .map(|(n, _)| (*n).to_owned()),
            );
        } else if SCOPES.iter().any(|(n, _)| *n == s) {
            out.insert(s.to_owned());
        } else {
            let known: Vec<&str> = SCOPES.iter().map(|(n, _)| *n).collect();
            return Err(Problem::invalid(format!("unknown scope `{s}`"))
                .hint(format!("Scopes: {}.", known.join(", "))));
        }
    }
    if out.is_empty() {
        return Err(Problem::invalid("an agent token needs at least one scope"));
    }
    Ok(out)
}

/// The highest role any of `scopes` needs.
pub fn implied_role(scopes: &BTreeSet<String>) -> Role {
    scopes
        .iter()
        .map(|s| scope_role(s))
        .max()
        .unwrap_or(Role::Viewer)
}

/// What a route needs from an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Any agent (its own identity).
    Any,
    Scope(&'static str),
    /// Not for agents: users, tokens, passwords, backups, the audit log.
    Forbidden,
}

/// The scope an agent needs for `method path` (REQ: AGT-004). Deny by default.
#[allow(clippy::too_many_lines)] // one flat table of routes and the scope each needs
pub fn required(method: &Method, path: &str) -> Need {
    let p = path.trim_end_matches('/');
    let read = *method == Method::GET || *method == Method::HEAD;
    let write = *method == Method::PUT || *method == Method::DELETE;
    let under = |prefix: &str| {
        p.strip_prefix(prefix)
            .is_some_and(|r| r.starts_with('/') && r.len() > 1)
    };
    if read {
        match p {
            "/api/v1/auth/me" | "/api/v1/auth/status" | "/mcp" | "/api/v1/plans" => {
                return Need::Any;
            }
            "/api/v1/system/info"
            | "/api/v1/system/health"
            | "/api/v1/system/probes"
            | "/api/v1/system/interfaces"
            | "/api/v1/cluster"
            | "/api/v1/explain"
            | "/api/v1/cache/stats"
            | "/api/v1/cache/lookup"
            | "/api/v1/cache/entries"
            | "/api/v1/blocking"
            // REQ: OBS-033 — change markers.
            | "/api/v1/annotations"
            // REQ: OBS-045 (ADR-225) — the Service health overview: counts, names, levels.
            | "/api/v1/health/overview" => {
                return Need::Scope("analytics:read");
            }
            // REQ: AGT-012 — vqlog reads the query log row by row (by client and name).
            // REQ: OBS-030 — an exemplar's trace ID names one query.
            "/api/v1/queries"
            | "/api/v1/queries/stream"
            | "/api/v1/analytics/vqlog"
            | "/api/v1/stats/latency/exemplars" => {
                return Need::Scope("querylog:read");
            }
            "/api/v1/lists"
            | "/api/v1/presets/lists"
            | "/api/v1/services"
            | "/api/v1/groups"
            | "/api/v1/clients"
            | "/api/v1/upstreams"
            | "/api/v1/records"
            | "/api/v1/zones"
            | "/api/v1/alerts"
            | "/api/v1/forwards"
            | "/api/v1/rules"
            | "/api/v1/config/entries"
            // REQ: API-014 (ADR-268) — the settings made by hand, as a file: the same reading as
            // the entries above, but the route itself needs the operator role (and no group
            // restriction: `group_aware` doesn't list it).
            | "/api/v1/settings/export" => {
                return Need::Scope("config:read");
            }
            // REQ: OBS-034 — a device's names bin by bin reads like its query log.
            _ if timeline_path(p) => return Need::Scope("querylog:read"),
            _ if under("/api/v1/stats") || under("/api/v1/analytics") => {
                return Need::Scope("analytics:read");
            }
            _ if analytics_extra(p) => return Need::Scope("analytics:read"),
            _ => {}
        }
    }
    if write {
        if under("/api/v1/clients") {
            return Need::Scope("config:write:clients");
        }
        if under("/api/v1/records") {
            return Need::Scope("config:write:records");
        }
        if under("/api/v1/forwards") {
            return Need::Scope("config:write:forwards");
        }
        if under("/api/v1/rules") {
            return Need::Scope("config:write:rules");
        }
        // T7.5 (ADR-069)
        if under("/api/v1/upstreams") || under("/api/v1/upstream-groups") {
            return Need::Scope("config:write:upstreams");
        }
        if under("/api/v1/lists") {
            return Need::Scope("config:write:lists");
        }
        // Schedules are group settings (FLT-010, T9.7).
        if under("/api/v1/groups") || under("/api/v1/schedules") {
            return Need::Scope("config:write:groups");
        }
        // REQ: T8.2, API-002 (ADR-181) — not for agents, whatever a token holds (a token an
        // earlier build made may hold `config:write:routers`).
        if under("/api/v1/routers") {
            return Need::Forbidden;
        }
        // REQ: OBS-010 (T9.6)
        if under("/api/v1/alerts") {
            return Need::Scope("config:write:alerts");
        }
        // REQ: OBS-038 (ADR-161) — a mute can hide a compromised device, so it has its own scope.
        if under("/api/v1/anomaly-mutes") {
            return Need::Scope("config:write:anomalies");
        }
        // REQ: DNS-014 (review 01 q1)
        if under("/api/v1/ratelimit") {
            return Need::Scope("config:write:ratelimit");
        }
        // REQ: OBS-022 (T12.1)
        if under("/api/v1/exclusions") {
            return Need::Scope("config:write:exclusions");
        }
        // REQ: OBS-024 (T13.1)
        if under("/api/v1/simulate-settings") {
            return Need::Scope("config:write:simulate");
        }
        // REQ: API-015 (T48.1)
        if under("/api/v1/reverse-dns") {
            return Need::Scope("config:write:reverse_dns");
        }
        // REQ: DNS-001 (ADR-236) — binding DNS listeners to host interfaces is admin-only, not for agents.
        if under("/api/v1/listen-interfaces") {
            return Need::Forbidden;
        }
        // REQ: OPS-004, FLT-004 (ADR-240) — outbound proxy carries update/list traffic and credentials: admin-only.
        if under("/api/v1/outbound-proxy") {
            return Need::Forbidden;
        }
        // REQ: CLU-013 (T13.2) — what every node serves.
        if under("/api/v1/cluster/rollout-settings") {
            return Need::Scope("cluster:admin");
        }
        if *method == Method::DELETE
            && let Some(need) = delete_need(p)
        {
            return need;
        }
    }
    if *method == Method::POST
        && let Some(need) = post_need(p)
    {
        return need;
    }
    Need::Forbidden
}

/// REQ: OBS-034 — `/api/v1/clients/{id}/timeline`.
fn timeline_path(p: &str) -> bool {
    p.strip_prefix("/api/v1/clients/")
        .and_then(|r| r.strip_suffix("/timeline"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Reads under `analytics:read` beyond the plain paths.
fn analytics_extra(p: &str) -> bool {
    // REQ: OBS-025 — what kind of device each address is.
    p == "/api/v1/clients/identities"
        || p.strip_prefix("/api/v1/clients/")
            .and_then(|r| r.strip_suffix("/identity"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        // REQ: CLU-013 — the rollout in progress and the kept versions.
        || p == "/api/v1/cluster/rollout"
        || p == "/api/v1/cluster/versions"
        // REQ: OBS-028 — the node comparison.
        || p == "/api/v1/cluster/compare"
        // REQ: OBS-031 — how a device's queries are spaced.
        || p.strip_prefix("/api/v1/clients/")
            .and_then(|r| r.strip_suffix("/rhythm"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        // REQ: CLU-014 — drill reports, the running drill, and the affinity view.
        || p == "/api/v1/drills"
        || p.strip_prefix("/api/v1/drills/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        || drill_path(p)
        || p == "/api/v1/clients/affinity"
        // REQ: OPS-014 — a node's version and update state.
        || update_path(p)
}

/// REQ: OPS-014 — `/api/v1/nodes/{id}/update`.
fn update_path(p: &str) -> bool {
    p.strip_prefix("/api/v1/nodes/")
        .and_then(|r| r.strip_suffix("/update"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// REQ: CLU-014 — `/api/v1/nodes/{id}/drill`.
fn drill_path(p: &str) -> bool {
    p.strip_prefix("/api/v1/nodes/")
        .and_then(|r| r.strip_suffix("/drill"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// REQ: FLT-004 (ADR-206) — `/api/v1/lists/{name}/<op>`, for `op` `check` or `refresh`.
fn list_now_path(p: &str, op: &str) -> bool {
    p.strip_prefix("/api/v1/lists/")
        .and_then(|r| r.strip_suffix(op))
        .and_then(|r| r.strip_suffix('/'))
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// What a `DELETE` outside the configuration areas needs.
fn delete_need(p: &str) -> Option<Need> {
    // REQ: CLU-013 — unpinning changes what every node serves.
    if p == "/api/v1/cluster/pin" {
        return Some(Need::Scope("cluster:admin"));
    }
    // REQ: CLU-001 (ADR-155) — removing a node changes who is in the cluster.
    if p.strip_prefix("/api/v1/cluster/nodes/")
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    {
        return Some(Need::Scope("cluster:admin"));
    }
    // REQ: CLU-014 — ending a drill early.
    if drill_path(p) {
        return Some(Need::Scope("ops:drill"));
    }
    // REQ: OPS-010 — ending maintenance (starting it is a POST).
    maintenance_path(p).then_some(Need::Scope("ops:maintenance"))
}

/// REQ: OPS-010 — `/api/v1/nodes/{id}/maintenance`.
fn maintenance_path(p: &str) -> bool {
    p.strip_prefix("/api/v1/nodes/")
        .and_then(|r| r.strip_suffix("/maintenance"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// What a `POST` to `p` needs: tests, MCP, and the immediate operations.
fn post_need(p: &str) -> Option<Need> {
    Some(match p {
        // REQ: OPS-010 — maintenance is an immediate op (agents at most two hours).
        _ if maintenance_path(p) => Need::Scope("ops:maintenance"),
        // REQ: OPS-014 — installing a version on a node (admin; never in the default scopes).
        _ if update_path(p) => Need::Scope("cluster:upgrade"),
        // REQ: CLU-014 — a drill (at most five minutes; never in the default scopes).
        _ if drill_path(p) => Need::Scope("ops:drill"),
        _ if p.starts_with("/api/v1/alerts/destinations/") && p.ends_with("/test") => {
            Need::Scope("config:write:alerts")
        }
        // REQ: API-002 (T9.12) — checks need the scope that saves the entry.
        "/api/v1/checks/upstream" => Need::Scope("config:write:upstreams"),
        "/api/v1/checks/list" => Need::Scope("config:write:lists"),
        // REQ: FLT-004, API-002 (ADR-206) — Check now of a configured list changes nothing: the
        // scope of the pre-save check of a list. Refresh now is an operator's button: not for
        // agents, whatever a token holds.
        _ if list_now_path(p, "check") => Need::Scope("config:write:lists"),
        _ if list_now_path(p, "refresh") => Need::Forbidden,
        // MCP: each tool's REST calls are checked on their own (ADR-065).
        "/mcp" => Need::Any,
        // REQ: AGT-004 (T6.13) — flushing the cache is an immediate low-risk op (spec/13 §3).
        "/api/v1/cache/flush" => Need::Scope("ops:cache"),
        // REQ: AGT-004 (T7.1) — pausing blocking is another (at most 60 minutes).
        "/api/v1/blocking/pause" | "/api/v1/blocking/resume" => Need::Scope("ops:pause"),
        // REQ: OBS-014 — acknowledging anomalies is an immediate, reversible op.
        "/api/v1/analytics/anomalies/acknowledge" | "/api/v1/analytics/anomalies/unacknowledge" => {
            Need::Scope("ops:anomalies")
        }
        // REQ: T8.2, API-010 (ADR-248) — a DHCP host's own scope: this route and no other.
        "/api/v1/dhcp/leases" => Need::Scope("dhcp:push"),
        "/api/v1/cluster/promote" => Need::Scope("cluster:admin"),
        // REQ: OBS-033 — a note on the time charts is an immediate, append-only op.
        "/api/v1/annotations" => Need::Scope("ops:annotate"),
        // REQ: CLU-013 — rollouts and pins change what every node serves.
        "/api/v1/cluster/rollout/promote" | "/api/v1/cluster/rollout/abort" => {
            Need::Scope("cluster:admin")
        }
        _ if p
            .strip_prefix("/api/v1/cluster/versions/")
            .and_then(|r| r.strip_suffix("/pin"))
            .is_some_and(|v| !v.is_empty() && !v.contains('/')) =>
        {
            Need::Scope("cluster:admin")
        }
        // REQ: OBS-024 — a simulation reads the query log (and, for a whole configuration,
        // `config:read`: checked by the route).
        "/api/v1/simulate" => Need::Scope("querylog:read"),
        _ => return None,
    })
}

/// Routes a group-restricted agent may use; each of them narrows to the group (ADR-064).
pub fn group_aware(method: &Method, path: &str) -> bool {
    let p = path.trim_end_matches('/');
    let read = *method == Method::GET || *method == Method::HEAD;
    match p {
        "/api/v1/auth/me"
        | "/api/v1/auth/status"
        | "/api/v1/queries"
        | "/api/v1/stats/top"
        | "/api/v1/clients" => read,
        "/mcp" => true,
        _ => {
            (*method == Method::PUT || *method == Method::DELETE)
                && p.strip_prefix("/api/v1/clients/")
                    .is_some_and(|n| !n.is_empty())
        }
    }
}

/// The kill switch and rate limits, updated from `[agents]` on every config change.
#[derive(Debug)]
pub struct Policy {
    enabled: AtomicBool,
    /// REQ: AGT-007 — `[agents] require_approval`: plans wait for an operator.
    require_approval: AtomicBool,
    rate_per_minute: AtomicU32,
    /// Token ID → (requests left, last refill in ms).
    buckets: Mutex<HashMap<String, (f64, u64)>>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            require_approval: AtomicBool::new(false),
            rate_per_minute: AtomicU32::new(120),
            buckets: Mutex::new(HashMap::new()),
        }
    }
}

impl Policy {
    pub fn set(&self, enabled: bool, rate_per_minute: u32) {
        self.enabled.store(enabled, Ordering::Relaxed);
        self.rate_per_minute
            .store(rate_per_minute.max(1), Ordering::Relaxed);
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_require_approval(&self, on: bool) {
        self.require_approval.store(on, Ordering::Relaxed);
    }

    pub fn require_approval(&self) -> bool {
        self.require_approval.load(Ordering::Relaxed)
    }

    /// Takes one request from the token's bucket; `Err(seconds)` to wait when it's empty.
    pub fn take(&self, token: &str, own_rate: Option<u32>, now_ms: u64) -> Result<(), u64> {
        let rate = f64::from(
            own_rate
                .unwrap_or_else(|| self.rate_per_minute.load(Ordering::Relaxed))
                .max(1),
        );
        let mut b = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if b.len() > 10_000 {
            b.clear();
        }
        let (left, last) = b.entry(token.to_owned()).or_insert((rate, now_ms));
        #[allow(clippy::cast_precision_loss)] // milliseconds since the last request
        let refill = now_ms.saturating_sub(*last) as f64 / 60_000.0 * rate;
        *left = (*left + refill).min(rate);
        *last = now_ms;
        if *left >= 1.0 {
            *left -= 1.0;
            Ok(())
        } else {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // small, positive
            let wait = ((1.0 - *left) * 60.0 / rate).ceil() as u64;
            Err(wait.max(1))
        }
    }
}

/// Checks an agent's request (REQ: AGT-004, AGT-009); `Ok` lets it through.
/// `charge_at_ms`: take one request from the token's rate-limit bucket at that time; `None`
/// for the REST calls the MCP server makes for a tool (the `/mcp` request paid).
pub fn check(
    policy: &Policy,
    grant: &super::AgentGrant,
    token_id: &str,
    method: &Method,
    path: &str,
    reason: Option<&str>,
    charge_at_ms: Option<u64>,
) -> Result<(), Problem> {
    if !policy.enabled() {
        return Err(
            Problem::new(Code::Forbidden, "agents are switched off on this cluster")
                .hint("An admin turned them off with [agents] enabled = false."),
        );
    }
    if let Some(now_ms) = charge_at_ms
        && let Err(wait) = policy.take(token_id, grant.rate_per_minute, now_ms)
    {
        return Err(Problem::new(
            Code::RateLimited,
            format!("this agent token is over its request rate; try again in {wait} s"),
        )
        .retry_after(wait));
    }
    match required(method, path) {
        Need::Forbidden => {
            return Err(Problem::new(
                Code::Forbidden,
                format!("agent tokens can't use {method} {path}"),
            )
            .hint("Users, tokens, passwords, backups, and the audit log are for people."));
        }
        Need::Scope(s) if !grant.scopes.contains(s) => {
            return Err(Problem::new(
                Code::Forbidden,
                format!("this needs the `{s}` scope"),
            )
            .hint("Create an agent token with that scope (POST /api/v1/tokens with kind = agent)."));
        }
        Need::Any | Need::Scope(_) => {}
    }
    if let Some(g) = &grant.group
        && !group_aware(method, path)
    {
        return Err(Problem::new(
            Code::Forbidden,
            format!("a token restricted to group `{g}` can't use {method} {path}"),
        )
        .hint("Restricted tokens can read the query log, top lists, and devices, and change devices, for their group."));
    }
    // MCP messages are POSTs, but the tools are read-only (their REST calls are GETs).
    // REQ: OBS-024 — nor does a simulation change anything.
    let changes = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && !matches!(path.trim_end_matches('/'), "/mcp" | "/api/v1/simulate");
    if changes && reason.is_none_or(|r| r.trim().is_empty()) {
        return Err(
            Problem::invalid("agents must say why they change something").hint(
                "Send the reason in the X-Wayline-Reason header; it goes into the audit log.",
            ),
        );
    }
    Ok(())
}

/// REQ: AGT-004, FLT-013 (ADR-183) — whether the caller may read the devices (`GET /api/v1/clients`,
/// which shows the MACs in their keys), and so the MAC addresses the nodes see: a signed-in person
/// or an API token of any role does; an agent token only with the scope that route needs and not
/// restricted to a client group; a display session never does. Anything that names a MAC the
/// caller didn't give (explain's `client.mac`, an identity's `recognition.mac`) is for them alone.
pub(crate) fn may_read_clients(p: &Principal) -> bool {
    if p.display.is_some() {
        return false;
    }
    match &p.agent {
        None => true,
        Some(g) => {
            g.group.is_none()
                && matches!(
                    required(&Method::GET, "/api/v1/clients"),
                    Need::Scope(s) if g.scopes.contains(s)
                )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(scopes: &[&str], group: Option<&str>) -> super::super::AgentGrant {
        super::super::AgentGrant {
            token_name: "helper".into(),
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            group: group.map(str::to_owned),
            rate_per_minute: None,
            client: None,
        }
    }

    // REQ: AGT-004 — routes map to scopes; everything else is refused (deny by default).
    #[test]
    fn agt_004_scope_map_denies_by_default() {
        use Need::{Any, Forbidden, Scope};
        let g = Method::GET;
        assert_eq!(
            required(&g, "/api/v1/stats/summary"),
            Scope("analytics:read")
        );
        assert_eq!(required(&g, "/api/v1/queries"), Scope("querylog:read"));
        // REQ: AGT-012 — vqlog reads the query log.
        assert_eq!(
            required(&g, "/api/v1/analytics/vqlog"),
            Scope("querylog:read")
        );
        assert_eq!(required(&g, "/api/v1/clients"), Scope("config:read"));
        assert_eq!(
            required(&Method::PUT, "/api/v1/clients/tv"),
            Scope("config:write:clients")
        );
        assert_eq!(
            required(&Method::DELETE, "/api/v1/records/nas.lan"),
            Scope("config:write:records")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/cluster/promote"),
            Scope("cluster:admin")
        );
        assert_eq!(
            required(&Method::DELETE, "/api/v1/cluster/nodes/3f9c2a1b7d0e4c55"),
            Scope("cluster:admin")
        );
        assert_eq!(required(&g, "/api/v1/auth/me"), Any);
        for (m, p) in [
            (Method::GET, "/api/v1/users"),
            (Method::POST, "/api/v1/tokens"),
            (Method::GET, "/api/v1/tokens"),
            (Method::GET, "/api/v1/backup"),
            // REQ: OPS-011 (ADR-156) — a support package reads logs and state: for people.
            (Method::POST, "/api/v1/system/support-package"),
            (Method::GET, "/api/v1/system/support-package/abc/map"),
            (Method::GET, "/api/v1/audit"),
            (Method::POST, "/api/v1/auth/password"),
            (Method::PUT, "/api/v1/clients"),
            (Method::GET, "/api/v1/stats"),
            (Method::GET, "/api/v1/something-new"),
        ] {
            assert_eq!(required(&m, p), Forbidden, "{m} {p}");
        }
    }

    /// REQ: AGT-004 (T6.12) — quick rules: reading needs `config:read`, changing needs
    /// `config:write:rules`.
    #[test]
    fn agt_004_quick_rule_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        assert_eq!(
            required(&Method::GET, "/api/v1/rules"),
            Scope("config:read")
        );
        assert_eq!(
            required(&Method::PUT, "/api/v1/rules/r1"),
            Scope("config:write:rules")
        );
        assert_eq!(
            required(&Method::DELETE, "/api/v1/rules/r1"),
            Scope("config:write:rules")
        );
        assert_eq!(required(&Method::PUT, "/api/v1/rules"), Forbidden);
    }

    /// REQ: API-014, AGT-004 (ADR-268) — the settings export is read with `config:read` and no
    /// other scope, by GET only; nothing else on the path is mapped (so the narrow scopes, the lease
    /// push and the upgrade, don't reach it), and a token restricted to a group is refused.
    #[test]
    fn api_014_the_settings_export_needs_config_read_and_a_get() {
        use Need::{Forbidden, Scope};
        assert_eq!(
            required(&Method::GET, "/api/v1/settings/export"),
            Scope("config:read")
        );
        assert_eq!(
            required(&Method::GET, "/api/v1/settings/export/"),
            Scope("config:read")
        );
        for m in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            assert_eq!(required(&m, "/api/v1/settings/export"), Forbidden, "{m}");
        }
        for p in [
            "/api/v1/settings",
            "/api/v1/settings/import",
            "/api/v1/settings/export/all",
        ] {
            assert_eq!(required(&Method::GET, p), Forbidden, "{p}");
            assert_eq!(required(&Method::POST, p), Forbidden, "{p}");
        }
        assert!(
            !group_aware(&Method::GET, "/api/v1/settings/export"),
            "a token restricted to a group can't export every device"
        );
    }

    /// REQ: T8.2, API-010, AGT-004 (ADR-248) — the lease push has a scope of its own, `dhcp:push`:
    /// an operator-level scope (a viewer can't make the token), not part of `config:write:*`, not
    /// a default, and not for an OAuth sign-in for MCP. Reading the leases maps to nothing.
    #[test]
    fn agt_004_the_lease_push_needs_its_own_scope() {
        assert_eq!(
            required(&Method::POST, "/api/v1/dhcp/leases"),
            Need::Scope("dhcp:push")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/dhcp/leases/"),
            Need::Scope("dhcp:push")
        );
        // (Reading the leases isn't mapped either, today.)
        for m in [Method::GET, Method::PUT, Method::DELETE, Method::PATCH] {
            assert_eq!(required(&m, "/api/v1/dhcp/leases"), Need::Forbidden, "{m}");
        }
        let scopes = parse_scopes(&["dhcp:push".into()]).unwrap();
        assert_eq!(implied_role(&scopes), Role::Operator);
        assert!(!DEFAULT_SCOPES.contains(&"dhcp:push"));
        assert!(
            !parse_scopes(&["config:write:*".into()])
                .unwrap()
                .contains("dhcp:push"),
            "config:write:* is the write areas, not the push"
        );
        assert!(!oauth_scope("dhcp:push"));
        assert!(SCOPES.iter().any(|(n, _)| *n == "dhcp:push"));
    }

    /// REQ: T8.2, API-010, AGT-004 (ADR-248) — each way in is refused: another scope, a switched-off
    /// agent policy, a token restricted to a group, a push with no reason.
    #[test]
    fn agt_004_the_lease_push_is_refused_without_the_scope_or_a_reason() {
        let policy = Policy::default();
        let push = |g: &super::super::AgentGrant, why: Option<&str>| {
            check(
                &policy,
                g,
                "tok",
                &Method::POST,
                "/api/v1/dhcp/leases",
                why,
                None,
            )
        };
        assert!(push(&grant(&["dhcp:push"], None), Some("lease event")).is_ok());
        let other = grant(
            &[
                "analytics:read",
                "config:read",
                "config:write:clients",
                "ops:cache",
                "cluster:admin",
                "cluster:upgrade",
            ],
            None,
        );
        let e = push(&other, Some("lease event")).unwrap_err();
        assert!(format!("{e:?}").contains("dhcp:push"), "{e:?}");
        let e = push(&grant(&["dhcp:push"], Some("kids")), Some("lease event")).unwrap_err();
        assert!(format!("{e:?}").contains("restricted to group"), "{e:?}");
        let e = push(&grant(&["dhcp:push"], None), None).unwrap_err();
        assert!(format!("{e:?}").contains("say why"), "{e:?}");
        let e = push(&grant(&["dhcp:push"], None), Some("  ")).unwrap_err();
        assert!(format!("{e:?}").contains("say why"), "{e:?}");
        policy.set(false, 120);
        let e = push(&grant(&["dhcp:push"], None), Some("lease event")).unwrap_err();
        assert!(format!("{e:?}").contains("switched off"), "{e:?}");
    }

    /// REQ: T8.2, API-010, AGT-004 (ADR-248) — a token that holds only `dhcp:push` is refused on
    /// every other route of the API: the whole OpenAPI document is walked (every path and method),
    /// with each parameter filled in, and the push is the only route that takes it (besides the
    /// two that every agent may read, who it is). Neither MCP tool nor REST call behind one needs it.
    #[test]
    fn agt_004_the_dhcp_push_scope_allows_nothing_else() {
        use utoipa::OpenApi;
        let doc = serde_json::to_value(crate::ApiDoc::openapi()).unwrap();
        let g = grant(&["dhcp:push"], None);
        let policy = Policy::default();
        let (mut walked, mut allowed) = (0, Vec::new());
        for (path, item) in doc["paths"].as_object().unwrap() {
            let concrete = path
                .split('/')
                .map(|seg| if seg.starts_with('{') { "x" } else { seg })
                .collect::<Vec<_>>()
                .join("/");
            for verb in item.as_object().unwrap().keys() {
                let method = match verb.as_str() {
                    "get" => Method::GET,
                    "head" => Method::HEAD,
                    "post" => Method::POST,
                    "put" => Method::PUT,
                    "delete" => Method::DELETE,
                    "patch" => Method::PATCH,
                    _ => continue,
                };
                walked += 1;
                if required(&method, &concrete) == Need::Any {
                    continue;
                }
                if check(&policy, &g, "tok", &method, &concrete, Some("why"), None).is_ok() {
                    allowed.push(format!("{method} {path}"));
                }
            }
        }
        assert!(walked > 150, "the document lists the routes: {walked}");
        assert_eq!(allowed, ["POST /api/v1/dhcp/leases"]);
        // And the MCP endpoint itself is open to any agent, but no tool's REST call is: a tool
        // reads or plans through the paths above, none of which the scope allows.
        assert_eq!(required(&Method::POST, "/mcp"), Need::Any);
    }

    /// REQ: AGT-004 (T6.13) — looking at the cache is analytics; flushing needs `ops:cache`.
    #[test]
    fn agt_004_cache_routes_need_their_scope() {
        use Need::Scope;
        assert_eq!(
            required(&Method::GET, "/api/v1/cache/stats"),
            Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::GET, "/api/v1/cache/lookup"),
            Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/cache/flush"),
            Scope("ops:cache")
        );
        // T7.1 — pausing blocking needs ops:pause; reading it is analytics.
        assert_eq!(
            required(&Method::POST, "/api/v1/blocking/pause"),
            Scope("ops:pause")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/blocking/resume"),
            Scope("ops:pause")
        );
        assert_eq!(
            required(&Method::GET, "/api/v1/blocking"),
            Scope("analytics:read")
        );
        // T6.15 — the top entries are analytics too.
        assert_eq!(
            required(&Method::GET, "/api/v1/cache/entries"),
            Scope("analytics:read")
        );
    }

    /// REQ: OBS-014, OBS-015, AGT-004 — acknowledging anomalies needs `ops:anomalies`;
    /// reading health and anomalies is analytics.
    #[test]
    fn obs_014_anomaly_and_health_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        for p in [
            "/api/v1/analytics/anomalies/acknowledge",
            "/api/v1/analytics/anomalies/unacknowledge",
        ] {
            assert_eq!(required(&Method::POST, p), Scope("ops:anomalies"), "{p}");
        }
        assert_eq!(
            required(&Method::GET, "/api/v1/analytics/anomalies"),
            Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::GET, "/api/v1/system/health"),
            Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/analytics/anomalies"),
            Forbidden
        );
        assert_eq!(
            implied_role(&parse_scopes(&["ops:anomalies".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: OPS-010, AGT-004 — starting and ending maintenance need `ops:maintenance` (an
    /// operator scope); other paths under `/nodes` stay forbidden.
    #[test]
    fn ops_010_maintenance_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        for m in [Method::POST, Method::DELETE] {
            assert_eq!(
                required(&m, "/api/v1/nodes/local/maintenance"),
                Scope("ops:maintenance"),
                "{m}"
            );
            assert_eq!(
                required(&m, "/api/v1/nodes/pi/maintenance"),
                Scope("ops:maintenance")
            );
        }
        for (m, p) in [
            (Method::PUT, "/api/v1/nodes/pi/maintenance"),
            (Method::POST, "/api/v1/nodes//maintenance"),
            (Method::POST, "/api/v1/nodes/a/b/maintenance"),
            (Method::DELETE, "/api/v1/nodes/pi"),
        ] {
            assert_eq!(required(&m, p), Forbidden, "{m} {p}");
        }
        assert_eq!(
            implied_role(&parse_scopes(&["ops:maintenance".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: OPS-014, AGT-004 — asking a node to install a version needs `cluster:upgrade` (an
    /// admin scope, and nothing else grants it); reading its update state is analytics.
    #[test]
    fn ops_014_update_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        for node in ["local", "dns-02", "4846e5a9974bc21c"] {
            let p = format!("/api/v1/nodes/{node}/update");
            assert_eq!(required(&Method::POST, &p), Scope("cluster:upgrade"));
            assert_eq!(required(&Method::GET, &p), Scope("analytics:read"));
        }
        for (m, p) in [
            (Method::PUT, "/api/v1/nodes/pi/update"),
            (Method::DELETE, "/api/v1/nodes/pi/update"),
            (Method::POST, "/api/v1/nodes//update"),
            (Method::POST, "/api/v1/nodes/a/b/update"),
        ] {
            assert_eq!(required(&m, p), Forbidden, "{m} {p}");
        }
        assert_eq!(
            implied_role(&parse_scopes(&["cluster:upgrade".into()]).unwrap()),
            Role::Admin
        );
    }

    /// REQ: OBS-033, AGT-004 — reading change markers is analytics; a note needs
    /// `ops:annotate` (an operator scope, not in the default set); changing one isn't for
    /// anyone.
    #[test]
    fn obs_033_annotation_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        assert_eq!(
            required(&Method::GET, "/api/v1/annotations"),
            Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::POST, "/api/v1/annotations"),
            Scope("ops:annotate")
        );
        for m in [Method::PUT, Method::DELETE] {
            assert_eq!(required(&m, "/api/v1/annotations"), Forbidden, "{m}");
        }
        assert!(!DEFAULT_SCOPES.contains(&"ops:annotate"));
        assert_eq!(
            implied_role(&parse_scopes(&["ops:annotate".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: OBS-025 — identities are analytics.
    #[test]
    fn obs_025_identity_routes_need_analytics() {
        for p in [
            "/api/v1/clients/identities",
            "/api/v1/clients/192.168.1.20/identity",
            "/api/v1/clients/living-room-tv/identity",
        ] {
            assert_eq!(
                required(&Method::GET, p),
                Need::Scope("analytics:read"),
                "{p}"
            );
        }
        assert_eq!(
            required(&Method::GET, "/api/v1/clients/a/b/identity"),
            Need::Forbidden
        );
    }

    /// REQ: API-015 — the reverse-DNS settings need their own write scope, an operator's.
    #[test]
    fn api_015_reverse_dns_routes_need_their_scope() {
        for m in [Method::PUT, Method::DELETE] {
            assert_eq!(
                required(&m, "/api/v1/reverse-dns/default"),
                Need::Scope("config:write:reverse_dns"),
                "{m}"
            );
        }
        assert_eq!(
            implied_role(&parse_scopes(&["config:write:reverse_dns".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: OBS-024 — the simulation settings need their own write scope; a simulation needs
    /// the query log.
    #[test]
    fn obs_024_simulation_routes_need_their_scope() {
        use Need::{Forbidden, Scope};
        for m in [Method::PUT, Method::DELETE] {
            assert_eq!(
                required(&m, "/api/v1/simulate-settings/default"),
                Scope("config:write:simulate"),
                "{m}"
            );
        }
        assert_eq!(
            required(&Method::POST, "/api/v1/simulate"),
            Scope("querylog:read")
        );
        assert_eq!(required(&Method::GET, "/api/v1/simulate"), Forbidden);
        assert_eq!(
            implied_role(&parse_scopes(&["config:write:simulate".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: OBS-038 — muting anomalies has its own write scope (the mutes are read through
    /// `GET /config/entries?kind=anomaly_mute`, `config:read`).
    #[test]
    fn obs_038_anomaly_mutes_need_their_scope() {
        use Need::Scope;
        for m in [Method::PUT, Method::DELETE] {
            assert_eq!(
                required(&m, "/api/v1/anomaly-mutes/lg-tv"),
                Scope("config:write:anomalies"),
                "{m}"
            );
        }
        assert!(
            parse_scopes(&["config:write:*".into()])
                .unwrap()
                .contains("config:write:anomalies")
        );
        assert_eq!(
            implied_role(&parse_scopes(&["config:write:anomalies".into()]).unwrap()),
            Role::Operator
        );
    }

    /// REQ: API-002, T8.2 (ADR-181, as ADR-179) — no agent token writes a router: there is no
    /// scope for it (`config:write:*` and a named `config:write:routers` alike), and the routes
    /// are refused to agents whatever a token holds.
    #[test]
    fn api_002_agents_never_write_routers() {
        for m in [Method::PUT, Method::DELETE] {
            assert_eq!(required(&m, "/api/v1/routers/udm"), Need::Forbidden, "{m}");
        }
        assert!(parse_scopes(&["config:write:routers".into()]).is_err());
        assert!(
            !parse_scopes(&["config:write:*".into()])
                .unwrap()
                .iter()
                .any(|s| s.contains("router"))
        );
        assert!(!SCOPES.iter().any(|(n, _)| n.contains("router")));
        // Reading the configuration (routers included, redacted) is `config:read` as before.
        assert_eq!(
            required(&Method::GET, "/api/v1/config/entries"),
            Need::Scope("config:read")
        );
    }

    /// REQ: FLT-004, API-002 (ADR-206) — Check now of a list is the scope of the pre-save check;
    /// Refresh now is refused to agents whatever a token holds; nothing else under a list is
    /// either.
    #[test]
    fn flt_004_agents_check_a_list_and_never_refresh_one() {
        let post = |p: &str| required(&Method::POST, p);
        assert_eq!(
            post("/api/v1/lists/ads/check"),
            Need::Scope("config:write:lists")
        );
        for p in [
            "/api/v1/lists/ads/refresh",
            "/api/v1/lists//refresh",
            "/api/v1/lists/a/b/check",
            "/api/v1/lists/ads/checks",
            "/api/v1/lists/adscheck",
        ] {
            assert_eq!(post(p), Need::Forbidden, "{p}");
        }
    }

    #[test]
    fn agt_004_scopes_parse_and_imply_roles() {
        let s = parse_scopes(&["config:write:*".into(), "analytics:read".into()]).unwrap();
        assert_eq!(
            s.len(),
            14,
            "thirteen write areas (clients, records, forwards, rules, upstreams, lists, groups, alerts, ratelimit, anomalies, exclusions, simulate, reverse_dns; not routers) + analytics"
        );
        assert!(s.contains("config:write:upstreams") && s.contains("config:write:lists"));
        assert!(s.contains("config:write:rules"));
        assert_eq!(implied_role(&s), Role::Operator);
        assert_eq!(
            implied_role(&parse_scopes(&["cluster:admin".into()]).unwrap()),
            Role::Admin
        );
        assert!(parse_scopes(&["root".into()]).is_err());
        assert!(parse_scopes(&[]).is_err());
    }

    // REQ: DNS-001 (ADR-236) — agents may read `/system/interfaces` with `analytics:read`, and may
    // never change `/listen-interfaces/*`.
    #[test]
    fn dns_001_agent_scope_for_network_interfaces() {
        assert_eq!(
            required(&Method::GET, "/api/v1/system/interfaces"),
            Need::Scope("analytics:read")
        );
        assert_eq!(
            required(&Method::PUT, "/api/v1/listen-interfaces/default"),
            Need::Forbidden
        );
        assert_eq!(
            required(&Method::DELETE, "/api/v1/listen-interfaces/default"),
            Need::Forbidden
        );
    }

    // REQ: OPS-004, FLT-004 (ADR-240) — agents may never change `/outbound-proxy/*`.
    #[test]
    fn ops_004_agent_scope_for_outbound_proxy() {
        assert_eq!(
            required(&Method::PUT, "/api/v1/outbound-proxy/default"),
            Need::Forbidden
        );
        assert_eq!(
            required(&Method::DELETE, "/api/v1/outbound-proxy/default"),
            Need::Forbidden
        );
    }

    // REQ: AGT-009 — the kill switch, rate limits, required reasons, group restriction.
    #[test]
    fn agt_009_guardrails() {
        let p = Policy::default();
        let g = grant(&["analytics:read", "config:write:clients"], None);
        let get = |path: &str| check(&p, &g, "t1", &Method::GET, path, None, Some(0));
        assert!(get("/api/v1/stats/summary").is_ok());
        assert!(get("/api/v1/queries").is_err(), "no querylog:read");
        assert!(
            check(
                &p,
                &g,
                "t1",
                &Method::PUT,
                "/api/v1/clients/tv",
                None,
                Some(0)
            )
            .is_err(),
            "no reason"
        );
        assert!(
            check(
                &p,
                &g,
                "t1",
                &Method::PUT,
                "/api/v1/clients/tv",
                Some("rename the TV"),
                Some(0)
            )
            .is_ok()
        );
        p.set(false, 120);
        assert!(get("/api/v1/stats/summary").is_err(), "switched off");
        p.set(true, 2);
        let fresh = grant(&["analytics:read"], None);
        let charged = |at: Option<u64>| {
            check(
                &p,
                &fresh,
                "t2",
                &Method::GET,
                "/api/v1/stats/summary",
                None,
                at,
            )
        };
        let r = |ms| charged(Some(ms));
        assert!(r(0).is_ok() && r(0).is_ok());
        assert!(r(0).is_err(), "over 2 per minute");
        // The REST calls behind an MCP tool call don't take from the bucket (review 06-04).
        assert!(charged(None).is_ok(), "in-process calls aren't charged");
        assert!(r(30_000).is_ok(), "refilled after 30 s");
        let restricted = grant(&["querylog:read", "analytics:read"], Some("kids"));
        let rr = |path: &str| {
            check(
                &Policy::default(),
                &restricted,
                "t3",
                &Method::GET,
                path,
                None,
                Some(0),
            )
        };
        assert!(rr("/api/v1/queries").is_ok());
        assert!(rr("/api/v1/stats/summary").is_err(), "no group view");
        assert!(
            rr("/api/v1/analytics/vqlog").is_err(),
            "vqlog has no group view"
        );
    }

    // REQ: AGT-004, FLT-013 (ADR-183) — who may read the devices, and so the MACs the nodes see: a
    // person or token of any role; an agent only with `config:read` and no group restriction; a
    // display session never.
    #[test]
    fn agt_004_may_read_clients_follows_the_clients_route() {
        use super::super::Via;
        let who = |role: Role, agent: Option<super::super::AgentGrant>, display: Option<&str>| {
            Principal {
                user_id: 1,
                username: "x".into(),
                role,
                via: Via::Basic,
                agent,
                display: display.map(str::to_owned),
            }
        };
        for role in [Role::Viewer, Role::Operator, Role::Admin] {
            assert!(may_read_clients(&who(role, None, None)), "{role:?}");
        }
        assert!(may_read_clients(&who(
            Role::Viewer,
            Some(grant(&["analytics:read", "config:read"], None)),
            None
        )));
        assert!(
            !may_read_clients(&who(
                Role::Viewer,
                Some(grant(&["analytics:read", "querylog:read"], None)),
                None
            )),
            "without the scope the devices route needs"
        );
        assert!(
            !may_read_clients(&who(
                Role::Viewer,
                Some(grant(&["analytics:read", "config:read"], Some("kids"))),
                None
            )),
            "restricted to a group"
        );
        assert!(
            !may_read_clients(&who(Role::Viewer, None, Some("wall"))),
            "a display session"
        );
    }
}
