//! Semantic validation beyond what serde enforces. Collects *every* problem, each with its path.
//! REQ: OPS-005, CLU-003 - preserve diagnostic order across file and snapshot validation.

mod auth;
mod cache;
mod clients;
mod cluster;
mod exports;
mod listeners;
mod lists;
mod monitoring;
mod operations;
mod policy;
mod records;
mod routers;
mod routing;

use crate::{Config, ConfigError};
pub use clients::MatchKey;
pub use clients::client_id_keyable_name;
pub use clients::client_id_keyed;
pub use clients::group_site;
pub use listeners::is_loopback_interface_name;
pub use listeners::valid_interface_name;
pub use lists::MAX_LISTS;
pub use lists::valid_list_name;
pub use monitoring::probe_target;
pub use policy::rule_device_known;
pub use routing::UPSTREAM_SCHEMES;

/// Accumulates errors and warnings during validation.
#[derive(Default)]
struct Report {
    errors: Vec<ConfigError>,
    warnings: Vec<String>,
}

impl Report {
    fn err(&mut self, path: impl Into<String>, msg: impl std::fmt::Display) {
        self.errors.push(ConfigError::new(path, msg));
    }
    fn warn(&mut self, msg: impl Into<String>) {
        self.warnings.push(msg.into());
    }
}

/// Run every pass, including after an error, so operators can fix a file in one edit.
pub(crate) fn validate(cfg: &Config) -> Result<Vec<String>, Vec<ConfigError>> {
    let mut r = Report::default();
    listeners::validate(cfg, &mut r);
    routing::validate(cfg, &mut r);
    lists::validate(cfg, &mut r);
    clients::validate(cfg, &mut r);
    policy::validate(cfg, &mut r);
    monitoring::validate(cfg, &mut r);
    // REQ: OPS-010 (T13.4) — a minute to a day, like the API's bounds.
    if !(60..=86_400).contains(&cfg.node.maintenance_default_secs) {
        r.err(
            "node.maintenance_default_secs",
            "from 60 to 86400 seconds (a minute to a day)",
        );
    }
    monitoring::upstream_check(cfg, &mut r);
    exports::validate(cfg, &mut r);
    routers::validate(cfg, &mut r);
    records::validate(cfg, &mut r);
    exports::otlp(cfg, &mut r);
    operations::validate(cfg, &mut r);
    cache::validate(cfg, &mut r);
    auth::validate(cfg, &mut r);
    cluster::validate(cfg, &mut r);
    if r.errors.is_empty() {
        Ok(r.warnings)
    } else {
        Err(r.errors)
    }
}
