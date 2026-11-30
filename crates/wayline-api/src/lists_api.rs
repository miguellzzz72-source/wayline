//! REQ: FLT-004, API-002 (ADR-206; GitHub issue #125) — Check now and Refresh now for one
//! configured list. Both run where lists are downloaded (this node, or in a cluster the primary,
//! which a replica asks), need the operator role, and are audited (`list.check`, `list.refresh`).
//! An agent token may check a list (`config:write:lists`, as for the pre-save check of a list);
//! Refresh now is an operator's button, and agent tokens are refused (`auth::agent`).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};

use crate::auth::Auth;
use crate::auth::routes::{principal, reason, remote};
use crate::model::ListNowResult;
use crate::problem::Problem;
use crate::{ListNowWrite, Shared};

type Ctx = (Shared, Arc<Auth>);

/// The two operations (operator).
pub(crate) fn routes(backend: Shared, auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/lists/{name}/check", post(check_now))
        .route("/api/v1/lists/{name}/refresh", post(refresh_now))
        .with_state((backend, auth))
}

/// Check one configured list now, changing nothing (FLT-004, ADR-206).
///
/// Downloads the saved list's source once, the way its refresh would (the same size limit,
/// timeout and refusal of link-local addresses, one attempt, without validators), or reads its
/// file or rules, then makes a refresh's checks and parses it as the compiler would. Answers with
/// `ok`, what a refresh would do now (`outcome`), the rules, the lines it couldn't use (up to 10,
/// with why), the size and the time, and the node that ran it. Nothing is stored and the list's
/// state is unchanged. Runs where lists are downloaded: in a cluster, the primary (a replica asks
/// it). A list that is off is checked too, and the answer says so (`enabled`). At most one check
/// of a list every 10 seconds, and two checks or refreshes at once, per node (429 with
/// `Retry-After`). Needs the operator role (agents: `config:write:lists`; an agent gets how many
/// lines couldn't be used and why, never text of the lines, nor why a download failed); audited
/// as `list.check`. For a list read from a local file, only an administrator sees its lines and
/// what went wrong reading it (ADR-180): anyone else is told only whether it worked.
#[utoipa::path(post, path = "/api/v1/lists/{name}/check", tag = "config",
    params(("name" = String, Path, description = "The configured list, as `GET /api/v1/lists` names it.")),
    responses(
        (status = 200, body = ListNowResult, description = "Checked: `ok`, or why not."),
        (status = 404, body = Problem, description = "No configured list by that name."),
        (status = 429, body = Problem, description = "This list was checked less than 10 seconds ago, or two checks or refreshes are running on the node (`rate_limited`, with `Retry-After`)."),
        (status = 503, body = Problem, description = "This node doesn't download lists, or the primary runs an older version (`unavailable`); or it is a cluster replica and the primary can't be reached (`node_unreachable`)."),
    ))]
pub(crate) async fn check_now(
    State((backend, auth)): State<Ctx>,
    Path(name): Path<String>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
) -> Result<Json<ListNowResult>, Problem> {
    now(&backend, &auth, name, false, &headers, &ext)
        .await
        .map(Json)
}

/// Refresh one configured list now (FLT-004, ADR-206).
///
/// The list's own refresh, as the schedule makes it, at once and for this list only: a
/// conditional request (an unchanged list costs one small request), stored and compiled into the
/// filter only when the content changed. One attempt: no retries (the schedule's refreshes keep
/// them). A success is recorded as a scheduled one is: it clears the list's error, its failure
/// count and its retry backoff. A failure or a held download records only why (shown at once)
/// and counts no failure: the failure count and the retry ladder stay as they were, and the next
/// automatic refresh or retry is never later than it was. After a failure on a list that was
/// healthy and isn't held, the schedule refreshes it again 5 minutes after the press, which
/// clears the error if the source is back and counts as a failure if it isn't. A held download
/// schedules nothing and cancels a refresh an earlier failed press brought forward, and a failed
/// press on a held list schedules nothing either (the second look is the next scheduled refresh,
/// or another press). A list held for
/// shrinking (ADR-147) is taken while its source still serves the content that was held. A file
/// list is read again, inline rules are taken again. The other lists are left alone. Answers with
/// `outcome` (`updated`, `unchanged`, `held`, `failed`), the list's `state` afterwards, the stored
/// copy's size and lines, the time, and the node that ran it. Runs where lists are downloaded: in
/// a cluster, the primary (a replica asks it). A list that is off is refreshed too (its copy is
/// kept for when it's switched on). At most one refresh of a list every 10 seconds, and two
/// checks or refreshes at once, per node (429 with `Retry-After`). If a refresh of the list was
/// already under way, the answer waits for it, at most a download's time limit and a minute: then
/// 503 with `Retry-After: 30` (it goes on). Needs the operator role; agent tokens are refused (it
/// is an operator's button). Audited as `list.refresh`. For a list read from a local file, only an
/// administrator sees what went wrong reading it (ADR-180).
#[utoipa::path(post, path = "/api/v1/lists/{name}/refresh", tag = "config",
    params(("name" = String, Path, description = "The configured list, as `GET /api/v1/lists` names it.")),
    responses(
        (status = 200, body = ListNowResult, description = "Refreshed, or why not (`outcome`)."),
        (status = 403, body = Problem, description = "The caller isn't an operator, or is an agent token (Refresh now is an operator's button)."),
        (status = 404, body = Problem, description = "No configured list by that name."),
        (status = 429, body = Problem, description = "This list was refreshed less than 10 seconds ago, or two checks or refreshes are running on the node (`rate_limited`, with `Retry-After`)."),
        (status = 503, body = Problem, description = "This node doesn't download lists, the primary runs an older version, or a refresh of the list already under way hasn't ended (`unavailable`, the last with `Retry-After`); or it is a cluster replica and the primary can't be reached (`node_unreachable`)."),
    ))]
pub(crate) async fn refresh_now(
    State((backend, auth)): State<Ctx>,
    Path(name): Path<String>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
) -> Result<Json<ListNowResult>, Problem> {
    now(&backend, &auth, name, true, &headers, &ext)
        .await
        .map(Json)
}

/// Runs the operation on the backend, audits it, and gives an agent what AGT-009 lets it see.
async fn now(
    backend: &Shared,
    auth: &Auth,
    name: String,
    refresh: bool,
    headers: &HeaderMap,
    ext: &axum::http::Extensions,
) -> Result<ListNowResult, Problem> {
    let p = principal(ext)?;
    let actor = auth.actor(&p, remote(auth, ext, headers), reason(headers));
    let mut r = backend
        .list_now(ListNowWrite {
            name: name.clone(),
            refresh,
            by: actor.name.clone(),
            by_admin: crate::config_api::by_admin(&p),
        })
        .await?;
    auth.record(
        &actor,
        if refresh {
            "list.refresh"
        } else {
            "list.check"
        },
        &name,
        &serde_json::json!({ "ok": r.ok, "outcome": r.outcome, "node": r.node, "error": r.error }),
    );
    if p.agent.is_some() {
        // REQ: AGT-009 — the lines are the list's content: an agent gets how many and why, and
        // never text of them.
        r.warnings = crate::config_api::unusable_summary(&r.warnings, "an operator");
        // REQ: AGT-009 — why a download failed (refused, timed out, reset) tells open from closed
        // ports: an agent learns only that it didn't arrive, as with the pre-save check of a
        // list; why a body that did arrive was refused comes without text of its lines. The
        // audit log keeps both.
        r.error = match r.error.take() {
            // A local file's generic reason (ADR-180) says no more than that already.
            Some(e) if e == crate::LOCAL_LIST_ERROR => Some(e),
            Some(_) if !r.ok && r.bytes.is_none() => {
                Some("unreachable (an operator can see why in the UI)".into())
            }
            Some(e) => Some(crate::config_api::error_without_text(&e)),
            None => None,
        };
    }
    Ok(r)
}
