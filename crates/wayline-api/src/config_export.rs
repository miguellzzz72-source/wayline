//! REQ: API-007 (GitHub issue #196) — a partial configuration export: the admin picks sections
//! (quick rules, devices, groups, lists, ...) and downloads them as one JSON file. It is a
//! readable copy of the configuration in effect, not a restorable archive (`wayline backup`
//! is that). It holds no users, tokens, or passwords, and no router or alert-destination
//! sections, whose definitions point at credentials. Admin only; audited as `config.export`.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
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

fn to_json<T: serde::Serialize>(items: Vec<T>) -> Value {
    serde_json::to_value(items).unwrap_or_default()
}

/// Download part of the configuration as JSON.
///
/// `sections` picks what is in the file: `rules` (quick rules), `clients` (devices), `groups`,
/// `lists`, `upstreams`, `upstream_groups`, `records` (local names), `zones`, `forwards`, or
/// `all` (the default). It is a copy of what is in effect, to keep or compare: it has no
/// users, tokens, or passwords, and nothing in it can be restored with a command (use
/// `wayline backup create` for a restorable backup). Admin only; audited as `config.export`.
#[utoipa::path(get, path = "/api/v1/config/export", tag = "config",
    params(ExportQuery),
    responses(
        (status = 200, content_type = "application/json", body = Object,
            description = "The export, as an attachment named `wayline-config-<time>.json`."),
        (status = 400, body = Problem, description = "A section is unknown."),
    ))]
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
        let entries = |kind: &str| {
            Value::Array(
                b.config_entries(Some(kind))
                    .into_iter()
                    .filter_map(|e| e.definition)
                    .collect(),
            )
        };
        let mut out = Map::new();
        for s in &s2 {
            let v = match *s {
                "rules" => to_json(b.rules()),
                "clients" => {
                    let mut v = to_json(b.clients());
                    // What was seen lately is state, not configuration.
                    if let Some(a) = v.as_array_mut() {
                        a.iter_mut().filter_map(Value::as_object_mut).for_each(|o| {
                            o.remove("identity");
                        });
                    }
                    v
                }
                "groups" => entries("group"),
                "lists" => entries("list"),
                "upstreams" => entries("upstream"),
                "upstream_groups" => entries("upstream_group"),
                "records" => to_json(b.local_names()),
                "zones" => to_json(b.zones()),
                "forwards" => to_json(b.forwards()),
                _ => continue,
            };
            out.insert((*s).to_owned(), v);
        }
        Ok(json!({
            "format": "wayline-config-export",
            "version": 1,
            "created": b.now_unix_seconds(),
            "configVersion": b.config_version(),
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
    let mut resp = Json(body).into_response();
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}
