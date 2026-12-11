//! Environment-variable overrides: `WAYLINE_<SECTION>_<KEY>=value`.
//!
//! REQ: OPS-005 — precedence is defaults < files < env < CLI flags (`spec/08` §5).
//!
//! Variable names are resolved against the *schema* (the serialized defaults), so keys that
//! contain underscores work: `WAYLINE_CACHE_MAX_TTL` → `cache.max_ttl`,
//! `WAYLINE_TELEMETRY_QLOG_RETENTION_DAYS` → `telemetry.qlog.retention_days`.
//! Keys of `[node]` may omit the section: `WAYLINE_ROLE` → `node.role`.
//! Values are coerced to the type of the field they override.
//!
//! Unknown `WAYLINE_*` variables are warnings, not errors: Kubernetes injects
//! `WAYLINE_PORT`, `WAYLINE_SERVICE_HOST`, ... for any Service named `wayline`, and a
//! hard error would crash-loop the pod.

use toml::{Table, Value};

use crate::ConfigError;

pub const ENV_PREFIX: &str = "WAYLINE_";

/// Variables consumed by the binary itself rather than mapped onto the schema.
const RESERVED: &[&str] = &[
    "CONFIG",
    "NODE_CONFIG",
    "LOG",
    "LOG_FORMAT",
    "BOOTSTRAP_ADMIN_USER",
    "BOOTSTRAP_ADMIN_PASSWORD",
    "BOOTSTRAP_ADMIN_PASSWORD_HASH",
    "NODE_IPS",
    // How it was installed, for the update status (ADR-046; image, Helm, install.sh).
    "INSTALL",
    // REQ: OPS-014 (ADR-182) — the update channel install.sh sets for a native node and its root
    // update service, and where that service's health check asks.
    "UPDATE_CHANNEL",
    "UPDATE_HEALTH_URL",
    // T6.14 — the Kubernetes node and pod (downward API, set by the Helm charts).
    "KUBE_NODE",
    "POD",
    // REQ: FLT-017 — the workload watcher's test hook (a pods file instead of an API server).
    "KUBERNETES_FIXTURE",
    // REQ: CLU-014 — the drill test hooks (the gap between drills, the "came back" check, how
    // long missing parts are retried).
    "DRILL_GAP_SECS",
    "DRILL_RETURN_SECS",
    "DRILL_RETRY_SECS",
    "DRILL_IGNORE_HEALTH",
    // REQ: CLU-009 (ADR-234) — the Helm chart's `resolvers.site.required`.
    "CLUSTER_SITE_REQUIRED",
];

/// REQ: CLU-009 (ADR-233) — the site variable; it counts as unset when empty.
pub const SITE_VAR: &str = "WAYLINE_CLUSTER_SITE";
const SITE_REQUIRED_VAR: &str = "WAYLINE_CLUSTER_SITE_REQUIRED";

/// REQ: CLU-009 (ADR-233) — what the environment says of this node's site.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SiteEnv {
    /// `WAYLINE_CLUSTER_SITE` is set and not empty: it is the node's site.
    pub set: bool,
    /// `WAYLINE_CLUSTER_SITE` is set but empty (or only spaces): ignored.
    pub empty: bool,
    /// `WAYLINE_CLUSTER_SITE_REQUIRED` is true (`true`, `1`, `yes` or `on`, as any boolean
    /// variable): the node is not ready without a site from the variable.
    pub required: bool,
}

impl SiteEnv {
    /// Reads `vars` as [`crate::Loader::env`] takes them.
    pub fn from_vars<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut out = Self::default();
        for (k, v) in vars {
            let v = v.as_ref().trim();
            match k.as_ref() {
                SITE_VAR => {
                    out.set = !v.is_empty();
                    out.empty = v.is_empty();
                }
                SITE_REQUIRED_VAR => {
                    out.required = bool_word(v) == Some(true);
                }
                _ => {}
            }
        }
        out
    }

    /// Reads the process environment (non-UTF-8 variables are skipped).
    pub fn from_process() -> Self {
        Self::from_vars(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        )
    }

    /// Required, and the variable gives no site: the node must not become ready.
    pub fn missing(&self) -> bool {
        self.required && !self.set
    }

    /// The node runs with its configured site: the variable is empty, or unset where required.
    pub fn fell_back(&self) -> bool {
        self.empty || self.missing()
    }
}

/// The words a boolean variable takes, in any case: `None` for anything else.
fn bool_word(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Applies matching variables onto `root`, using `defaults` for path resolution and types.
/// Returns warnings; errors are pushed to `errors`.
pub(crate) fn apply(
    root: &mut Table,
    defaults: &Table,
    vars: &[(String, String)],
    errors: &mut Vec<ConfigError>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut sorted: Vec<&(String, String)> = vars
        .iter()
        .filter(|(k, _)| k.starts_with(ENV_PREFIX))
        .collect();
    sorted.sort();
    for (name, raw) in sorted {
        let rest = &name[ENV_PREFIX.len()..];
        if name == SITE_REQUIRED_VAR && bool_word(raw).is_none() {
            warnings.push(format!(
                "{SITE_REQUIRED_VAR} is `{raw}`, not a boolean: the site isn't required"
            ));
        }
        if RESERVED.contains(&rest) {
            continue;
        }
        if name == SITE_VAR && raw.trim().is_empty() {
            warnings.push(format!(
                "{SITE_VAR} is empty: ignoring it, the site is `[cluster] site` from the config files"
            ));
            continue;
        }
        let parts: Vec<String> = rest
            .to_ascii_lowercase()
            .split('_')
            .map(str::to_owned)
            .collect();
        let path = resolve(defaults, &parts).or_else(|| {
            let node = defaults.get("node")?.as_table()?;
            resolve(node, &parts).map(|mut p| {
                p.insert(0, "node".to_owned());
                p
            })
        });
        let Some(path) = path else {
            warnings.push(format!("ignoring unknown environment variable {name}"));
            continue;
        };
        let dotted = path.join(".");
        let Some(template) = lookup(defaults, &path) else {
            continue;
        };
        match coerce(raw, template) {
            Ok(v) => set(root, &path, v),
            Err(msg) => errors.push(ConfigError::new(format!("{dotted} (from {name})"), msg)),
        }
    }
    warnings
}

/// Greedy longest-key-first match of `parts` (already lowercase) against nested tables.
fn resolve(table: &Table, parts: &[String]) -> Option<Vec<String>> {
    for take in (1..=parts.len()).rev() {
        let key = parts[..take].join("_");
        let Some(value) = table.get(&key) else {
            continue;
        };
        let rest = &parts[take..];
        if rest.is_empty() {
            if is_leaf(value) {
                return Some(vec![key]);
            }
        } else if let Value::Table(inner) = value
            && let Some(mut tail) = resolve(inner, rest)
        {
            tail.insert(0, key);
            return Some(tail);
        }
    }
    None
}

/// A key that env can set: not a table, and not an array of tables (e.g. `[[listen]]`).
fn is_leaf(value: &Value) -> bool {
    match value {
        Value::Table(_) => false,
        Value::Array(items) => !items.iter().any(Value::is_table),
        _ => true,
    }
}

fn lookup<'a>(table: &'a Table, path: &[String]) -> Option<&'a Value> {
    let (last, init) = path.split_last()?;
    let mut t = table;
    for k in init {
        t = t.get(k)?.as_table()?;
    }
    t.get(last)
}

fn set(root: &mut Table, path: &[String], value: Value) {
    let Some((last, init)) = path.split_last() else {
        return;
    };
    let mut t = root;
    for k in init {
        let entry = t
            .entry(k.clone())
            .or_insert_with(|| Value::Table(Table::new()));
        if !entry.is_table() {
            *entry = Value::Table(Table::new());
        }
        let Value::Table(inner) = entry else {
            return;
        };
        t = inner;
    }
    t.insert(last.clone(), value);
}

fn coerce(raw: &str, template: &Value) -> Result<Value, String> {
    let raw_t = raw.trim();
    match template {
        Value::String(_) => Ok(Value::String(raw.to_owned())),
        Value::Integer(_) => raw_t
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| format!("expected an integer, got `{raw}`")),
        Value::Float(_) => raw_t
            .parse::<f64>()
            .map(Value::Float)
            .map_err(|_| format!("expected a number, got `{raw}`")),
        Value::Boolean(_) => bool_word(raw_t)
            .map(Value::Boolean)
            .ok_or_else(|| format!("expected a boolean, got `{raw}`")),
        Value::Array(_) => {
            // Accept a TOML inline array (`["a", "b"]`) or a comma-separated list of strings.
            if raw_t.starts_with('[') {
                let text = format!("v = {raw_t}");
                crate::check_depth(&text).map_err(|e| format!("invalid TOML array: {e}"))?;
                let doc: Table = toml::from_str(&text)
                    .map_err(|e| format!("invalid TOML array `{raw}`: {e}"))?;
                doc.get("v")
                    .cloned()
                    .ok_or_else(|| format!("invalid TOML array `{raw}`"))
            } else if raw_t.is_empty() {
                Ok(Value::Array(Vec::new()))
            } else {
                Ok(Value::Array(
                    raw_t
                        .split(',')
                        .map(|s| Value::String(s.trim().to_owned()))
                        .collect(),
                ))
            }
        }
        Value::Datetime(_) | Value::Table(_) => {
            Err("this key cannot be set from the environment".to_owned())
        }
    }
}
