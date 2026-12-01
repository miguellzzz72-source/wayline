//! What kind of device each address is (REQ: OBS-025; T13.3, ADR-117).

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::get;

use crate::Shared;
use crate::model::{DeviceIdentity, Items};
use crate::problem::Problem;

pub(crate) fn routes(backend: Shared) -> axum::Router {
    axum::Router::new()
        .route("/api/v1/clients/identities", get(identities))
        .route("/api/v1/clients/{id}/identity", get(identity))
        .with_state(backend)
}

/// What each device looks like (OBS-025).
///
/// One row per device seen in the last day (every node's, in a cluster: the most confident
/// guess per device): the product (`Roku player`), its class (`streaming`), how sure
/// (`likely` from a score of 0.6, `possibly` from 0.35, else `unknown` with the MAC vendor
/// alone), the vendor, and `suggestedGroup` when a group's `device_classes` asks for it. A
/// device's `[[client]] kind` wins (`source: override`). Guessed from the MAC vendor, the names
/// the device announces, and the domains it talks to; it never changes how a query is
/// answered. Empty at query-log privacy level 1 and above, or with `[identify] enabled = false`.
#[utoipa::path(get, path = "/api/v1/clients/identities", tag = "config",
    responses((status = 200, body = Items<DeviceIdentity>, description = "The identities, by device.")))]
pub(crate) async fn identities(State(b): State<Shared>) -> Json<Items<DeviceIdentity>> {
    let (items, missing_nodes) =
        tokio::task::spawn_blocking(move || (b.identities(), b.missing_nodes()))
            .await
            .unwrap_or_default();
    Json(Items {
        items,
        missing_nodes,
    })
}

/// What one device looks like, and why (OBS-025).
///
/// `id` is the device's address, or a named device's name: its first address key (one seen in
/// the last day first), or, for a device named only by its MAC, an address where that MAC is
/// recognized as the device now (REQ: FLT-006, ADR-211; `client` says which; `not_seen` with the
/// name when there is none). The answer carries the evidence: the signature's domains the device talked to and their weights, the
/// MAC prefix and vendor, the announced name that matched, every name and domain seen, and a
/// runner-up within 0.1 ("could also be …"). `available: false` with `reason`: `disabled`,
/// `privacy_level`, `not_seen` (no queries from it in the last day), or `client_id` (a device
/// recognized by client ID, given by its name: it isn't classified; REQ: API-010, ADR-218).
#[utoipa::path(get, path = "/api/v1/clients/{id}/identity", tag = "config",
    params(("id" = String, Path, description = "An address, or a named device's name (its first address, or where its MAC is recognized now).")),
    responses(
        (status = 200, body = DeviceIdentity, description = "The identity and its evidence."),
        (status = 404, body = Problem, description = "No named device by that name, and not an address."),
        (status = 422, body = Problem, description = "`client_id_given`: a client ID was given (a device is given by its name)."),
    ))]
pub(crate) async fn identity(
    State(b): State<Shared>,
    ext: axum::http::Extensions,
    Path(id): Path<String>,
) -> Result<Json<DeviceIdentity>, Problem> {
    // REQ: FLT-006, AGT-004 (ADR-183, ADR-210) — the MAC a device here could be named by, where it
    // comes from, whether it is shared, and why a router's MAC isn't offered go only to a caller
    // who may read the devices: a MAC is what `/api/v1/clients` shows in a device's keys, and the
    // reason says that a router lists the address. (MCP's `identify_device` reaches this route as
    // the caller, so it follows.)
    let shows_macs = crate::auth::routes::principal(&ext)
        .is_ok_and(|who| crate::auth::agent::may_read_clients(&who));
    let mut found = tokio::task::spawn_blocking(move || b.identity(&id))
        .await
        .map_err(|e| Problem::internal(format!("request worker failed: {e}")))??;
    if !shows_macs && let Some(r) = found.recognition.as_mut() {
        r.mac = None;
        r.mac_from = None;
        r.mac_shared = false;
        r.mac_withheld = None;
    }
    Ok(Json(found))
}
