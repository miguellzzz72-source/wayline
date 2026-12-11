//! REQ: T8.2 (issue 150) — a DHCP server on another host (dnsmasq on a router Wayline can't
//! read) pushes its leases so devices get names. Needs the operator role; audit-logged as
//! `dhcp.push`. No agent scope names it, so agents are refused.

use std::sync::Arc;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

use crate::auth::Auth;
use crate::auth::routes::{body, principal, reason, remote};
use crate::model::{DhcpLeasePush, DhcpLeasePushed};
use crate::problem::Problem;
use crate::{Backend, Shared};

pub(crate) fn write_routes(backend: Shared, auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/dhcp/leases", post(push))
        .with_state((backend, auth))
}

/// Push a DHCP server's leases.
///
/// Replaces everything `source` pushed before with `leases` (so ended leases drop out; an empty
/// list clears the source) and names those devices in the query log and the clients list, below
/// the routers Wayline reads itself. A source that stays silent for an hour is forgotten, so
/// push on every lease event and at least every 15 minutes. Held on the node that gets the push
/// (not copied to other nodes). Needs the operator role; audit-logged as `dhcp.push`.
#[utoipa::path(post, path = "/api/v1/dhcp/leases", tag = "config",
    request_body = DhcpLeasePush,
    responses(
        (status = 200, body = DhcpLeasePushed, description = "What was kept."),
        (status = 400, body = Problem, description = "A bad source name, MAC, address, or host name, or too many leases."),
    ))]
pub(crate) async fn push(
    State((backend, auth)): State<(Shared, Arc<Auth>)>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
    b: Result<Json<DhcpLeasePush>, JsonRejection>,
) -> Response {
    let req = match body(b) {
        Ok(r) => r,
        Err(p) => return p.into_response(),
    };
    let p = match principal(&ext) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let actor = auth.actor(&p, remote(&auth, &ext, &headers), reason(&headers));
    let source = req.source.clone();
    let b2: Arc<dyn Backend> = Arc::clone(&backend);
    match tokio::task::spawn_blocking(move || b2.dhcp_leases_push(req)).await {
        Ok(Ok(done)) => {
            auth.record(
                &actor,
                "dhcp.push",
                &source,
                &serde_json::json!({ "accepted": done.accepted, "skippedExpired": done.skipped_expired }),
            );
            Json(done).into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(e) => Problem::internal(format!("dhcp push: {e}")).into_response(),
    }
}
