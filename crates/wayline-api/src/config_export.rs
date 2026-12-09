//! REQ: API-007 (GitHub issue #196) — a partial configuration export: the admin picks sections
//! (quick rules, devices, groups, lists, ...) and downloads them as one JSON file. It is a
//! readable copy of the configuration in effect, not a restorable archive (`wayline backup`
//! is that). It holds no users, tokens, or passwords, and no router or alert-destination
//! sections, whose definitions point at credentials; upstream, list and group definitions go
//! through the support package's classification (`wayline-support`), so credentials in them
//! (DoH `headers`, plugin `args`, `user:pass@` and `?token=` in URLs) are removed and the
//! paths of what was removed are listed under `removed`. Admin only; audited as `config.export`.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use utoipa::IntoParams;

use crate::auth::Auth;
use crate::auth::routes::{principal, reason, remote};
use crate::problem::Problem;
use crate::{Shared, blocking};

/// The sections an export can hold (`sections=all` is every one of them).
pub const SECTIONS: &[&str] = &[
    "rules",
    "clients",
    "groups",
    "lists",
    "upstreams",
    "upstream_groups",
    "records",
    "zones",
    "forwards",
];

pub(crate) fn admin_routes(backend: Shared, auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/config/export", get(export))
        .with_state((backend, auth))
}

/// `GET /api/v1/config/export` parameters.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ExportQuery {
    /// Comma-separated sections: `rules`, `clients`, `groups`, `lists`, `upstreams`,
    /// `upstream_groups`, `records`, `zones`, `forwards`, or `all` (the default).
    pub sections: Option<String>,
}

/// The sections `raw` names, in `SECTIONS` order; a problem for an unknown one.
pub fn parse_sections(raw: Option<&str>) -> Result<Vec<&'static str>, Problem> {
    let raw = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    let named: Vec<&str> = raw.split(',').map(str::trim).collect();
    if named.contains(&"all") {
        return Ok(SECTIONS.to_vec());
    }
    if let Some(bad) = named.iter().find(|n| !SECTIONS.contains(n)) {
        return Err(
            Problem::invalid(format!("`sections`: `{bad}` isn't a section"))
                .hint(format!("Use `all` or any of: {}.", SECTIONS.join(", "))),
        );
    }
    Ok(SECTIONS
        .iter()
        .copied()
        .filter(|s| named.contains(s))
        .collect())
}

fn to_json<T: serde::Serialize>(items: Vec<T>) -> Result<Value, Problem> {
    serde_json::to_value(items)
        .map_err(|e| Problem::internal(format!("a section couldn't be written: {e}")))
}

/// Download part of the configuration as JSON.
///
/// `sections` picks what is in the file: `rules` (quick rules), `clients` (devices), `groups`,
/// `lists`, `upstreams`, `upstream_groups`, `records` (local names), `zones`, `forwards`, or
/// `all` (the default). It is an indented copy of what is in effect, to keep or compare, and
/// nothing in it can be restored with a command (use `wayline backup create` for a restorable
/// backup).
///
/// Secrets are left out. There are no users, API tokens or passwords, and no routers or alert
/// destinations. Upstream, list and group definitions go through the support package's
/// classification at level `none`: a DoH upstream's `headers`, a plugin's `args`, and the
/// `user:pass@` and `?token=` parts of upstream, proxy, relay and list URLs are removed, and
/// `removed` lists the field paths that were. The URLs of forwarded domains lose the same parts.
/// `zones` is a summary (name, groups, zone file path, record count, negative TTL), not the
/// records. `configVersion` is read before the sections. Admin only; audited as `config.export`.
#[utoipa::path(get, path = "/api/v1/config/export", tag = "config",
    params(ExportQuery),
    responses(
        (status = 200, content_type = "application/json", body = Object,
            description = "The export, as an attachment named `wayline-config-<time>.json`."),
        (status = 400, body = Problem, description = "A section is unknown."),
        (status = 500, body = Problem, description = "A section couldn't be written."),
    ))]
// The backend reads stay inside `blocking(..)`, in this function (the CLU-004 guard reads the text).
#[allow(clippy::too_many_lines)]
pub(crate) async fn export(
    State((backend, auth)): State<(Shared, Arc<Auth>)>,
    Query(q): Query<ExportQuery>,
    headers: HeaderMap,
    ext: axum::http::Extensions,
) -> Response {
    let p = match principal(&ext) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };
    let sections = match parse_sections(q.sections.as_deref()) {
        Ok(s) => s,
        Err(e) => return e.into_response(),
    };
    let actor = auth.actor(&p, remote(&auth, &ext, &headers), reason(&headers));
    let s2 = sections.clone();
    // REQ: CLU-004 (ADR-174) — the reads can wait for the cluster: off the worker.
    let body = match blocking(move || {
        let b = &backend;
        // The version first: the sections are never older than the version they name.
        let config_version = b.config_version();
        // The definitions of one kind, as in the files, without their secrets (the support
        // package's classification, at level `none`).
        let mut removed = std::collections::BTreeSet::new();
        let mut entries = |kind: &str| -> Result<Value, Problem> {
            let defs: Vec<Value> = b
                .config_entries(Some(kind))
                .into_iter()
                .filter_map(|e| e.definition)
                .collect();
            let view = wayline_support::classify::export_view(&json!({ kind: defs }));
            removed.extend(view.dropped);
            removed.extend(view.unclassified);
            view.value
                .get(kind)
                .cloned()
                .ok_or_else(|| Problem::internal("a section couldn't be written"))
        };
        let mut out = Map::new();
        for s in &s2 {
            let v = match *s {
                "rules" => to_json(b.rules())?,
                "clients" => {
                    let mut v = to_json(b.clients())?;
                    // What was seen lately is state, not configuration.
                    if let Some(a) = v.as_array_mut() {
                        a.iter_mut().filter_map(Value::as_object_mut).for_each(|o| {
                            o.remove("identity");
                        });
                    }
                    v
                }
                "groups" => entries("group")?,
                "lists" => entries("list")?,
                "upstreams" => entries("upstream")?,
                "upstream_groups" => entries("upstream_group")?,
                "records" => to_json(b.local_names())?,
                // A summary: the zone files and inline records aren't read back.
                "zones" => to_json(b.zones())?,
                "forwards" => {
                    let mut f = b.forwards();
                    for x in &mut f {
                        x.servers = x
                            .servers
                            .iter()
                            .map(|u| wayline_support::classify::export_url(u))
                            .collect();
                    }
                    to_json(f)?
                }
                _ => continue,
            };
            out.insert((*s).to_owned(), v);
        }
        Ok(json!({
            "format": "wayline-config-export",
            "version": 1,
            "created": b.now_unix_seconds(),
            "configVersion": config_version,
            "removed": removed,
            "sections": out,
        }))
    })
    .await
    {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let name = format!(
        "wayline-config-{}.json",
        body["created"].as_u64().unwrap_or(0)
    );
    auth.record(
        &actor,
        "config.export",
        &name,
        &json!({ "sections": sections }),
    );
    // Indented: it is a copy to read.
    let Ok(text) = serde_json::to_vec_pretty(&body) else {
        return Problem::internal("the export couldn't be written").into_response();
    };
    let mut resp = text.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}
