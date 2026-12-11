//! REQ: API-014 (ADR-268; GitHub issue #196) — reading a settings file back.
//!
//! The file is read by the types of [`crate::settings_file`] (size first, format before fields,
//! unknown fields refused). Each entry of the kinds asked for is then given one outcome, in the
//! order the kinds depend on each other (upstreams, upstream groups, lists, schedules, groups,
//! devices, local names, forwarded domains, quick rules, mutes):
//!
//! - `add`: the name is new here, and the planner of its kind (the one a change through the API goes
//!   through, unchanged) accepts it, on top of everything the entries before it add;
//! - `unchanged`: the same entry is stored here already, compared after normalisation and with every
//!   credential taken out of BOTH sides (the user part of an address, query values, fragments,
//!   header values: what the export never writes). A credential in the file is therefore never
//!   compared with the stored one, so the answer cannot tell a caller whether a guessed credential
//!   is the stored one (ADR-261 hides stored credentials from every caller); it is not imported
//!   over a stored entry either, and the entry says so;
//! - `conflict`: an entry of that name exists and differs, or a config file (or the cluster version
//!   a promoted primary builds on) defines it. An import never replaces anything and there is no
//!   flag that makes it: the planner's override of a file's entry is not reachable from here, because
//!   every name is classified first, by this module, against the same base a write is checked on;
//! - `refused`: it cannot be imported: a path on this machine (never, for anyone), a program or
//!   socket upstream, content the planner refuses (a reference to something that does not exist, an
//!   invalid value). While one entry is refused nothing is stored;
//! - `needs_value`: a credential was taken out when the file was written (`values_removed`) and the
//!   field holds none now: the entry is not created (the more conservative reading, ADR-268);
//! - `left_out`: an expired rule or mute.
//!
//! Planning runs on a throw-away copy of the stored rows ([`wayline_store::state::State::
//! scratch_copy`]): each entry is planned on it and its rows written to it, so the next entry sees
//! it, and the real database is not touched. An apply then stores every planned row in ONE
//! transaction with ONE version bump, under the same lock a change through the API takes, and
//! reloads once. Nothing is stored on a preview, or when any entry is refused.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wayline_api::model::{
    ClientInput, SettingsImport, SettingsImportEntry, SettingsImportRequest,
};
use wayline_api::problem::{Code, Problem};
use wayline_api::{ClientWrite, ManagedKind, ManagedWrite};
use wayline_config::url_secrets::Shape;
use wayline_config::{Config, FilterList, Upstream};
use wayline_store::state::State;

use super::{
    Sources, WriteBase, kind_name, norm, plan_client, plan_managed, provenance, write_base,
};
use crate::managed::{Entries, Ovr, is_plugin_url};
use crate::settings_file::{self, Kind, SettingsFile};

/// The most entries (names) one import takes: more is a `422` that says to split the file.
pub(crate) const MAX_ENTRIES: usize = 500;

/// How long the checking of one file may take: it is checked between entries.
pub(crate) const BUDGET: Duration = Duration::from_secs(20);

/// The longest text of a name or a reason in an answer.
const SHOWN: usize = 160;

/// `text` as it is shown in an answer: control characters and the characters that reorder or hide
/// the text around them are shown as `?`, and a long text is cut. A name in the file is the
/// author's, so nothing of it reaches an answer, an audit entry or a terminal as it is.
pub(crate) fn shown(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(SHOWN)
        .map(|c| {
            let reorders = matches!(
                c,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            );
            if c.is_control() || reorders { '?' } else { c }
        })
        .collect();
    if text.chars().count() > SHOWN {
        out.push('~');
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Add,
    Unchanged,
    Conflict,
    Refused,
    NeedsValue,
    LeftOut,
}

impl Outcome {
    const ALL: [Outcome; 6] = [
        Outcome::Add,
        Outcome::Unchanged,
        Outcome::Conflict,
        Outcome::Refused,
        Outcome::NeedsValue,
        Outcome::LeftOut,
    ];

    const fn name(self) -> &'static str {
        match self {
            Outcome::Add => "add",
            Outcome::Unchanged => "unchanged",
            Outcome::Conflict => "conflict",
            Outcome::Refused => "refused",
            Outcome::NeedsValue => "needs_value",
            Outcome::LeftOut => "left_out",
        }
    }
}

/// Where a name that is not new is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// Made through the web UI or the API on this node (a stored row).
    Stored,
    /// A config file on this node.
    File,
    /// The cluster version a primary promoted from a replica builds on.
    Inherited,
}

impl Origin {
    const fn name(self) -> &'static str {
        match self {
            Origin::Stored => "stored",
            Origin::File => "file",
            Origin::Inherited => "inherited",
        }
    }
}

/// One entry of the file, ready to be classified.
struct Cand {
    kind: Kind,
    /// As the file writes it.
    name: String,
    /// What the planner is given (a device: its input).
    body: Value,
    /// What a stored entry of the same name is compared with: normalised, with every credential taken
    /// out (the same strip the export applies). `None` when an address of the entry cannot be read
    /// well enough to tell where a credential is: it is then the same as nothing.
    shape: Option<Value>,
    /// Whether the file holds a credential for this entry (an address with a user part, a query
    /// value, a header value): for what is said when the entry is stored here already.
    credential: bool,
    /// Decided before anything stored is looked at.
    pre: Option<(Outcome, String)>,
    /// The fields a credential was taken out of that hold none now.
    missing: Vec<String>,
    /// What the entry refers to: (field, the kind of what it names, the names).
    refs: Vec<(&'static str, Kind, Vec<String>)>,
}

/// One entry of the answer.
struct Entry {
    kind: Kind,
    name: String,
    outcome: Outcome,
    origin: Option<Origin>,
    reason: Option<String>,
    fields: Vec<String>,
    warnings: Vec<String>,
}

impl Entry {
    fn new(c: &Cand, outcome: Outcome) -> Self {
        Self {
            kind: c.kind,
            name: c.name.clone(),
            outcome,
            origin: None,
            reason: None,
            fields: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn model(&self) -> SettingsImportEntry {
        SettingsImportEntry {
            kind: self.kind.name().to_owned(),
            name: shown(&self.name),
            outcome: self.outcome.name().to_owned(),
            origin: self.origin.map(|o| o.name().to_owned()),
            reason: self.reason.as_deref().map(shown),
            fields: self.fields.iter().map(|f| shown(f)).collect(),
            warnings: self.warnings.iter().map(|w| shown(w)).collect(),
        }
    }
}

/// What an apply stores for one entry, and what Git would take for it.
struct Planned {
    /// (`state.db` kind, name, body): the entry's rows, first to last.
    rows: Vec<(String, String, String)>,
    recent_queries: u64,
    warnings: Vec<String>,
    git: GitItem,
}

enum GitItem {
    Managed {
        kind: ManagedKind,
        name: String,
        body: Value,
        after: Option<Value>,
    },
    Client(Value),
}

/// What checking the file found.
pub(crate) struct Plan {
    entries: Vec<Entry>,
    rows: Vec<(String, String, String)>,
    git: Vec<GitItem>,
    recent_queries: u64,
    warnings: Vec<String>,
    /// The configuration version the plan was made at.
    pub(crate) version: u64,
    not_selected: u32,
    format: u32,
    from: String,
    kinds: Vec<Kind>,
}

impl Plan {
    fn count(&self, o: Outcome) -> u32 {
        u32::try_from(self.entries.iter().filter(|e| e.outcome == o).count()).unwrap_or(u32::MAX)
    }

    /// The entries an apply would store.
    pub(crate) fn adds(&self) -> u32 {
        self.count(Outcome::Add)
    }

    /// The entries that stop an apply.
    pub(crate) fn refused(&self) -> u32 {
        self.count(Outcome::Refused)
    }
}

// ---- the file's entries

/// Without the nulls an optional field serialises as: the planners read a missing field.
fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, strip_nulls(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

fn to_json<T: serde::Serialize>(v: &T) -> Value {
    strip_nulls(serde_json::to_value(v).unwrap_or(Value::Null))
}

fn texts<T: ToString>(items: &[T]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

/// An expiry as an instant (seconds) when it reads as a time, else as the text: two spellings of the
/// same time compare equal.
fn expiry_shape(expires: Option<&str>) -> Value {
    match expires {
        None => Value::Null,
        Some(t) => wayline_config::parse_rfc3339(t).map_or_else(|| json!(t), |s| json!(s)),
    }
}

/// An address of the file, whether a credential was put back into it: the stripped form differs.
fn holds_credential(text: &str, shape: Shape) -> bool {
    settings_file::strip_address(text, shape, None).is_some_and(|s| s != text)
}

/// The text of a note on an entry that is stored here already and has a credential in the file.
const CREDENTIAL_NOT_IMPORTED: &str = "a credential in the file is not compared and not imported: an import never changes an entry that is stored here";

/// An upstream as the file would write it with every credential taken out (the export's strip), for
/// comparing, and whether it held one. `None` when an address cannot be read well enough to say
/// where a credential is in it.
fn upstream_shape(u: &Upstream) -> (Option<Value>, bool) {
    let mut stripped = u.clone();
    match settings_file::strip_upstream(&mut stripped) {
        Some(fields) => (Some(to_json(&stripped)), !fields.is_empty()),
        None => (None, false),
    }
}

/// A list as [`upstream_shape`] says of an upstream.
fn list_shape(l: &FilterList) -> (Option<Value>, bool) {
    let mut stripped = l.clone();
    match settings_file::strip_list(&mut stripped) {
        Some(changed) => (Some(to_json(&stripped)), changed),
        None => (None, false),
    }
}

/// A forwarded domain's servers (trimmed, then stripped as the export strips them) as [`upstream_shape`]
/// says of an upstream.
fn forward_shape(servers: &[String], stub: bool) -> (Option<Value>, bool) {
    let trimmed: Vec<String> = servers.iter().map(|s| s.trim().to_owned()).collect();
    match settings_file::strip_servers(&trimmed) {
        Some((stripped, fields)) => (
            Some(json!({ "servers": texts(&stripped), "stub": stub })),
            !fields.is_empty(),
        ),
        None => (None, false),
    }
}

/// The fields of an upstream the file's header says a value was taken out of, that hold none.
///
/// REQ: API-014 (ADR-269) — the header may list a field any number of times, so each address and
/// header of the entry is looked at once, before the list is gone through (here and below).
fn upstream_missing(u: &Upstream, listed: &[String]) -> Vec<String> {
    if listed.is_empty() {
        return Vec::new();
    }
    let url = holds_credential(u.url.as_str(), Shape::Web);
    let proxy = u
        .proxy
        .as_ref()
        .is_some_and(|p| holds_credential(p.as_str(), Shape::Proxy));
    let relay = u
        .relay
        .as_ref()
        .is_some_and(|p| holds_credential(p.as_str(), Shape::Proxy));
    let headers: HashSet<&str> = u
        .headers
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(n, _)| n.as_str())
        .collect();
    listed
        .iter()
        .filter(|f| !match f.as_str() {
            "url" => url,
            "proxy" => proxy,
            "relay" => relay,
            other => other
                .strip_prefix("headers.")
                .is_some_and(|name| headers.contains(name)),
        })
        .cloned()
        .collect()
}

fn list_missing(l: &FilterList, listed: &[String]) -> Vec<String> {
    if listed.is_empty() {
        return Vec::new();
    }
    let url = l
        .url
        .as_ref()
        .is_some_and(|u| holds_credential(u.as_str(), Shape::Web));
    listed
        .iter()
        .filter(|f| !(f.as_str() == "url" && url))
        .cloned()
        .collect()
}

fn forward_missing(servers: &[String], listed: &[String]) -> Vec<String> {
    if listed.is_empty() {
        return Vec::new();
    }
    let held: Vec<bool> = servers
        .iter()
        .map(|s| s.contains("://") && holds_credential(s, Shape::Web))
        .collect();
    listed
        .iter()
        .filter(|f| {
            let index = f
                .strip_prefix("servers[")
                .and_then(|r| r.strip_suffix(']'))
                .and_then(|n| n.parse::<usize>().ok());
            index.and_then(|i| held.get(i)) != Some(&true)
        })
        .cloned()
        .collect()
}

/// `(kind, name)` → the fields the header says a value was taken out of.
type Removed = HashMap<(String, String), Vec<String>>;

fn removed_of(file: &SettingsFile) -> Removed {
    let mut out: Removed = HashMap::new();
    for r in &file.wayline_settings.values_removed {
        out.entry((r.kind.clone(), norm(&r.name)))
            .or_default()
            .extend(r.fields.iter().cloned());
    }
    out
}

fn upstream_cand(u: &Upstream, removed: &Removed) -> Cand {
    let name = u.name.to_string();
    let mut paths = Vec::new();
    for (field, set) in [
        ("tls_ca", u.tls_ca.is_some()),
        ("tls_client_cert", u.tls_client_cert.is_some()),
        ("tls_client_key", u.tls_client_key.is_some()),
    ] {
        if set {
            paths.push(field);
        }
    }
    let pre = if paths.is_empty() {
        (is_plugin_url(u.url.as_str()) || !u.args.is_empty()).then(|| {
            (
                Outcome::Refused,
                "a program or socket upstream (`exec://`, `unix://`, `args`) is defined in a config file only"
                    .to_owned(),
            )
        })
    } else {
        Some((
            Outcome::Refused,
            format!(
                "`{}` names a file on this machine: a path is never imported",
                paths.join("`, `")
            ),
        ))
    };
    let listed = removed
        .get(&("upstream".to_owned(), norm(&name)))
        .cloned()
        .unwrap_or_default();
    let (shape, credential) = upstream_shape(u);
    Cand {
        kind: Kind::Upstream,
        body: to_json(u),
        shape,
        credential,
        pre,
        missing: upstream_missing(u, &listed),
        refs: Vec::new(),
        name,
    }
}

fn list_cand(l: &FilterList, removed: &Removed) -> Cand {
    let name = l.name.to_string();
    let pre = if l.path.is_some() {
        Some((
            Outcome::Refused,
            "`path` names a file on this machine: a path is never imported".to_owned(),
        ))
    } else if l
        .url
        .as_ref()
        .is_some_and(|u| !(u.starts_with("https://") || u.starts_with("http://")))
    {
        Some((
            Outcome::Refused,
            "a list's `url` is an http:// or https:// address (anything else may name a path)"
                .to_owned(),
        ))
    } else {
        None
    };
    let listed = removed
        .get(&("list".to_owned(), norm(&name)))
        .cloned()
        .unwrap_or_default();
    let (shape, credential) = list_shape(l);
    Cand {
        kind: Kind::List,
        body: to_json(l),
        shape,
        credential,
        pre,
        missing: list_missing(l, &listed),
        refs: Vec::new(),
        name,
    }
}

fn plain_cand<T: serde::Serialize>(
    kind: Kind,
    name: &str,
    v: &T,
    refs: Vec<(&'static str, Kind, Vec<String>)>,
) -> Cand {
    Cand {
        kind,
        name: name.to_owned(),
        body: to_json(v),
        shape: Some(to_json(v)),
        credential: false,
        pre: None,
        missing: Vec::new(),
        refs,
    }
}

fn client_cand(c: &wayline_config::ClientConfig) -> Cand {
    let name = c.name.to_string();
    let groups = if c.groups.is_empty() {
        vec!["default".to_owned()]
    } else {
        texts(&c.groups)
    };
    let mut matches = texts(&c.match_keys);
    matches.sort();
    let kind = c.kind.map(|k| k.as_str().to_owned());
    Cand {
        kind: Kind::Client,
        body: json!({ "name": name, "match": texts(&c.match_keys), "groups": groups, "kind": kind }),
        shape: Some(strip_nulls(
            json!({ "name": name, "match": matches, "groups": groups, "kind": kind }),
        )),
        credential: false,
        pre: None,
        missing: Vec::new(),
        refs: vec![("groups", Kind::Group, groups)],
        name,
    }
}

/// One local name: all its records, as the planner takes them.
fn record_cand(name: &str, rows: &[&settings_file::RecordEntry]) -> Cand {
    let mut shape: Vec<Value> = rows
        .iter()
        .map(|r| {
            strip_nulls(json!({
                "type": r.rtype.trim().to_ascii_uppercase(),
                "value": r.value.trim(),
                "ttl": r.ttl,
            }))
        })
        .collect();
    shape.sort_by_cached_key(ToString::to_string);
    let body: Vec<Value> = rows
        .iter()
        .map(|r| {
            strip_nulls(
                json!({ "type": r.rtype.as_str(), "value": r.value.as_str(), "ttl": r.ttl }),
            )
        })
        .collect();
    Cand {
        kind: Kind::Record,
        name: name.to_owned(),
        body: json!({ "records": body }),
        shape: Some(json!({ "records": shape })),
        credential: false,
        pre: None,
        missing: Vec::new(),
        refs: Vec::new(),
    }
}

fn forward_cand(f: &settings_file::ForwardEntry, removed: &Removed) -> Cand {
    let name = f.domain.to_string();
    let servers = texts(&f.servers);
    let pre = servers
        .iter()
        .any(|s| is_plugin_url(&crate::managed::server_url(s)))
        .then(|| {
            (
                Outcome::Refused,
                "a program or socket server (`exec://`, `unix://`) is defined in a config file only"
                    .to_owned(),
            )
        });
    let listed = removed
        .get(&("forward".to_owned(), norm(&name)))
        .cloned()
        .unwrap_or_default();
    let (shape, credential) = forward_shape(&servers, f.stub);
    Cand {
        kind: Kind::Forward,
        body: json!({ "servers": servers, "stub": f.stub }),
        shape,
        credential,
        pre,
        missing: forward_missing(&servers, &listed),
        refs: Vec::new(),
        name,
    }
}

fn rule_cand(r: &wayline_config::RuleConfig, now: i64) -> Cand {
    let name = r.id.to_string();
    let expires = r.expires.as_ref().map(ToString::to_string);
    let pre = if r.created.is_some() || r.created_by.is_some() {
        Some((
            Outcome::Refused,
            "a file can't say who made a rule or when (`created`, `created_by`)".to_owned(),
        ))
    } else {
        match expires.as_deref().map(wayline_config::parse_rfc3339) {
            Some(None) => Some((
                Outcome::Refused,
                "`expires` is not a time (RFC 3339, like 2030-01-01T00:00:00Z)".to_owned(),
            )),
            Some(Some(at)) if at <= now => {
                Some((Outcome::LeftOut, "the rule has expired".to_owned()))
            }
            _ => None,
        }
    };
    let action = serde_json::to_value(r.action).unwrap_or(Value::Null);
    let domain = norm(r.domain.as_str());
    let note = r.note.as_ref().map(ToString::to_string);
    Cand {
        kind: Kind::Rule,
        body: strip_nulls(json!({
            "action": action, "domain": r.domain.as_str(), "devices": texts(&r.devices),
            "groups": texts(&r.groups), "expires": expires, "note": note,
        })),
        shape: Some(strip_nulls(json!({
            "action": action, "domain": domain, "devices": texts(&r.devices),
            "groups": texts(&r.groups), "expires": expiry_shape(expires.as_deref()), "note": note,
        }))),
        credential: false,
        pre,
        missing: Vec::new(),
        refs: vec![("groups", Kind::Group, texts(&r.groups))],
        name,
    }
}

fn mute_cand(m: &wayline_config::AnomalyMuteConfig, now: i64) -> Cand {
    let name = m.name.to_string();
    let expires = m.expires.as_ref().map(ToString::to_string);
    let pre = match expires.as_deref().map(wayline_config::parse_rfc3339) {
        Some(None) => Some((
            Outcome::Refused,
            "`expires` is not a time (RFC 3339, like 2030-01-01T00:00:00Z)".to_owned(),
        )),
        Some(Some(at)) if at <= now => Some((Outcome::LeftOut, "the mute has expired".to_owned())),
        _ => None,
    };
    let mut shape = to_json(m);
    if let Some(o) = shape.as_object_mut()
        && expires.is_some()
    {
        o.insert("expires".into(), expiry_shape(expires.as_deref()));
    }
    Cand {
        kind: Kind::AnomalyMute,
        body: to_json(m),
        shape: Some(shape),
        credential: false,
        pre,
        missing: Vec::new(),
        refs: vec![("groups", Kind::Group, texts(&m.groups))],
        name,
    }
}

/// The entries of the kinds asked for, in the order an import applies them.
fn candidates(file: &SettingsFile, kinds: &[Kind], now: i64) -> Vec<Cand> {
    let removed = removed_of(file);
    let mut out = Vec::new();
    for kind in Kind::ALL.into_iter().filter(|k| kinds.contains(k)) {
        match kind {
            Kind::Upstream => out.extend(file.upstream.iter().map(|u| upstream_cand(u, &removed))),
            Kind::UpstreamGroup => out.extend(file.upstream_group.iter().map(|g| {
                plain_cand(
                    kind,
                    g.name.as_str(),
                    g,
                    vec![
                        ("members", Kind::Upstream, texts(&g.members)),
                        // REQ: API-014, UPS-013 (ADR-264, ADR-268) — a backup names an upstream as
                        // a member does: one only a config file defines is relied on the same way.
                        ("backup", Kind::Upstream, texts(&g.backup)),
                    ],
                )
            })),
            Kind::List => out.extend(file.list.iter().map(|l| list_cand(l, &removed))),
            Kind::Schedule => out.extend(file.schedule.iter().map(|s| {
                plain_cand(
                    kind,
                    s.name.as_str(),
                    s,
                    vec![("lists", Kind::List, texts(&s.lists))],
                )
            })),
            Kind::Group => out.extend(file.group.iter().map(|g| {
                let mut refs = vec![("schedules", Kind::Schedule, texts(&g.schedules))];
                if let Some(lists) = &g.lists {
                    refs.push(("lists", Kind::List, texts(lists)));
                }
                if let Some(u) = &g.upstreams {
                    refs.push(("upstreams", Kind::UpstreamGroup, vec![u.to_string()]));
                }
                plain_cand(kind, g.name.as_str(), g, refs)
            })),
            Kind::Client => out.extend(file.client.iter().map(client_cand)),
            Kind::Record => {
                // One entry a local name, with all its rows, in the order the names first appear;
                // the rows are gone through once.
                let mut place: HashMap<String, usize> = HashMap::new();
                let mut names: Vec<Vec<&settings_file::RecordEntry>> = Vec::new();
                for r in &file.record {
                    let at = *place.entry(norm(r.name.as_str())).or_insert_with(|| {
                        names.push(Vec::new());
                        names.len() - 1
                    });
                    if let Some(rows) = names.get_mut(at) {
                        rows.push(r);
                    }
                }
                for rows in names {
                    // Never empty (a place is made for a row), but nothing here may panic.
                    if let Some(first) = rows.first() {
                        out.push(record_cand(first.name.as_str(), &rows));
                    }
                }
            }
            Kind::Forward => out.extend(file.forward.iter().map(|f| forward_cand(f, &removed))),
            Kind::Rule => out.extend(file.rule.iter().map(|r| rule_cand(r, now))),
            Kind::AnomalyMute => out.extend(file.anomaly_mute.iter().map(|m| mute_cand(m, now))),
        }
    }
    out
}

/// The number of entries of `kind` in the file (a local name once).
fn entries_of(file: &SettingsFile, kind: Kind) -> usize {
    match kind {
        Kind::Upstream => file.upstream.len(),
        Kind::UpstreamGroup => file.upstream_group.len(),
        Kind::List => file.list.len(),
        Kind::Schedule => file.schedule.len(),
        Kind::Group => file.group.len(),
        Kind::Client => file.client.len(),
        Kind::Record => file
            .record
            .iter()
            .map(|r| norm(r.name.as_str()))
            .collect::<HashSet<_>>()
            .len(),
        Kind::Forward => file.forward.len(),
        Kind::Rule => file.rule.len(),
        Kind::AnomalyMute => file.anomaly_mute.len(),
    }
}

/// The file's own shape: not more than [`MAX_ENTRIES`] entries of the kinds asked for, and no name
/// twice (after the normalisation the planners apply: case and a trailing dot, for names).
fn check_shape(file: &SettingsFile, kinds: &[Kind]) -> Result<(), Problem> {
    let total: usize = kinds.iter().map(|k| entries_of(file, *k)).sum();
    if total > MAX_ENTRIES {
        return Err(Problem::new(
            Code::InvalidConfig,
            format!("the file has {total} entries of the kinds asked for; an import takes at most {MAX_ENTRIES}"),
        )
        .hint("Split the file, or read some kinds at a time (`kinds`)."));
    }
    let twice = |kind: Kind, names: Vec<&str>| -> Result<(), Problem> {
        let mut seen = HashSet::new();
        for n in names {
            if !seen.insert(norm(n)) {
                return Err(Problem::new(
                    Code::InvalidConfig,
                    format!("the file names {} `{}` twice", kind.name(), shown(n)),
                )
                .hint("Each name is in a settings file once (names are compared without case or a trailing dot)."));
            }
        }
        Ok(())
    };
    for kind in Kind::ALL.into_iter().filter(|k| kinds.contains(k)) {
        match kind {
            Kind::Upstream => twice(
                kind,
                file.upstream.iter().map(|x| x.name.as_str()).collect(),
            )?,
            Kind::UpstreamGroup => twice(
                kind,
                file.upstream_group
                    .iter()
                    .map(|x| x.name.as_str())
                    .collect(),
            )?,
            Kind::List => twice(kind, file.list.iter().map(|x| x.name.as_str()).collect())?,
            Kind::Schedule => twice(
                kind,
                file.schedule.iter().map(|x| x.name.as_str()).collect(),
            )?,
            Kind::Group => twice(kind, file.group.iter().map(|x| x.name.as_str()).collect())?,
            Kind::Client => twice(kind, file.client.iter().map(|x| x.name.as_str()).collect())?,
            Kind::Record => {}
            Kind::Forward => twice(
                kind,
                file.forward.iter().map(|x| x.domain.as_str()).collect(),
            )?,
            Kind::Rule => twice(kind, file.rule.iter().map(|x| x.id.as_str()).collect())?,
            Kind::AnomalyMute => twice(
                kind,
                file.anomaly_mute.iter().map(|x| x.name.as_str()).collect(),
            )?,
        }
    }
    Ok(())
}

// ---- what is defined here, and what is stored

/// Whether `cfg` defines `name` as an entry of `kind` (names compared as the planners store them).
fn defines(cfg: &Config, kind: Kind, name: &str) -> bool {
    let n = norm(name);
    let same = |x: &str| norm(x) == n;
    match kind {
        Kind::Upstream => cfg.upstream.iter().any(|x| same(x.name.as_str())),
        Kind::UpstreamGroup => cfg.upstream_group.iter().any(|x| same(x.name.as_str())),
        Kind::List => cfg.list.iter().any(|x| same(x.name.as_str())),
        Kind::Schedule => cfg.schedule.iter().any(|x| same(x.name.as_str())),
        Kind::Group => cfg.group.iter().any(|x| same(x.name.as_str())),
        Kind::Client => cfg.client.iter().any(|x| same(x.name.as_str())),
        Kind::Record => cfg.record.iter().any(|x| same(x.name.as_str())),
        Kind::Forward => cfg
            .route
            .iter()
            .any(|r| r.match_suffix.iter().any(|s| same(s.as_str()))),
        Kind::Rule => cfg.rule.iter().any(|x| same(x.id.as_str())),
        Kind::AnomalyMute => cfg.anomaly_mute.iter().any(|x| same(x.name.as_str())),
    }
}

/// What this node has stored under a name.
enum Stored {
    /// A marker that hides an entry a config file defines.
    Hidden,
    /// The entry as the file would write it with every credential taken out (what the export takes
    /// out), to compare with the file's entry in the same form: a credential is never what makes two
    /// entries the same or different, so an answer cannot say whether a guessed one is the stored
    /// one. `None` when an address of the stored entry cannot be read well enough to say where a
    /// credential is in it: it is then the same as nothing the file says.
    Entry(Option<Value>),
}

/// What this node has stored under `name` (`None`: nothing).
fn stored_shape(kind: Kind, name: &str, e: &Entries) -> Option<Stored> {
    fn find<'a, T>(rows: &'a [(String, Ovr<T>)], name: &str) -> Option<&'a Ovr<T>> {
        let n = norm(name);
        rows.iter().find(|(k, _)| norm(k) == n).map(|(_, v)| v)
    }
    fn entry<T>(row: Option<&Ovr<T>>, shape: impl FnOnce(&T) -> Option<Value>) -> Option<Stored> {
        row.map(|r| match r {
            Ovr::Set(v) => Stored::Entry(shape(v)),
            Ovr::Hidden => Stored::Hidden,
        })
    }
    match kind {
        Kind::Upstream => entry(find(&e.upstreams, name), |u| upstream_shape(u).0),
        Kind::UpstreamGroup => entry(find(&e.upstream_groups, name), |g| Some(to_json(g))),
        Kind::List => entry(find(&e.lists, name), |l| list_shape(l).0),
        Kind::Schedule => entry(find(&e.schedules, name), |s| Some(to_json(s))),
        Kind::Group => entry(find(&e.groups, name), |g| Some(to_json(g))),
        Kind::Client => entry(find(&e.clients, name), |c| client_cand(c).shape),
        Kind::Record => entry(find(&e.records, name), |rows| {
            let mut shape: Vec<Value> = rows
                .iter()
                .map(|r| {
                    strip_nulls(json!({
                        "type": r.rtype.trim().to_ascii_uppercase(),
                        "value": r.value.trim(),
                        "ttl": r.ttl,
                    }))
                })
                .collect();
            shape.sort_by_key(ToString::to_string);
            Some(json!({ "records": shape }))
        }),
        Kind::Forward => entry(find(&e.forwards, name), |f| {
            forward_shape(&f.servers, f.stub).0
        }),
        Kind::Rule => entry(find(&e.rules, name), |r| {
            let expires = r.expires.as_ref().map(ToString::to_string);
            Some(strip_nulls(json!({
                "action": serde_json::to_value(r.action).unwrap_or(Value::Null),
                "domain": norm(r.domain.as_str()),
                "devices": texts(&r.devices),
                "groups": texts(&r.groups),
                "expires": expiry_shape(expires.as_deref()),
                "note": r.note.as_ref().map(ToString::to_string),
            })))
        }),
        Kind::AnomalyMute => entry(find(&e.anomaly_mutes, name), |m| {
            let mut shape = to_json(m);
            if let (Some(o), Some(x)) = (shape.as_object_mut(), m.expires.as_ref()) {
                o.insert("expires".into(), expiry_shape(Some(x.as_str())));
            }
            Some(shape)
        }),
    }
}

/// The warnings about what an entry refers to that only a config file defines: it stays an `add`
/// (the planner has found the name), and says that it relies on the file.
fn reference_warnings(c: &Cand, in_file: &HashSet<(Kind, String)>, wb: &WriteBase) -> Vec<String> {
    let mut out = Vec::new();
    for (field, kind, names) in &c.refs {
        // REQ: API-014 (ADR-269) — each name is looked up once, however often the entry lists it.
        let mut notes: HashMap<&str, Option<String>> = HashMap::new();
        for n in names {
            let note = notes.entry(n.as_str()).or_insert_with(|| {
                if in_file.contains(&(*kind, norm(n))) || !defines(&wb.base, *kind, n) {
                    return None;
                }
                let whose = if wb.inherited && !defines(&wb.own, *kind, n) {
                    "the cluster version this node builds on"
                } else {
                    "a config file on this node"
                };
                Some(format!(
                    "`{field}`: {} `{}` is defined in {whose}, not in the settings file; this entry relies on it staying there",
                    kind.name(),
                    shown(n)
                ))
            });
            out.extend(note.clone());
        }
    }
    out
}

/// What the settings file itself defines of the kinds an entry can refer to, names as they are
/// compared. Built once for a plan.
fn referable_in(file: &SettingsFile) -> HashSet<(Kind, String)> {
    let upstreams = file
        .upstream
        .iter()
        .map(|x| (Kind::Upstream, x.name.as_str()));
    let upstream_groups = file
        .upstream_group
        .iter()
        .map(|x| (Kind::UpstreamGroup, x.name.as_str()));
    let lists = file.list.iter().map(|x| (Kind::List, x.name.as_str()));
    let schedules = file
        .schedule
        .iter()
        .map(|x| (Kind::Schedule, x.name.as_str()));
    let groups = file.group.iter().map(|x| (Kind::Group, x.name.as_str()));
    upstreams
        .chain(upstream_groups)
        .chain(lists)
        .chain(schedules)
        .chain(groups)
        .map(|(kind, name)| (kind, norm(name)))
        .collect()
}

// ---- planning one entry

const fn managed_kind(kind: Kind) -> Option<ManagedKind> {
    Some(match kind {
        Kind::Upstream => ManagedKind::Upstream,
        Kind::UpstreamGroup => ManagedKind::UpstreamGroup,
        Kind::List => ManagedKind::List,
        Kind::Schedule => ManagedKind::Schedule,
        Kind::Group => ManagedKind::Group,
        Kind::Record => ManagedKind::Record,
        Kind::Forward => ManagedKind::Forward,
        Kind::Rule => ManagedKind::Rule,
        Kind::AnomalyMute => ManagedKind::AnomalyMute,
        Kind::Client => return None,
    })
}

/// What checking runs on.
struct Run<'a> {
    src: &'a Sources,
    scratch: State,
    by: &'a str,
    now: u64,
}

impl Run<'_> {
    /// Plans one new entry on the scratch copy, with the planner of its kind, and writes its rows
    /// there so the next entry sees them.
    fn plan(&self, c: &Cand) -> Result<Planned, Problem> {
        let put = |kind: &str, name: &str, body: &str| {
            self.scratch
                .put_managed(kind, name, body, None, None, self.now, self.by)
                .map_err(|e| Problem::internal(e.to_string()))
        };
        if let Some(kind) = managed_kind(c.kind) {
            let w = ManagedWrite {
                kind,
                name: c.name.clone(),
                body: Some(c.body.clone()),
                dry_run: true,
                expect: None,
                by: self.by.to_owned(),
                simulate: None,
                // Never an administrator's write here: the planner's own guard of a list's `path` is
                // a second line behind this module's, and an import never reads a path.
                by_admin: false,
            };
            let plan = plan_managed(self.src, &self.scratch, &w)?;
            if !plan.also.is_empty() {
                return Err(Problem::internal(
                    "a new entry changed other entries: not an import's business",
                ));
            }
            let body = plan
                .body
                .clone()
                .ok_or_else(|| Problem::internal("the planner stored nothing for a new entry"))?;
            put(kind_name(kind), &plan.name, &body)?;
            return Ok(Planned {
                rows: vec![(kind_name(kind).to_owned(), plan.name.clone(), body)],
                recent_queries: plan.recent_queries,
                warnings: plan.warnings,
                git: GitItem::Managed {
                    kind,
                    name: plan.name,
                    body: c.body.clone(),
                    after: plan.after,
                },
            });
        }
        let input = ClientInput {
            name: Some(c.name.clone()),
            matches: texts_of(&c.body["match"]),
            groups: texts_of(&c.body["groups"]),
            kind: c.body["kind"].as_str().map(str::to_owned),
        };
        let w = ClientWrite {
            name: c.name.clone(),
            input: Some(input),
            dry_run: true,
            expect: None,
            by: self.by.to_owned(),
            simulate: None,
        };
        let plan = plan_client(self.src, &self.scratch, &w)?;
        let after = plan
            .after
            .ok_or_else(|| Problem::internal("the planner stored nothing for a new device"))?;
        let body = serde_json::to_string(&after).map_err(|e| Problem::internal(e.to_string()))?;
        put(crate::managed::CLIENT, after.name.as_str(), &body)?;
        let block = json!({
            "name": after.name.as_str(),
            "match": texts(&after.match_keys),
            "groups": texts(&after.groups),
            "kind": after.kind.map(|k| k.as_str().to_owned()),
        });
        Ok(Planned {
            rows: vec![(
                crate::managed::CLIENT.to_owned(),
                after.name.to_string(),
                body,
            )],
            recent_queries: plan.recent_queries,
            warnings: plan.warnings,
            git: GitItem::Client(strip_nulls(block)),
        })
    }
}

fn texts_of(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Checks the file against this node and says what an import would do: [`Plan`]. Stores nothing:
/// the entries are planned on a throw-away copy of the stored rows. `budget` is how long it may
/// take (checked between entries); `now` is seconds since the epoch.
#[allow(clippy::too_many_lines)] // one pass: classify each entry, plan the new ones
pub(crate) fn plan(
    src: &Sources,
    state: &State,
    file: &SettingsFile,
    kinds: &[Kind],
    by: &str,
    now: u64,
    budget: Duration,
) -> Result<Plan, Problem> {
    check_shape(file, kinds)?;
    let started = Instant::now();
    let (scratch, version) = state
        .scratch_copy()
        .map_err(|e| Problem::internal(e.to_string()))?;
    // What this node has stored now, read once: every entry is classified against it, not against
    // what the import itself adds.
    let stored = crate::managed::entries(&scratch);
    let wb = write_base(src);
    let run = Run {
        src,
        scratch,
        by,
        now,
    };
    let signed_now = i64::try_from(now).unwrap_or(i64::MAX);
    let in_file = referable_in(file);
    let mut plan = Plan {
        entries: Vec::new(),
        rows: Vec::new(),
        git: Vec::new(),
        recent_queries: 0,
        warnings: Vec::new(),
        version,
        not_selected: Kind::ALL
            .into_iter()
            .filter(|k| !kinds.contains(k))
            .map(|k| u32::try_from(entries_of(file, k)).unwrap_or(u32::MAX))
            .sum(),
        format: file.wayline_settings.format,
        from: file.wayline_settings.from.clone(),
        kinds: Kind::ALL
            .into_iter()
            .filter(|k| kinds.contains(k))
            .collect(),
    };
    for c in candidates(file, kinds, signed_now) {
        if started.elapsed() > budget {
            return Err(Problem::unavailable(
                "checking the file took longer than this node allows (20 seconds)",
            )
            .hint("Split the file, or read some kinds at a time (`kinds`)."));
        }
        let mut entry = Entry::new(&c, Outcome::Add);
        // 1. What the file says that this node never imports, whatever else is true of the name.
        if let Some((outcome, why)) = &c.pre
            && *outcome == Outcome::Refused
        {
            entry.outcome = *outcome;
            entry.reason = Some(why.clone());
            plan.entries.push(entry);
            continue;
        }
        // 2. An expired rule or mute is not created.
        if let Some((outcome, why)) = &c.pre {
            entry.outcome = *outcome;
            entry.reason = Some(why.clone());
            plan.entries.push(entry);
            continue;
        }
        // 3. A name that is not new: defined by a file, inherited, or stored here.
        let stored_here = stored_shape(c.kind, &c.name, &stored);
        let origin = if defines(&wb.own, c.kind, &c.name) {
            Some(Origin::File)
        } else if wb.inherited && defines(&wb.base, c.kind, &c.name) {
            Some(Origin::Inherited)
        } else {
            stored_here.as_ref().map(|_| Origin::Stored)
        };
        if let Some(origin) = origin {
            entry.origin = Some(origin);
            // The same entry, compared with every credential taken out of both sides (see the module
            // doc): what the file says about a credential never changes the outcome, and an address
            // that cannot be read on either side is never the same.
            let same = origin == Origin::Stored
                && match (&stored_here, &c.shape) {
                    (Some(Stored::Entry(Some(here))), Some(file_shape)) => here == file_shape,
                    _ => false,
                };
            if same {
                entry.outcome = Outcome::Unchanged;
                if c.credential {
                    entry.warnings.push(CREDENTIAL_NOT_IMPORTED.to_owned());
                }
            } else {
                entry.outcome = Outcome::Conflict;
                entry.reason = Some(
                    match origin {
                        Origin::File => "a config file defines it: an import never replaces an entry a config file defines",
                        Origin::Inherited => "the cluster version this node builds on defines it: an import never replaces it",
                        Origin::Stored => "an entry of this name is stored here and is not the same: an import never replaces an entry",
                    }
                    .to_owned(),
                );
            }
            plan.entries.push(entry);
            continue;
        }
        // 4. A value that was taken out when the file was written and has not been put back.
        if !c.missing.is_empty() {
            entry.outcome = Outcome::NeedsValue;
            entry.reason = Some(
                "a value was taken out of this entry when the file was written and it has none now: it is not created"
                    .to_owned(),
            );
            entry.fields.clone_from(&c.missing);
            plan.entries.push(entry);
            continue;
        }
        // 5. New: the planner of its kind decides, on top of what the entries before it add.
        match run.plan(&c) {
            Ok(p) => {
                entry.warnings = reference_warnings(&c, &in_file, &wb);
                plan.rows.extend(p.rows);
                plan.git.push(p.git);
                plan.recent_queries = plan.recent_queries.saturating_add(p.recent_queries);
                for w in p.warnings {
                    if !plan.warnings.contains(&w) && plan.warnings.len() < 20 {
                        plan.warnings.push(w);
                    }
                }
            }
            Err(problem) => {
                entry.outcome = Outcome::Refused;
                entry.reason = Some(problem.detail);
            }
        }
        plan.entries.push(entry);
    }
    let left = file.wayline_settings.left_out.len();
    if left > 0 {
        plan.warnings.push(format!(
            "The file was written without {left} entr{} (see its `left_out`): they are not in it.",
            if left == 1 { "y" } else { "ies" }
        ));
    }
    Ok(plan)
}

/// The answer for `plan`.
fn answer(
    plan: &Plan,
    dry_run: bool,
    applied: bool,
    saved: bool,
    version: u64,
    keep_in_git: Option<String>,
) -> SettingsImport {
    let mut summary: BTreeMap<String, u32> = Outcome::ALL
        .into_iter()
        .map(|o| (o.name().to_owned(), plan.count(o)))
        .collect();
    summary.insert("not_selected".to_owned(), plan.not_selected);
    let adds = plan.adds();
    let mut by_kind: BTreeMap<&str, u32> = BTreeMap::new();
    for e in plan.entries.iter().filter(|e| e.outcome == Outcome::Add) {
        *by_kind.entry(e.kind.name()).or_default() += 1;
    }
    let kinds_text = by_kind
        .iter()
        .map(|(k, n)| format!("{n} {k}"))
        .collect::<Vec<_>>()
        .join(", ");
    let impact = if adds == 0 {
        "Nothing to add: nothing is stored.".to_owned()
    } else if applied || saved {
        format!(
            "Added {adds} entr{} ({kinds_text}) in one change. An import can't be undone through the API: restore a backup, or change the entries one by one. {} queries in the last two hours (at least) are for names an added local name, forwarded domain or quick rule covers.",
            if adds == 1 { "y" } else { "ies" },
            plan.recent_queries
        )
    } else {
        format!(
            "Would add {adds} entr{} ({kinds_text}) in one change, or none if the configuration changes before it is applied. An import can't be undone through the API: run `wayline backup create` first. {} queries in the last two hours (at least) are for names an added local name, forwarded domain or quick rule covers.",
            if adds == 1 { "y" } else { "ies" },
            plan.recent_queries
        )
    };
    SettingsImport {
        dry_run,
        applied,
        saved,
        config_version: version,
        format: plan.format,
        from: shown(&plan.from),
        kinds: plan.kinds.iter().map(|k| k.name().to_owned()).collect(),
        summary,
        entries: plan.entries.iter().map(Entry::model).collect(),
        impact,
        recent_queries: plan.recent_queries,
        warnings: plan.warnings.iter().map(|w| shown(w)).collect(),
        keep_in_git,
    }
}

/// What to add to Git to keep the imported entries there: what each would give by itself.
fn keep_in_git(plan: &Plan) -> String {
    let mut parts = Vec::new();
    for item in &plan.git {
        match item {
            GitItem::Managed {
                kind,
                name,
                body,
                after,
            } => {
                let hide = |v: &Value| {
                    let mut v = v.clone();
                    if let Some(k) = kind.credential_kind() {
                        wayline_api::secret_fields::hide_credentials(k, &mut v);
                    }
                    v
                };
                parts.push(super::keep_in_git(
                    *kind,
                    name,
                    Some(&hide(body)),
                    after.as_ref().map(hide).as_ref(),
                ));
            }
            GitItem::Client(block) => {
                let mut root = toml::Table::new();
                if let Ok(toml::Value::Table(t)) = toml::Value::try_from(block) {
                    root.insert(
                        "client".to_owned(),
                        toml::Value::Array(vec![toml::Value::Table(t)]),
                    );
                }
                parts.push(format!(
                    "# Add to the configuration in Git (with the Helm chart: under `config:`).\n{}",
                    toml::to_string(&root).unwrap_or_default()
                ));
            }
        }
    }
    parts.join("\n")
}

/// `POST /api/v1/settings/import`'s work, on this node.
///
/// The file is read, and the entries planned, on a blocking thread, outside the configuration lock:
/// the lock is taken for the one store and the reload only, as long as any change takes it.
pub(crate) async fn run(
    src: Arc<Sources>,
    req: SettingsImportRequest,
    now: u64,
    budget: Duration,
) -> Result<SettingsImport, Problem> {
    let state = src
        .auth
        .get()
        .map(|a| Arc::clone(a.state()))
        .ok_or_else(|| Problem::unavailable("the state database isn't open yet"))?;
    if src.files_unread.load(Ordering::Acquire) {
        return Err(Problem::unavailable(
            "this node couldn't read its config files at start-up, so it can't tell what they define",
        )
        .hint("Fix the config files and restart, then import."));
    }
    let kinds = settings_file::select(&req.kinds).map_err(Problem::invalid)?;
    let (plan, apply, expect, by, git) = {
        let (src, state, by) = (Arc::clone(&src), Arc::clone(&state), req.by.clone());
        let (text, expect, apply) = (req.text, req.expect, req.apply);
        let gitops = src.config.load().cluster.config_source.as_str() == "gitops";
        tokio::task::spawn_blocking(move || {
            let file = settings_file::parse(&text).map_err(|e| Problem::invalid(shown(&e)))?;
            let plan = self::plan(&src, &state, &file, &kinds, &by, now, budget)?;
            if let Some(v) = expect
                && v != plan.version
            {
                return Err(super::version_conflict(plan.version));
            }
            let git = (gitops && apply).then(|| keep_in_git(&plan));
            Ok::<_, Problem>((plan, apply, expect, by, git))
        })
        .await
        .map_err(|e| Problem::internal(format!("request worker failed: {e}")))??
    };
    if !apply {
        return Ok(answer(&plan, true, false, false, plan.version, None));
    }
    if plan.refused() > 0 {
        let named: Vec<String> = plan
            .entries
            .iter()
            .filter(|e| e.outcome == Outcome::Refused)
            .take(8)
            .map(|e| {
                format!(
                    "{} `{}`: {}",
                    e.kind.name(),
                    shown(&e.name),
                    shown(e.reason.as_deref().unwrap_or(""))
                )
            })
            .collect();
        return Err(Problem::new(
            Code::InvalidConfig,
            format!(
                "{} entr{} can't be imported, so nothing was stored: {}",
                plan.refused(),
                if plan.refused() == 1 { "y" } else { "ies" },
                named.join("; ")
            ),
        )
        .hint("Preview the file (the default), fix or remove the refused entries, or read fewer kinds (`kinds`)."));
    }
    if plan.rows.is_empty() {
        return Ok(answer(&plan, false, false, false, plan.version, None));
    }
    // The one change: every planned row in one transaction with one version bump, if the version is
    // still the preview's; then one reload. The lock is the one every change takes, held as long as
    // a change holds it (the planning above was not under it).
    let one_at_a_time = src.config_writes.lock().await;
    let version = {
        let (state, rows, by) = (Arc::clone(&state), plan.rows.clone(), by.clone());
        let at = expect.unwrap_or(plan.version);
        tokio::task::spawn_blocking(move || {
            let refs: Vec<(&str, &str, &str)> = rows
                .iter()
                .map(|(k, n, b)| (k.as_str(), n.as_str(), b.as_str()))
                .collect();
            state.put_managed_batch(&refs, Some(at), now, &by)
        })
        .await
        .map_err(|e| Problem::internal(format!("request worker failed: {e}")))?
        .map_err(|e| match e {
            wayline_store::state::ManagedError::VersionConflict { current } => {
                super::version_conflict(current)
            }
            other => Problem::internal(other.to_string()),
        })?
    };
    provenance(&req.by, version);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let applied = src.reload.send(tx).await.is_ok() && rx.await.unwrap_or(false);
    drop(one_at_a_time);
    if !applied {
        // Saved, not applied: the answer says so, with the names (the handler turns it into a 500).
        return Ok(answer(&plan, false, false, true, version, None));
    }
    Ok(answer(&plan, false, true, false, version, git))
}
