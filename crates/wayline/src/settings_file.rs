//! REQ: API-014 (ADR-268; GitHub issue #196) — the settings file: a portable, versioned TOML export
//! of the settings a person made by hand (devices, local names, forwarded domains, quick rules,
//! upstreams and their groups, lists, groups, schedules, and, only when asked for, anomaly mutes),
//! and the types a later import reads it back with.
//!
//! It is not a backup: it carries no users, tokens, sessions, audit log, statistics, router keys or
//! cluster identity (`wayline backup` is the tool for a whole node). It is written from the
//! entries stored on this node (`state.db`), never from what the readers of the API show, because
//! the readers label an entry's source from this node's own view (a replica reads everything as
//! `file`; a promoted primary reads everything it inherited as `api`). What a config file (or the
//! cluster version a promoted primary builds on) defines is never exported: it travels with the
//! files. What cannot travel is left out whole and named in the header (`left_out`): an entry with a
//! path to a local file or certificate, a program or socket upstream, an entry that belongs to one
//! node, an expired rule or mute, an entry holding a value the file cannot carry. Credentials are
//! left out of the entries that are written (the whole user part of an address, a query's values and
//! a fragment, a header's value), never marked: the file holds no `(hidden)` and the header says
//! which values were taken out (`values_removed`). A promoted primary does not see the entries it
//! inherited from the cluster version (they are not stored rows), so its header says so
//! (`inherited_left_out`).
//!
//! The format: a `[wayline_settings]` header (an integer `format`, `created`, the app version it
//! `from`, the `kinds` asked for, what was left out), then one `[[table]]` per entry, named by the
//! config's own section where the kind is a config struct (`client`, `upstream`, `upstream_group`,
//! `list`, `group`, `schedule`, `anomaly_mute`, `rule`, and `record`, one table per record), or by
//! the API's concept where it is not (`forward`: a domain and its servers). Kinds come in the order
//! an import applies them (what others refer to first), entries by name. The header is what keeps
//! the file out of a configuration directory: the config loader refuses a file that has it (an
//! unknown section), so it fails closed there. With the header taken off, a file of tables the
//! configuration also has (`[[client]]`) is an ordinary configuration and loads (the format's own
//! readers refuse a file with no header). The types refuse unknown fields, so an import can refuse
//! a file from a newer version instead of ignoring a part of it.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use wayline_api::ManagedKind;
use wayline_config::url_secrets::{self, Shape};
use wayline_config::{
    AnomalyMuteConfig, ClientConfig, Config, FilterList, GroupConfig, RuleConfig, SafeString,
    ScheduleConfig, Upstream, UpstreamGroup,
};

use crate::managed::{Entries, Ovr, is_plugin_url};

/// The file format's version: bumped only for a change an older reader must not read (a new
/// optional field or kind does not bump it, and an older reader refuses what it does not know).
pub(crate) const FORMAT: u32 = 1;

/// The most bytes of a settings file this node reads or writes (the API's default body limit).
pub(crate) const MAX_BYTES: usize = 2 << 20;

/// The kinds of entry the file holds, in the order an import applies them: an entry refers to the
/// ones before it (a group to its lists, schedules and upstream group; a device to its groups; a rule
/// or a mute to devices and groups).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    Upstream,
    UpstreamGroup,
    List,
    Schedule,
    Group,
    Client,
    Record,
    Forward,
    Rule,
    AnomalyMute,
}

impl Kind {
    /// Every kind, in file order.
    pub(crate) const ALL: [Kind; 10] = [
        Kind::Upstream,
        Kind::UpstreamGroup,
        Kind::List,
        Kind::Schedule,
        Kind::Group,
        Kind::Client,
        Kind::Record,
        Kind::Forward,
        Kind::Rule,
        Kind::AnomalyMute,
    ];

    /// The name the API, the file's `kinds` and the config use.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Kind::Upstream => "upstream",
            Kind::UpstreamGroup => "upstream_group",
            Kind::List => "list",
            Kind::Schedule => "schedule",
            Kind::Group => "group",
            Kind::Client => "client",
            Kind::Record => "record",
            Kind::Forward => "forward",
            Kind::Rule => "rule",
            Kind::AnomalyMute => "anomaly_mute",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == name)
    }

    /// Whether the export includes the kind when none is named. A mute is about particular devices
    /// (a compromised one can be muted: ADR-161), so it travels only when asked for.
    pub(crate) const fn by_default(self) -> bool {
        !matches!(self, Kind::AnomalyMute)
    }
}

/// What the export does with each kind of managed entry. The match has no wildcard: a kind added to
/// [`ManagedKind`] does not build until it is placed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Coverage {
    /// In the file when asked for.
    Exported(Kind),
    /// Not in phase 1: alert destinations and rules (webhook tokens live in an address path, and
    /// their `*_file` fields name files), the one-entry settings (they replace a whole section of
    /// the files, so what a conflict means differs) and Kubernetes maps (they describe one
    /// cluster's workloads).
    Later,
    /// Never: it holds credentials or is about this node alone.
    Never,
}

pub(crate) const fn coverage(kind: ManagedKind) -> Coverage {
    match kind {
        ManagedKind::Record => Coverage::Exported(Kind::Record),
        ManagedKind::Forward => Coverage::Exported(Kind::Forward),
        ManagedKind::Rule => Coverage::Exported(Kind::Rule),
        ManagedKind::Upstream => Coverage::Exported(Kind::Upstream),
        ManagedKind::UpstreamGroup => Coverage::Exported(Kind::UpstreamGroup),
        ManagedKind::List => Coverage::Exported(Kind::List),
        ManagedKind::Group => Coverage::Exported(Kind::Group),
        ManagedKind::Schedule => Coverage::Exported(Kind::Schedule),
        ManagedKind::AnomalyMute => Coverage::Exported(Kind::AnomalyMute),
        ManagedKind::AlertDestination
        | ManagedKind::AlertRule
        | ManagedKind::RateLimit
        | ManagedKind::Exclusions
        | ManagedKind::Simulate
        | ManagedKind::KubernetesMap => Coverage::Later,
        ManagedKind::Router
        | ManagedKind::Rollout
        | ManagedKind::ListenInterfaces
        | ManagedKind::OutboundProxy => Coverage::Never,
    }
}

/// The kinds a request names (`names` empty: the default ones), in file order, or why it can't be
/// served (the detail of a 400, `invalid_parameter`).
pub(crate) fn select(names: &[String]) -> Result<Vec<Kind>, String> {
    if names.is_empty() {
        return Ok(Kind::ALL.into_iter().filter(|k| k.by_default()).collect());
    }
    let mut chosen = Vec::new();
    for raw in names {
        let name = raw.trim();
        if let Some(k) = Kind::from_name(name) {
            if !chosen.contains(&k) {
                chosen.push(k);
            }
            continue;
        }
        let known: Vec<&str> = Kind::ALL.iter().map(|k| k.name()).collect();
        let why =
            match serde_json::from_value::<ManagedKind>(serde_json::Value::String(name.to_owned()))
                .map(coverage)
            {
                Ok(Coverage::Later) => "isn't in the settings file yet",
                Ok(Coverage::Never) => {
                    "is never in the settings file (it holds credentials or belongs to this node)"
                }
                _ => "isn't a kind of setting",
            };
        return Err(format!(
            "`{}` {why}; the kinds are {}",
            name.chars().filter(|c| !c.is_control()).collect::<String>(),
            known.join(", ")
        ));
    }
    chosen.sort();
    Ok(chosen)
}

/// Why an entry is not in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Reason {
    /// It names a file on this machine (a list's `path`, an upstream's `tls_ca`, `tls_client_cert`
    /// or `tls_client_key`): a path means nothing on another install, and a file may not ask the
    /// install that reads it to read a path.
    Path,
    /// A config file (or the cluster version this node builds on) defines the name: the entry
    /// belongs to the files and travels with them.
    File,
    /// A rule or mute that has expired.
    Expired,
    /// It belongs to this node alone (`node_only`).
    NodeOnly,
    /// A plugin upstream (a program or a local socket), or a forwarded domain with such a server:
    /// defined in a config file only (ADR-180).
    Plugin,
    /// A marker that hides a config file's entry here: it refers to something on this install.
    Hidden,
    /// It holds a value the file cannot carry: a control character, an address in which a
    /// credential cannot be told from the rest, or an expiry that cannot be read.
    Invalid,
}

/// One entry that is not in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeftOut {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) reason: Reason,
}

/// The values taken out of one entry that is in the file: where a person has to supply them again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ValuesRemoved {
    pub(crate) kind: String,
    pub(crate) name: String,
    /// The fields, as `url`, `proxy`, `relay`, `servers[1]` or `headers.<name>`.
    pub(crate) fields: Vec<String>,
}

/// The header of the file. Nothing here names this node or its addresses; `left_out` and
/// `values_removed` name entries (by kind and name), and a name can be a person's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Header {
    /// [`FORMAT`].
    pub(crate) format: u32,
    /// When it was written (RFC 3339, UTC). Informational.
    pub(crate) created: String,
    /// The app version that wrote it. Informational.
    pub(crate) from: String,
    /// The kinds asked for, in file order (a kind with no entry is still listed).
    pub(crate) kinds: Vec<String>,
    /// Written only when true: the node is a primary promoted from a replica, and the entries it
    /// inherited from the cluster version are not rows it stores, so they are not in this file and
    /// are not named in `left_out` either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) inherited_left_out: bool,
    /// What was left out, and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) left_out: Vec<LeftOut>,
    /// Entries written without a credential, and which.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) values_removed: Vec<ValuesRemoved>,
}

/// One record of a local name, as the config writes a `[[record]]` (one table per record).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordEntry {
    pub(crate) name: SafeString,
    #[serde(rename = "type")]
    pub(crate) rtype: SafeString,
    pub(crate) value: SafeString,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ttl: Option<u32>,
}

/// A domain sent to other servers: the API's concept, not a config section (it stands for an
/// upstream, an upstream group and a route).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForwardEntry {
    pub(crate) domain: SafeString,
    pub(crate) servers: Vec<SafeString>,
    /// A stub zone: the servers are the zone's own, asked iteratively (DNS-022).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stub: bool,
}

/// The whole file, in file order. An import reads it back with this type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsFile {
    pub(crate) wayline_settings: Header,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) upstream: Vec<Upstream>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) upstream_group: Vec<UpstreamGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) list: Vec<FilterList>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) schedule: Vec<ScheduleConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) group: Vec<GroupConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) client: Vec<ClientConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) record: Vec<RecordEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) forward: Vec<ForwardEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) rule: Vec<RuleConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) anomaly_mute: Vec<AnomalyMuteConfig>,
}

/// How many entries of each asked-for kind are in the file, and how many were left out for each
/// reason: the counts the audit entry and the CLI's summary hold (names stay in the header).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Counts {
    pub(crate) exported: BTreeMap<String, u32>,
    pub(crate) left_out: BTreeMap<String, u32>,
}

impl SettingsFile {
    /// Entries per asked-for kind, and left-out entries per reason.
    pub(crate) fn counts(&self) -> Counts {
        let n = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
        let mut exported = BTreeMap::new();
        for k in &self.wayline_settings.kinds {
            let count = match Kind::from_name(k) {
                Some(Kind::Upstream) => self.upstream.len(),
                Some(Kind::UpstreamGroup) => self.upstream_group.len(),
                Some(Kind::List) => self.list.len(),
                Some(Kind::Schedule) => self.schedule.len(),
                Some(Kind::Group) => self.group.len(),
                Some(Kind::Client) => self.client.len(),
                // A local name counts once, whatever its number of records.
                Some(Kind::Record) => {
                    let mut names: Vec<&str> =
                        self.record.iter().map(|r| r.name.as_str()).collect();
                    names.dedup();
                    names.len()
                }
                Some(Kind::Forward) => self.forward.len(),
                Some(Kind::Rule) => self.rule.len(),
                Some(Kind::AnomalyMute) => self.anomaly_mute.len(),
                None => 0,
            };
            exported.insert(k.clone(), n(count));
        }
        let mut left_out = BTreeMap::new();
        for l in &self.wayline_settings.left_out {
            let reason = serde_json::to_value(l.reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            *left_out.entry(reason).or_insert(0) += 1;
        }
        Counts { exported, left_out }
    }
}

/// What the export reads: the entries stored on this node, what the config files (and, on a primary
/// promoted from a replica, the cluster version it builds on) define, and the time.
pub(crate) struct Input<'a> {
    pub(crate) entries: &'a Entries,
    pub(crate) base: &'a Config,
    pub(crate) kinds: &'a [Kind],
    /// Seconds since the Unix epoch: what an `expires` is compared with.
    pub(crate) now: i64,
    pub(crate) created: String,
    pub(crate) from: String,
    /// Whether `base` includes a cluster version this node inherited (a primary promoted from a
    /// replica): the header then says that what it defines is not in the file.
    pub(crate) inherited: bool,
}

/// `s` as a value of the file, or `None` when it holds a control character (a typed config value
/// never does; a stored record's text or a forwarded domain's server is a plain string): the entry
/// it belongs to is then left out, never written with the value blanked.
pub(crate) fn safe(s: &str) -> Option<SafeString> {
    SafeString::new(s).ok()
}

/// What an `expires` says about a rule or mute at `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expiry {
    /// No end, or one still to come: the entry is written.
    Live,
    /// The end has passed (or is this very second).
    Passed,
    /// A text that is not a time: nobody knows when it ends, so it is not written.
    Unreadable,
}

fn expiry(expires: Option<&SafeString>, now: i64) -> Expiry {
    let Some(text) = expires else {
        return Expiry::Live;
    };
    match wayline_config::parse_rfc3339(text.as_str()) {
        None => Expiry::Unreadable,
        Some(at) if at <= now => Expiry::Passed,
        Some(_) => Expiry::Live,
    }
}

/// One entry that is not in the file.
fn out(kind: Kind, name: &str, reason: Reason) -> LeftOut {
    LeftOut {
        kind: kind.name().to_owned(),
        name: name.to_owned(),
        reason,
    }
}

/// The stored entries of one kind that are this node's own, by name: a hidden marker and a name the
/// files define are set aside in `left` (a file defines it when `defined` says so).
fn own<'a, T>(
    kind: Kind,
    rows: &'a [(String, Ovr<T>)],
    defined: impl Fn(&str) -> bool,
    left: &mut Vec<LeftOut>,
) -> Vec<(&'a str, &'a T)> {
    let mut kept = Vec::new();
    for (name, row) in rows {
        match row {
            Ovr::Hidden => left.push(out(kind, name, Reason::Hidden)),
            Ovr::Set(_) if defined(name) => left.push(out(kind, name, Reason::File)),
            Ovr::Set(v) => kept.push((name.as_str(), v)),
        }
    }
    kept.sort_by(|a, b| a.0.cmp(b.0));
    kept
}

/// Notes the fields of an entry that a credential was taken out of.
fn note(removed: &mut Vec<ValuesRemoved>, kind: Kind, name: &str, fields: Vec<String>) {
    if !fields.is_empty() {
        removed.push(ValuesRemoved {
            kind: kind.name().to_owned(),
            name: name.to_owned(),
            fields,
        });
    }
}

/// An address as the file writes it, or `None` when it cannot be read well enough to say where a
/// credential is in it (the entry is then left out, never written as it is).
///
/// With a `://` the text before it must be a plain scheme: `gu:SECRET@dns3.example://x` has no
/// scheme and a credential in what stands before the `://`. Without a `://` the address has no
/// scheme to find a user part by: where `default_scheme` is given (a forwarded domain's server,
/// which the API takes as plain DNS when it has none) the text is read as that scheme's address and
/// written without it; otherwise a text with a `@`, a `?` or a `#` is not read at all. The user
/// part, the query's values and the fragment are taken out as [`url_secrets::strip_url`] does.
///
/// Two more texts are not read, with or without a default scheme (review of the export fix round,
/// findings 1 and 2): an address whose host is empty or ends in a colon that is not an IPv6
/// address's (`//u:SECRET@h/x`, `https:/u:SECRET@h/x`, `a://b://u:SECRET@h`: to the readers there
/// is no user part before the `@`, and the credential would be written as it is), and the text of a
/// program, a socket or a recursive resolver (`exec://`, `unix://`, `recursive://`) with an `@` in
/// it, which [`url_secrets::strip_url`] does not take apart. A DNS stamp (`sdns://`) is written
/// whole, as decided.
pub(crate) fn strip_address(
    text: &str,
    shape: Shape,
    default_scheme: Option<&str>,
) -> Option<String> {
    if let Some((scheme, _)) = text.split_once("://") {
        if !url_secrets::is_plain_scheme(scheme) || opaque_with_an_at(scheme, text) {
            return None;
        }
        return (!authority_unreadable(text, shape)).then(|| url_secrets::strip_url(text, shape));
    }
    match default_scheme {
        Some(scheme) => {
            let prefix = format!("{scheme}://");
            let full = format!("{prefix}{text}");
            if authority_unreadable(&full, shape) {
                return None;
            }
            let stripped = url_secrets::strip_url(&full, shape);
            stripped.strip_prefix(&prefix).map(str::to_owned)
        }
        None => (!text.contains(['@', '?', '#'])).then(|| text.to_owned()),
    }
}

/// Whether `text` is the text of a program, a socket or a recursive resolver with an `@` in it: the
/// address reader leaves these whole, so a credential in them would not be found.
fn opaque_with_an_at(scheme: &str, text: &str) -> bool {
    ["exec", "unix", "recursive"]
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
        && text.contains('@')
}

/// Whether the address reads as an authority that is empty, or ends in a colon that no port follows
/// and that is not part of an IPv6 address (`2001:db8::` is one): the readers find no user part in
/// it, but the text after it can still hold one.
fn authority_unreadable(text: &str, shape: Shape) -> bool {
    url_secrets::split(text, shape).is_some_and(|p| {
        p.host.is_empty() || (p.host.ends_with(':') && p.host.parse::<std::net::IpAddr>().is_err())
    })
}

/// An upstream without its credentials: the user part, query values and fragment of `url`, `proxy`
/// and `relay`, and every header's value (the names stay). The fields that were changed, in the
/// order written; `None` when an address cannot be read (see [`strip_address`]).
pub(crate) fn strip_upstream(u: &mut Upstream) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let url = strip_address(u.url.as_str(), Shape::Web, None)?;
    if url != u.url.as_str() {
        u.url = safe(&url)?;
        fields.push("url".to_owned());
    }
    for (field, slot) in [("proxy", &mut u.proxy), ("relay", &mut u.relay)] {
        if let Some(v) = slot {
            let stripped = strip_address(v.as_str(), Shape::Proxy, None)?;
            if stripped != v.as_str() {
                *v = safe(&stripped)?;
                fields.push(field.to_owned());
            }
        }
    }
    for (name, value) in &mut u.headers {
        if !value.is_empty() {
            *value = SafeString::default();
            fields.push(format!("headers.{name}"));
        }
    }
    Some(fields)
}

/// A list without the credentials in its address: whether it changed, or `None` when the address
/// cannot be read (see [`strip_address`]).
pub(crate) fn strip_list(l: &mut FilterList) -> Option<bool> {
    let Some(url) = l.url.as_mut() else {
        return Some(false);
    };
    let stripped = strip_address(url.as_str(), Shape::Web, None)?;
    if stripped == url.as_str() {
        return Some(false);
    }
    *url = safe(&stripped)?;
    Some(true)
}

/// A forwarded domain's servers as the file writes them, and the indexes of those that had
/// something taken out; `None` when a server cannot be read (see [`strip_address`]). A server with
/// no `scheme://` is plain DNS, as the API reads it.
pub(crate) fn strip_servers(servers: &[String]) -> Option<(Vec<SafeString>, Vec<String>)> {
    let mut out = Vec::new();
    let mut fields = Vec::new();
    for (i, s) in servers.iter().enumerate() {
        let stripped = strip_address(s, Shape::Web, Some("udp"))?;
        if stripped != *s {
            fields.push(format!("servers[{i}]"));
        }
        out.push(safe(&stripped)?);
    }
    Some((out, fields))
}

/// The file for `input`, deterministic but for `created`.
#[allow(clippy::too_many_lines)] // one block per kind of entry
pub(crate) fn build(input: &Input<'_>) -> SettingsFile {
    // REQ: API-014 (ADR-268) — the order an import applies the kinds in, whatever was asked.
    let mut kinds = input.kinds.to_vec();
    kinds.sort();
    kinds.dedup();
    let (stored, base, now) = (input.entries, input.base, input.now);
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let mut left: Vec<LeftOut> = Vec::new();
    let mut removed: Vec<ValuesRemoved> = Vec::new();
    let mut file = SettingsFile {
        wayline_settings: Header {
            format: FORMAT,
            created: input.created.clone(),
            from: input.from.clone(),
            kinds: kinds.iter().map(|k| k.name().to_owned()).collect(),
            // REQ: API-014 (ADR-268) — what a promoted primary inherited is not a stored row, so
            // nothing names it in `left_out`: the header says the file is incomplete that way.
            inherited_left_out: input.inherited,
            left_out: Vec::new(),
            values_removed: Vec::new(),
        },
        upstream: Vec::new(),
        upstream_group: Vec::new(),
        list: Vec::new(),
        schedule: Vec::new(),
        group: Vec::new(),
        client: Vec::new(),
        record: Vec::new(),
        forward: Vec::new(),
        rule: Vec::new(),
        anomaly_mute: Vec::new(),
    };
    for kind in kinds {
        match kind {
            Kind::Upstream => {
                let defined = |n: &str| base.upstream.iter().any(|b| same(b.name.as_str(), n));
                for (name, u) in own(kind, &stored.upstreams, defined, &mut left) {
                    if u.node_only {
                        left.push(out(kind, name, Reason::NodeOnly));
                    } else if is_plugin_url(u.url.as_str()) || !u.args.is_empty() {
                        left.push(out(kind, name, Reason::Plugin));
                    } else if u.tls_ca.is_some()
                        || u.tls_client_cert.is_some()
                        || u.tls_client_key.is_some()
                    {
                        left.push(out(kind, name, Reason::Path));
                    } else {
                        let mut u = u.clone();
                        match strip_upstream(&mut u) {
                            Some(fields) => {
                                note(&mut removed, kind, name, fields);
                                file.upstream.push(u);
                            }
                            None => left.push(out(kind, name, Reason::Invalid)),
                        }
                    }
                }
            }
            Kind::UpstreamGroup => {
                let defined =
                    |n: &str| base.upstream_group.iter().any(|b| same(b.name.as_str(), n));
                for (name, g) in own(kind, &stored.upstream_groups, defined, &mut left) {
                    if g.node_only {
                        left.push(out(kind, name, Reason::NodeOnly));
                    } else {
                        file.upstream_group.push(g.clone());
                    }
                }
            }
            Kind::List => {
                let defined = |n: &str| base.list.iter().any(|b| same(b.name.as_str(), n));
                for (name, l) in own(kind, &stored.lists, defined, &mut left) {
                    if l.path.is_some() {
                        left.push(out(kind, name, Reason::Path));
                    } else {
                        let mut l = l.clone();
                        match strip_list(&mut l) {
                            Some(changed) => {
                                if changed {
                                    note(&mut removed, kind, name, vec!["url".to_owned()]);
                                }
                                file.list.push(l);
                            }
                            None => left.push(out(kind, name, Reason::Invalid)),
                        }
                    }
                }
            }
            Kind::Schedule => {
                let defined = |n: &str| base.schedule.iter().any(|b| same(b.name.as_str(), n));
                for (_, s) in own(kind, &stored.schedules, defined, &mut left) {
                    file.schedule.push(s.clone());
                }
            }
            Kind::Group => {
                let defined = |n: &str| base.group.iter().any(|b| same(b.name.as_str(), n));
                for (_, g) in own(kind, &stored.groups, defined, &mut left) {
                    file.group.push(g.clone());
                }
            }
            Kind::Client => {
                let defined = |n: &str| base.client.iter().any(|b| same(b.name.as_str(), n));
                for (_, c) in own(kind, &stored.clients, defined, &mut left) {
                    file.client.push(c.clone());
                }
            }
            Kind::Record => {
                let defined = |n: &str| base.record.iter().any(|b| same(b.name.as_str(), n));
                for (name, rows) in own(kind, &stored.records, defined, &mut left) {
                    // All of a name's records or none: a name with one that cannot be written is
                    // left out whole, not written short.
                    let written: Option<Vec<RecordEntry>> = rows
                        .iter()
                        .map(|r| {
                            Some(RecordEntry {
                                name: safe(name)?,
                                rtype: safe(&r.rtype)?,
                                value: safe(&r.value)?,
                                ttl: r.ttl,
                            })
                        })
                        .collect();
                    match written {
                        Some(rows) => file.record.extend(rows),
                        None => left.push(out(kind, name, Reason::Invalid)),
                    }
                }
            }
            Kind::Forward => {
                let defined = |n: &str| {
                    base.route
                        .iter()
                        .any(|r| r.match_suffix.iter().any(|s| same(s.as_str(), n)))
                };
                for (name, f) in own(kind, &stored.forwards, defined, &mut left) {
                    if f.servers.iter().any(|s| is_plugin_url(s)) {
                        left.push(out(kind, name, Reason::Plugin));
                        continue;
                    }
                    match (safe(name), strip_servers(&f.servers)) {
                        (Some(domain), Some((servers, fields))) => {
                            note(&mut removed, kind, name, fields);
                            file.forward.push(ForwardEntry {
                                domain,
                                servers,
                                stub: f.stub,
                            });
                        }
                        _ => left.push(out(kind, name, Reason::Invalid)),
                    }
                }
            }
            Kind::Rule => {
                let defined = |n: &str| base.rule.iter().any(|b| same(b.id.as_str(), n));
                for (name, r) in own(kind, &stored.rules, defined, &mut left) {
                    match expiry(r.expires.as_ref(), now) {
                        Expiry::Passed => left.push(out(kind, name, Reason::Expired)),
                        Expiry::Unreadable => left.push(out(kind, name, Reason::Invalid)),
                        Expiry::Live => {
                            let mut r = r.clone();
                            // Who made it and when are this install's record, not part of the rule.
                            r.created_by = None;
                            r.created = None;
                            file.rule.push(r);
                        }
                    }
                }
            }
            Kind::AnomalyMute => {
                let defined = |n: &str| base.anomaly_mute.iter().any(|b| same(b.name.as_str(), n));
                for (name, m) in own(kind, &stored.anomaly_mutes, defined, &mut left) {
                    match expiry(m.expires.as_ref(), now) {
                        Expiry::Passed => left.push(out(kind, name, Reason::Expired)),
                        Expiry::Unreadable => left.push(out(kind, name, Reason::Invalid)),
                        Expiry::Live => file.anomaly_mute.push(m.clone()),
                    }
                }
            }
        }
    }
    let rank = |kind: &str, name: &str| (Kind::from_name(kind), name.to_owned());
    left.sort_by_key(|l| rank(&l.kind, &l.name));
    removed.sort_by_key(|r| rank(&r.kind, &r.name));
    file.wayline_settings.left_out = left;
    file.wayline_settings.values_removed = removed;
    file
}

/// The lines every file starts with: what it is, and that it is sensitive.
const PREAMBLE: &str = "\
# Wayline settings export. It is not a backup: no users, tokens, history or credentials.
# It still names your devices (with their MAC addresses and client IDs), local names, addresses and
# notes: keep it private, like a backup, and delete it when it has been used.
# Logins (user names and passwords) in addresses, header values, query values and fragments are taken
# out of what is written (see values_removed).
";

/// The file as text (the preamble, then the TOML).
pub(crate) fn render(file: &SettingsFile) -> Result<String, String> {
    let body =
        toml::to_string(file).map_err(|e| format!("the settings file can't be written: {e}"))?;
    let text = format!("{PREAMBLE}{body}");
    if text.len() > MAX_BYTES {
        return Err(format!(
            "the settings file would be {} bytes, more than the {MAX_BYTES} a file may hold: ask for fewer kinds",
            text.len()
        ));
    }
    Ok(text)
}

/// Reads a settings file: the size and the depth are checked before anything is parsed, a file from
/// a newer format is refused whole before its fields are looked at, and unknown fields are refused.
pub(crate) fn parse(text: &str) -> Result<SettingsFile, String> {
    if text.len() > MAX_BYTES {
        return Err(format!(
            "the file is {} bytes; a settings file holds at most {MAX_BYTES}",
            text.len()
        ));
    }
    // REQ: API-014 (ADR-268, ADR-269) — reading a file has a bounded depth and cost whatever its
    // shape.
    wayline_config::check_depth(text)
        .map_err(|e| format!("the settings file is not valid: {e}"))?;
    let mut table: toml::Table = text.parse().map_err(|e| format!("not a TOML file: {e}"))?;
    let format = table
        .get("wayline_settings")
        .and_then(toml::Value::as_table)
        .and_then(|h| h.get("format"))
        .and_then(toml::Value::as_integer)
        .ok_or("not a Wayline settings file: there is no [wayline_settings] with a format")?;
    if format > i64::from(FORMAT) {
        return Err(format!(
            "this file is settings format {format}, made by a newer Wayline than this one reads (format {FORMAT}): upgrade this one"
        ));
    }
    if format < 1 {
        return Err(format!("`format = {format}` isn't a settings format"));
    }
    // REQ: API-014 (ADR-268, ADR-269) — the file is read ONCE, by the configuration loader's own
    // path, so an error in a value names the key path it is at (`rule[0].action`), not a line and
    // column (a syntax error has been found above, with its line and column). An `expires` written
    // as a bare TOML datetime (`expires = 2030-01-01T00:00:00Z`, no quotes) is a datetime to the
    // parser, not a string: it is made the text it was written as before the one reading, and then
    // checked as any expiry is (a datetime without an offset is not an RFC 3339 time and the import
    // refuses the entry). A datetime anywhere else is refused here: the loader's reading of a table
    // would take it as text wherever a string goes, which the reading of the file never did.
    stringify_expiries(&mut table);
    refuse_date_times(&table, &mut Vec::new())?;
    wayline_config::deserialize_table(table)
        .map_err(|e| format!("the settings file is not valid: {e}"))
}

/// Turns the `expires` datetimes of `[[rule]]` and `[[anomaly_mute]]` into the text they were
/// written as.
fn stringify_expiries(table: &mut toml::Table) {
    for section in ["rule", "anomaly_mute"] {
        let Some(toml::Value::Array(items)) = table.get_mut(section) else {
            continue;
        };
        for item in items {
            if let toml::Value::Table(t) = item
                && let Some(v) = t.get_mut("expires")
                && let toml::Value::Datetime(d) = v
            {
                *v = toml::Value::String(d.to_string());
            }
        }
    }
}

/// One step of the way from the file's own table to a value in it.
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

/// The way as a key path (`client[0].match[1]`).
fn key_path(way: &[Step<'_>]) -> String {
    let mut out = String::new();
    for step in way {
        match step {
            Step::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
            Step::Index(i) => {
                let _ = write!(out, "[{i}]");
            }
        }
    }
    out
}

/// Refuses a TOML datetime anywhere in `table` (reached by `way`, empty for the file's own table),
/// naming the key path it is at. Only the `expires` of a rule or a mute may hold one, and by now they
/// are text. The key path is written out only for a datetime that is found: writing it for every
/// value would cost the length of the keys times the number of values.
fn refuse_date_times<'a>(table: &'a toml::Table, way: &mut Vec<Step<'a>>) -> Result<(), String> {
    for (key, value) in table {
        way.push(Step::Key(key));
        refuse_date_time(value, way)?;
        way.pop();
    }
    Ok(())
}

fn refuse_date_time<'a>(value: &'a toml::Value, way: &mut Vec<Step<'a>>) -> Result<(), String> {
    match value {
        toml::Value::Datetime(d) => Err(format!(
            "the settings file is not valid: {}: a TOML date-time (`{d}`) is read only as the `expires` of a rule or a mute; put it in quotes if it is text",
            key_path(way)
        )),
        toml::Value::Table(t) => refuse_date_times(t, way),
        toml::Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                way.push(Step::Index(i));
                refuse_date_time(item, way)?;
                way.pop();
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "settings_file_tests.rs"]
mod tests;
