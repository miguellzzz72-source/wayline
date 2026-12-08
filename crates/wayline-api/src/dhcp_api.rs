//! REQ: T8.2, API-010 (ADR-248, issue 150) — a DHCP server on another host (dnsmasq on a router
//! Wayline can't read) pushes its leases so devices get names. Needs the operator role, or an
//! agent-kind token with the `dhcp:push` scope (which allows nothing else); audit-logged as
//! `dhcp.push` when a push changes a set. No MCP tool names it.

use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};

use crate::auth::Auth;
use crate::auth::routes::{body, principal, reason, remote};
use crate::model::{DhcpLeasePush, DhcpLeasePushed};
use crate::problem::Problem;
use crate::{Backend, Shared};

/// REQ: API-010 (ADR-248) — the most a push body may be: 2,048 leases at their longest (a host
/// name of 253 bytes) take about 0.9 MiB. A longer body is a 400.
pub const MAX_PUSH_BODY: usize = 1 << 20;

pub(crate) fn write_routes(backend: Shared, auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/dhcp/leases", post(push))
        .layer(DefaultBodyLimit::max(MAX_PUSH_BODY))
        .with_state((backend, auth))
}

/// Push a DHCP server's leases.
///
/// For a DHCP server on another host than this node (a `dnsmasq` Wayline can't read). Replaces
/// everything `source` pushed before with `leases` (so ended leases drop out; an empty list clears
/// the source) and names those devices in the query log and the clients list, below the routers
/// Wayline reads itself. At most 8 sources hold a set at once, at most 2,048 leases across all
/// of them, and a body is at most 1 MiB. A host name always names a device; the MAC addresses of a
/// source may identify devices (as a router's do) only when `[clients] dhcp_push_sources` lists it:
/// the answer says which (`identifies`, also `false` while `router_macs` is off). The list names
/// sources; it does not tie a token to one: any token that may push can push under any source name,
/// replace or clear that source's set, and take up the 8 source slots, so give each DHCP host its
/// own token and trust it as much as that host. A listed source can bind any IPv4 address, as a
/// `[[router]]` can. A lease stops naming its address when it ends; a set not
/// pushed again within 15 minutes stops identifying devices, and one not pushed within an hour is
/// forgotten, as is every set when the node restarts: push on every lease event and at least every
/// 5 to 10 minutes. The set is held on the node that gets the push; the other cluster members learn
/// the names from it through the device-name exchange within about a minute (a full member also
/// takes the MACs of a listed source, for up to 15 minutes after that node last answers), so push to
/// one full member, such as the primary's address. Needs the operator role, or an agent token with
/// the `dhcp:push` scope (which allows nothing else; send `X-Wayline-Reason`). Audit-logged as
/// `dhcp.push` when the set changed.
#[utoipa::path(post, path = "/api/v1/dhcp/leases", tag = "config",
    operation_id = "dhcp_leases_push",
    request_body = DhcpLeasePush,
    responses(
        (status = 200, body = DhcpLeasePushed, description = "What was kept."),
        (status = 400, body = Problem, description = "A bad source name, MAC, address, or host name, more than 2,048 leases, a ninth source, more than 2,048 across all sources, or a body over 1 MiB."),
        (status = 403, body = Problem, description = "Signed in, but not allowed to do this (role, token scope, or agent restriction)."),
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
            // A push that repeats the last set only refreshes its clock: nothing to record.
            if done.changed {
                auth.record(
                    &actor,
                    "dhcp.push",
                    &source,
                    &serde_json::json!({
                        "accepted": done.accepted,
                        "skippedExpired": done.skipped_expired,
                        "skippedUnusable": done.skipped_unusable,
                        "identifies": done.identifies,
                    }),
                );
            }
            Json(done).into_response()
        }
        Ok(Err(e)) => e.into_response(),
        Err(e) => Problem::internal(format!("dhcp push: {e}")).into_response(),
    }
}
