//! RFC 9457 problem details (`application/problem+json`) with a stable `code` and an
//! actionable `hint` (`spec/07` §1, AGT-001).

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use utoipa::ToSchema;

/// Stable error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// A parameter is missing, malformed, or out of range.
    InvalidParameter,
    /// No such route or object.
    NotFound,
    /// The `scope` needs clustering.
    UnsupportedScope,
    /// The feature is off or not ready (for example, the query log).
    Unavailable,
    /// A server-side failure; retrying may help.
    Internal,
    /// Not signed in, or the credentials are wrong.
    Unauthorized,
    /// The password was right; a TOTP code (or recovery code) is needed too.
    TotpRequired,
    /// Signed in, but the role or token scope doesn't allow this.
    Forbidden,
    /// A session-authenticated change without a valid `X-CSRF-Token` header.
    CsrfRejected,
    /// Conflicts with existing state (a duplicate name, the last admin).
    Conflict,
    /// The configuration changed since the version in `If-Match`: re-read and retry.
    VersionConflict,
    /// The change is well-formed but the resulting configuration is invalid (the detail
    /// names the field).
    InvalidConfig,
    /// Too many failed sign-ins; wait and retry.
    RateLimited,
    /// The cluster's configuration comes from Git (ADR-048): change it there.
    GitopsManaged,
    /// REQ: OPS-010 — a maintenance window longer than allowed (a day; two hours for agents).
    MaintenanceTooLong,
    /// REQ: OPS-010 — a maintenance request without a usable reason, or shorter than a minute.
    MaintenanceInvalid,
    /// REQ: OPS-010 — the node a request is for isn't reachable over the cluster channel.
    NodeUnreachable,
    /// REQ: OPS-010 — no cluster node by that ID, site, or pod name.
    NodeUnknown,
    /// REQ: OBS-024 — this node is already running a simulation (one at a time per node).
    SimulationBusy,
    /// REQ: OBS-024 — a simulation window that isn't a duration, or is longer than 7 days.
    SimulationWindow,
    /// REQ: CLU-013 — the cluster is pinned to an older version: configuration changes wait
    /// until it's unpinned (`diff` says what the pin holds back).
    ClusterPinned,
    /// REQ: CLU-013 — no version is baking (nothing to promote or abort).
    NoRollout,
    /// REQ: CLU-013 — no kept version by that number.
    VersionUnknown,
    /// REQ: CLU-013 — the version is listed but its files are no longer kept.
    VersionBlobsMissing,
    /// REQ: OBS-033 — a note's text is empty, longer than 200 characters, or not one line.
    AnnotationText,
    /// REQ: OBS-033 — a note's time is in the future or more than 7 days back.
    AnnotationTime,
    /// The route exists but not for this method (annotations are append-only).
    MethodNotAllowed,
    /// REQ: OBS-029 — a heatmap window too long for its grain, or a finer grain than the data.
    HeatmapWindow,
    /// The query log's privacy level hides what was asked for (names, or devices).
    PrivacyLevel,
    /// REQ: FLT-017 — Kubernetes workloads aren't on (`[kubernetes] enabled`, the chart's
    /// `kubernetes.enabled`).
    KubernetesDisabled,
    /// REQ: CLU-014 — a drill a precondition refuses (the detail says which: no other node,
    /// maintenance, a recent drill, a pinned or baking rollout, severe health).
    DrillRefused,
    /// REQ: CLU-014 — a drill is already running on the node.
    DrillActive,
    /// REQ: CLU-014 — a drill's targets, length, or reason are unusable (an unknown group, no
    /// device seen, more than 300 seconds).
    DrillTargets,
    /// REQ: CLU-001 (ADR-155) — the node to remove is the primary (it keeps the member list and
    /// can't remove itself).
    NodeIsPrimary,
    /// REQ: CLU-001 (ADR-155) — the node to remove is up: pass `force` to cut it off anyway.
    NodeIsUp,
    /// REQ: AGT-003 (ADR-181) — the first request with this Idempotency-Key is still running:
    /// retry after `Retry-After` for its answer.
    ChangeInProgress,
    /// REQ: OPS-014 — this node can't install a version for the cluster: it runs in a
    /// container or Kubernetes (its image is upgraded by its deployment), or it is a local build.
    UpdateUnsupported,
    /// REQ: OPS-014 — the node's root update service (`wayline-update.path`) isn't enabled, so
    /// nothing would pick a request up.
    UpdateNotEnabled,
    /// REQ: OPS-014 — the version asked for is older than the one the node runs (downgrades
    /// are done by hand, as root).
    UpdateDowngrade,
    /// REQ: OPS-014 — not a release (`0.8.0`) or edge build (`0.8.0-edge.393`) version.
    UpdateInvalid,
    /// REQ: OPS-014 (ADR-182) — a request never changes a node's channel: a node on the stable
    /// channel takes only a release (an edge build is installed by hand, with `self-update`).
    UpdateChannel,
    /// REQ: OPS-014 (ADR-182) — the node already has a request waiting for its update service,
    /// or an update running (one at a time per node): retry after `Retry-After`.
    UpdateInProgress,
    /// REQ: OPS-014 (ADR-182) — this version's new build was installed on the node less than 24
    /// hours ago and didn't come up (`rolled_back`, or `failed` after the swap; a failure in the
    /// downloads doesn't count): it isn't asked for again for a day (install it by hand
    /// with `self-update --to`, or wait).
    UpdateFailedRecently,
    /// REQ: API-010 (ADR-218) — a `client` given as a client ID (`id:…`): a device recognized by
    /// client ID is given by its name. The same answer whether or not a device has that ID.
    ClientIdGiven,
    /// REQ: API-010, OBS-034 (ADR-218) — a read from the query log for a device recognized by
    /// client ID: the query log can't be read by such a device's name yet (its rows show the name, and
    /// the address each query came from).
    ClientIdDeviceUnsupported,
}

impl Code {
    const fn uri(self) -> &'static str {
        match self {
            Self::InvalidParameter => "https://wayline.dev/problems/invalid_parameter",
            Self::NotFound => "https://wayline.dev/problems/not_found",
            Self::UnsupportedScope => "https://wayline.dev/problems/unsupported_scope",
            Self::Unavailable => "https://wayline.dev/problems/unavailable",
            Self::Internal => "https://wayline.dev/problems/internal",
            Self::Unauthorized => "https://wayline.dev/problems/unauthorized",
            Self::TotpRequired => "https://wayline.dev/problems/totp_required",
            Self::Forbidden => "https://wayline.dev/problems/forbidden",
            Self::CsrfRejected => "https://wayline.dev/problems/csrf_rejected",
            Self::Conflict => "https://wayline.dev/problems/conflict",
            Self::RateLimited => "https://wayline.dev/problems/rate_limited",
            Self::VersionConflict => "https://wayline.dev/problems/version_conflict",
            Self::InvalidConfig => "https://wayline.dev/problems/invalid_config",
            Self::GitopsManaged => "https://wayline.dev/problems/gitops_managed",
            Self::MaintenanceTooLong => "https://wayline.dev/problems/maintenance_too_long",
            Self::MaintenanceInvalid => "https://wayline.dev/problems/maintenance_invalid",
            Self::NodeUnreachable => "https://wayline.dev/problems/node_unreachable",
            Self::NodeUnknown => "https://wayline.dev/problems/node_unknown",
            Self::SimulationBusy => "https://wayline.dev/problems/simulation_busy",
            Self::SimulationWindow => "https://wayline.dev/problems/simulation_window",
            Self::ClusterPinned => "https://wayline.dev/problems/cluster_pinned",
            Self::NoRollout => "https://wayline.dev/problems/no_rollout",
            Self::VersionUnknown => "https://wayline.dev/problems/version_unknown",
            Self::VersionBlobsMissing => "https://wayline.dev/problems/version_blobs_missing",
            Self::AnnotationText => "https://wayline.dev/problems/annotation_text",
            Self::AnnotationTime => "https://wayline.dev/problems/annotation_time",
            Self::MethodNotAllowed => "https://wayline.dev/problems/method_not_allowed",
            Self::HeatmapWindow => "https://wayline.dev/problems/heatmap_window",
            Self::PrivacyLevel => "https://wayline.dev/problems/privacy_level",
            Self::KubernetesDisabled => "https://wayline.dev/problems/kubernetes_disabled",
            Self::DrillRefused => "https://wayline.dev/problems/drill_refused",
            Self::DrillActive => "https://wayline.dev/problems/drill_active",
            Self::DrillTargets => "https://wayline.dev/problems/drill_targets",
            Self::NodeIsPrimary => "https://wayline.dev/problems/node_is_primary",
            Self::NodeIsUp => "https://wayline.dev/problems/node_is_up",
            Self::ChangeInProgress => "https://wayline.dev/problems/change_in_progress",
            Self::UpdateUnsupported => "https://wayline.dev/problems/update_unsupported",
            Self::UpdateNotEnabled => "https://wayline.dev/problems/update_not_enabled",
            Self::UpdateDowngrade => "https://wayline.dev/problems/update_downgrade",
            Self::UpdateInvalid => "https://wayline.dev/problems/update_invalid",
            Self::UpdateChannel => "https://wayline.dev/problems/update_channel",
            Self::UpdateInProgress => "https://wayline.dev/problems/update_in_progress",
            Self::UpdateFailedRecently => "https://wayline.dev/problems/update_failed_recently",
            Self::ClientIdGiven => "https://wayline.dev/problems/client_id_given",
            Self::ClientIdDeviceUnsupported => {
                "https://wayline.dev/problems/client_id_device_unsupported"
            }
        }
    }

    const fn title(self) -> &'static str {
        match self {
            Self::InvalidParameter => "Invalid parameter",
            Self::NotFound => "Not found",
            Self::UnsupportedScope => "Unsupported scope",
            Self::Unavailable => "Temporarily unavailable",
            Self::Internal => "Internal error",
            Self::Unauthorized => "Authentication required",
            Self::TotpRequired => "Second factor required",
            Self::Forbidden => "Not allowed",
            Self::CsrfRejected => "CSRF check failed",
            Self::Conflict => "Conflict",
            Self::RateLimited => "Too many attempts",
            Self::VersionConflict => "Configuration changed",
            Self::InvalidConfig => "Invalid configuration",
            Self::GitopsManaged => "Managed in Git",
            Self::MaintenanceTooLong => "Maintenance window too long",
            Self::MaintenanceInvalid => "Invalid maintenance request",
            Self::NodeUnreachable => "Node unreachable",
            Self::NodeUnknown => "Unknown node",
            Self::SimulationBusy => "Simulation already running",
            Self::SimulationWindow => "Invalid simulation window",
            Self::ClusterPinned => "Cluster pinned",
            Self::NoRollout => "No rollout in progress",
            Self::VersionUnknown => "Unknown version",
            Self::VersionBlobsMissing => "Version no longer kept",
            Self::AnnotationText => "Invalid note text",
            Self::AnnotationTime => "Invalid note time",
            Self::MethodNotAllowed => "Method not allowed",
            Self::HeatmapWindow => "Heatmap window too long",
            Self::PrivacyLevel => "Hidden by the privacy level",
            Self::KubernetesDisabled => "Kubernetes workloads are off",
            Self::DrillRefused => "Drill refused",
            Self::DrillActive => "A drill is already running",
            Self::DrillTargets => "Invalid drill request",
            Self::NodeIsPrimary => "The node is the primary",
            Self::NodeIsUp => "The node is up",
            Self::ChangeInProgress => "The change is still running",
            Self::UpdateUnsupported => "The node doesn't update itself",
            Self::UpdateNotEnabled => "Updates from the cluster are off on the node",
            Self::UpdateDowngrade => "Older than the node's version",
            Self::UpdateInvalid => "Invalid version",
            Self::UpdateChannel => "Not on the node's channel",
            Self::UpdateInProgress => "An update is already under way on the node",
            Self::UpdateFailedRecently => "This version didn't come up on the node in the last day",
            Self::ClientIdGiven => "A client ID doesn't name a device",
            Self::ClientIdDeviceUnsupported => "Not available for a device recognized by client ID",
        }
    }

    const fn status(self) -> StatusCode {
        match self {
            Self::InvalidParameter | Self::UnsupportedScope => StatusCode::BAD_REQUEST,
            Self::NotFound | Self::NodeUnknown | Self::VersionUnknown => StatusCode::NOT_FOUND,
            Self::Unavailable | Self::NodeUnreachable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Unauthorized | Self::TotpRequired => StatusCode::UNAUTHORIZED,
            Self::Forbidden | Self::CsrfRejected => StatusCode::FORBIDDEN,
            Self::Conflict
            | Self::GitopsManaged
            | Self::SimulationBusy
            | Self::ClusterPinned
            | Self::NoRollout
            | Self::VersionBlobsMissing
            | Self::KubernetesDisabled
            | Self::DrillRefused
            | Self::DrillActive
            | Self::NodeIsPrimary
            | Self::NodeIsUp
            | Self::ChangeInProgress
            | Self::UpdateUnsupported
            | Self::UpdateNotEnabled
            | Self::UpdateDowngrade
            | Self::UpdateChannel
            | Self::UpdateInProgress
            | Self::UpdateFailedRecently => StatusCode::CONFLICT,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::VersionConflict => StatusCode::PRECONDITION_FAILED,
            Self::InvalidConfig
            | Self::MaintenanceTooLong
            | Self::MaintenanceInvalid
            | Self::SimulationWindow
            | Self::AnnotationText
            | Self::AnnotationTime
            | Self::HeatmapWindow
            | Self::PrivacyLevel
            | Self::DrillTargets
            | Self::UpdateInvalid
            | Self::ClientIdGiven
            | Self::ClientIdDeviceUnsupported => StatusCode::UNPROCESSABLE_ENTITY,
            Self::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
        }
    }
}

/// An API error.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[schema(example = json!({
    "type": "https://wayline.dev/problems/invalid_parameter",
    "title": "Invalid parameter",
    "status": 400,
    "code": "invalid_parameter",
    "detail": "`from`: `yesterday`: expected RFC 3339 time (2026-10-03T12:00:00Z) or a relative offset (-24h)",
    "hint": "Use a relative offset such as -24h, or RFC 3339 such as 2026-10-03T00:00:00Z."
}))]
pub struct Problem {
    /// URI identifying the problem type.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Short, human-readable summary of the problem type.
    pub title: &'static str,
    /// HTTP status code.
    pub status: u16,
    /// Stable machine-readable code.
    pub code: Code,
    /// What went wrong in this request.
    pub detail: String,
    /// What to do about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// REQ: CLU-013 — with `cluster_pinned`: what the pin holds back, as JSON Patch operations
    /// from the pinned version's shared configuration to the one this node would publish.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Vec<Object>>)]
    pub diff: Option<Box<serde_json::Value>>,
    /// Seconds to wait, sent as `Retry-After` (rate limits).
    #[serde(skip)]
    pub retry_after: Option<u64>,
    /// REQ: FLT-005, AGT-004 (GitHub issue #73) — `hint` with what the node that refused learned
    /// from its own tables (which address a device name belongs to). `hint` itself is the plain
    /// text, so a node that doesn't know this field (an older one, in a rolling upgrade) shows the
    /// plain text and nothing else. Never serialized into the public problem: the node that answers
    /// the caller puts this in place of `hint` only for a caller who may read every device's queries
    /// (`simulate_api::sanitize_problem`: not an agent token without `querylog:read`). (Boxed:
    /// `Problem` is the error of most of the API, and a bigger one makes every `Result` that carries
    /// it large, which clippy refuses past 128 bytes.)
    #[serde(skip)]
    #[allow(clippy::box_collection)] // a `Box<String>` is 8 bytes; a `String` is 24
    pub fuller_hint: Option<Box<String>>,
}

impl Problem {
    pub fn new(code: Code, detail: impl Into<String>) -> Self {
        Self {
            kind: code.uri(),
            title: code.title(),
            status: code.status().as_u16(),
            code,
            detail: detail.into(),
            hint: None,
            diff: None,
            retry_after: None,
            fuller_hint: None,
        }
    }

    /// Gives the hint a fuller form, for callers who may see what it learned from this node's
    /// tables (see [`Problem::fuller_hint`]); `hint` is what everyone else gets.
    #[must_use]
    pub fn fuller_hint(mut self, fuller: impl Into<String>) -> Self {
        self.fuller_hint = Some(Box::new(fuller.into()));
        self
    }

    /// Attaches the diff a `cluster_pinned` problem shows.
    #[must_use]
    pub fn diff(mut self, diff: serde_json::Value) -> Self {
        self.diff = Some(Box::new(diff));
        self
    }

    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Sends `Retry-After: <seconds>` with the problem.
    #[must_use]
    pub fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after = Some(seconds);
        self
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(Code::InvalidParameter, detail)
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self::new(Code::NotFound, detail)
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new(Code::Unavailable, detail)
    }

    /// The HTTP status this problem is sent with.
    pub fn code_status(&self) -> StatusCode {
        self.code.status()
    }

    pub fn internal(detail: impl Into<String>) -> Self {
        Self::new(Code::Internal, detail)
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let status = self.code.status();
        let body = serde_json::to_vec(&self).unwrap_or_default();
        let mut resp = (
            status,
            [(header::CONTENT_TYPE, "application/problem+json")],
            body,
        )
            .into_response();
        if let Some(s) = self.retry_after
            && let Ok(v) = header::HeaderValue::from_str(&s.to_string())
        {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        resp
    }
}
