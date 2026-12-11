//! REQ: API-014, AGT-004 (ADR-268; GitHub issue #196) — `GET /api/v1/settings/export`: the settings a
//! person made by hand, as one TOML file. It reads the entries stored on this node and changes
//! nothing (it takes no configuration lock and starts no reload), needs the operator role, and is
//! audited as `settings.export` with counts only, never the file. An agent token reaches it with
//! `config:read` (and the operator-level role its other scopes give it), and never when it is
//! restricted to a group: the file names every device.
//!
//! REQ: API-014, AGT-004 (ADR-268) — `POST /api/v1/settings/import` reads a file back: a preview
//! first (the default; nothing is stored), then, only with `dryRun=false` and the preview's version
//! as `If-Match`, ONE change of the entries that are new. Operator role, and never an agent token
//! (the owner's decision: agents may read the export and may not import; no scope gives it). One
//! import plan at a time on a node; audited as `settings.import` with counts and names, never the
//! file.

use std::sync::Arc;

use axum::Router;
use axum::extract::rejection::StringRejection;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use crate::auth::Auth;
use crate::auth::routes::{principal, reason, remote};
use crate::config_api::{IDEMPOTENCY_KEY, claim_key, expected_version, idempotency_key};
use crate::problem::{Code, Problem};
use crate::{Shared, blocking};

type Ctx = (Shared, Arc<Auth>);

/// How many kinds one request may name (there are ten).
const MAX_KINDS: usize = 32;

/// REQ: API-014 (ADR-268) — the most a settings file may be, which is also what an import body may
/// be: the same 2 MiB as the file's own reader (`wayline::settings_file::MAX_BYTES`). Checked
/// before anything is parsed: the body limit is the first line, the reader's own check the second.
pub const MAX_IMPORT_BODY: usize = 2 << 20;

/// The route (operator).
pub(crate) fn routes(backend: Shared, auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/settings/export", get(settings_export))
        .route(
            "/api/v1/settings/import",
            post(settings_import).layer(DefaultBodyLimit::max(MAX_IMPORT_BODY)),
        )
        .with_state((backend, auth))
}

/// `GET /api/v1/settings/export` parameters.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct ExportQuery {
    /// The kinds to include, comma separated: `upstream`, `upstream_group`, `list`, `schedule`,
    /// `group`, `client`, `record`, `forward`, `rule`, `anomaly_mute`. Default: all but
    /// `anomaly_mute` (mutes are about particular devices and travel only when named).
    pub kinds: Option<String>,
}

/// Export the settings made by hand, as one TOML file.
///
/// The entries made in the web UI or through the API and stored on this node: devices, local
/// names, forwarded domains, quick rules, upstreams, upstream groups, lists, groups and schedules,
/// and, only when named in `kinds`, anomaly mutes. The answer is a settings file
/// (`application/toml`, an attachment named `wayline-settings-<date>.toml`, `Cache-Control:
/// no-store`): a `[wayline_settings]` header (an integer `format`, `created`, `from`, `kinds`,
/// what was left out and why, the entries a credential was taken out of), then one `[[table]]` per
/// entry. It is not a backup: no users, tokens, sessions, audit log, statistics, router keys or
/// cluster identity. The whole user part of an address (name and password), the values of its query,
/// its fragment and header values are left out of what is written (never marked `(hidden)`), but the
/// file names devices with their MAC addresses and client IDs, local names, addresses and notes:
/// treat it like a backup. Left out and named in the header: entries a config file (or the cluster
/// version a promoted primary builds on) defines, entries that name a file on this machine (a list's
/// `path`; an upstream's `tls_ca`, `tls_client_cert`, `tls_client_key`), program or socket
/// upstreams, node-only entries, expired rules and mutes, and entries with a value the file cannot
/// carry (`invalid`). On a primary promoted from a replica the header says
/// (`inherited_left_out = true`) that the entries inherited from the cluster version are not in the
/// file. It runs on a standalone node or a cluster's primary: a replica answers 409 and names the
/// primary. Needs the operator role (agents: `config:read` plus another scope that gives the
/// operator role, and no restriction to a group); audited as `settings.export` (counts only).
/// Changes nothing.
#[utoipa::path(get, path = "/api/v1/settings/export", tag = "config",
    params(ExportQuery),
    responses(
        (status = 200, content_type = "application/toml", body = String,
            description = "The settings file, as an attachment."),
        (status = 400, body = Problem, description = "A kind that isn't in the settings file (`invalid_parameter`; the answer names the kinds there are, or says the kind is not in the file yet or never)."),
        (status = 403, body = Problem, description = "Not an operator, or an agent token that lacks `config:read` or is restricted to a group."),
        (status = 409, body = Problem, description = "This node is a cluster replica: export on the primary, which the answer names (`conflict`)."),
        (status = 503, body = Problem, description = "Exporting isn't available on this node (`unavailable`)."),
    ))]
pub(crate) async fn settings_export(
    State((backend, auth)): State<Ctx>,
    Query(q): Query<ExportQuery>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
) -> Result<Response, Problem> {
    let p = principal(&ext)?;
    // REQ: AGT-004 — the file names every device, so a token restricted to one group is refused.
    if p.agent.as_ref().is_some_and(|a| a.group.is_some()) {
        return Err(Problem::new(
            Code::Forbidden,
            "a token restricted to a group can't export the settings",
        )
        .hint("The file names every device. Use a token that isn't restricted to a group."));
    }
    let kinds: Vec<String> = q
        .kinds
        .as_deref()
        .map(|k| {
            k.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if kinds.len() > MAX_KINDS {
        return Err(Problem::invalid("`kinds` names too many kinds"));
    }
    let actor = auth.actor(&p, remote(&auth, &ext, &headers), reason(&headers));
    // The day, as digits and `-` (formatted here), for the file's name.
    let day = crate::time::format_us(backend.now_unix_seconds().saturating_mul(1_000_000))
        .get(..10)
        .unwrap_or("export")
        .to_owned();
    let b = Arc::clone(&backend);
    let out = blocking(move || b.settings_export(&kinds)).await?;
    // REQ: API-006 — names and counts only: never the file.
    auth.record(
        &actor,
        "settings.export",
        &out.kinds.join(","),
        &serde_json::json!({
            "kinds": out.kinds,
            "exported": out.exported,
            "leftOut": out.left_out,
            "bytes": out.text.len(),
        }),
    );
    let mut resp = (StatusCode::OK, out.text).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/toml"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // The date is digits and `-` (formatted here), so it is safe in the header.
    if let Ok(v) = HeaderValue::from_str(&format!(
        "attachment; filename=\"wayline-settings-{day}.toml\""
    )) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

/// `POST /api/v1/settings/import` parameters.
#[derive(Debug, Clone, Default, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub(crate) struct ImportQuery {
    /// `true` (the default) only checks the file and says what an import would do: nothing is
    /// stored. `false` imports, and needs `If-Match` with the `configVersion` the preview answered
    /// with. There is no way to import without having previewed: an apply without that version
    /// stores nothing.
    pub dry_run: Option<bool>,
    /// The kinds to read from the file, comma separated: `upstream`, `upstream_group`, `list`,
    /// `schedule`, `group`, `client`, `record`, `forward`, `rule`, `anomaly_mute`. Default: all but
    /// `anomaly_mute` (mutes are about particular devices and are imported only when named).
    pub kinds: Option<String>,
}

/// Import the settings from a settings file (a preview first; one change to apply it).
///
/// The body is a settings file (the answer of `GET /api/v1/settings/export`, `text/plain` or
/// `application/toml`, at most 2 MiB). By default this only checks it and answers what an import
/// would do (`dryRun: true`): for each entry of the kinds read (`kinds`) `add` (it is new here),
/// `unchanged` (the same entry is stored here already), `conflict` (an entry of that name exists and
/// is not the same, or a config file or the cluster version this node builds on defines it: the
/// import never replaces one, and there is no way to ask it to), `refused` (it cannot be imported:
/// it names a file on this machine, which is never imported, or a program or socket upstream, or a
/// reference to something that does not exist, or any other content this node refuses; nothing is
/// stored while one is), `needs_value` (a credential was taken out of the entry when the file was
/// written and has not been put back: the entry is not created) or `left_out` (an expired rule or
/// mute). To import, repeat the request with `dryRun=false` and `If-Match` set to the preview's
/// `configVersion`: every `add` entry is stored in ONE change (in the order upstreams, upstream
/// groups, lists, schedules, groups, devices, local names, forwarded domains, quick rules, mutes),
/// or none is, and the node reloads once. **An import cannot be undone through the API**: take a
/// backup first (`wayline backup create`). If the reload fails after the change was stored, the
/// answer is a `500` that names the entries (they are saved, not applied). A change made since the
/// preview (another version) stores nothing (`412`). Needs the operator role and a person: an agent
/// token is refused whatever its scopes. A replica answers `409` and names the primary; a cluster
/// whose configuration comes from Git answers `409` (`gitops_managed`), and on a node whose
/// configuration source is Git the answer carries `keepInGit`. One import is checked at a time on a
/// node (`503` with `Retry-After` for another). `Idempotency-Key` is honoured for an import. Audited
/// as `settings.import` with the counts and the names, never the file.
#[utoipa::path(post, path = "/api/v1/settings/import", tag = "config",
    params(ImportQuery),
    request_body(content = String, content_type = "text/plain",
        description = "A settings file (`GET /api/v1/settings/export`), at most 2 MiB."),
    responses(
        (status = 200, body = crate::model::SettingsImport, description = "What an import would do (`dryRun: true`), or did (`applied: true`). Send the `ETag` (the configuration version) as `If-Match` to apply a preview."),
        (status = 400, body = Problem, description = "The file is not a settings file, is over 2 MiB, or is a newer format than this node reads; an unknown kind; or an apply without `If-Match` (`invalid_parameter`)."),
        (status = 403, body = Problem, description = "Not an operator, or an agent token (agents never import)."),
        (status = 409, body = Problem, description = "This node is a cluster replica (`conflict`, naming the primary), or the cluster's configuration comes from Git (`gitops_managed`)."),
        (status = 412, body = Problem, description = "The configuration changed since the preview (`version_conflict`): preview again."),
        (status = 422, body = Problem, description = "An entry cannot be imported (`invalid_config`; the detail names the entries and why: nothing was stored), or the file has more than 500 entries or names an entry twice."),
        (status = 500, body = Problem, description = "The entries were saved but could not be applied (`internal`): the detail names them; the node's log says why."),
        (status = 503, body = Problem, description = "Another import is being checked on this node, the file took too long to check, or too many changes are running (`unavailable`, with `Retry-After`)."),
    ))]
#[allow(clippy::too_many_lines)] // one pass: the gates, the key, the places, the work, the audit, the answer
pub(crate) async fn settings_import(
    State((backend, auth)): State<Ctx>,
    Query(q): Query<ImportQuery>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
    body: Result<String, StringRejection>,
) -> Response {
    let p = match principal(&ext) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    // REQ: API-014, AGT-004 (ADR-268; owner decision 2026-12-10) — agents may read the export and may
    // never import. The agent scope table refuses this route too (nothing grants it); this is the
    // second line, whatever that table says later.
    if p.agent.is_some() {
        return Problem::new(Code::Forbidden, "an agent token can't import settings")
            .hint("Importing a settings file is for a person: sign in, or use a user's API token.")
            .into_response();
    }
    let text = match body {
        Ok(t) => t,
        Err(e) => {
            return Problem::invalid(format!(
                "the settings file can't be read: {} (a settings file is UTF-8 text of at most {MAX_IMPORT_BODY} bytes)",
                e.body_text()
            ))
            .into_response();
        }
    };
    let kinds: Vec<String> = q
        .kinds
        .as_deref()
        .map(|k| {
            k.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if kinds.len() > MAX_KINDS {
        return Problem::invalid("`kinds` names too many kinds").into_response();
    }
    // REQ: API-014 (ADR-268) — a preview unless it is said, in so many words, that this is not one.
    let apply = q.dry_run == Some(false);
    let expect = match expected_version(&headers) {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    if apply && expect.is_none() {
        return Problem::invalid("an import needs `If-Match`: the configuration version of the preview")
            .hint("Preview first (the default, `dryRun=true`) and send its `configVersion` (the ETag) as `If-Match`; a change made since then stores nothing.")
            .into_response();
    }
    let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
    let bytes = text.len();
    let now = backend.now_unix_seconds();
    // REQ: AGT-003 (ADR-268) — a retried import gets the first answer: the key is for what the body
    // says (its hash) and the kinds read, not for the whole text.
    let mut sorted = kinds.clone();
    sorted.sort();
    let request = format!(
        "POST /api/v1/settings/import blake3:{hash} kinds={} if-match={}",
        sorted.join(","),
        expect.map_or_else(String::new, |v| v.to_string())
    );
    let key = headers
        .get(IDEMPOTENCY_KEY)
        .and_then(|v| v.to_str().ok())
        .and_then(|k| idempotency_key(&p, k))
        .filter(|k| apply && k.len() > 2);
    let held = match &key {
        Some(k) => match claim_key(&auth, k, &request, now) {
            Ok(h) => Some(h),
            Err(answer) => return *answer,
        },
        None => None,
    };
    // REQ: API-014, NFR-005 (ADR-268) — one import plan at a time on this node (a preview is a dry
    // run, which the places for changes do not count, and each plans up to 500 entries).
    let Some(slot) = auth.write_gate().try_import_slot() else {
        return Problem::new(
            Code::Unavailable,
            "another settings import is being checked or applied on this node",
        )
        .hint("Retry in a few seconds.")
        .retry_after(2)
        .into_response();
    };
    // A place among the changes running at once, for an apply (a preview is not counted).
    let place = if apply {
        let Some(place) = auth.write_gate().try_place() else {
            return Problem::new(
                Code::Unavailable,
                format!(
                    "{} configuration changes are running already",
                    crate::config_api::CHANGES_AT_ONCE
                ),
            )
            .hint("Retry in a few seconds.")
            .retry_after(2)
            .into_response();
        };
        Some(place)
    } else {
        None
    };
    let actor = auth.actor(&p, remote(&auth, &ext, &headers), reason(&headers));
    let req = crate::model::SettingsImportRequest {
        text,
        kinds,
        apply,
        expect,
        by: actor.name.clone(),
    };
    let work = {
        let (backend, auth) = (Arc::clone(&backend), Arc::clone(&auth));
        async move {
            // Kept until the answer is stored for the key (below), then given back.
            let _kept = (held, place, slot);
            let result = backend.settings_import(req).await;
            let result = match result {
                Ok(out) if apply && (out.applied || out.saved) => {
                    let kinds = out.kinds.join(",");
                    // REQ: API-006, API-014 (ADR-268) — counts and names, never the file or a value.
                    let mut added: std::collections::BTreeMap<&str, Vec<&str>> =
                        std::collections::BTreeMap::new();
                    for e in out.entries.iter().filter(|e| e.outcome == "add") {
                        added
                            .entry(e.kind.as_str())
                            .or_default()
                            .push(e.name.as_str());
                    }
                    auth.record(
                        &actor,
                        "settings.import",
                        &kinds,
                        &serde_json::json!({
                            "format": out.format,
                            "from": out.from,
                            "bodyHash": format!("blake3:{hash}"),
                            "bytes": bytes,
                            "kinds": out.kinds,
                            "summary": out.summary,
                            "added": added,
                            "configVersion": out.config_version,
                            "applied": out.applied,
                            "saved": out.saved,
                        }),
                    );
                    if out.applied {
                        Ok(out)
                    } else {
                        let names: Vec<String> = out
                            .entries
                            .iter()
                            .filter(|e| e.outcome == "add")
                            .map(|e| format!("{} {}", e.kind, e.name))
                            .collect();
                        Err(Problem::internal(format!(
                            "the settings were saved but couldn't be applied; the server log says why. Saved (version {}): {}.",
                            out.config_version,
                            names.join(", ")
                        ))
                        .hint("An import can't be undone through the API: restore a backup (`wayline backup`), or change or delete these entries one by one."))
                    }
                }
                other => other,
            };
            let (status, text) = match &result {
                Ok(c) => (StatusCode::OK, serde_json::to_string(c).unwrap_or_default()),
                Err(e) => (
                    e.code_status(),
                    serde_json::to_string(e).unwrap_or_default(),
                ),
            };
            if let (Some(k), true, true) = (&key, status.is_success(), apply) {
                let r = wayline_store::state::Replay {
                    request: request.into_bytes(),
                    status: status.as_u16(),
                    response: text,
                };
                if let Err(e) = auth.state().remember_idempotent(k, &r, now) {
                    tracing::warn!("idempotency key not stored: {e}");
                }
            }
            result
        }
    };
    // REQ: API-002, AGT-003 (ADR-181) — an import that stores something runs to its end in a task of
    // its own, with its audit entry and its key's record, whether or not the client waits.
    // REQ: API-014, NFR-005 (ADR-268) — so does a preview: the node's one place for an import is
    // given back when the work has ended, not when the client stops waiting for it.
    let result = tokio::spawn(work).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a settings import's task failed");
        Err(Problem::internal(
            "the import didn't finish; the server log says why",
        ))
    });
    match result {
        Ok(out) => {
            let version = out.config_version;
            let mut r = axum::Json(out).into_response();
            if let Ok(v) = HeaderValue::from_str(&format!("\"{version}\"")) {
                r.headers_mut().insert(header::ETAG, v);
            }
            r
        }
        Err(e) => e.into_response(),
    }
}
