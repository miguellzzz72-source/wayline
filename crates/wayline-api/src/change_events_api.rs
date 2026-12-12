//! REQ: NDI-005 (ADR-270) — `POST /api/v1/events/changes`.
//!
//! A normalized external change (CI deploy, cloud DNS edit, rollout) becomes an append-only
//! change marker. The route needs the operator role; agent tokens with `ops:annotate` can call
//! it too. Nothing here runs on the DNS path.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{Extensions, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::annotations_api::marker;
use crate::auth::routes::{body, principal};
use crate::problem::Problem;
use crate::{Shared, blocking};

/// How long a dedupe key is remembered.
const DEDUPE_TTL: Duration = Duration::from_secs(3_600);
/// The most dedupe keys kept before a silent cleanup.
const MAX_SEEN: usize = 10_000;
/// The kinds this endpoint accepts.
const KINDS: &[&str] = &["deploy", "config", "dns", "infra", "rollout", "note"];

static SEEN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn seen() -> &'static Mutex<HashMap<String, Instant>> {
    SEEN.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn routes(backend: Shared) -> Router {
    Router::new()
        .route("/api/v1/events/changes", post(add_change_event))
        .with_state(backend)
}

/// One normalized external change.
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChangeEventRequest {
    /// A stable id; a repeat within an hour is accepted but not written twice.
    pub id: String,
    /// RFC 3339 or relative; default now.
    #[serde(default)]
    pub at: Option<String>,
    /// `deploy`, `config`, `dns`, `infra`, `rollout`, or `note`.
    pub kind: String,
    /// One sentence, at most 500 characters.
    pub summary: String,
    /// Where the change came from: `github`, `kubernetes`, `cloudflare`, ...
    #[serde(default)]
    pub source: Option<String>,
    /// Who made it; default: the signed-in user or token owner.
    #[serde(default)]
    pub actor: Option<String>,
    /// Affected nodes as `kind:name`, at most 20.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// A link to the run, commit, change request, or console entry.
    #[serde(default)]
    pub url: Option<String>,
    /// A dedupe key; default: `id`.
    #[serde(default)]
    pub dedupe_key: Option<String>,
}

/// The answer to a posted change.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ChangeEventResponse {
    pub accepted: bool,
    pub id: String,
    pub at_ms: u64,
    pub duplicate: bool,
}

/// Records an external change as a marker.
///
/// REQ: NDI-005 (ADR-270). Read by `GET /api/v1/investigations` and the annotations page.
#[utoipa::path(post, path = "/api/v1/events/changes", tag = "stats",
    request_body = ChangeEventRequest,
    responses(
        (status = 202, body = ChangeEventResponse, description = "The change was recorded, or was a known duplicate."),
        (status = 400, body = Problem, description = "Invalid request: problem+json says which field and how to fix it."),
        (status = 403, body = Problem, description = "The caller may not write change markers.")
    ))]
pub(crate) async fn add_change_event(
    State(backend): State<Shared>,
    ext: Extensions,
    req: Result<Json<ChangeEventRequest>, JsonRejection>,
) -> Response {
    let req = match body(req) {
        Ok(value) => value,
        Err(problem) => return problem.into_response(),
    };
    let who = match principal(&ext) {
        Ok(who) => who,
        Err(problem) => return problem.into_response(),
    };
    let now_ms = backend.now_unix_seconds().saturating_mul(1_000);
    let event = match normalize(req, now_ms, &who.username) {
        Ok(event) => event,
        Err(problem) => return problem.into_response(),
    };
    let key = event.dedupe_key.clone().unwrap_or_else(|| event.id.clone());
    if duplicate(&key) {
        return (
            StatusCode::ACCEPTED,
            Json(ChangeEventResponse {
                accepted: false,
                id: event.id,
                at_ms: event.at_ms,
                duplicate: true,
            }),
        )
            .into_response();
    }

    let mut annotation = marker("change.external", event.at_ms, event.summary);
    annotation.source = Some(event.source);
    annotation.actor = Some(event.actor);
    annotation.href = event.url;
    let b = Arc::clone(&backend);
    if let Err(problem) = blocking(move || b.annotate(annotation).map(|_| ())).await {
        return problem.into_response();
    }
    remember(&key);
    (
        StatusCode::ACCEPTED,
        Json(ChangeEventResponse {
            accepted: true,
            id: event.id,
            at_ms: event.at_ms,
            duplicate: false,
        }),
    )
        .into_response()
}

struct Normalized {
    id: String,
    at_ms: u64,
    kind: String,
    summary: String,
    source: String,
    actor: String,
    url: Option<String>,
    dedupe_key: Option<String>,
}

fn clean(text: &str, max: usize, field: &str) -> Result<String, Problem> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Problem::invalid(format!("`{field}` is required")));
    }
    if text.len() > max {
        return Err(Problem::invalid(format!(
            "`{field}` is at most {max} bytes"
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(Problem::invalid(format!(
            "`{field}` may not contain control characters"
        )));
    }
    Ok(text.to_owned())
}

fn normalize(req: ChangeEventRequest, now_ms: u64, signed_in: &str) -> Result<Normalized, Problem> {
    let id = clean(&req.id, 200, "id")?;
    let kind = clean(&req.kind, 64, "kind")?;
    if !KINDS.contains(&kind.as_str()) {
        return Err(Problem::invalid(format!(
            "`kind`: `{kind}` isn't one of {}",
            KINDS.join(", ")
        )));
    }
    let mut summary = clean(&req.summary, 500, "summary")?;
    if !req.subjects.is_empty() {
        if req.subjects.len() > 20 {
            return Err(Problem::invalid("`subjects` may hold at most 20 nodes"));
        }
        let mut subjects = Vec::new();
        for subject in &req.subjects {
            subjects.push(clean(subject, 256, "subjects[]")?);
        }
        subjects.sort();
        summary.push_str(" [");
        summary.push_str(&subjects.join(", "));
        summary.push(']');
    }
    let at_ms = match req.at.as_deref() {
        Some(text) => crate::time::parse_time_ms(text, now_ms).map_err(|error| {
            Problem::invalid(format!("`at`: {error}"))
                .hint("Use RFC 3339 or a relative offset such as -5m.")
        })?,
        None => now_ms,
    };
    let source = match req.source {
        Some(source) => clean(&source, 64, "source")?,
        None => "api".to_owned(),
    };
    let actor = match req.actor {
        Some(actor) => clean(&actor, 200, "actor")?,
        None => clean(signed_in, 200, "actor")?,
    };
    let url = match req.url {
        Some(url) => {
            let url = clean(&url, 2_048, "url")?;
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err(Problem::invalid(
                    "`url` must start with http:// or https://",
                ));
            }
            Some(url)
        }
        None => None,
    };
    let dedupe_key = match req.dedupe_key {
        Some(key) => Some(clean(&key, 300, "dedupeKey")?),
        None => None,
    };
    Ok(Normalized {
        id,
        at_ms,
        kind: format!("{kind}.external"),
        summary,
        source,
        actor,
        url,
        dedupe_key,
    })
}

fn duplicate(key: &str) -> bool {
    let now = Instant::now();
    let mut map = seen().lock().unwrap_or_else(PoisonError::into_inner);
    map.retain(|_, at| now.duration_since(*at) < DEDUPE_TTL);
    if map.len() >= MAX_SEEN {
        map.clear();
    }
    map.contains_key(key)
}

fn remember(key: &str) {
    let mut map = seen().lock().unwrap_or_else(PoisonError::into_inner);
    map.insert(key.to_owned(), Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ChangeEventRequest {
        ChangeEventRequest {
            id: "github:repo:run:1".to_owned(),
            at: Some("-5m".to_owned()),
            kind: "deploy".to_owned(),
            summary: "deploy api v1.2.3".to_owned(),
            source: Some("github".to_owned()),
            actor: Some("joao".to_owned()),
            subjects: vec!["service:api".to_owned()],
            url: Some("https://github.com/owner/repo/actions/runs/1".to_owned()),
            dedupe_key: None,
        }
    }

    #[test]
    fn ndi_005_external_changes_are_normalized() {
        let event = normalize(request(), 1_000_000, "admin").unwrap();
        assert_eq!(event.id, "github:repo:run:1");
        assert_eq!(event.at_ms, 700_000);
        assert_eq!(event.kind, "deploy.external");
        assert!(event.summary.contains("[service:api]"));
        assert_eq!(event.source, "github");
        assert_eq!(event.actor, "joao");
    }

    #[test]
    fn ndi_005_external_changes_refuse_bad_kinds_and_control_characters() {
        let mut bad = request();
        bad.kind = "surprise".to_owned();
        assert!(normalize(bad, 1_000_000, "admin").is_err());

        let mut bad = request();
        bad.summary = "deploy\napi".to_owned();
        assert!(normalize(bad, 1_000_000, "admin").is_err());
    }

    #[test]
    fn ndi_005_a_duplicate_is_recognized() {
        let key = "github:repo:run:duplicate";
        assert!(!duplicate(key));
        remember(key);
        assert!(duplicate(key));
    }
}
