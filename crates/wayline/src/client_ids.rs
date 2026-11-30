//! REQ: OBS-001, OBS-004, API-010 (ADR-218) — devices recognized by client ID as devices of the
//! per-device analytics: which `client_ref` is which device key (published to the aggregator at
//! every device-list change), the node's own history of that (`client-refs.json`, read by the
//! restart replay), and the names the API shows for the keys and takes for them.
//!
//! The key is made from the device's name (`wayline_telemetry::client_id::key`), never from an
//! ID; the API shows the name, never the key or an ID. The history file is node-local: never
//! replicated, shipped, backed up or put in a support package; it holds only `client_ref`s, times
//! and keys.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use wayline_policy::ClientTable;
use wayline_telemetry::client_id::{self, Span, Spans};

/// The history file, in the data directory.
pub(crate) const FILE: &str = "client-refs.json";
/// The history file's format.
const VERSION: u32 = 1;

/// Whether a device of this name can be keyed: a name that is an address, or starts with `id:`,
/// couldn't be given back as a `client` (it would read as an address, or be refused as an ID).
pub(crate) fn keyable(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty()
        && n.parse::<IpAddr>().is_err()
        && !n.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("id:"))
}

/// REQ: OBS-001 (ADR-218) — `(client_ref, key)` of every device in `clients` that has an `id:`
/// key: the table the aggregator keys by. Empty when none has one.
pub(crate) fn refs(clients: &ClientTable) -> Vec<(u32, [u8; 16])> {
    clients
        .clients()
        .iter()
        .enumerate()
        .filter(|(i, c)| clients.has_client_id(*i) && keyable(&c.name))
        .filter_map(|(i, c)| {
            let r = u32::try_from(i).ok()?.checked_add(1)?;
            Some((r, client_id::key(&c.name)))
        })
        .collect()
}

/// REQ: API-010 (ADR-218) — the devices recognized by client ID in the device list in force, by
/// key and by name (any case).
#[derive(Debug, Default)]
pub(crate) struct Names {
    by_key: HashMap<[u8; 16], String>,
    by_name: HashMap<String, [u8; 16]>,
}

impl Names {
    pub(crate) fn of(clients: &ClientTable) -> Self {
        let mut n = Self::default();
        for (i, c) in clients.clients().iter().enumerate() {
            if clients.has_client_id(i) && keyable(&c.name) {
                let k = client_id::key(&c.name);
                n.by_key.insert(k, c.name.to_string());
                n.by_name.insert(c.name.to_ascii_lowercase(), k);
            }
        }
        n
    }

    /// The configured name of the device whose key is `key`.
    pub(crate) fn name(&self, key: &[u8; 16]) -> Option<&str> {
        self.by_key.get(key).map(String::as_str)
    }

    /// The key and configured name of the device named `name` (any case).
    pub(crate) fn device(&self, name: &str) -> Option<([u8; 16], &str)> {
        let k = *self.by_name.get(&name.trim().to_ascii_lowercase())?;
        Some((k, self.name(&k)?))
    }
}

pub(crate) use wayline_api::client_ids::{id_value_refused, is_id_value};

// ---- The history (`client-refs.json`) ----

#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    version: u32,
    spans: Vec<SavedSpan>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedSpan {
    from_us: u64,
    to_us: Option<u64>,
    /// `(client_ref, key)`.
    refs: Vec<(u32, Ipv6Addr)>,
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(FILE)
}

/// A file that doesn't parse is logged once per process.
static BAD_LOGGED: AtomicBool = AtomicBool::new(false);

/// REQ: OBS-004 (ADR-218, condition 7) — the node's history, or `None` without one. A file that
/// doesn't parse, or of another version, is ignored (logged once): the rows it would have named
/// keep their addresses, never a device from today's list (ADR-040).
pub(crate) fn load(data_dir: &Path) -> Option<Spans> {
    let bytes = std::fs::read(path(data_dir)).ok()?;
    match serde_json::from_slice::<Saved>(&bytes) {
        Ok(s) if s.version == VERSION => Some(Spans::new(
            s.spans
                .into_iter()
                .map(|x| Span {
                    from_us: x.from_us,
                    to_us: x.to_us,
                    refs: x.refs.into_iter().map(|(r, k)| (r, k.octets())).collect(),
                })
                .collect(),
        )),
        _ => {
            if !BAD_LOGGED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    file = %path(data_dir).display(),
                    "analytics: the client-ID device history isn't readable; it is started \
                     afresh, and queries logged before now keep their addresses after a restart"
                );
            }
            None
        }
    }
}

/// Writes the history atomically (a temporary file, then a rename).
fn save(data_dir: &Path, spans: &Spans) {
    let saved = Saved {
        version: VERSION,
        spans: spans
            .spans()
            .iter()
            .map(|s| SavedSpan {
                from_us: s.from_us,
                to_us: s.to_us,
                refs: s
                    .refs
                    .iter()
                    .map(|(r, k)| (*r, Ipv6Addr::from(*k)))
                    .collect(),
            })
            .collect(),
    };
    let file = path(data_dir);
    let tmp = file.with_extension("json.tmp");
    let r = serde_json::to_vec(&saved)
        .map_err(std::io::Error::other)
        .and_then(|b| std::fs::write(&tmp, b))
        .and_then(|()| std::fs::rename(&tmp, &file));
    if let Err(e) = r {
        tracing::warn!(
            "analytics: the client-ID device history wasn't saved to {}: {e}",
            file.display()
        );
    }
}

/// REQ: OBS-004 (ADR-218, condition 7) — the device list in force from `at_us` on (a start, a
/// reload): a span is added when it differs from the last, the history is pruned to what the
/// query log keeps (`retention_days`) and to [`client_id::MAX_SPANS`], and written. Nothing is
/// written while no device ever had an `id:` key.
pub(crate) fn record_change(
    data_dir: &Path,
    at_us: u64,
    refs: Vec<(u32, [u8; 16])>,
    retention_days: u32,
) {
    let had = path(data_dir).exists();
    if !had && refs.is_empty() {
        return;
    }
    let mut spans = load(data_dir).unwrap_or_default();
    let added = spans.push(at_us, refs);
    let before = spans.spans().len();
    spans.prune(at_us.saturating_sub(u64::from(retention_days).saturating_mul(86_400_000_000)));
    if added || !had || spans.spans().len() != before {
        save(data_dir, &spans);
    }
}

/// REQ: OBS-004 (ADR-218) — a clean stop at `at_us`: the span in force ends there.
pub(crate) fn record_stop(data_dir: &Path, at_us: u64) {
    if let Some(mut spans) = load(data_dir) {
        spans.close(at_us);
        save(data_dir, &spans);
    }
}

/// Microseconds since the Unix epoch, now.
pub(crate) fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(toml: &str) -> ClientTable {
        let cfg = wayline_config::Loader::new()
            .toml_str("t.toml", toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config;
        ClientTable::from_config(&cfg)
    }

    const DEVICES: &str = r#"
[[client]]
name = "tv"
match = ["10.0.0.20"]

[[client]]
name = "Phone-A"
match = ["id:fake-alpha-1"]

[[client]]
name = "laptop"
match = ["10.0.0.30", "id:fake-gamma-3"]
"#;

    // REQ: OBS-001, API-010 (ADR-218) — the devices with an `id:` key, and only they, get a key,
    // by their configured index + 1; names are found in any case and give back the configured one.
    #[test]
    fn obs_001_devices_with_an_id_have_keys_by_index_and_name() {
        let t = table(DEVICES);
        assert_eq!(
            refs(&t),
            vec![
                (2, client_id::key("phone-a")),
                (3, client_id::key("laptop"))
            ]
        );
        let n = Names::of(&t);
        assert_eq!(
            n.device("PHONE-a"),
            Some((client_id::key("phone-a"), "Phone-A"))
        );
        assert_eq!(n.name(&client_id::key("laptop")), Some("laptop"));
        assert_eq!(n.device("tv"), None, "no ID: its address is its key");
        assert_eq!(
            refs(&table(
                "[[client]]\nname = \"tv\"\nmatch = [\"10.0.0.20\"]\n"
            )),
            Vec::new()
        );
    }

    // REQ: OBS-004 (ADR-218, condition 7) — the history is written atomically, only when there is
    // something to keep, grows a span only when the list changes, ends the span in force at a clean
    // stop, and keeps nothing older than the query log's retention.
    #[test]
    fn obs_004_history_file_follows_the_device_list() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        record_change(d, 1_000, Vec::new(), 30);
        assert!(!path(d).exists(), "no device with an ID: no file");
        let a = vec![(1, client_id::key("phone-a"))];
        record_change(d, 2_000, a.clone(), 30);
        record_change(d, 3_000, a.clone(), 30);
        assert_eq!(load(d).unwrap().spans().len(), 1, "unchanged list");
        record_change(d, 4_000, vec![(1, client_id::key("phone-b"))], 30);
        record_stop(d, 5_000);
        let s = load(d).unwrap();
        assert_eq!(s.spans().len(), 2);
        assert_eq!(s.spans()[1].to_us, Some(5_000));
        assert!(!d.join("client-refs.json.tmp").exists());
        // Only refs, times and keys: nothing else is in the file.
        let text = std::fs::read_to_string(path(d)).unwrap();
        assert!(!text.contains("phone"), "{text}");
        // Days later, the old spans fall out with the query log's retention (1 day here).
        let later = 4_000 + 3 * 86_400_000_000;
        record_change(d, later, a, 1);
        let s = load(d).unwrap();
        assert_eq!(s.spans().len(), 1, "{s:?}");
        assert_eq!(s.spans()[0].from_us, later);
    }
}
