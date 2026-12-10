//! REQ: API-002, FLT-004, UPS-011 (ADR-261) — credentials in an upstream, list or forwarded-domain
//! definition are not shown back.
//!
//! One place knows which fields of those definitions hold a credential and how to hide it, so
//! every route, diff, audit entry and plan that carries such a definition says the same thing, and a
//! later export can call the same functions. A credential is a header's value, a plugin's argument,
//! the password of an address' user part, and every value of an address' query; each reads
//! [`HIDDEN`]. Names, counts, hosts, ports, paths and file paths stay. Where the credentials are in
//! an address is `wayline_config::url_secrets`' (the upstream transports use it too). The support
//! package classes the same fields (`wayline-support`'s table); a test in the binary's crate walks
//! that table so a field added there can't be left out here.
//!
//! The marker is also what a client writes back when it saves what it read: [`restore_hidden`] puts
//! the stored value in its place, for the same place only (the same header name, the same query name
//! in the same order, the same user), and only while the definition goes where the stored one went:
//! every field that decides where a value is sent or what the server is trusted with must be as
//! stored (an explicit list of tuning fields may change; a field this table doesn't know counts as
//! one that must not). What it put back is returned, so what is said of the same request (an error,
//! a check's answer) can be freed of it ([`Restored`]).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use wayline_config::alert_fields::{Placement, count_placed, names_placed};
use wayline_config::url_secrets::{self, Parts, Shape};

use crate::problem::Problem;

/// What stands in for a value that is not shown.
pub const HIDDEN: &str = url_secrets::HIDDEN;

/// The definitions whose credentials are not shown back, as [`hide_credentials`] names them.
pub const CREDENTIAL_KINDS: [&str; 4] = ["upstream", "list", "forward", "alert_destination"];

/// The fields of an upstream that tune it and change nothing about where a stored header, argument
/// or token is sent or what the server is trusted with: its name; the weight, timeout, pool size and
/// idle timeout (numbers); its labels; the ECS setting (what the query says about the client); the
/// loop-detection option (an EDNS option in the query); `node_only` (which nodes keep it); and how a
/// DoH query is sent (`doh_method`: GET or POST to the same address; `http_version`: HTTP/2 or 3 to
/// the same server). A change to one of them may be written beside a hidden value.
pub const UPSTREAM_TUNING: [&str; 11] = [
    "name",
    "weight",
    "timeout_ms",
    "pool_size",
    "idle_timeout_ms",
    "labels",
    "ecs",
    "loop_tag",
    "node_only",
    "doh_method",
    "http_version",
];

/// The fields of an upstream that hold a credential: the addresses (`url`, `proxy`, `relay`, which
/// must still be for the same scheme, host, port and path, and have their hidden parts put back place by
/// place) and the headers and arguments (put back by name and by position).
pub const UPSTREAM_CARRIERS: [&str; 5] = ["url", "proxy", "relay", "headers", "args"];

/// The fields of an upstream that decide where it connects or what it trusts, and must be as stored
/// for a hidden value to be put back: the resolvers that find its host (`bootstrap`), the name and
/// CA it is verified against, the keys it is pinned to, the client certificate it presents, whether
/// verification is on, and how a `recursive://` upstream resolves. (A field of `Upstream` that is in
/// none of the three lists counts as one of these: the comparison is by default.)
pub const UPSTREAM_ROUTING: [&str; 8] = [
    "bootstrap",
    "tls_server_name",
    "tls_ca",
    "tls_client_cert",
    "tls_client_key",
    "tls_insecure_skip_verify",
    "spki_pins",
    "recursive",
];

/// The fields of a list that are its settings: they say what is done with what the address returns,
/// not where it is fetched from.
pub const LIST_TUNING: [&str; 9] = [
    "name",
    "rules",
    "kind",
    "match",
    "enabled",
    "mode",
    "refresh_secs",
    "max_bytes",
    "stale_after_days",
];

/// A list's address, which holds the credential.
pub const LIST_CARRIERS: [&str; 1] = ["url"];

/// The fields of a list that decide what it reads: a local file in place of the address.
pub const LIST_ROUTING: [&str; 1] = ["path"];

/// An alert destination's name: the one field that may change beside a hidden address. (Read from
/// `wayline_config::alert_fields::ALERT_FIELDS`, the one list of what each field of a destination
/// is: this and the next two are its placements, as arrays.)
pub const ALERT_DESTINATION_TUNING: [&str; count_placed(Placement::Tuning)] =
    names_placed(Placement::Tuning);

/// An alert destination's address (a webhook's, a topic's, a server's), which can hold a login in
/// its user part and a token in its query.
pub const ALERT_DESTINATION_CARRIERS: [&str; count_placed(Placement::Carrier)] =
    names_placed(Placement::Carrier);

/// The fields of an alert destination that say what is sent where and how it is trusted: the kind,
/// the files that hold a token or a password, the account and chat, the sender and recipients and
/// the CA. A stored address is put back only while they are as stored.
pub const ALERT_DESTINATION_ROUTING: [&str; count_placed(Placement::Routing)] =
    names_placed(Placement::Routing);

/// The fields of `Upstream` (kind `upstream`), `FilterList` (kind `list`) or `AlertDestination`
/// (kind `alert_destination`) in `properties` that this table has not placed in one of its three
/// lists, and the names in a list that the definition no longer has (each as `- name`): a test hands
/// it the schema's properties, so a field added later is a decision, not an accident. Empty when
/// every field is placed.
#[must_use]
pub fn unplaced_fields(kind: &str, properties: &[&str]) -> Vec<String> {
    let lists: [&[&str]; 3] = match kind {
        "upstream" => [&UPSTREAM_TUNING, &UPSTREAM_CARRIERS, &UPSTREAM_ROUTING],
        "list" => [&LIST_TUNING, &LIST_CARRIERS, &LIST_ROUTING],
        "alert_destination" => [
            &ALERT_DESTINATION_TUNING,
            &ALERT_DESTINATION_CARRIERS,
            &ALERT_DESTINATION_ROUTING,
        ],
        _ => return properties.iter().map(|p| (*p).to_owned()).collect(),
    };
    let mut out: Vec<String> = properties
        .iter()
        .filter(|p| !lists.iter().any(|l| l.contains(p)))
        .map(|p| (*p).to_owned())
        .collect();
    for name in lists.iter().flat_map(|l| l.iter()) {
        if !properties.contains(name) {
            out.push(format!("- {name}"));
        }
    }
    out
}

/// Which reader's rule finds the user part of the address in `field` of a definition of `kind`: a
/// proxy's and a relay's are read as the proxy parser reads them, every other as an HTTP address.
fn shape_of(kind: &str, field: &str) -> Shape {
    if kind == "upstream" && matches!(field, "proxy" | "relay") {
        Shape::Proxy
    } else {
        Shape::Web
    }
}

/// `url`, an HTTP address (an upstream's `url`, a list's, a forward's server, a check's), without the
/// credentials in it: the password of its user part and every value of its query are [`HIDDEN`]; the
/// scheme, host, port, path and fragment are as written. A string that is not an address with a user
/// part or a query (a bare address, a DNS stamp, a program path, text) is returned as it is. Hiding
/// twice gives the same text.
#[must_use]
pub fn hide_url_credentials(url: &str) -> String {
    url_secrets::hide_url(url, Shape::Web)
}

/// [`hide_url_credentials`] for a proxy's address, whose user part runs to the last `@`.
#[must_use]
pub fn hide_proxy_credentials(url: &str) -> String {
    url_secrets::hide_url(url, Shape::Proxy)
}

/// `text` with every address in it hidden as [`hide_url_credentials`] does, for a sentence that
/// quotes one.
#[must_use]
pub fn hide_urls_in_text(text: &str) -> String {
    url_secrets::hide_urls_in_text(text)
}

fn hide_url_field(o: &mut Map<String, Value>, kind: &str, field: &str) {
    if let Some(Value::String(s)) = o.get_mut(field) {
        *s = url_secrets::hide_url(s, shape_of(kind, field));
    }
}

/// `def`, a definition of `kind` (`upstream`, `list`, `forward`, the last as `{servers: [..]}`, or
/// `alert_destination`), without its credentials: an upstream's `headers` values and `args` (their
/// names and number stay) and the credentials of its `url`, `proxy` and `relay`; the credentials of
/// a list's or an alert destination's `url`; a forward's `servers`. (A token that stands in an
/// address' path, as a chat webhook's does, is not found by this: it is not told from the path.)
/// Anything else, and a value that is not an object, is left as it is.
pub fn hide_credentials(kind: &str, def: &mut Value) {
    let Some(o) = def.as_object_mut() else {
        return;
    };
    match kind {
        "upstream" => {
            for f in ["url", "proxy", "relay"] {
                hide_url_field(o, kind, f);
            }
            if let Some(Value::Object(headers)) = o.get_mut("headers") {
                for v in headers.values_mut() {
                    *v = HIDDEN.into();
                }
            }
            if let Some(Value::Array(args)) = o.get_mut("args") {
                for v in args.iter_mut() {
                    *v = HIDDEN.into();
                }
            }
        }
        "list" => hide_url_field(o, kind, "url"),
        "alert_destination" => {
            for f in ALERT_DESTINATION_CARRIERS {
                hide_url_field(o, kind, f);
            }
        }
        "forward" => {
            if let Some(Value::Array(servers)) = o.get_mut("servers") {
                for s in servers {
                    if let Value::String(t) = s {
                        *t = hide_url_credentials(t);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The `before` and `after` of a configuration change (a write's answer) without credentials, for a
/// write to a definition of `kind`.
pub fn hide_change(kind: Option<&str>, change: &mut Value) {
    let Some(kind) = kind else {
        return;
    };
    for side in ["before", "after"] {
        if let Some(v) = change.get_mut(side) {
            hide_credentials(kind, v);
        }
    }
}

/// A JSON Pointer's reference tokens, unescaped.
fn tokens(path: &str) -> Vec<String> {
    path.trim_start_matches('/')
        .split('/')
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// A JSON Patch diff (a pin's, a rollout's, a refused write's) without credentials: where an
/// operation's value is a whole section (`/upstream`, `/list`, `/alerts/destination`), an entry
/// (`/upstream/3`), or one field, header or argument of an entry, the credentials in it are hidden,
/// as they are in a read. Operations on anything else are left as they are.
pub fn hide_diff(ops: &mut [Value]) {
    for op in ops {
        let mut parts = match op.get("path").and_then(Value::as_str) {
            Some(p) => tokens(p),
            None => continue,
        };
        let Some(value) = op.get_mut("value") else {
            continue;
        };
        let kind = match parts.first().map(String::as_str) {
            Some("upstream") => "upstream",
            Some("list") => "list",
            Some("alerts") => match parts.get(1).map(String::as_str) {
                // The whole alert section, with its destinations in it.
                None => {
                    if let Some(Value::Array(entries)) = value.get_mut("destination") {
                        for e in entries.iter_mut() {
                            hide_credentials("alert_destination", e);
                        }
                    }
                    continue;
                }
                Some("destination") => {
                    parts.remove(0);
                    "alert_destination"
                }
                Some(_) => continue,
            },
            _ => continue,
        };
        match parts.as_slice() {
            [_] => {
                if let Some(entries) = value.as_array_mut() {
                    for e in entries.iter_mut() {
                        hide_credentials(kind, e);
                    }
                }
            }
            [_, _] => hide_credentials(kind, value),
            [_, _, rest @ ..] => hide_member(kind, rest, value),
            [] => {}
        }
    }
}

/// `value`, found at `path` below an entry of `kind`: a field, or a header or an argument of one.
fn hide_member(kind: &str, path: &[String], value: &mut Value) {
    let Some(field) = path.first().map(String::as_str) else {
        return;
    };
    let deeper = path.len() > 1;
    match (kind, field) {
        ("upstream", "url" | "proxy" | "relay") | ("list" | "alert_destination", "url") => {
            if let Value::String(s) = value {
                *s = url_secrets::hide_url(s, shape_of(kind, field));
            }
        }
        ("upstream", "headers" | "args") if deeper => *value = HIDDEN.into(),
        ("upstream", "headers" | "args") => {
            // The whole map or list: wrap it as a definition to reuse the one rule.
            let mut wrapped = serde_json::json!({ field: value.take() });
            hide_credentials("upstream", &mut wrapped);
            *value = wrapped[field].take();
        }
        _ => {}
    }
}

/// An audit entry's target and detail without credentials, and the target to store or show: the
/// `before` and `after` of a change to an upstream, a list, a forwarded domain or an alert
/// destination, the address a pre-save check was asked about (the target, and wherever the check's
/// error quotes it, or another address), the error of an alert test (which quotes the address it
/// sent to), and the Git repository's address. Other entries are returned as they are.
pub fn hide_audit(action: &str, target: &str, detail: &mut Value) -> String {
    if let Some((kind, verb)) = action.split_once('.') {
        if CREDENTIAL_KINDS.contains(&kind) && matches!(verb, "put" | "delete") {
            hide_change(Some(kind), detail);
        } else if (kind, verb) == ("alert", "test") {
            if let Some(Value::String(error)) = detail.get_mut("error") {
                *error = hide_urls_in_text(error);
            }
        } else if (kind, verb) == ("config", "git") {
            if let Some(Value::String(repo)) = detail.get_mut("repo") {
                *repo = hide_url_credentials(repo);
            }
        } else if kind == "check" && matches!(verb, "upstream" | "list") {
            let hidden = hide_url_credentials(target);
            if let Some(Value::String(error)) = detail.get_mut("error") {
                let said = if target.is_empty() {
                    error.clone()
                } else {
                    error.replace(target, &hidden)
                };
                *error = hide_urls_in_text(&said);
            }
            return hidden;
        }
    }
    target.to_owned()
}

/// The kind of definition a write's path (as a plan keeps it) names, if it holds credentials.
#[must_use]
pub fn kind_of_path(path: &str) -> Option<&'static str> {
    let path = path.split(['?', '#']).next().unwrap_or(path);
    [
        ("/api/v1/upstreams/", "upstream"),
        ("/api/v1/lists/", "list"),
        ("/api/v1/forwards/", "forward"),
        ("/api/v1/alerts/destinations/", "alert_destination"),
    ]
    .into_iter()
    .find(|(prefix, _)| path.starts_with(prefix))
    .map(|(_, kind)| kind)
}

/// What a restore put back from the stored definition: the stored values (a password, a token, a
/// header's value, an argument) and the addresses that now hold them, each with the text that stands
/// for it. What is said of the same request (an error, a warning, a check's answer) goes through
/// [`Restored::scrub`], so a stored value the caller did not write is not quoted back. Holds secrets:
/// it prints only how many.
#[derive(Default, Clone)]
pub struct Restored {
    /// Addresses that now hold restored values (each once), each with how it reads without them.
    addresses: HashMap<String, String>,
    /// The stored values that were put back.
    values: HashSet<String>,
    /// How many more bytes a restore may copy out of the stored definition: see [`restore_hidden`].
    /// A restore starts with its budget; what has not been restored has none.
    room: usize,
}

/// What a restore may copy beyond the size of the stored definition (as JSON): room for the values
/// that are as short as the marker, which are copied but not noted.
const RESTORE_ROOM: usize = 256;

/// The length in bytes of `v` as JSON text, counted without making the text.
fn json_len(v: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // A value always serialises, and this writer never fails: the count is what was written.
    let _ = serde_json::to_writer(&mut count, v);
    count.0
}

/// More restored values and addresses than this and [`Restored::scrub`] says only that the text was
/// left out.
const SCRUB_LIMIT: usize = 2_000;

/// How much work the scrub of one answer may do: the number of restored values and addresses times
/// the length of each text it frees, summed over the texts of the answer (one budget for all of
/// them: [`Restored::scrub_texts`], [`Restored::scrub_problem`], [`Restored::scrub_check`]). A text
/// that would take it over is left out, as for too many values. The scrub looks for each value in
/// the text; measured in a debug build, a budget spent in full takes tens of milliseconds
/// (27 ms for 574 values over a text of 4 KB, 223 ms for 10 values of one character over a text of
/// 781 KB; a release build was not measured). It lets a text of 4,000 bytes be freed of as many
/// values as the limit allows (an error text is a few hundred bytes, the diff of a refused
/// definition a few kilobytes).
const SCRUB_WORK: usize = 8_000_000;

/// What stands for a text that was too long, or held too many restored values, to be freed of them.
const SCRUB_LEFT_OUT: &str = "(text left out: it quoted a definition with many hidden values)";

impl std::fmt::Debug for Restored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Restored({} addresses, {} values)",
            self.addresses.len(),
            self.values.len()
        )
    }
}

impl Restored {
    /// Nothing was put back.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.values.is_empty()
    }

    /// Adds what `other` put back.
    pub fn merge(&mut self, other: Restored) {
        self.addresses.extend(other.addresses);
        self.values.extend(other.values);
    }

    /// A restore that has nothing put back yet and may copy at most `room` bytes out of the stored
    /// definition.
    fn with_room(room: usize) -> Self {
        Self {
            room,
            ..Self::default()
        }
    }

    /// Takes `n` bytes of the budget for a copy that is about to be made out of the stored
    /// definition; `Err` when the budget does not cover it (nothing is taken then).
    fn spend(&mut self, n: usize) -> Result<(), ()> {
        self.room = self.room.checked_sub(n).ok_or(())?;
        Ok(())
    }

    /// A stored value that is about to be put back: it is paid for from the budget, then noted.
    /// (A value that is part of the marker itself, or empty, is not noted: it would damage the
    /// marker. A value that is noted already is not copied again for the scrub.) Call it before the
    /// copy is made: `Err` when the budget does not cover the value.
    fn value(&mut self, v: &str) -> Result<(), ()> {
        self.spend(v.len())?;
        if !v.is_empty() && !HIDDEN.contains(v) && !self.values.contains(v) {
            self.values.insert(v.to_owned());
        }
        Ok(())
    }

    /// The copy of a stored header value or argument, paid for and noted first.
    fn copy_of(&mut self, kept: &Value) -> Result<Value, ()> {
        match kept {
            Value::String(s) => self.value(s)?,
            other => self.spend(json_len(other))?,
        }
        Ok(kept.clone())
    }

    /// An address that now holds restored values, and how it reads without them. It is made of
    /// what the caller wrote and of stored pieces that [`Self::value`] has paid for, so it is not
    /// paid for again.
    fn address(&mut self, restored: &str, shape: Shape) {
        if !self.addresses.contains_key(restored) {
            self.addresses
                .insert(restored.to_owned(), url_secrets::hide_url(restored, shape));
        }
    }

    /// `text` with each restored address and value replaced by what stands for it (the longest
    /// first, so an address goes before the password inside it); the sentence that stands for a
    /// text left out when that would take more than [`SCRUB_LIMIT`] values or [`SCRUB_WORK`].
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let mut budget = SCRUB_WORK;
        self.scrub_within(text, &mut budget)
    }

    /// [`Self::scrub`], taking its work from `budget`.
    fn scrub_within(&self, text: &str, budget: &mut usize) -> String {
        if self.is_empty() {
            return text.to_owned();
        }
        let entries = self.addresses.len() + self.values.len();
        let work = entries.saturating_mul(text.len());
        if entries > SCRUB_LIMIT || work > *budget {
            return SCRUB_LEFT_OUT.to_owned();
        }
        *budget -= work;
        let mut order: Vec<(&str, &str)> = self
            .addresses
            .iter()
            .map(|(from, to)| (from.as_str(), to.as_str()))
            .chain(self.values.iter().map(|v| (v.as_str(), HIDDEN)))
            .collect();
        order.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        let mut out = text.to_owned();
        for (from, to) in order {
            if out.contains(from) {
                out = out.replace(from, to);
            }
        }
        out
    }

    /// Every string in `v`, scrubbed (within one work bound).
    pub fn scrub_value(&self, v: &mut Value) {
        let mut budget = SCRUB_WORK;
        self.scrub_value_within(v, &mut budget);
    }

    fn scrub_value_within(&self, v: &mut Value, budget: &mut usize) {
        match v {
            Value::String(s) => *s = self.scrub_within(s, budget),
            Value::Array(a) => a
                .iter_mut()
                .for_each(|x| self.scrub_value_within(x, budget)),
            Value::Object(o) => o
                .values_mut()
                .for_each(|x| self.scrub_value_within(x, budget)),
            _ => {}
        }
    }

    /// Every text of `texts` (the texts of one answer: a plan's impact and its warnings), scrubbed
    /// within one work bound that they share.
    pub fn scrub_texts<'a>(&self, texts: impl IntoIterator<Item = &'a mut String>) {
        let mut budget = SCRUB_WORK;
        for t in texts {
            *t = self.scrub_within(t, &mut budget);
        }
    }

    /// A problem's texts and diff, scrubbed (within one work bound).
    pub fn scrub_problem(&self, p: &mut Problem) {
        if self.is_empty() {
            return;
        }
        let mut budget = SCRUB_WORK;
        p.detail = self.scrub_within(&p.detail, &mut budget);
        if let Some(h) = p.hint.as_mut() {
            *h = self.scrub_within(h, &mut budget);
        }
        if let Some(h) = p.fuller_hint.as_mut() {
            **h = self.scrub_within(h, &mut budget);
        }
        if let Some(d) = p.diff.as_mut() {
            self.scrub_value_within(d, &mut budget);
        }
    }

    /// A pre-save check's answer, scrubbed (within one work bound).
    pub fn scrub_check(&self, r: &mut crate::model::CheckResult) {
        if self.is_empty() {
            return;
        }
        let mut budget = SCRUB_WORK;
        if let Some(e) = r.error.as_mut() {
            *e = self.scrub_within(e, &mut budget);
        }
        r.detail = self.scrub_within(&r.detail, &mut budget);
        for w in &mut r.warnings {
            *w = self.scrub_within(w, &mut budget);
        }
    }
}

/// The sentence of the refusal for a marker that can't be matched, naming `field`.
fn cant_save(field: &str) -> String {
    format!("`{field}`: a hidden value can't be saved: write the new value, or leave the field out")
}

/// The same, for a marker that could be matched but for `moved`, which isn't what it was.
fn cant_save_moved(field: &str, moved: &str) -> String {
    format!("{} (`{moved}` changed)", cant_save(field))
}

/// The address a stored value is sent to: scheme and host (with port) in lower case, and the path as
/// written (a path is case-sensitive). The user part, the query and the fragment are not part of
/// where it goes. Anything that is not an address stands for itself.
///
/// REQ: API-002 (ADR-261).
fn destination(url: &str, shape: Shape) -> String {
    match url_secrets::split(url.trim(), shape) {
        Some(p) => {
            let mut at = format!("{}://{}", p.scheme, p.host).to_ascii_lowercase();
            at.push_str(p.path);
            at
        }
        None => url.trim().to_owned(),
    }
}

/// Whether the host of an address holds no backslash and no control character, and neither does its
/// user part, which for a web address may not hold a backslash either: readers differ on where the
/// host is in a web address that has one. A proxy's user part is everything before the last `@` and
/// is read by the proxy parser alone, so a backslash in it (`DOMAIN\user`) is part of the login;
/// a control character is refused in either part, for every shape.
///
/// REQ: API-002 (ADR-261).
fn plain_authority(p: &Parts<'_>, shape: Shape) -> bool {
    let no_control = |s: &str| !s.chars().any(char::is_control);
    let plain = |s: &str| no_control(s) && !s.contains('\\');
    let user_ok = |u: &str| {
        if shape == Shape::Proxy {
            no_control(u)
        } else {
            plain(u)
        }
    };
    plain(p.host) && p.userinfo.is_none_or(user_ok)
}

/// Whether `u` is a user part that holds the marker: all of it, or its password.
fn is_hidden_userinfo(u: &str) -> bool {
    u == HIDDEN || u.split_once(':').is_some_and(|(_, pw)| pw == HIDDEN)
}

fn has_hidden_query(q: &str) -> bool {
    url_secrets::pairs(q).any(|(n, v)| v.map_or(n == HIDDEN, |v| v == HIDDEN))
}

/// Whether `url` (read as `shape`) holds the marker in its user part or its query.
fn url_has_marker(url: &str, shape: Shape) -> bool {
    url_secrets::split(url.trim(), shape).is_some_and(|p: Parts<'_>| {
        p.userinfo.is_some_and(is_hidden_userinfo) || p.query.is_some_and(has_hidden_query)
    })
}

/// The user part to store for a written one that holds the marker, from the stored one: only for
/// the same user (and the same shape, with a password or without).
fn restored_userinfo(written: &str, stored: Option<&str>, seen: &mut Restored) -> Option<String> {
    let stored = stored?;
    let same = if written == HIDDEN {
        !stored.contains(':')
    } else {
        let (user, _) = written.split_once(':')?;
        let (stored_user, _) = stored.split_once(':')?;
        user == stored_user
    };
    if !same {
        return None;
    }
    // What was put back: the password, or all of a user part that has no colon (the user of a
    // part that has one is the one written).
    seen.value(stored.split_once(':').map_or(stored, |(_, pw)| pw))
        .ok()?;
    Some(stored.to_owned())
}

/// The query to store for a written one, from the stored one: a value that is the marker takes the
/// stored value of the same name (the n-th of that name, for a name that repeats), a bare marker the
/// n-th bare pair; anything else is as written. `None` when a marker has nothing to take. The stored
/// pairs are indexed once, so the work grows with the length of the two queries.
fn restored_query(written: &str, stored: Option<&str>, seen: &mut Restored) -> Option<String> {
    let mut valued: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut bare: Vec<&str> = Vec::new();
    for (name, value) in stored.into_iter().flat_map(url_secrets::pairs) {
        match value {
            Some(v) => valued.entry(name).or_default().push(v),
            None if !name.is_empty() => bare.push(name),
            None => {}
        }
    }
    // How many of each (name, bare) the written pairs have had so far.
    let mut had: HashMap<(&str, bool), usize> = HashMap::new();
    let mut out: Vec<String> = Vec::new();
    for (name, value) in url_secrets::pairs(written) {
        let counter = had.entry((name, value.is_none())).or_insert(0);
        let nth = *counter;
        *counter += 1;
        let text = match value {
            Some(HIDDEN) => {
                let kept = valued.get(name)?.get(nth)?;
                seen.value(kept).ok()?;
                format!("{name}={kept}")
            }
            None if name == HIDDEN => {
                let kept = bare.get(nth)?;
                seen.value(kept).ok()?;
                (*kept).to_owned()
            }
            Some(v) => format!("{name}={v}"),
            None => name.to_owned(),
        };
        out.push(text);
    }
    Some(out.join("&"))
}

/// `written` with each hidden part replaced from `stored` (`Ok(None)`: nothing was hidden), when the
/// stored address is for the same scheme, host, port and path and has what the marker stands for,
/// and the written one has no backslash or control character in its host (nor in its user part, for
/// a web address; a proxy's login may hold a backslash, but not a control character).
///
/// REQ: API-002 (ADR-261).
fn restore_url(
    written: &str,
    stored: Option<&str>,
    shape: Shape,
    seen: &mut Restored,
) -> Result<Option<String>, ()> {
    let Some(p) = url_secrets::split(written.trim(), shape) else {
        return Ok(None);
    };
    let user_hidden = p.userinfo.is_some_and(is_hidden_userinfo);
    let query_hidden = p.query.is_some_and(has_hidden_query);
    if !user_hidden && !query_hidden {
        return Ok(None);
    }
    let old = stored
        .and_then(|s| url_secrets::split(s.trim(), shape))
        .ok_or(())?;
    if !p.scheme.eq_ignore_ascii_case(old.scheme)
        || !p.host.eq_ignore_ascii_case(old.host)
        || p.path != old.path
        || !plain_authority(&p, shape)
    {
        return Err(());
    }
    let userinfo = match p.userinfo {
        Some(u) if is_hidden_userinfo(u) => {
            Some(restored_userinfo(u, old.userinfo, seen).ok_or(())?)
        }
        Some(u) => Some(u.to_owned()),
        None => None,
    };
    let query = match p.query {
        Some(q) if has_hidden_query(q) => Some(restored_query(q, old.query, seen).ok_or(())?),
        Some(q) => Some(q.to_owned()),
        None => None,
    };
    let restored = p.render(userinfo.as_deref(), query.as_deref());
    seen.address(&restored, shape);
    Ok(Some(restored))
}

fn restore_url_field(
    written: &mut Map<String, Value>,
    stored: Option<&Map<String, Value>>,
    field: &str,
    shape: Shape,
    seen: &mut Restored,
) -> Result<(), String> {
    let Some(Value::String(text)) = written.get(field) else {
        return Ok(());
    };
    let old = stored.and_then(|o| o.get(field)).and_then(Value::as_str);
    match restore_url(text, old, shape, seen) {
        Ok(Some(new)) => {
            written.insert(field.to_owned(), Value::String(new));
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(()) => Err(cant_save(field)),
    }
}

/// How the fields of a kind of definition are told apart for the comparison of a written one with
/// the stored one.
struct Policy {
    /// Fields that may change.
    tuning: &'static [&'static str],
    /// Fields that hold credentials and are put back place by place: not compared as a whole.
    carriers: &'static [&'static str],
    /// The carriers that are addresses, which must be for the same scheme, host, port and path, and how
    /// each is read.
    addresses: &'static [(&'static str, Shape)],
}

const UPSTREAM_POLICY: Policy = Policy {
    tuning: &UPSTREAM_TUNING,
    carriers: &["headers", "args"],
    addresses: &[
        ("url", Shape::Web),
        ("proxy", Shape::Proxy),
        ("relay", Shape::Proxy),
    ],
};

const LIST_POLICY: Policy = Policy {
    tuning: &LIST_TUNING,
    carriers: &[],
    addresses: &[("url", Shape::Web)],
};

const ALERT_DESTINATION_POLICY: Policy = Policy {
    tuning: &ALERT_DESTINATION_TUNING,
    carriers: &[],
    addresses: &[("url", Shape::Web)],
};

/// Whether two values of an address field go to the same place (both absent, or both addresses for
/// the same scheme, host, port and path).
fn same_destination(a: Option<&Value>, b: Option<&Value>, shape: Shape) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::String(a)), Some(Value::String(b))) => {
            destination(a, shape) == destination(b, shape)
        }
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The value of `k` in `m`; a field written as `null` is a field left out.
fn present<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k).filter(|v| !v.is_null())
}

/// The first field (in `written` or only in `stored`) that is not what is stored and that decides
/// where a value is sent or what the server is trusted with: every field but the tuning ones and
/// the credential carriers, and an address by where it goes. A field this table has never heard of
/// is compared, as any other routing field.
fn moved_field(
    written: &Map<String, Value>,
    stored: &Map<String, Value>,
    policy: &Policy,
) -> Option<String> {
    let only_stored = stored.keys().filter(|k| !written.contains_key(*k));
    for key in written.keys().chain(only_stored) {
        let k = key.as_str();
        if policy.tuning.contains(&k) || policy.carriers.contains(&k) {
            continue;
        }
        let (now, then) = (present(written, k), present(stored, k));
        let same = match policy.addresses.iter().find(|(f, _)| *f == k) {
            Some((_, shape)) => same_destination(now, then, *shape),
            None => now == then,
        };
        if !same {
            return Some(k.to_owned());
        }
    }
    None
}

/// The headers whose value says which site on a server a request is for. A front end may route by
/// one of them, so a stored credential goes with a request for the site it was stored for: while a
/// value is put back, each of these is as stored. (`:authority` is HTTP/2's name for `Host`.) The
/// names are matched in any letter case, with `_` read as `-`. The list is a deny-list of the names
/// front ends are known to route by (the forwarded-host, original-host, original-address and
/// rewrite headers of the common proxies and gateways), not every name a server could read; a test
/// walks it, so a name added here is covered.
///
/// REQ: API-002, UPS-011 (ADR-261).
const SITE_HEADERS: [&str; 14] = [
    "host",
    "x-forwarded-host",
    "x-forwarded-server",
    "forwarded",
    "x-original-host",
    "x-original-url",
    "x-original-uri",
    "x-rewrite-url",
    "x-forwarded-uri",
    "x-forwarded-prefix",
    "x-host",
    "x-envoy-original-dst-host",
    "x-envoy-original-path",
    ":authority",
];

/// Whether `name`, a header name in any letter case, with `_` read as `-`, is one of
/// [`SITE_HEADERS`]. The list is a deny-list: the names a front end is known to route by; a header
/// that is not on it is compared like any other new header name.
fn is_site_header(name: &str) -> bool {
    let same = |a: u8, b: u8| {
        let norm = |c: u8| {
            if c == b'_' {
                b'-'
            } else {
                c.to_ascii_lowercase()
            }
        };
        norm(a) == norm(b)
    };
    SITE_HEADERS
        .iter()
        .any(|h| name.len() == h.len() && name.bytes().zip(h.bytes()).all(|(a, b)| same(a, b)))
}

/// A stored header: the name it is stored under, and its value.
type StoredHeader<'a> = (&'a str, &'a Value);

/// The stored headers, found by name in any letter case.
struct StoredHeaders<'a> {
    exact: Option<&'a Map<String, Value>>,
    /// By lower-case name; `None` for a name that two stored headers share in that case.
    by_lower: HashMap<String, Option<StoredHeader<'a>>>,
}

impl<'a> StoredHeaders<'a> {
    /// The index is made once, so a lookup costs the length of the name.
    fn new(stored: Option<&'a Map<String, Value>>) -> Self {
        let mut by_lower: HashMap<String, Option<StoredHeader<'a>>> = HashMap::new();
        for (name, value) in stored.into_iter().flatten() {
            by_lower
                .entry(name.to_ascii_lowercase())
                .and_modify(|seen| *seen = None)
                .or_insert(Some((name.as_str(), value)));
        }
        Self {
            exact: stored,
            by_lower,
        }
    }

    /// The stored header that `name` stands for: the one stored under exactly that name, else the
    /// only one that reads the same in another letter case.
    fn get(&self, name: &str) -> Option<StoredHeader<'a>> {
        self.exact
            .and_then(|m| m.get_key_value(name))
            .map(|(stored_name, value)| (stored_name.as_str(), value))
            .or_else(|| {
                self.by_lower
                    .get(&name.to_ascii_lowercase())
                    .copied()
                    .flatten()
            })
    }
}

/// The first written header (as `headers.<name>`) that a stored header's value may not go with: one
/// that is not stored, when `names_fixed` (a header's value is being put back: a header is added
/// or renamed only by writing the hidden values again) or when it names the site; and one that
/// names the site with a value other than the stored one's.
///
/// REQ: API-002, UPS-011 (ADR-261).
fn moved_header(
    written: &Map<String, Value>,
    stored: &StoredHeaders<'_>,
    names_fixed: bool,
) -> Option<String> {
    for (name, value) in written {
        let site = is_site_header(name);
        let moved = match stored.get(name) {
            None => names_fixed || site,
            Some((_, kept)) => site && value.as_str() != Some(HIDDEN) && value != kept,
        };
        if moved {
            return Some(format!("headers.{name}"));
        }
    }
    None
}

/// The first written header (as it is named) that stands for a stored header that a hidden value of
/// another written header already takes: a stored header is taken by at most one written header, in
/// whatever letter case the names are written (`Authorization` and `authorization` are one header),
/// so a restore puts back no more copies of a stored value than it has. Two stored headers whose
/// names differ only in letter case are two headers, each taken once. A header typed in full under
/// another spelling of the name of a hidden one is refused as well: which of the two a server would
/// read is not for the write to decide. The check reads the written names only, before anything is
/// put back.
///
/// REQ: API-002 (ADR-261).
fn repeated_header(written: &Map<String, Value>, stored: &StoredHeaders<'_>) -> Option<String> {
    let mut taken: HashSet<&str> = HashSet::new();
    for (name, value) in written {
        if value.as_str() == Some(HIDDEN)
            && let Some((stored_name, _)) = stored.get(name)
            && !taken.insert(stored_name)
        {
            return Some(name.clone());
        }
    }
    written
        .iter()
        .filter(|(_, value)| value.as_str() != Some(HIDDEN))
        .find(|(name, _)| stored.get(name).is_some_and(|(at, _)| taken.contains(at)))
        .map(|(name, _)| name.clone())
}

/// The first place in an upstream's body that holds the marker, as a message names it.
fn first_marker(o: &Map<String, Value>) -> Option<String> {
    for (field, shape) in [
        ("url", Shape::Web),
        ("proxy", Shape::Proxy),
        ("relay", Shape::Proxy),
    ] {
        if o.get(field)
            .and_then(Value::as_str)
            .is_some_and(|t| url_has_marker(t, shape))
        {
            return Some(field.to_owned());
        }
    }
    if let Some(Value::Object(headers)) = o.get("headers")
        && let Some((name, _)) = headers.iter().find(|(_, v)| v.as_str() == Some(HIDDEN))
    {
        return Some(format!("headers.{name}"));
    }
    if let Some(Value::Array(args)) = o.get("args")
        && let Some(i) = args.iter().position(|v| v.as_str() == Some(HIDDEN))
    {
        return Some(format!("args[{i}]"));
    }
    None
}

/// Whether `def`, a definition of `kind`, has the marker where [`restore_hidden`] would put a stored
/// value: a definition without one is written as it is, whatever is stored.
#[must_use]
pub fn has_marker(kind: &str, def: &Value) -> bool {
    let Some(o) = def.as_object() else {
        return false;
    };
    let web = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|t| url_has_marker(t, Shape::Web))
    };
    match kind {
        "upstream" => first_marker(o).is_some(),
        "list" | "alert_destination" => web(o.get("url")),
        "forward" => o
            .get("servers")
            .and_then(Value::as_array)
            .is_some_and(|servers| servers.iter().any(|s| web(Some(s)))),
        _ => false,
    }
}

fn restore_upstream(
    written: &mut Map<String, Value>,
    stored: Option<&Value>,
    seen: &mut Restored,
) -> Result<(), String> {
    // A body with no marker is never looked at, whatever is stored.
    let Some(place) = first_marker(written) else {
        return Ok(());
    };
    let Some(old) = stored.and_then(Value::as_object) else {
        return Err(cant_save(&place));
    };
    if let Some(moved) = moved_field(written, old, &UPSTREAM_POLICY) {
        return Err(cant_save_moved(&place, &moved));
    }
    // Whatever is put back (a header's value, an argument, a token) goes to the request for `url`,
    // whether or not that address holds a marker itself: it may not have a host that a reader could
    // find elsewhere. A proxy's or a relay's address is checked when it holds a marker (that is,
    // when something is put into it, in `restore_url`); one typed in full beside another marker is
    // not looked at, and its host is read by our parser alone.
    if let Some(Value::String(t)) = written.get("url")
        && url_secrets::split(t.trim(), Shape::Web)
            .is_some_and(|p| !plain_authority(&p, Shape::Web))
    {
        return Err(cant_save("url"));
    }
    let stored_headers = StoredHeaders::new(old.get("headers").and_then(Value::as_object));
    if let Some(Value::Object(headers)) = written.get("headers") {
        let names_fixed = headers.values().any(|v| v.as_str() == Some(HIDDEN));
        if let Some(moved) = moved_header(headers, &stored_headers, names_fixed) {
            return Err(cant_save_moved(&place, &moved));
        }
        // A stored header is taken by one written header: the names are read before any value is
        // put back, so a refusal builds nothing.
        if let Some(name) = repeated_header(headers, &stored_headers) {
            return Err(cant_save(&format!("headers.{name}")));
        }
    }
    for (field, shape) in [
        ("url", Shape::Web),
        ("proxy", Shape::Proxy),
        ("relay", Shape::Proxy),
    ] {
        restore_url_field(written, Some(old), field, shape, seen)?;
    }
    if let Some(Value::Object(headers)) = written.get_mut("headers") {
        for (name, v) in headers.iter_mut() {
            if v.as_str() != Some(HIDDEN) {
                continue;
            }
            let Some((_, kept)) = stored_headers.get(name) else {
                return Err(cant_save(&format!("headers.{name}")));
            };
            *v = seen
                .copy_of(kept)
                .map_err(|()| cant_save(&format!("headers.{name}")))?;
        }
    }
    if let Some(Value::Array(args)) = written.get_mut("args") {
        let old_args = old.get("args").and_then(Value::as_array);
        for (i, v) in args.iter_mut().enumerate() {
            if v.as_str() != Some(HIDDEN) {
                continue;
            }
            let Some(kept) = old_args.and_then(|a| a.get(i)) else {
                return Err(cant_save(&format!("args[{i}]")));
            };
            *v = seen
                .copy_of(kept)
                .map_err(|()| cant_save(&format!("args[{i}]")))?;
        }
    }
    Ok(())
}

/// A definition whose one credential carrier is its `url` (a list, an alert destination).
fn restore_url_only(
    written: &mut Map<String, Value>,
    stored: Option<&Value>,
    policy: &Policy,
    seen: &mut Restored,
) -> Result<(), String> {
    let marked = written
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|t| url_has_marker(t, Shape::Web));
    if !marked {
        return Ok(());
    }
    let Some(old) = stored.and_then(Value::as_object) else {
        return Err(cant_save("url"));
    };
    if let Some(moved) = moved_field(written, old, policy) {
        return Err(cant_save_moved("url", &moved));
    }
    restore_url_field(written, Some(old), "url", Shape::Web, seen)
}

/// What tells a forwarded domain's servers apart when they are matched: scheme, host with port, path
/// and the names of the query (a pair with no name stands for any bare token, which is hidden).
fn server_key(server: &str) -> Option<String> {
    let p = url_secrets::split(server.trim(), Shape::Web)?;
    let names: Vec<&str> = p
        .query
        .map(|q| {
            url_secrets::pairs(q)
                .map(|(n, v)| if v.is_none() { "\u{2}" } else { n })
                .collect()
        })
        .unwrap_or_default();
    Some(format!(
        "{}\u{1}{}\u{1}{}\u{1}{}",
        p.scheme.to_ascii_lowercase(),
        p.host.to_ascii_lowercase(),
        p.path,
        names.join("&")
    ))
}

fn restore_forward(
    written: &mut Map<String, Value>,
    stored: Option<&Value>,
    seen: &mut Restored,
) -> Result<(), String> {
    let marked: Vec<usize> = match written.get("servers") {
        Some(Value::Array(servers)) => servers
            .iter()
            .enumerate()
            .filter(|(_, s)| s.as_str().is_some_and(|t| url_has_marker(t, Shape::Web)))
            .map(|(i, _)| i)
            .collect(),
        _ => return Ok(()),
    };
    let Some(&first) = marked.first() else {
        return Ok(());
    };
    let place = |i: usize| format!("servers[{i}]");
    let Some(old) = stored.and_then(Value::as_object) else {
        return Err(cant_save(&place(first)));
    };
    // A stub zone's servers are addresses of its own: what a token goes to is not the same. (Left
    // out is not a stub.)
    let stub = |m: &Map<String, Value>| m.get("stub").and_then(Value::as_bool).unwrap_or(false);
    if stub(written) != stub(old) {
        return Err(cant_save_moved(&place(first), "stub"));
    }
    // The stored servers by what tells them apart (scheme, host, path and query names), in the order
    // they are stored, with whether they all read the same, worked out once as they are indexed.
    let mut by_key: HashMap<String, StoredServers<'_>> = HashMap::new();
    for s in old
        .get("servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some(k) = server_key(s) {
            let kind = by_key.entry(k).or_default();
            kind.alike &= kind.servers.first().is_none_or(|first| *first == s);
            kind.servers.push(s);
        }
    }
    let Some(Value::Array(servers)) = written.get_mut("servers") else {
        return Ok(());
    };
    // The n-th hidden server of an address takes the n-th stored server of that address, and one
    // beyond the stored count has none to take: what is put back is never more than what is stored.
    // Stored servers of an address that differ can't be told apart by a hidden one (it reads the
    // same whichever it stands for, and its place in the list is not a name), so each is refused.
    // Every hidden server has its stored one before any is put back, so a refusal builds nothing.
    let mut plan: Vec<(usize, &str)> = Vec::with_capacity(marked.len());
    for i in marked {
        let Some(Value::String(text)) = servers.get(i) else {
            continue;
        };
        let kept = server_key(text)
            .and_then(|k| by_key.get_mut(&k))
            .and_then(|kind| {
                let nth = kind.used;
                kind.used += 1;
                kind.alike.then(|| kind.servers.get(nth).copied()).flatten()
            });
        let Some(kept) = kept else {
            return Err(cant_save(&place(i)));
        };
        plan.push((i, kept));
    }
    for (i, kept) in plan {
        let Some(Value::String(text)) = servers.get_mut(i) else {
            continue;
        };
        match restore_url(text, Some(kept), Shape::Web, seen) {
            Ok(Some(new)) => *text = new,
            Ok(None) => {}
            Err(()) => return Err(cant_save(&place(i))),
        }
    }
    Ok(())
}

/// The stored servers of a forwarded domain that are for one address (see [`server_key`]).
struct StoredServers<'a> {
    /// In the order they are stored.
    servers: Vec<&'a str>,
    /// Whether they all read the same: only then can a hidden server take any of them.
    alike: bool,
    /// How many hidden servers of this address have taken one so far.
    used: usize,
}

impl Default for StoredServers<'_> {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            alike: true,
            used: 0,
        }
    }
}

/// A written definition of `kind` with each value that is [`HIDDEN`] (or an address whose hidden
/// parts are) replaced by the stored one, so a client that reads a definition and writes it back
/// changes only what it edited. `stored` is the definition in effect under that name: the API's
/// entry, else the config file's. Both are in the form the configuration types serialise to (a
/// default left out), so a field that is written as its default and one that is left out compare
/// equal. A hidden value is restored only for the same place (the header of that name, the query
/// value of that name, the user of that name; for a forward, the n-th hidden server of an address
/// takes the n-th stored server of that address, when the stored servers of it read the same, and a
/// hidden server beyond the stored count is refused, so what is put back is never more than what is
/// stored), and only while every field that decides where it is sent or what the
/// server is trusted with is as stored: the addresses by scheme, host, port and path, and every field
/// that is not a tuning one ([`UPSTREAM_TUNING`], [`LIST_TUNING`]). A definition with no hidden
/// value is left alone, whatever is stored. Returns what was put back, for [`Restored::scrub`].
///
/// One budget bounds the whole restore: the bytes it copies out of the stored definition may not
/// exceed the size of that definition as JSON plus [`RESTORE_ROOM`]. Every value is paid for before
/// it is copied, and a restore that would pass the budget is refused (the field it was filling is
/// named). A restore that puts each stored value back once, which is all an honest write does,
/// copies less than the definition holds, so it never reaches the budget; it is the bound on every
/// carrier at once (a header, an argument, a user part, a query value, a server) for a body of any
/// size.
///
/// REQ: API-002 (ADR-261).
///
/// # Errors
/// The sentence of the 422 (naming the field, and the field that moved) when a hidden value has
/// nothing to take its place: nothing stored, a name or place that isn't there, a definition that
/// goes somewhere other than where the stored one went, or more to put back than the stored
/// definition holds.
pub fn restore_hidden(
    kind: &str,
    submitted: &mut Value,
    stored: Option<&Value>,
) -> Result<Restored, String> {
    if !has_marker(kind, submitted) {
        return Ok(Restored::default());
    }
    let room = stored.map_or(0, json_len).saturating_add(RESTORE_ROOM);
    restore_within(kind, submitted, stored, room)
}

/// [`restore_hidden`] with the budget given: at most `room` bytes copied out of `stored`.
fn restore_within(
    kind: &str,
    submitted: &mut Value,
    stored: Option<&Value>,
    room: usize,
) -> Result<Restored, String> {
    let mut seen = Restored::with_room(room);
    let Some(o) = submitted.as_object_mut() else {
        return Ok(seen);
    };
    match kind {
        "upstream" => restore_upstream(o, stored, &mut seen)?,
        "list" => restore_url_only(o, stored, &LIST_POLICY, &mut seen)?,
        "alert_destination" => restore_url_only(o, stored, &ALERT_DESTINATION_POLICY, &mut seen)?,
        "forward" => restore_forward(o, stored, &mut seen)?,
        _ => {}
    }
    Ok(seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// REQ: API-002 (ADR-261) — the alert destination's three lists and its comparison policy are
    /// the placements of the one declared list (`wayline_config::alert_fields`): the addresses the
    /// policy compares are exactly the carriers it hides, and every field the list names is in
    /// exactly one of the three.
    #[test]
    fn api_002_the_alert_destination_policy_reads_the_declared_list() {
        let declared: Vec<&str> = wayline_config::alert_fields::ALERT_FIELDS
            .iter()
            .map(|f| f.name)
            .collect();
        let mut placed: Vec<&str> = ALERT_DESTINATION_TUNING
            .iter()
            .chain(&ALERT_DESTINATION_CARRIERS)
            .chain(&ALERT_DESTINATION_ROUTING)
            .copied()
            .collect();
        placed.sort_unstable();
        let mut want = declared;
        want.sort_unstable();
        assert_eq!(placed, want);
        let addresses: Vec<&str> = ALERT_DESTINATION_POLICY
            .addresses
            .iter()
            .map(|(f, _)| *f)
            .collect();
        assert_eq!(addresses, ALERT_DESTINATION_CARRIERS);
        assert_eq!(ALERT_DESTINATION_POLICY.tuning, ALERT_DESTINATION_TUNING);
        // A destination's carriers are hidden, and nothing else in it is.
        let mut d = json!({
            "name": "n", "type": "ntfy", "url": "https://u:SECRET@ntfy.example/t?auth=SECRET2",
            "chat_id": "-1001", "username": "me@example.com", "to": ["a@example.com"],
            "token_file": "/run/secrets/t",
        });
        hide_credentials("alert_destination", &mut d);
        assert_eq!(d["url"], "https://u:(hidden)@ntfy.example/t?auth=(hidden)");
        assert_eq!(d["chat_id"], "-1001");
        assert_eq!(d["username"], "me@example.com");
        assert_eq!(d["token_file"], "/run/secrets/t");
    }

    /// REQ: API-002 (ADR-261) — what `hide_url_credentials` makes of odd URLs: the user part's
    /// password and every query value become the marker; scheme, host, port, path and fragment stay;
    /// strings that aren't URLs with a user part are left as they are.
    #[test]
    fn api_002_hide_url_credentials_on_odd_urls() {
        let cases = [
            (
                "https://u:SECRET@dns.example/dns-query?token=T1&x=y",
                "https://u:(hidden)@dns.example/dns-query?token=(hidden)&x=(hidden)",
            ),
            (
                "https://dns.example/dns-query",
                "https://dns.example/dns-query",
            ),
            (
                "https://[2001:db8::1]:853/dns-query?k=v",
                "https://[2001:db8::1]:853/dns-query?k=(hidden)",
            ),
            (
                "https://u:p@[2001:db8::1]:853/x",
                "https://u:(hidden)@[2001:db8::1]:853/x",
            ),
            ("https://TOKEN@host/p", "https://(hidden)@host/p"),
            ("https://h/p?a=&b=2", "https://h/p?a=&b=(hidden)"),
            ("https://h/p?a=1&a=2", "https://h/p?a=(hidden)&a=(hidden)"),
            ("https://h/p?a=1#frag", "https://h/p?a=(hidden)#frag"),
            ("https://h/p#frag", "https://h/p#frag"),
            (
                "https://u:p%40ss%3A@h/p?k=a%20b",
                "https://u:(hidden)@h/p?k=(hidden)",
            ),
            ("https://u:p@ss@h/", "https://u:(hidden)@h/"),
            ("https://u:@h/", "https://u:(hidden)@h/"),
            ("https://@h/", "https://@h/"),
            ("https://h/p?SECRET", "https://h/p?(hidden)"),
            ("https://h?a=1", "https://h?a=(hidden)"),
            ("https://h/p?", "https://h/p?"),
            ("HTTPS://U:p@H/", "HTTPS://U:(hidden)@H/"),
            ("socks5://u:SECRET@h:1080", "socks5://u:(hidden)@h:1080"),
            ("socks5://127.0.0.1:9050", "socks5://127.0.0.1:9050"),
            // Not URLs with a user part: left alone.
            (
                "sdns://AgcAAAAAAAAABzEuMS4xLjEAEmRucy5jbG91ZGZsYXJlLmNvbQ",
                "sdns://AgcAAAAAAAAABzEuMS4xLjEAEmRucy5jbG91ZGZsYXJlLmNvbQ",
            ),
            ("exec:///usr/bin/x", "exec:///usr/bin/x"),
            ("unix:///run/plugin@x.sock", "unix:///run/plugin@x.sock"),
            ("recursive://", "recursive://"),
            ("10.0.0.53", "10.0.0.53"),
            ("[::1]:53", "[::1]:53"),
            ("dns.example", "dns.example"),
            ("", ""),
            ("see https://u:p@h", "see https://u:p@h"),
            ("(hidden)", "(hidden)"),
        ];
        for (input, want) in cases {
            assert_eq!(hide_url_credentials(input), want, "{input}");
            // Hiding twice changes nothing more.
            assert_eq!(hide_url_credentials(want), want, "again: {want}");
        }
    }

    /// REQ: API-002 (ADR-261) — an upstream's header values, plugin arguments, and the credentials
    /// of its `url`, `proxy` and `relay` are the marker; names, counts, hosts, paths and file
    /// paths stay.
    #[test]
    fn api_002_hide_credentials_of_an_upstream() {
        let mut def = json!({
            "name": "doh",
            "url": "https://u:SECRET4@dns.example/dns-query?token=SECRET5",
            "headers": {"Authorization": "Bearer SECRET1", "X-Other": "SECRET9"},
            "args": ["--key=SECRET2", "--zone", "home"],
            "proxy": "socks5://u:SECRET3@h:1080",
            "relay": "sdns://gRelayStamp",
            "tls_client_key": "/etc/wayline/key.pem",
            "tls_server_name": "dns.example",
            "timeout_ms": 2000,
            "tls_insecure_skip_verify": false,
        });
        hide_credentials("upstream", &mut def);
        assert_eq!(
            def,
            json!({
                "name": "doh",
                "url": "https://u:(hidden)@dns.example/dns-query?token=(hidden)",
                "headers": {"Authorization": "(hidden)", "X-Other": "(hidden)"},
                "args": ["(hidden)", "(hidden)", "(hidden)"],
                "proxy": "socks5://u:(hidden)@h:1080",
                "relay": "sdns://gRelayStamp",
                "tls_client_key": "/etc/wayline/key.pem",
                "tls_server_name": "dns.example",
                "timeout_ms": 2000,
                "tls_insecure_skip_verify": false,
            })
        );
    }

    /// REQ: API-002 (ADR-261) — a list's `url` and a forwarded domain's servers.
    #[test]
    fn api_002_hide_credentials_of_a_list_and_a_forward() {
        let mut list = json!({"name": "l", "url": "https://u:SECRET6@lists.example/x.txt?key=SECRET7", "path": null});
        hide_credentials("list", &mut list);
        assert_eq!(
            list["url"],
            "https://u:(hidden)@lists.example/x.txt?key=(hidden)"
        );
        let mut forward = json!({"domain": "corp.example", "servers": ["10.0.0.53", "https://dns.corp.example/dns-query?token=SECRET8"], "stub": false});
        hide_credentials("forward", &mut forward);
        assert_eq!(
            forward["servers"],
            json!([
                "10.0.0.53",
                "https://dns.corp.example/dns-query?token=(hidden)"
            ])
        );
        // Another kind, and something that isn't an object, are left as they are.
        let mut group = json!({"name": "g", "url": "https://u:p@h/"});
        hide_credentials("group", &mut group);
        assert_eq!(group["url"], "https://u:p@h/");
        let mut text = json!("https://u:p@h/");
        hide_credentials("upstream", &mut text);
        assert_eq!(text, "https://u:p@h/");
    }

    /// REQ: API-002 (ADR-261) — a JSON Patch diff: the credentials of an added or replaced entry,
    /// of a whole section, and of one field or header, in every shape the diff builder makes.
    #[test]
    fn api_002_hide_diff_in_every_shape() {
        let secret = "https://u:SECRET@dns.example/dns-query?token=SECRET";
        let mut ops = vec![
            json!({"op": "replace", "path": "/upstream", "value": [
                {"name": "a", "url": secret, "headers": {"A": "SECRET"}},
                {"name": "b", "url": "udp://9.9.9.9"}]}),
            json!({"op": "add", "path": "/upstream/2", "value": {"name": "c", "url": secret, "args": ["SECRET"]}}),
            json!({"op": "replace", "path": "/upstream/0/url", "value": secret}),
            json!({"op": "replace", "path": "/upstream/0/proxy", "value": "socks5://u:SECRET@h:1"}),
            json!({"op": "replace", "path": "/upstream/0/headers", "value": {"A": "SECRET"}}),
            json!({"op": "add", "path": "/upstream/0/headers/X-Key", "value": "SECRET"}),
            json!({"op": "replace", "path": "/upstream/0/args", "value": ["SECRET"]}),
            json!({"op": "replace", "path": "/upstream/0/args/0", "value": "SECRET"}),
            json!({"op": "replace", "path": "/list", "value": [{"name": "l", "url": secret}]}),
            json!({"op": "replace", "path": "/list/0/url", "value": secret}),
            json!({"op": "add", "path": "/list/1", "value": {"name": "m", "url": secret}}),
            json!({"op": "replace", "path": "/upstream/0/timeout_ms", "value": 3000}),
            json!({"op": "replace", "path": "/upstream/0/tls_server_name", "value": "dns.example"}),
            json!({"op": "remove", "path": "/upstream/1"}),
            json!({"op": "replace", "path": "/group/0/name", "value": "https://u:SECRET@h/"}),
        ];
        hide_diff(&mut ops);
        let text = serde_json::to_string(&ops).unwrap();
        // Only the last operation, on a section this doesn't cover, may still hold the text.
        let kept = text.matches("SECRET").count();
        assert_eq!(kept, 1, "{text}");
        assert!(
            text.contains("dns.example/dns-query?token=(hidden)"),
            "{text}"
        );
        assert!(
            text.contains("/upstream/0/timeout_ms") && text.contains("3000"),
            "{text}"
        );
        assert!(text.contains("udp://9.9.9.9"), "{text}");
    }

    /// REQ: API-002 (ADR-261) — the audit log's entries: a definition's before and after, and the
    /// address of a pre-save check.
    #[test]
    fn api_002_hide_audit_of_a_definition_and_a_check() {
        let mut detail = json!({"before": {"name": "a", "url": "https://h/p?k=SECRET", "headers": {"A": "SECRET"}},
            "after": null, "configVersion": 4});
        let target = hide_audit("upstream.put", "a", &mut detail);
        assert_eq!(target, "a");
        assert!(!detail.to_string().contains("SECRET"), "{detail}");
        assert_eq!(detail["configVersion"], 4);
        let mut detail =
            json!({"before": null, "after": {"domain": "d", "servers": ["https://h/p?k=SECRET"]}});
        hide_audit("forward.delete", "d", &mut detail);
        assert!(!detail.to_string().contains("SECRET"), "{detail}");
        let mut detail = json!({"ok": true});
        assert_eq!(
            hide_audit(
                "check.upstream",
                "https://u:SECRET@h/p?k=SECRET",
                &mut detail
            ),
            "https://u:(hidden)@h/p?k=(hidden)"
        );
        assert_eq!(
            hide_audit("check.list", "(rules)", &mut json!({})),
            "(rules)"
        );
        // Other actions are left as they are.
        let mut other = json!({"before": {"url": "https://h/p?k=SECRET"}});
        assert_eq!(hide_audit("group.put", "g", &mut other), "g");
        assert!(other.to_string().contains("SECRET"));
    }

    /// REQ: API-002 (ADR-261) — the kind of definition a plan's write path names.
    #[test]
    fn api_002_kind_of_path() {
        assert_eq!(kind_of_path("/api/v1/upstreams/doh"), Some("upstream"));
        assert_eq!(kind_of_path("/api/v1/lists/ads?dryRun=true"), Some("list"));
        assert_eq!(
            kind_of_path("/api/v1/forwards/corp.example"),
            Some("forward")
        );
        assert_eq!(kind_of_path("/api/v1/groups/kids"), None);
        assert_eq!(kind_of_path("/api/v1/upstream-groups/default"), None);
    }

    fn stored_upstream() -> Value {
        json!({
            "name": "doh",
            "url": "https://dns.example/dns-query?token=SECRET5&mode=fast",
            "headers": {"Authorization": "Bearer SECRET1"},
            "proxy": "socks5://u:SECRET3@h:1080",
        })
    }

    /// REQ: API-002 (ADR-261) — a definition read and written back keeps the stored values: a
    /// marker is the stored header, query value or password of the same place.
    #[test]
    fn api_002_a_marker_means_keep_the_stored_value() {
        let stored = stored_upstream();
        let mut read = stored.clone();
        hide_credentials("upstream", &mut read);
        assert!(!read.to_string().contains("SECRET"));
        restore_hidden("upstream", &mut read, Some(&stored)).unwrap();
        assert_eq!(read, stored);
        // Changed beside the markers, still kept.
        let mut edited = stored.clone();
        hide_credentials("upstream", &mut edited);
        edited["timeout_ms"] = json!(900);
        edited["url"] = json!("https://dns.example/dns-query?token=(hidden)&mode=slow");
        edited["headers"]["Authorization"] = json!("(hidden)");
        restore_hidden("upstream", &mut edited, Some(&stored)).unwrap();
        assert_eq!(
            edited["url"],
            "https://dns.example/dns-query?token=SECRET5&mode=slow"
        );
        assert_eq!(edited["headers"]["Authorization"], "Bearer SECRET1");
        assert_eq!(edited["proxy"], "socks5://u:SECRET3@h:1080");
    }

    /// REQ: API-002 (ADR-261) — a marker that can't be matched to a stored value is refused with
    /// the sentence the API gives: no stored entry, a header name that is new, a query name that
    /// is new, a user that changed, a shape that changed.
    #[test]
    fn api_002_a_marker_without_a_stored_value_is_refused() {
        let stored = stored_upstream();
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let refuse = |mut def: Value, stored: Option<&Value>| {
            restore_hidden("upstream", &mut def, stored).expect_err("refused")
        };
        // No stored entry at all.
        let e = refuse(json!({"url": "https://h/p?token=(hidden)"}), None);
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
        // A header name that was renamed: the old value isn't carried to the new name.
        let e = refuse(
            json!({"url": "https://dns.example/dns-query?token=SECRET5&mode=fast",
                "headers": {"Renamed": "(hidden)"}}),
            Some(&stored),
        );
        assert!(e.contains(want) && e.contains("headers.Renamed"), "{e}");
        // A query name that is new.
        let e = refuse(
            json!({"url": "https://dns.example/dns-query?other=(hidden)"}),
            Some(&stored),
        );
        assert!(e.contains(want), "{e}");
        // The user of the proxy changed.
        let e = refuse(
            json!({"url": "https://dns.example/dns-query", "proxy": "socks5://other:(hidden)@h:1080"}),
            Some(&stored),
        );
        assert!(e.contains(want) && e.contains("`proxy`"), "{e}");
        // The stored one has no password to keep.
        let e = refuse(
            json!({"url": "https://dns.example/dns-query", "proxy": "socks5://(hidden)@h:1080"}),
            Some(&stored),
        );
        assert!(e.contains(want), "{e}");
        // A plugin argument without one at that place.
        let e = refuse(
            json!({"url": "https://dns.example/dns-query", "args": ["(hidden)"]}),
            Some(&stored),
        );
        assert!(e.contains(want) && e.contains("args"), "{e}");
    }

    /// REQ: API-002 (ADR-261) — a stored value goes only where it went before: a marker with another
    /// host, scheme or port is refused (so a stored token can't be sent somewhere else by writing
    /// the marker back), and so is a header marker when the upstream's address changed.
    #[test]
    fn api_002_a_stored_value_is_not_sent_to_another_destination() {
        let stored = stored_upstream();
        for url in [
            "https://elsewhere.example/dns-query?token=(hidden)",
            "http://dns.example/dns-query?token=(hidden)",
            "https://dns.example:8443/dns-query?token=(hidden)",
        ] {
            let mut def = json!({"url": url});
            assert!(
                restore_hidden("upstream", &mut def, Some(&stored)).is_err(),
                "{url}"
            );
        }
        let mut def = json!({"url": "https://elsewhere.example/dns-query",
            "headers": {"Authorization": "(hidden)"}});
        assert!(restore_hidden("upstream", &mut def, Some(&stored)).is_err());
        // The same address in another letter case is the same address (written with the proxy it
        // was read with: a header is kept only while the definition goes where it went).
        let mut def = json!({"url": "HTTPS://DNS.example/dns-query?token=(hidden)",
            "headers": {"Authorization": "(hidden)"}, "proxy": "socks5://u:(hidden)@h:1080"});
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["headers"]["Authorization"], "Bearer SECRET1");
        assert_eq!(def["proxy"], "socks5://u:SECRET3@h:1080");
        // Left out, the proxy is a change of where the request goes.
        let mut def = json!({"url": "https://dns.example/dns-query?token=(hidden)",
            "headers": {"Authorization": "(hidden)"}});
        let e = restore_hidden("upstream", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`proxy` changed"), "{e}");
        // A definition with no marker is never looked at.
        let mut def = json!({"url": "https://elsewhere.example/x?token=new"});
        restore_hidden("upstream", &mut def, None).unwrap();
        assert_eq!(def["url"], "https://elsewhere.example/x?token=new");
    }

    /// REQ: API-002, FLT-004 (ADR-261) — a stored query or user part is put back only into an address
    /// with the same scheme, host, port AND path, for every kind of address (an upstream's `url`,
    /// `proxy`, a list's `url`, an alert destination's `url`, a forwarded domain's server): a path
    /// that is left out, added or changed refuses the write and names the moved field, and what the
    /// refusal says has no part of the stored value in it, whatever the value holds (a colon, an `@`).
    #[test]
    fn api_002_a_marker_is_restored_only_into_the_same_path() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        for token in [
            "SECRETX0",
            "AAA:SECRETX1",
            "AAA:BBB:SECRETX2",
            "AAA@SECRETX3",
        ] {
            let stored = json!({"name": "ext",
                "url": format!("https://dns.example/dns-query?token={token}")});
            for url in [
                "https://dns.example?token=(hidden)",
                "https://dns.example/?token=(hidden)",
                "https://dns.example/other?token=(hidden)",
                "https://dns.example/DNS-QUERY?token=(hidden)",
                "https://dns.example/dns-query/x?token=(hidden)",
            ] {
                let mut def = json!({"name": "ext", "url": url});
                let e = restore_hidden("upstream", &mut def, Some(&stored))
                    .expect_err(&format!("{url} with {token}"));
                assert!(e.contains(want) && e.contains("`url`"), "{url}: {e}");
                assert!(!e.contains("SECRETX"), "{url}: {e}");
            }
            // The same path, in the same address: restored (host and scheme in any letter case).
            let mut def =
                json!({"name": "ext", "url": "HTTPS://DNS.example/dns-query?token=(hidden)"});
            restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
            assert_eq!(
                def["url"],
                format!("HTTPS://DNS.example/dns-query?token={token}")
            );
        }
        // A user part is a stored value too.
        let stored = json!({"name": "ext", "url": "https://u:SECRETX4@dns.example/dns-query"});
        let mut def = json!({"name": "ext", "url": "https://u:(hidden)@dns.example/x"});
        let e = restore_hidden("upstream", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains(want) && !e.contains("SECRETX"), "{e}");
        // A header is kept only while the address goes to the same path, too.
        let stored = stored_upstream();
        let mut def = json!({"url": "https://dns.example/other",
            "headers": {"Authorization": "(hidden)"}, "proxy": "socks5://u:(hidden)@h:1080"});
        let e = restore_hidden("upstream", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`url` changed"), "{e}");
        // The proxy's and the relay's, which have no path of their own: one that is added is a change.
        for field in ["proxy", "relay"] {
            let stored = json!({"name": "ext", "url": "https://dns.example/dns-query",
                field: "socks5://u:SECRETX5@h:1080"});
            let mut def = json!({"name": "ext", "url": "https://dns.example/dns-query",
                field: "socks5://u:(hidden)@h:1080/x"});
            let e = restore_hidden("upstream", &mut def, Some(&stored)).unwrap_err();
            assert!(e.contains(want) && e.contains(field), "{field}: {e}");
            assert!(!e.contains("SECRETX"), "{e}");
        }
        // A list's address, an alert destination's and a forwarded domain's server.
        let stored = json!({"name": "l", "url": "https://lists.example/x.txt?key=SECRETX6"});
        let mut def = json!({"name": "l", "url": "https://lists.example/y.txt?key=(hidden)"});
        let e = restore_hidden("list", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
        let stored = json!({"name": "hook", "type": "webhook",
            "url": "https://hooks.example/notify/room?key=SECRETX7"});
        let mut def = json!({"name": "hook", "type": "webhook",
            "url": "https://hooks.example/notify/other?key=(hidden)"});
        let e = restore_hidden("alert_destination", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
        let stored = json!({"domain": "d",
            "servers": ["https://a.example/dns-query?token=SECRETX8"]});
        let mut def = json!({"servers": ["https://a.example/other?token=(hidden)"]});
        let e = restore_hidden("forward", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains(want) && e.contains("servers[0]"), "{e}");
    }

    /// REQ: API-002 (ADR-261) — a stored value is not put into an address whose user part or host
    /// holds a backslash or a control character (readers differ on where such an address' host is).
    #[test]
    fn api_002_a_marker_is_not_restored_into_an_address_with_a_backslash_or_a_control_character() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let plain = json!({"name": "ext", "url": "https://dns.example/dns-query?token=SECRET5"});
        let mut def = json!({"name": "ext", "url": "https://dns.example/dns-query?token=(hidden)"});
        restore_hidden("upstream", &mut def, Some(&plain)).unwrap();
        // A user part with a backslash in front of an `@`, as another reader would read a host.
        let mut def = json!({"name": "ext",
            "url": "https://evil.example\\@dns.example/dns-query?token=(hidden)"});
        let e = restore_hidden("upstream", &mut def, Some(&plain)).unwrap_err();
        assert!(e.contains(want) && !e.contains("SECRET5"), "{e}");
        // The same text stored (a file can hold anything): the stored value is not put back into it.
        for authority in [
            "u\\x:PW@dns.example",
            "u\u{1}:PW@dns.example",
            "dns.example\\evil",
        ] {
            let stored = json!({"name": "ext",
                "url": format!("https://{authority}/dns-query?token=SECRET5")});
            let written = authority.replace("PW", "(hidden)");
            let mut def = json!({"name": "ext",
                "url": format!("https://{written}/dns-query?token=(hidden)")});
            assert!(
                restore_hidden("upstream", &mut def, Some(&stored)).is_err(),
                "{authority:?}"
            );
        }
        // A list, an alert destination and a forwarded domain's server read the same rule.
        let stored = json!({"name": "l", "url": "https://lists.example\\x/f.txt?key=SECRET7"});
        let mut def = json!({"name": "l", "url": "https://lists.example\\x/f.txt?key=(hidden)"});
        assert!(restore_hidden("list", &mut def, Some(&stored)).is_err());
        let stored = json!({"domain": "d", "servers": ["https://a.example\\x/dns-query?token=T"]});
        let mut def = json!({"servers": ["https://a.example\\x/dns-query?token=(hidden)"]});
        assert!(restore_hidden("forward", &mut def, Some(&stored)).is_err());
    }

    /// REQ: API-002, UPS-011 (ADR-261) — while a header's value is put back, the header names are
    /// the stored ones (in any letter case) and the headers that name the site on a server (`Host`,
    /// `X-Forwarded-Host`, `Forwarded`, `X-Original-URL`, `X-Rewrite-URL`, `X-Host`, `:authority`) are
    /// as stored: a header is added or renamed only by writing the hidden values again.
    #[test]
    fn api_002_a_header_beside_a_hidden_one_is_a_stored_header() {
        let stored = json!({"name": "doh", "url": "https://dns.example/dns-query",
            "headers": {"Authorization": "Bearer SECRET1", "X-Trace": "a"}});
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let with = |headers: Value| json!({"name": "doh", "url": "https://dns.example/dns-query", "headers": headers});
        // The one written back as read, and a harmless change of another stored header.
        let mut def = with(json!({"Authorization": "(hidden)", "X-Trace": "b"}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(
            def["headers"],
            json!({"Authorization": "Bearer SECRET1", "X-Trace": "b"})
        );
        // A name in another letter case is the stored header.
        let mut def = with(json!({"authorization": "(hidden)", "x-trace": "c"}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["headers"]["authorization"], "Bearer SECRET1");
        // A header that is not stored: added, or the stored one renamed.
        for headers in [
            json!({"Authorization": "(hidden)", "X-New": "v"}),
            json!({"Auth2": "(hidden)"}),
            json!({"Authorization": "(hidden)", "Host": "other.example",
                "X-Forwarded-Host": "other.example"}),
        ] {
            let mut def = with(headers.clone());
            let e = restore_hidden("upstream", &mut def, Some(&stored))
                .expect_err(&headers.to_string());
            assert!(
                e.contains(want) && e.contains("`headers."),
                "{headers}: {e}"
            );
            assert!(!e.contains("SECRET1"), "{e}");
        }
        // Each header that names the site, added beside a hidden header, in any letter case.
        for name in [
            "Host",
            "HOST",
            "x-forwarded-host",
            "X-Forwarded-Host",
            "Forwarded",
            "X-Original-URL",
            "x-rewrite-url",
            "X-Host",
            ":authority",
            ":AUTHORITY",
        ] {
            let mut def = with(json!({"Authorization": "(hidden)", name: "other.example"}));
            let e = restore_hidden("upstream", &mut def, Some(&stored)).expect_err(name);
            assert!(e.contains(&format!("`headers.{name}`")), "{name}: {e}");
        }
        // A stored `Host` header: as stored it is kept, with another value it is refused, in any case.
        let stored = json!({"name": "doh", "url": "https://dns.example/dns-query",
            "headers": {"Authorization": "Bearer SECRET1", "Host": "dns.example"}});
        let mut def = with(json!({"Authorization": "(hidden)", "Host": "dns.example"}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        let mut def = with(json!({"Authorization": "(hidden)", "Host": "(hidden)"}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["headers"]["Host"], "dns.example");
        for name in ["Host", "host", "HOST"] {
            let mut def = with(json!({"Authorization": "(hidden)", name: "other.example"}));
            let e = restore_hidden("upstream", &mut def, Some(&stored)).expect_err(name);
            assert!(e.contains(&format!("`headers.{name}`")), "{name}: {e}");
        }
        // Another hidden value beside it (the address' token) is put back only while the site
        // headers are as stored; with no hidden value anywhere, nothing is looked at.
        let stored = json!({"name": "doh", "url": "https://dns.example/dns-query?token=SECRET5",
            "headers": {"X-Trace": "a"}});
        let mut def = json!({"name": "doh", "url": "https://dns.example/dns-query?token=(hidden)",
            "headers": {"X-Trace": "a", "Host": "other.example"}});
        let e = restore_hidden("upstream", &mut def, Some(&stored)).unwrap_err();
        assert!(
            e.contains("`headers.Host`") && !e.contains("SECRET5"),
            "{e}"
        );
        let mut def = json!({"name": "doh", "url": "https://dns.example/dns-query?token=(hidden)",
            "headers": {"X-Trace": "a", "X-New": "v"}});
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        let mut def = json!({"name": "doh", "url": "https://other.example/x",
            "headers": {"Host": "other.example"}});
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["headers"]["Host"], "other.example");
    }

    /// REQ: API-002 (ADR-261) — a list's url and a forward's servers: kept from the stored entry,
    /// with repeated query names matched in order and servers matched by address when moved.
    #[test]
    fn api_002_a_list_and_a_forward_keep_their_stored_values() {
        let stored =
            json!({"name": "l", "url": "https://lists.example/x.txt?key=SECRET7&key=SECRET8"});
        let mut def =
            json!({"name": "l", "url": "https://lists.example/x.txt?key=(hidden)&key=(hidden)"});
        restore_hidden("list", &mut def, Some(&stored)).unwrap();
        assert_eq!(def, stored);
        let mut def =
            json!({"url": "https://lists.example/x.txt?key=(hidden)&key=(hidden)&key=(hidden)"});
        assert!(restore_hidden("list", &mut def, Some(&stored)).is_err());
        let stored = json!({"domain": "corp.example", "servers": [
            "10.0.0.53", "https://a.example/dns-query?token=SECRET_A", "https://b.example/dns-query?token=SECRET_B"]});
        let mut def = json!({"servers": [
            "https://b.example/dns-query?token=(hidden)", "10.0.0.53", "https://a.example/dns-query?token=(hidden)"]});
        restore_hidden("forward", &mut def, Some(&stored)).unwrap();
        assert_eq!(
            def["servers"],
            json!([
                "https://b.example/dns-query?token=SECRET_B",
                "10.0.0.53",
                "https://a.example/dns-query?token=SECRET_A"
            ])
        );
        let mut def = json!({"servers": ["https://c.example/dns-query?token=(hidden)"]});
        assert!(restore_hidden("forward", &mut def, Some(&stored)).is_err());
    }

    /// The upstream the routing tests start from: a token in the address, a header, a proxy login and
    /// the fields that say how the server is reached and trusted. As the configuration types
    /// serialise it (a default is left out).
    fn routed_upstream() -> Value {
        json!({
            "name": "doh",
            "url": "https://dns.example/dns-query?token=SECRET5",
            "headers": {"Authorization": "Bearer SECRET1"},
            "proxy": "socks5://u:SECRET3@10.0.0.9:1080",
            "bootstrap": ["9.9.9.9"],
            "tls_server_name": "dns.example",
            "spki_pins": ["AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="],
            "tls_ca": "/etc/wayline/ca.pem",
        })
    }

    /// `routed_upstream` as a client read it, with `field` set to `value` (`null`: left out).
    fn read_with(field: &str, value: &Value) -> Value {
        let mut def = routed_upstream();
        hide_credentials("upstream", &mut def);
        match value {
            Value::Null => {
                def.as_object_mut().unwrap().remove(field);
            }
            v => def[field] = v.clone(),
        }
        def
    }

    /// REQ: API-002 (ADR-261) — a stored header, argument or query value is put back only into a
    /// definition that goes where the stored one went and trusts what it trusted: a changed
    /// `bootstrap`, `proxy`, `relay`, `tls_*`, `spki_pins`, `recursive` (or any field this table
    /// doesn't know) refuses the write and names the field that moved.
    #[test]
    fn api_002_a_marker_is_refused_when_a_routing_field_changed() {
        let stored = routed_upstream();
        let moved = [
            ("bootstrap", json!(["203.0.113.9"])),
            ("bootstrap", Value::Null),
            ("proxy", json!("socks5://203.0.113.9:1080")),
            ("proxy", Value::Null),
            ("relay", json!("203.0.113.9:443")),
            ("tls_ca", json!("/tmp/mine.pem")),
            ("tls_ca", Value::Null),
            ("tls_insecure_skip_verify", json!(true)),
            ("tls_server_name", json!("other.example")),
            ("spki_pins", Value::Null),
            ("tls_client_cert", json!("/tmp/cert.pem")),
            ("tls_client_key", json!("/tmp/key.pem")),
            ("recursive", json!({"ipv6": true})),
            ("a_field_added_later", json!(1)),
        ];
        for (field, value) in &moved {
            let def = read_with(field, value);
            assert_eq!(def["headers"]["Authorization"], "(hidden)");
            let e = restore_hidden("upstream", &mut def.clone(), Some(&stored))
                .expect_err(&format!("`{field}` changed to {value}"));
            assert!(
                e.contains(&format!("`{field}`")) && e.contains("a hidden value can't be saved"),
                "{field}: {e}"
            );
            // The same for a marker in the address' query, with no header at all.
            let mut def = read_with(field, value);
            def.as_object_mut().unwrap().remove("headers");
            def["url"] = json!("https://dns.example/dns-query?token=(hidden)");
            let e = restore_hidden("upstream", &mut def, Some(&stored)).expect_err(field);
            assert!(e.contains(&format!("`{field}`")), "{field}: {e}");
        }
        // Changed, but with no marker anywhere: written as it is.
        let mut def = json!({"url": "https://other.example/x", "bootstrap": ["203.0.113.9"]});
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["url"], "https://other.example/x");
    }

    /// REQ: API-002 (ADR-261) — the tuning fields (a weight, a timeout, a pool, labels, how the
    /// query is sent) change nothing about where a stored value goes: written beside a marker, the
    /// marker is still restored.
    #[test]
    fn api_002_a_marker_is_kept_when_only_tuning_fields_changed() {
        let stored = routed_upstream();
        for (field, value) in [
            ("name", json!("renamed")),
            ("weight", json!(7)),
            ("timeout_ms", json!(900)),
            ("pool_size", json!(8)),
            ("idle_timeout_ms", json!(1000)),
            ("labels", json!(["a", "b"])),
            ("ecs", json!("strip")),
            ("loop_tag", json!(false)),
            ("node_only", json!(true)),
            ("doh_method", json!("get")),
            ("http_version", json!("2")),
        ] {
            let mut def = read_with(field, &value);
            restore_hidden("upstream", &mut def, Some(&stored))
                .unwrap_or_else(|e| panic!("{field}: {e}"));
            assert_eq!(def["headers"]["Authorization"], "Bearer SECRET1", "{field}");
            assert_eq!(def[field], value, "{field} is as written");
        }
    }

    /// REQ: API-002, FLT-004 (ADR-261) — a list's address is restored only while its other source
    /// fields are as stored; its settings (enabled, kind, refresh, limits) are tuning. A forward's
    /// servers are restored only while `stub` is as stored.
    #[test]
    fn api_002_a_list_and_a_forward_check_their_routing_fields_too() {
        let stored = json!({"name": "l", "url": "https://lists.example/x.txt?key=SECRET7",
            "enabled": true, "kind": "block", "refresh_secs": 3600});
        let mut def = json!({"name": "l", "url": "https://lists.example/x.txt?key=(hidden)",
            "enabled": false, "kind": "allow", "refresh_secs": 7200, "max_bytes": "1MiB",
            "mode": "shadow", "match": "exact", "stale_after_days": 3, "rules": ["x.example"]});
        restore_hidden("list", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["url"], "https://lists.example/x.txt?key=SECRET7");
        let mut def = json!({"name": "l", "url": "https://lists.example/x.txt?key=(hidden)",
            "path": "/etc/passwd"});
        let e = restore_hidden("list", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`path`"), "{e}");
        let mut def = json!({"name": "l", "url": "https://lists.example/x.txt?key=(hidden)",
            "a_field_added_later": 1});
        assert!(restore_hidden("list", &mut def, Some(&stored)).is_err());

        let stored =
            json!({"domain": "d", "servers": ["https://a.example/dns-query?token=SECRET_A"]});
        let mut def =
            json!({"servers": ["https://a.example/dns-query?token=(hidden)"], "stub": true});
        let e = restore_hidden("forward", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`stub`") || e.contains("servers[0]"), "{e}");
    }

    /// REQ: API-002 (ADR-261) — servers that share a host are told apart by their path and query
    /// names: written back reversed, each takes its own token; two stored servers that look alike
    /// can't be told apart, so a marker for them is refused; a server that isn't stored is refused.
    #[test]
    fn api_002_forward_servers_on_one_host_keep_their_own_token() {
        let stored = json!({"domain": "d", "servers": [
            "https://h.example/a?token=SECRET_A", "https://h.example/b?token=SECRET_B"]});
        let mut def = json!({"servers": [
            "https://h.example/b?token=(hidden)", "https://h.example/a?token=(hidden)"]});
        restore_hidden("forward", &mut def, Some(&stored)).unwrap();
        assert_eq!(
            def["servers"],
            json!([
                "https://h.example/b?token=SECRET_B",
                "https://h.example/a?token=SECRET_A"
            ])
        );
        let twins = json!({"domain": "d", "servers": [
            "https://h.example/a?token=SECRET_A", "https://h.example/a?token=SECRET_B"]});
        let mut def = json!({"servers": ["https://h.example/a?token=(hidden)"]});
        let e = restore_hidden("forward", &mut def, Some(&twins)).unwrap_err();
        assert!(e.contains("servers[0]"), "{e}");
        let mut def = json!({"servers": ["https://h.example/c?token=(hidden)"]});
        assert!(restore_hidden("forward", &mut def, Some(&stored)).is_err());
        let mut def = json!({"servers": ["https://h.example/a?other=(hidden)"]});
        assert!(restore_hidden("forward", &mut def, Some(&stored)).is_err());
    }

    /// REQ: API-002 (ADR-261) — the proxy's own parser takes everything before the LAST `@` after
    /// `://` as the user part, so a password can hold `/`, `?`, `#`, `+`, `=`, `%` and `@`: it is
    /// hidden whole in a read and in a diff, and put back from the stored one.
    #[test]
    fn api_002_a_proxy_password_with_reserved_characters_is_hidden() {
        let hidden = "socks5://user:(hidden)@10.0.0.1:1080";
        for pw in [
            "ab/cd",
            "ab#cd",
            "ab?cd",
            "a+b/c==",
            "p%2Fw",
            "a=b&c",
            "p@ss",
            "a/b?c#d@e",
            "x:y",
        ] {
            let proxy = format!("socks5://user:{pw}@10.0.0.1:1080");
            for field in ["proxy", "relay"] {
                let mut def = json!({"name": "x", "url": "tcp://9.9.9.9", field: &proxy});
                hide_credentials("upstream", &mut def);
                assert_eq!(def[field], hidden, "{field} with {pw}");
            }
            let mut ops = vec![
                json!({"op": "replace", "path": "/upstream/0/proxy", "value": &proxy}),
                json!({"op": "add", "path": "/upstream/1", "value": {"name": "y", "url": "tcp://9.9.9.9", "proxy": &proxy}}),
            ];
            hide_diff(&mut ops);
            assert_eq!(ops[0]["value"], hidden, "a diff, {pw}");
            assert_eq!(ops[1]["value"]["proxy"], hidden, "a diff, {pw}");
            let stored = json!({"name": "x", "url": "tcp://9.9.9.9", "proxy": &proxy});
            let mut read = stored.clone();
            hide_credentials("upstream", &mut read);
            restore_hidden("upstream", &mut read, Some(&stored)).unwrap();
            assert_eq!(read, stored, "{pw}");
        }
    }

    /// REQ: API-002 (ADR-261) — a web address (an upstream's `url`, a list's, a forward's server)
    /// ends its host at the first `/`, `?` or `#`, so an `@` in the path or the query is not a user
    /// part; a user part whose password holds `/`, `?` or `#` (the part before the first of them
    /// can't be a host and port) is hidden as well.
    #[test]
    fn api_002_a_web_address_keeps_an_at_sign_of_its_path_and_query() {
        for (input, want) in [
            (
                "https://h.example/p?email=a@b.c",
                "https://h.example/p?email=(hidden)",
            ),
            ("https://h.example:8443/p@x", "https://h.example:8443/p@x"),
            ("https://h.example/p@x#y", "https://h.example/p@x#y"),
            (
                "https://[2001:db8::1]:853/a@b",
                "https://[2001:db8::1]:853/a@b",
            ),
            (
                "https://user:ab/cd@h.example/x",
                "https://user:(hidden)@h.example/x",
            ),
            (
                "https://user:ab?cd@h.example/x",
                "https://user:(hidden)@h.example/x",
            ),
            (
                "https://user:ab#cd@h.example/x",
                "https://user:(hidden)@h.example/x",
            ),
            (
                "https://u:p%2Fw@h.example/x?k=v",
                "https://u:(hidden)@h.example/x?k=(hidden)",
            ),
        ] {
            assert_eq!(hide_url_credentials(input), want, "{input}");
            assert_eq!(hide_url_credentials(want), want, "again: {want}");
        }
    }

    /// REQ: API-002 (ADR-261) — a query of tens of thousands of pairs is restored in time that grows
    /// with its length (each stored pair is indexed once, not searched for each written one), for a
    /// hidden value, for a repeated name's n-th value, and for servers of a forward.
    #[test]
    fn api_002_a_long_query_is_restored_in_linear_time() {
        let n = 40_000;
        let limit = std::time::Duration::from_secs(1);
        let pairs = |marker: &str| {
            (0..n)
                .map(|_| format!("a={marker}"))
                .collect::<Vec<_>>()
                .join("&")
        };
        let stored_plain = format!(
            "https://h.example/x?k=SECRET7&{}",
            (0..n).map(|_| "a=1").collect::<Vec<_>>().join("&")
        );
        let stored = json!({"name": "l", "url": stored_plain});
        let mut def =
            json!({"name": "l", "url": format!("https://h.example/x?k=(hidden)&{}", pairs("1"))});
        let t = std::time::Instant::now();
        restore_hidden("list", &mut def, Some(&stored)).unwrap();
        assert!(
            t.elapsed() < limit,
            "one marker among {n} pairs: {:?}",
            t.elapsed()
        );
        assert_eq!(def, stored);
        // Every pair a marker, for a name that repeats.
        let values: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
        let stored = json!({"name": "l", "url": format!("https://h.example/x?{}",
            values.iter().map(|v| format!("a={v}")).collect::<Vec<_>>().join("&"))});
        let mut def =
            json!({"name": "l", "url": format!("https://h.example/x?{}", pairs("(hidden)"))});
        let t = std::time::Instant::now();
        restore_hidden("list", &mut def, Some(&stored)).unwrap();
        assert!(t.elapsed() < limit, "{n} markers: {:?}", t.elapsed());
        assert_eq!(def, stored);
        // Thousands of servers, each with a marker.
        let m = 5_000;
        let servers: Vec<String> = (0..m)
            .map(|i| format!("https://h{i}.example/dns-query?token=T{i}"))
            .collect();
        let stored = json!({"domain": "d", "servers": servers});
        let mut def = json!({"servers": (0..m)
            .rev()
            .map(|i| format!("https://h{i}.example/dns-query?token=(hidden)"))
            .collect::<Vec<_>>()});
        let t = std::time::Instant::now();
        restore_hidden("forward", &mut def, Some(&stored)).unwrap();
        assert!(t.elapsed() < limit, "{m} servers: {:?}", t.elapsed());
        assert_eq!(
            def["servers"][0],
            "https://h4999.example/dns-query?token=T4999"
        );
    }

    /// REQ: API-002 (ADR-261) — a forwarded domain with tens of thousands of servers that read alike
    /// is restored in time that grows with their number (whether all the stored servers of a kind
    /// are the same is worked out once, not for each hidden server), and the address it put back
    /// is noted once, so a text that quotes it is freed of it.
    ///
    /// The time is judged by how it scales, not by a wall-clock bound (a debug build on a loaded
    /// machine misses any absolute one: this restore alone takes 0.5 s idle and up to 1.4 s under
    /// load): 8 times as many servers must take far less than the up to 64 times a restore that
    /// is quadratic in them takes (about 40 times for one that works the "all alike" answer out
    /// again for each hidden server). Each size is timed 5 times, the two sizes alternating so
    /// that a load comes and goes over both, and the best time of each is compared.
    #[test]
    fn api_002_a_forward_of_many_identical_servers_is_restored_in_linear_time() {
        let n = 20_000;
        let server = "https://h.example/dns-query?token=SECRET_T";
        let hidden = "https://h.example/dns-query?token=(hidden)";
        let sizes = [n / 8, n];
        let stored = sizes.map(|m| json!({"domain": "d", "servers": vec![server; m]}));
        let mut best = [std::time::Duration::MAX; 2];
        for _ in 0..5 {
            for (i, m) in sizes.into_iter().enumerate() {
                let mut def = json!({"servers": vec![hidden; m]});
                let t = std::time::Instant::now();
                restore_hidden("forward", &mut def, Some(&stored[i])).unwrap();
                best[i] = best[i].min(t.elapsed());
            }
        }
        // Linear: about 8 (3.6 to 11.3 measured under a load of 26 on 16 cores). Quadratic: up to
        // 64. 24 is three times the first and well under the second.
        let ratio = best[1].as_secs_f64() / best[0].as_secs_f64().max(1e-6);
        assert!(
            ratio < 24.0,
            "{} identical servers took {:?} and {n} took {:?} (best of 5): {ratio:.1} times as long \
             for 8 times as many",
            sizes[0],
            best[0],
            best[1]
        );
        let mut def = json!({"servers": vec![hidden; n]});
        let put_back = restore_hidden("forward", &mut def, Some(&stored[1])).unwrap();
        assert_eq!(def["servers"], stored[1]["servers"]);
        assert_eq!(
            put_back.scrub(&format!("`{server}` didn't answer")),
            "`https://h.example/dns-query?token=(hidden)` didn't answer"
        );
        // Two stored servers that read alike but differ are still told apart by being refused.
        let stored = json!({"domain": "d", "servers": ["https://h.example/a?token=T1", "https://h.example/a?token=T2"]});
        let mut def = json!({"servers": ["https://h.example/a?token=(hidden)"]});
        assert!(restore_hidden("forward", &mut def, Some(&stored)).is_err());
    }

    /// REQ: API-002 (ADR-261) — the scrub's work is bounded by what it does (the number of restored
    /// values times the length of the text, over every text of an answer), not by the number of
    /// values alone: values almost as many as the limit against a text of 2 MiB are answered in well
    /// under a second with the sentence that stands for a text left out, and a text of a normal length
    /// is still freed of what it quotes.
    #[test]
    fn api_002_the_scrub_is_bounded_by_its_work() {
        let mut seen = Restored::with_room(usize::MAX);
        for i in 0..SCRUB_LIMIT - 10 {
            seen.value(&format!("value-{i:04}")).unwrap();
        }
        let second = std::time::Duration::from_secs(1);
        // 2 MiB that holds none of them, and 2 MiB that holds one of them over and over.
        for big in ["x".repeat(2 << 20), "value-0007 ".repeat((2 << 20) / 11)] {
            let t = std::time::Instant::now();
            assert_eq!(seen.scrub(&big), SCRUB_LEFT_OUT);
            assert!(t.elapsed() < second, "{:?}", t.elapsed());
        }
        // A text of the length of an error is freed of what it quotes.
        let said = "upstream `x`: value-0007 and value-1989 aren't valid";
        assert_eq!(
            seen.scrub(said),
            "upstream `x`: (hidden) and (hidden) aren't valid"
        );
        // The bound is the product: at it, the text is scrubbed; one byte over, it is left out.
        let mut few = Restored::with_room(usize::MAX);
        for i in 0..100 {
            few.value(&format!("v{i:03}x")).unwrap();
        }
        assert_ne!(few.scrub(&"y".repeat(SCRUB_WORK / 100)), SCRUB_LEFT_OUT);
        assert_eq!(few.scrub(&"y".repeat(SCRUB_WORK / 100 + 1)), SCRUB_LEFT_OUT);
        // The texts of one answer share it: a problem whose diff has thousands of strings, each short
        // enough alone, is answered in time, the first ones scrubbed and the rest left out.
        let mut many = Restored::with_room(usize::MAX);
        for i in 0..1_000 {
            many.value(&format!("value-{i:04}")).unwrap();
        }
        let chunk = "value-0007 ".repeat(90);
        let strings = 2_000;
        let mut problem = Problem::new(crate::problem::Code::InvalidConfig, chunk.clone());
        problem.diff = Some(Box::new(Value::Array(
            (0..strings)
                .map(|_| json!({"value": chunk.clone()}))
                .collect(),
        )));
        let t = std::time::Instant::now();
        many.scrub_problem(&mut problem);
        assert!(t.elapsed() < second, "{:?}", t.elapsed());
        let diff = problem.diff.as_ref().unwrap();
        assert!(!diff.to_string().contains("value-0007"));
        assert!(
            problem.detail.contains("(hidden)"),
            "the first text is scrubbed"
        );
        assert_eq!(diff[strings - 1]["value"], SCRUB_LEFT_OUT);
        // And a check's answer.
        let mut check = crate::model::CheckResult {
            warnings: vec![chunk; strings],
            ..Default::default()
        };
        let t = std::time::Instant::now();
        many.scrub_check(&mut check);
        assert!(t.elapsed() < second, "{:?}", t.elapsed());
        assert_eq!(check.warnings[strings - 1], SCRUB_LEFT_OUT);
        assert!(!format!("{check:?}").contains("value-0007"));
    }

    /// REQ: API-002 (ADR-261) — a restored value of one to three characters is swapped wherever it
    /// stands in a text, inside a word too; a value that is part of the marker, or empty, is not noted.
    #[test]
    fn api_002_a_short_restored_value_is_swapped_wherever_it_stands() {
        let mut seen = Restored::with_room(usize::MAX);
        for v in ["9", "ab", "xyz", "d", "hid", ""] {
            seen.value(v).unwrap();
        }
        assert_eq!(
            seen.values.len(),
            3,
            "the marker's own letters are not noted"
        );
        let clean = seen.scrub("invalid port 99999 for `ab` and xyz in a table");
        for part in ["9", "ab", "xyz"] {
            assert!(!clean.contains(part), "{part}: {clean}");
        }
        assert!(
            clean.starts_with("invalid port (hidden)") && clean.contains("in a t(hidden)le"),
            "the rest of the text is as it was: {clean}"
        );
    }

    /// REQ: API-002 (ADR-261) — a pre-save check's audit entry: the address it was asked about is
    /// hidden in the target and wherever the error text quotes it, or any other address.
    #[test]
    fn api_002_hide_audit_of_a_failed_check_hides_the_address_in_the_error() {
        let address = "https://dns.example:99999/dns-query?token=SECRET5";
        let mut detail = json!({"ok": false, "error": format!(
            "upstream `c`: `{address}`: invalid port `99999`")});
        let target = hide_audit("check.upstream", address, &mut detail);
        assert_eq!(target, "https://dns.example:99999/dns-query?token=(hidden)");
        assert!(!detail.to_string().contains("SECRET5"), "{detail}");
        assert!(
            detail["error"]
                .as_str()
                .unwrap()
                .contains("dns.example:99999"),
            "{detail}"
        );
        // An address the target doesn't name, in the text.
        let mut detail = json!({"ok": false, "rules": 0, "error":
            "fetch of https://u:SECRET6@other.example/x?key=SECRET7 failed"});
        hide_audit("check.list", address, &mut detail);
        let text = detail.to_string();
        assert!(
            !text.contains("SECRET6") && !text.contains("SECRET7"),
            "{text}"
        );
        assert!(text.contains("other.example"), "{text}");
        // An error that quotes nothing is as it was.
        let mut detail = json!({"ok": false, "error": "timed out after 5 s"});
        hide_audit("check.list", "https://lists.example/x", &mut detail);
        assert_eq!(detail["error"], "timed out after 5 s");
    }

    /// REQ: API-002, OBS-010, CLU-003 (ADR-261) — an alert destination's address is hidden as a list's
    /// is (a path stays), in a read, a diff of the shared configuration and an audit entry, and
    /// restored under the same rule; the error of an alert test and the Git repository's address
    /// are hidden in the audit log.
    #[test]
    fn api_002_an_alert_destination_is_hidden_diffed_audited_and_restored() {
        let stored = json!({"name": "hook", "type": "webhook", "username": "bob",
            "tls_ca": "/etc/wayline/ca.pem",
            "url": "https://u:SECRET_A1@hooks.example/notify/room?token=SECRET_A2"});
        let mut read = stored.clone();
        hide_credentials("alert_destination", &mut read);
        assert_eq!(
            read["url"],
            "https://u:(hidden)@hooks.example/notify/room?token=(hidden)"
        );
        assert_eq!(read["username"], "bob");
        // Every shape of the diff of the shared configuration.
        let mut ops = vec![
            json!({"op": "add", "path": "/alerts/destination/1", "value": stored.clone()}),
            json!({"op": "replace", "path": "/alerts/destination", "value": [stored.clone()]}),
            json!({"op": "replace", "path": "/alerts/destination/0/url", "value": stored["url"]}),
            json!({"op": "replace", "path": "/alerts", "value": {"interval_secs": 30,
                "destination": [stored.clone()]}}),
        ];
        hide_diff(&mut ops);
        for op in &ops {
            assert!(!op.to_string().contains("SECRET_A"), "{op}");
            assert!(op.to_string().contains("hooks.example"), "{op}");
        }
        // Audit entries.
        let mut detail = json!({"before": stored.clone(), "after": null});
        hide_audit("alert_destination.put", "hook", &mut detail);
        assert!(!detail.to_string().contains("SECRET_A"), "{detail}");
        let mut detail = json!({"ok": false, "error":
            "error sending request for url https://u:SECRET_A1@hooks.example/n?token=SECRET_A2 failed"});
        hide_audit("alert.test", "hook", &mut detail);
        assert!(!detail.to_string().contains("SECRET_A"), "{detail}");
        assert!(detail.to_string().contains("hooks.example"), "{detail}");
        let mut detail =
            json!({"author": "a", "repo": "https://u:SECRET_A1@git.example/r?k=SECRET_A2"});
        hide_audit("config.git", "abc123", &mut detail);
        assert_eq!(
            detail["repo"],
            "https://u:(hidden)@git.example/r?k=(hidden)"
        );
        // Restore: as read, it is kept; any other field changed, it is refused naming it.
        let mut written = read.clone();
        restore_hidden("alert_destination", &mut written, Some(&stored)).unwrap();
        assert_eq!(written, stored);
        for (field, value) in [
            ("type", json!("slack")),
            ("username", json!("eve")),
            ("tls_ca", json!("/tmp/x.pem")),
            ("token_file", json!("/run/secrets/t")),
            ("a_field_added_later", json!(1)),
        ] {
            let mut written = read.clone();
            written[field] = value;
            let e = restore_hidden("alert_destination", &mut written, Some(&stored)).unwrap_err();
            assert!(e.contains(&format!("`{field}` changed")), "{field}: {e}");
        }
        let mut renamed = read.clone();
        renamed["name"] = json!("other");
        restore_hidden("alert_destination", &mut renamed, Some(&stored)).unwrap();
        assert_eq!(
            kind_of_path("/api/v1/alerts/destinations/hook"),
            Some("alert_destination")
        );
    }

    /// REQ: API-002, FLT-004 (ADR-261) — what a restore put back is replaced, in every text said of
    /// the same request (a refusal, a check's answer, a plan's warnings), by how it reads hidden: the
    /// address as it was restored, and the bare values (a header's value, a password, a token); the
    /// rest of the text is as it was, and a request that restored nothing is not touched.
    #[test]
    fn api_002_a_scrub_frees_a_text_of_what_a_restore_put_back() {
        let stored = json!({"name": "u",
            "url": "https://gu:SECRET_G1@dns3.example/dns-query?token=SECRET_G2",
            "headers": {"X-Key": "Bearer SECRET9"}, "proxy": "socks5://p:SECRET_P6@h.example:1080"});
        let mut def = stored.clone();
        hide_credentials("upstream", &mut def);
        let put_back = restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def, stored);
        assert!(!put_back.is_empty());
        let url = def["url"].as_str().unwrap();
        let said = format!(
            "upstream `u`: `{url}`: invalid port; header `Bearer SECRET9`; password SECRET_P6; token SECRET_G2"
        );
        let clean = put_back.scrub(&said);
        for secret in ["SECRET_G1", "SECRET_G2", "SECRET9", "SECRET_P6"] {
            assert!(!clean.contains(secret), "{secret}: {clean}");
        }
        assert!(
            clean.contains("`https://gu:(hidden)@dns3.example/dns-query?token=(hidden)`"),
            "the address still says where it went: {clean}"
        );
        assert!(clean.contains("invalid port"), "{clean}");
        // A problem and a check's answer, whole.
        let mut problem = Problem::new(crate::problem::Code::InvalidConfig, said.clone())
            .hint("see Bearer SECRET9")
            .fuller_hint("more: SECRET_P6");
        problem.diff = Some(Box::new(json!([{"value": "SECRET_G2"}])));
        put_back.scrub_problem(&mut problem);
        let text = format!(
            "{} {:?} {:?} {:?}",
            problem.detail, problem.hint, problem.fuller_hint, problem.diff
        );
        assert!(!text.contains("SECRET"), "{text}");
        let mut check = crate::model::CheckResult {
            error: Some(said.clone()),
            detail: "answered Bearer SECRET9".into(),
            warnings: vec!["line 3: SECRET_G1".into()],
            ..Default::default()
        };
        put_back.scrub_check(&mut check);
        let text = format!("{check:?}");
        assert!(!text.contains("SECRET"), "{text}");
        // Nothing restored: the text is as it was. A value that is part of the marker is not noted.
        assert_eq!(Restored::default().scrub(&said), said);
        let mut seen = Restored::with_room(usize::MAX);
        seen.value("hid").unwrap();
        seen.value("").unwrap();
        assert!(seen.is_empty());
        // So many restored values that scrubbing one by one would be slow: the text is left out.
        let mut many = Restored::with_room(usize::MAX);
        for i in 0..=SCRUB_LIMIT {
            many.value(&format!("value-{i}")).unwrap();
        }
        assert_eq!(many.scrub("value-7 says no"), SCRUB_LEFT_OUT);
    }

    /// REQ: API-002 (ADR-261) — the restored text of a forwarded domain is never longer than the
    /// stored one: the n-th hidden server of an address takes the n-th stored server of that address,
    /// and a hidden server beyond the stored count is refused (naming it) before anything is put
    /// back, so what is put back is bounded by what is stored, whatever the size of the body.
    #[test]
    fn api_002_a_forward_restores_no_more_servers_than_are_stored() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let token = "T".repeat(100_000);
        let stored = json!({"domain": "d",
            "servers": [format!("https://h.example/p?t={token}")]});
        let hidden = "https://h.example/p?t=(hidden)";
        let mut def = json!({"servers": vec![hidden; 1_000]});
        let t = std::time::Instant::now();
        let e = restore_hidden("forward", &mut def, Some(&stored)).expect_err("1,000 for one");
        assert!(
            t.elapsed() < std::time::Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        assert!(e.contains(want) && e.contains("`servers[1]`"), "{e}");
        assert!(
            !e.contains(&token[..50]),
            "the refusal quotes no stored value"
        );
        // Nothing was put back: the body is as it was written.
        assert!(
            def.to_string().len() < 40_000,
            "no restored definition was built: {} bytes",
            def.to_string().len()
        );
        // The honest cases: as many servers back as are stored, and fewer.
        let alike = format!("https://h.example/p?t={}", "K".repeat(1_000));
        let stored = json!({"domain": "d", "servers": vec![alike.as_str(); 3]});
        for n in [3, 2, 1] {
            let mut def = json!({"servers": vec![hidden; n]});
            restore_hidden("forward", &mut def, Some(&stored)).unwrap();
            assert_eq!(def["servers"], json!(vec![alike.as_str(); n]), "{n} of 3");
        }
        let mut def = json!({"servers": vec![hidden; 4]});
        let e = restore_hidden("forward", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`servers[3]`"), "the fourth of three: {e}");
        // A server typed in full takes none of the stored ones: a hidden one beside it still can.
        let mut def = json!({"servers": [
            "https://h.example/p?t=typed", hidden, hidden, hidden]});
        restore_hidden("forward", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["servers"][0], "https://h.example/p?t=typed");
        assert_eq!(def["servers"][3], alike.as_str());
        // Servers of other addresses and plain ones in between, in any order: each kind is counted
        // on its own, and the hidden ones of each kind may be as many as the stored ones.
        let stored = json!({"domain": "d", "servers": [
            "https://a.example/x?t=A1", "10.0.0.53", "https://b.example/y?t=B1",
            "https://a.example/x?t=A1"]});
        let mut def = json!({"servers": [
            "https://b.example/y?t=(hidden)", "https://a.example/x?t=(hidden)",
            "10.0.0.53", "https://a.example/x?t=(hidden)"]});
        restore_hidden("forward", &mut def, Some(&stored)).unwrap();
        assert_eq!(
            def["servers"],
            json!([
                "https://b.example/y?t=B1",
                "https://a.example/x?t=A1",
                "10.0.0.53",
                "https://a.example/x?t=A1"
            ])
        );
        let mut def = json!({"servers": [
            "https://b.example/y?t=(hidden)", "https://b.example/y?t=(hidden)"]});
        let e = restore_hidden("forward", &mut def, Some(&stored)).unwrap_err();
        assert!(e.contains("`servers[1]`"), "{e}");
        // Two stored servers of one address that differ in what is hidden can't be told apart by
        // their place in the list (a hidden server reads the same): each stays refused, as many as
        // are written, whatever their order.
        let twins = json!({"domain": "d", "servers": [
            "https://h.example/a?t=T1", "https://h.example/a?t=T2"]});
        for n in [1, 2] {
            let mut def = json!({"servers": vec!["https://h.example/a?t=(hidden)"; n]});
            assert!(
                restore_hidden("forward", &mut def, Some(&twins)).is_err(),
                "{n}"
            );
        }
    }

    /// REQ: API-002 (ADR-261) — what a restore notes is allocated once for a value that comes back
    /// again: the set of restored values holds each value once, and noting one again adds nothing.
    #[test]
    fn api_002_a_restored_value_is_noted_once() {
        let mut seen = Restored::with_room(usize::MAX);
        let value = "V".repeat(1_000);
        for _ in 0..5 {
            seen.value(&value).unwrap();
        }
        assert_eq!(seen.values.len(), 1);
        assert_eq!(seen.values.iter().next().map(String::len), Some(1_000));
    }

    /// REQ: API-002 (ADR-261) — a proxy's login may hold a backslash (`DOMAIN\user`: the proxy's
    /// parser takes everything before the last `@` as the user part, and no other reader looks at
    /// it): its password is hidden, kept when the definition is written back, and the write is not
    /// refused for the backslash. The proxy's host, a web address' host and user part and a control
    /// character anywhere are refused as before.
    #[test]
    fn api_002_a_proxy_login_with_a_backslash_is_hidden_and_kept() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let proxy = "http://corp\\alice:SECRET_B1@10.0.0.1:3128";
        for field in ["proxy", "relay"] {
            let stored = json!({"name": "px", "url": "https://dns.example/dns-query",
                "headers": {"Authorization": "Bearer SECRET_B2"}, field: proxy});
            let mut read = stored.clone();
            hide_credentials("upstream", &mut read);
            assert_eq!(read[field], "http://corp\\alice:(hidden)@10.0.0.1:3128");
            assert!(!read.to_string().contains("SECRET_B"), "{read}");
            // Written back with only a new timeout: the stored login is kept.
            let mut edited = read.clone();
            edited["timeout_ms"] = json!(1234);
            restore_hidden("upstream", &mut edited, Some(&stored)).unwrap();
            assert_eq!(edited[field], proxy, "{field}");
            assert_eq!(edited["headers"]["Authorization"], "Bearer SECRET_B2");
            // The same, the login typed again in full beside a header that is still hidden.
            let mut typed = read.clone();
            typed[field] = json!("http://corp\\bob:NEW@10.0.0.1:3128");
            restore_hidden("upstream", &mut typed, Some(&stored)).unwrap();
            assert_eq!(typed[field], "http://corp\\bob:NEW@10.0.0.1:3128");
            assert_eq!(typed["headers"]["Authorization"], "Bearer SECRET_B2");
            // A host with a backslash, with the marker in the login: refused, naming the field.
            let mut moved = read.clone();
            moved[field] = json!("http://corp\\alice:(hidden)@10.0.0.1\\x:3128");
            let e = restore_hidden("upstream", &mut moved, Some(&stored)).unwrap_err();
            assert!(e.contains(want) && e.contains(&format!("`{field}`")), "{e}");
            assert!(!e.contains("SECRET_B"), "{e}");
            // A control character in the login: refused.
            let mut moved = read.clone();
            moved[field] = json!("http://corp\u{1}alice:(hidden)@10.0.0.1:3128");
            assert!(restore_hidden("upstream", &mut moved, Some(&stored)).is_err());
        }
        // A web address keeps the rule on its user part: a backslash there is refused, for the
        // address that holds the marker and for a hidden header beside it.
        let stored = json!({"name": "ext", "url": "https://corp\\alice:SECRET_B3@dns.example/dns-query",
            "headers": {"Authorization": "Bearer SECRET_B2"}});
        let mut read = stored.clone();
        hide_credentials("upstream", &mut read);
        let e = restore_hidden("upstream", &mut read.clone(), Some(&stored)).unwrap_err();
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
        let mut typed = read.clone();
        typed["url"] = json!("https://corp\\alice:NEW@dns.example/dns-query");
        let e = restore_hidden("upstream", &mut typed, Some(&stored)).unwrap_err();
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
    }

    /// REQ: API-002, UPS-011 (ADR-261) — every name in `SITE_HEADERS` is refused as a new header
    /// beside a hidden value of the address, in any letter case and with `_` for `-`, so a name added
    /// to the list is covered by this test; a header that is not on the list and is not named by the
    /// site is allowed there.
    #[test]
    fn api_002_every_site_header_is_refused_beside_a_hidden_address_value() {
        let stored = json!({"name": "doh", "url": "https://dns.example/dns-query?token=SECRET5",
            "headers": {"X-Trace": "a"}});
        let beside = |name: &str| {
            let mut def = json!({"name": "doh",
                "url": "https://dns.example/dns-query?token=(hidden)",
                "headers": {"X-Trace": "a", name: "other.example"}});
            restore_hidden("upstream", &mut def, Some(&stored))
        };
        for listed in SITE_HEADERS {
            for name in [
                listed.to_owned(),
                listed.to_ascii_uppercase(),
                listed.replace('-', "_"),
                listed.replace('-', "_").to_ascii_uppercase(),
                // Each word capitalised, as header names are usually written.
                listed
                    .split('-')
                    .map(|w| {
                        let mut c = w.chars();
                        c.next()
                            .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join("_"),
            ] {
                let e = beside(&name).expect_err(&name);
                assert!(e.contains(&format!("`headers.{name}`")), "{name}: {e}");
                assert!(!e.contains("SECRET5"), "{e}");
            }
        }
        // The names a front end routes by that were added to the list, by name.
        for name in [
            "X-Forwarded-Server",
            "X-Original-Host",
            "X-Forwarded-Uri",
            "X-Original-Uri",
            "X-Envoy-Original-Dst-Host",
            "X-Envoy-Original-Path",
            "X-Forwarded-Prefix",
            "X_Forwarded_Host",
        ] {
            assert!(beside(name).is_err(), "{name}");
        }
        // A header that names nothing about the site is a new header like any other: allowed here.
        assert!(beside("X-Request-Id").is_ok());
    }

    /// REQ: API-002 (ADR-261) — `restore_url` itself compares the path: a stored value is not put
    /// into an address with another path, whatever the caller compared before.
    #[test]
    fn api_002_restore_url_refuses_another_path_by_itself() {
        let stored = "https://dns.example/dns-query?token=SECRET5";
        let mut seen = Restored::with_room(usize::MAX);
        for written in [
            "https://dns.example/other?token=(hidden)",
            "https://dns.example?token=(hidden)",
            "https://dns.example/DNS-QUERY?token=(hidden)",
        ] {
            assert!(
                restore_url(written, Some(stored), Shape::Web, &mut seen).is_err(),
                "{written}"
            );
        }
        let kept = restore_url(
            "https://dns.example/dns-query?token=(hidden)",
            Some(stored),
            Shape::Web,
            &mut seen,
        );
        assert_eq!(kept, Ok(Some(stored.to_owned())));
    }

    /// REQ: API-002 (ADR-261) — the texts of one answer (a plan's impact and its warnings) are
    /// scrubbed together within one work bound: what the bound doesn't cover is replaced by the
    /// sentence for a text left out, never skipped, and the work over all of them is bounded.
    #[test]
    fn api_002_the_texts_of_one_answer_share_one_scrub_budget() {
        let mut seen = Restored::with_room(usize::MAX);
        for i in 0..100 {
            seen.value(&format!("value-{i:03}")).unwrap();
        }
        // Each text alone is well inside the bound (100 values x 40,000 bytes = 4,000,000 of
        // 8,000,000); together they are far over it.
        let text = format!("{} value-007 {}", "y".repeat(20_000), "y".repeat(19_988));
        let mut impact = text.clone();
        let mut warnings: Vec<String> = vec![text; 50];
        let t = std::time::Instant::now();
        seen.scrub_texts(std::iter::once(&mut impact).chain(warnings.iter_mut()));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            t.elapsed()
        );
        let all: Vec<&str> = std::iter::once(&impact)
            .chain(warnings.iter())
            .map(String::as_str)
            .collect();
        for t in &all {
            assert!(!t.contains("value-007"), "a text was skipped");
        }
        let scrubbed = all.iter().filter(|t| t.contains("(hidden)")).count();
        let left_out = all.iter().filter(|t| **t == SCRUB_LEFT_OUT).count();
        assert_eq!(scrubbed + left_out, 51, "each text is scrubbed or left out");
        assert_eq!(scrubbed, 2, "the budget covers two texts of this size");
        assert!(impact.contains("(hidden)"), "the first text is scrubbed");
        assert_eq!(warnings[49], SCRUB_LEFT_OUT, "the last text is left out");
        // Nothing restored: the texts are as they were.
        let mut plain = vec!["a".to_owned(), "b".to_owned()];
        Restored::default().scrub_texts(plain.iter_mut());
        assert_eq!(plain, ["a", "b"]);
    }

    /// The first `count` spellings of `name` in letter case (a name of `n` letters has `2^n`).
    fn case_variants(name: &str, count: usize) -> Vec<String> {
        (0..count)
            .map(|bits| {
                let mut letter = 0;
                name.chars()
                    .map(|c| {
                        if !c.is_ascii_alphabetic() {
                            return c;
                        }
                        letter += 1;
                        if (bits >> (letter - 1)) & 1 == 1 {
                            c.to_ascii_uppercase()
                        } else {
                            c.to_ascii_lowercase()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    /// A definition of an upstream with these `headers` and nothing else to put back.
    fn with_headers(headers: Value) -> Value {
        let mut def = json!({"name": "amp", "url": "https://dns.example/dns-query"});
        def["headers"] = headers;
        def
    }

    /// `names`, each written as the marker, as the `headers` of an upstream.
    fn all_hidden(names: Vec<String>) -> Value {
        Value::Object(names.into_iter().map(|n| (n, json!(HIDDEN))).collect())
    }

    /// REQ: API-002 (ADR-261) — a stored header is taken by at most one written header: header names
    /// that differ only in letter case are one header, so a second hidden value for it (or a header
    /// typed under another spelling of its name beside a hidden one) is refused, naming it, before
    /// anything is put back, whatever the size of the stored value; a header written back once in
    /// any single spelling, and two different stored headers each written hidden, are put back.
    #[test]
    fn api_002_a_stored_header_is_taken_by_at_most_one_written_header() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        // 100 KB stored, 500 spellings written: refused quickly, a small answer, nothing built.
        let big = format!("Bearer {}", "H".repeat(100_000));
        let stored = with_headers(json!({"Authorization": big}));
        let mut def = with_headers(all_hidden(case_variants("Authorization", 500)));
        let t = std::time::Instant::now();
        let result = restore_hidden("upstream", &mut def, Some(&stored));
        assert!(
            t.elapsed() < std::time::Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        assert!(
            def.to_string().len() < 100_000,
            "500 spellings of 100 KB were put back: {} bytes",
            def.to_string().len()
        );
        let e = result.expect_err("500 hidden values for one stored header");
        assert!(e.contains(want) && e.contains("`headers."), "{e}");
        assert!(e.len() < 1_000 && !e.contains("HHHHHHHH"), "a small answer");
        // The probe's size: 8,192 spellings (every case of 13 letters) of a 20 KB header.
        let stored = with_headers(json!({"Authorization": format!("B {}", "H".repeat(20_000))}));
        let mut def = with_headers(all_hidden(case_variants("Authorization", 8_192)));
        let t = std::time::Instant::now();
        let result = restore_hidden("upstream", &mut def, Some(&stored));
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            t.elapsed()
        );
        assert!(
            def.to_string().len() < 1_000_000,
            "8,192 spellings of 20 KB were put back: {} bytes",
            def.to_string().len()
        );
        assert!(result.is_err(), "8,192 hidden values for one stored header");
        // The same header written back once, in any single spelling.
        let stored =
            with_headers(json!({"Authorization": "Bearer SECRET_H1", "X-Api-Key": "SECRET_H2"}));
        for name in [
            "Authorization",
            "AUTHORIZATION",
            "authorization",
            "aUtHoRiZaTiOn",
        ] {
            let mut def = with_headers(json!({ name: HIDDEN }));
            restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
            assert_eq!(def["headers"][name], "Bearer SECRET_H1", "{name}");
        }
        // Two different stored headers, each hidden, in any spelling.
        let mut def = with_headers(json!({"authorization": HIDDEN, "X-API-KEY": HIDDEN}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(
            def["headers"],
            json!({"authorization": "Bearer SECRET_H1", "X-API-KEY": "SECRET_H2"})
        );
        // Two stored headers whose names differ only in letter case are two headers: each hidden
        // value takes its own.
        let twins =
            with_headers(json!({"Authorization": "SECRET_T1", "authorization": "SECRET_T2"}));
        let mut def = with_headers(json!({"Authorization": HIDDEN, "authorization": HIDDEN}));
        restore_hidden("upstream", &mut def, Some(&twins)).unwrap();
        assert_eq!(def["headers"], twins["headers"]);
        // A header typed under another spelling of the name of a hidden one is the same header:
        // refused whichever of the two is written first, and the answer names the second.
        for (hidden, typed) in [
            ("Authorization", "authorization"),
            ("authorization", "Authorization"),
            ("AUTHORIZATION", "Authorization"),
        ] {
            let mut def = with_headers(json!({ hidden: HIDDEN, typed: "Bearer typed" }));
            let e = restore_hidden("upstream", &mut def, Some(&stored)).expect_err(typed);
            assert!(
                e.contains(want) && e.contains(&format!("`headers.{typed}`")),
                "{hidden} and {typed}: {e}"
            );
            assert!(!e.contains("SECRET_H"), "{e}");
        }
        // A typed header of a name that is not the hidden one's is put beside it as it is.
        let mut def = with_headers(json!({"Authorization": HIDDEN, "X-Api-Key": "typed"}));
        restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def["headers"]["X-Api-Key"], "typed");
    }

    /// More than any restore of these tests copies.
    const MUCH: usize = 1 << 40;

    /// A stored definition of each kind that has a value in every place a restore fills.
    fn rich() -> Vec<(&'static str, Value)> {
        vec![
            (
                "upstream",
                json!({
                    "name": "rich",
                    "url": "https://ua:PW_URL@dns.example/dns-query?token=TOK_A&token=TOK_B&k=V3&BARE_TOK",
                    "headers": {"Authorization": "Bearer HDR_ONE", "X-Api-Key": "HDR_TWO", "x-extra": "HDR_THREE"},
                    "args": ["--key=ARG_ONE", "--zone", "ARG_THREE"],
                    "proxy": "socks5://pu:PW_PROXY@10.0.0.1:1080",
                    "relay": "http://ru:PW_RELAY@10.0.0.2:3128",
                }),
            ),
            (
                "list",
                json!({"name": "l",
                    "url": "https://lu:PW_LIST@lists.example/x.txt?key=KEY_ONE&key=KEY_TWO"}),
            ),
            (
                "alert_destination",
                json!({"name": "hook", "type": "webhook",
                    "url": "https://au:PW_ALERT@hooks.example/h?token=TOK_C"}),
            ),
            (
                "forward",
                json!({"domain": "corp.example", "servers": [
                    "10.0.0.53",
                    "https://a.example/dns-query?t=SRV_A",
                    "https://b.example/dns-query?t=SRV_B&u=SRV_B2",
                    "https://a.example/dns-query?t=SRV_A",
                    "tls://c.example:853?k=SRV_C"]}),
            ),
        ]
    }

    /// REQ: API-002 (ADR-261) — a write that puts back every stored value of a definition once (every
    /// header, argument, user part, query value, proxy, relay, server, list and alert address) copies
    /// less than the definition holds, so it is inside the restore budget, for each kind and in
    /// another order of the servers; exactly what it copies is enough, one byte less is refused
    /// naming a field, and the refusal quotes no stored value.
    #[test]
    fn api_002_an_honest_write_is_inside_the_restore_budget() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        for (kind, stored) in rich() {
            let mut read = stored.clone();
            hide_credentials(kind, &mut read);
            assert!(!read.to_string().contains("PW_"), "{kind}: {read}");
            // Everything it holds, restored in one write.
            let mut def = read.clone();
            let seen = restore_within(kind, &mut def, Some(&stored), MUCH).unwrap();
            assert_eq!(def, stored, "{kind}");
            let spent = MUCH - seen.room;
            assert!(
                spent > 0 && spent <= json_len(&stored),
                "{kind}: {spent} bytes copied out of {}",
                json_len(&stored)
            );
            // With a budget of the size of the definition and nothing to spare, and with the one
            // the restore has.
            let mut def = read.clone();
            restore_within(kind, &mut def, Some(&stored), json_len(&stored)).unwrap();
            assert_eq!(def, stored, "{kind}");
            let mut def = read.clone();
            restore_hidden(kind, &mut def, Some(&stored)).unwrap();
            assert_eq!(def, stored, "{kind}");
            // At the bound: what it copies is enough; one byte less is refused, naming a field.
            let mut def = read.clone();
            restore_within(kind, &mut def, Some(&stored), spent).unwrap();
            let mut def = read.clone();
            let e = restore_within(kind, &mut def, Some(&stored), spent - 1).expect_err(kind);
            assert!(e.contains(want) && e.contains('`'), "{kind}: {e}");
            for secret in ["PW_", "TOK_", "HDR_", "ARG_", "KEY_", "SRV_"] {
                assert!(
                    !e.contains(secret),
                    "{kind}: the refusal quotes {secret}: {e}"
                );
            }
        }
        // The servers of a forwarded domain in another order take their own values.
        let (_, stored) = rich().remove(3);
        let mut read = stored.clone();
        hide_credentials("forward", &mut read);
        if let Some(servers) = read["servers"].as_array_mut() {
            servers.reverse();
        }
        restore_within("forward", &mut read, Some(&stored), json_len(&stored)).unwrap();
        let mut again = stored["servers"].as_array().cloned().unwrap_or_default();
        again.reverse();
        assert_eq!(read["servers"], Value::Array(again));
    }

    /// REQ: API-002 (ADR-261) — each carrier pays for what it copies out of the stored definition
    /// before it copies it: a header's value, an argument, the password of a user part, a query value,
    /// a proxy's and a relay's password, a server, a list's and an alert destination's address. With
    /// a budget of exactly the value, the restore is made; one byte less, it is refused with the
    /// field named, and nothing is put into the body.
    #[allow(clippy::too_many_lines)] // one table of carriers
    #[test]
    fn api_002_each_carrier_is_paid_for_before_it_is_copied() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let up = |extra: Value| {
            let mut def = json!({"name": "x", "url": "https://dns.example/dns-query"});
            if let (Some(o), Some(e)) = (def.as_object_mut(), extra.as_object()) {
                o.extend(e.clone());
            }
            def
        };
        // (kind, stored, written, bytes copied, the field named)
        let cases = [
            (
                "upstream",
                up(json!({"headers": {"Authorization": "Bearer ABCDEFG"}})),
                up(json!({"headers": {"Authorization": HIDDEN}})),
                "Bearer ABCDEFG".len(),
                "headers.Authorization",
            ),
            (
                "upstream",
                up(json!({"args": ["--key=SECRET"]})),
                up(json!({"args": [HIDDEN]})),
                "--key=SECRET".len(),
                "args[0]",
            ),
            (
                "upstream",
                json!({"url": "https://u:PASSWORD@dns.example/x"}),
                json!({"url": "https://u:(hidden)@dns.example/x"}),
                "PASSWORD".len(),
                "url",
            ),
            (
                "upstream",
                json!({"url": "https://dns.example/x?token=TOKEN123&mode=fast"}),
                json!({"url": "https://dns.example/x?token=(hidden)&mode=fast"}),
                "TOKEN123".len(),
                "url",
            ),
            (
                "upstream",
                up(json!({"proxy": "socks5://u:PW12345@10.0.0.1:1080"})),
                up(json!({"proxy": "socks5://u:(hidden)@10.0.0.1:1080"})),
                "PW12345".len(),
                "proxy",
            ),
            (
                "upstream",
                up(json!({"relay": "http://u:PW12345@10.0.0.1:3128"})),
                up(json!({"relay": "http://u:(hidden)@10.0.0.1:3128"})),
                "PW12345".len(),
                "relay",
            ),
            (
                "forward",
                json!({"servers": ["https://a.example/p?t=TOKEN12"]}),
                json!({"servers": ["https://a.example/p?t=(hidden)"]}),
                "TOKEN12".len(),
                "servers[0]",
            ),
            (
                "list",
                json!({"url": "https://l:LISTPW@lists.example/x.txt?key=K1"}),
                json!({"url": "https://l:(hidden)@lists.example/x.txt?key=(hidden)"}),
                "LISTPW".len() + "K1".len(),
                "url",
            ),
            (
                "alert_destination",
                json!({"url": "https://a:HOOKPW@hooks.example/h?token=T1"}),
                json!({"url": "https://a:(hidden)@hooks.example/h?token=(hidden)"}),
                "HOOKPW".len() + "T1".len(),
                "url",
            ),
        ];
        for (kind, stored, written, bytes, field) in cases {
            let mut def = written.clone();
            let seen = restore_within(kind, &mut def, Some(&stored), bytes)
                .unwrap_or_else(|e| panic!("{kind} {field}: {e}"));
            assert_eq!(def, stored, "{kind} {field}");
            assert_eq!(
                seen.room, 0,
                "{kind} {field}: exactly the value was paid for"
            );
            let mut def = written.clone();
            let e = restore_within(kind, &mut def, Some(&stored), bytes - 1)
                .expect_err(&format!("{kind} {field}"));
            assert!(
                e.contains(want) && e.contains(&format!("`{field}`")),
                "{kind} {field}: {e}"
            );
            assert_eq!(
                def, written,
                "{kind} {field}: nothing was put into the body"
            );
        }
        // The budget alone bounds a copy that is made again: a second copy of a 20 KB header does
        // not fit in what the definition holds, so it is refused before it is made.
        let stored = with_headers(json!({"Authorization": format!("B {}", "H".repeat(20_000))}));
        let kept = &stored["headers"]["Authorization"];
        let mut seen = Restored::with_room(json_len(&stored) + RESTORE_ROOM);
        assert!(seen.copy_of(kept).is_ok());
        assert!(
            seen.copy_of(kept).is_err(),
            "a second copy is over the budget"
        );
        // With no stored definition there is nothing to take.
        let mut def = json!({"url": "https://dns.example/x?t=(hidden)"});
        assert!(restore_hidden("upstream", &mut def, None).is_err());
    }

    /// REQ: API-002 (ADR-261) — the other places a restore puts a stored value take no more than is
    /// stored, whatever the body holds: repeated query names take the n-th stored value of the name,
    /// arguments the one at their index, and a user part and a query value of one address take their
    /// own; the restore ends inside the budget, in time that does not depend on the body.
    #[test]
    fn api_002_the_other_carriers_put_back_no_more_than_is_stored() {
        let want = "a hidden value can't be saved: write the new value, or leave the field out";
        let big = "T".repeat(50_000);
        let t = std::time::Instant::now();
        // Query pairs: one stored value of a name, many hidden pairs of that name.
        let stored = json!({"url": format!("https://dns.example/x?t={big}")});
        let hidden = vec!["t=(hidden)"; 1_000].join("&");
        let mut def = json!({"url": format!("https://dns.example/x?{hidden}")});
        let e =
            restore_hidden("upstream", &mut def, Some(&stored)).expect_err("1,000 pairs for one");
        assert!(e.contains(want) && e.contains("`url`"), "{e}");
        assert!(def.to_string().len() < 40_000, "nothing was put back");
        // Arguments: one stored, many hidden.
        let stored = json!({"url": "https://dns.example/x", "args": [big.clone()]});
        let mut def = json!({"url": "https://dns.example/x", "args": vec![HIDDEN; 1_000]});
        let e =
            restore_hidden("upstream", &mut def, Some(&stored)).expect_err("1,000 args for one");
        assert!(e.contains(want) && e.contains("`args[1]`"), "{e}");
        // A user part and a query value of one address take their own and no more.
        let stored = json!({"url": format!("https://u:{big}@dns.example/x?t={big}")});
        let mut def = json!({"url": "https://u:(hidden)@dns.example/x?t=(hidden)"});
        let seen = restore_hidden("upstream", &mut def, Some(&stored)).unwrap();
        assert_eq!(def, stored);
        assert!(
            seen.room >= RESTORE_ROOM,
            "the restore copied no more than the definition holds"
        );
        assert!(
            t.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    /// REQ: API-002 (ADR-261) — `json_len` is the length of the JSON text of a value, counted
    /// without making the text.
    #[test]
    fn api_002_json_len_counts_the_text_of_a_value() {
        for v in [
            json!(null),
            json!("a \"quoted\" \\ text\n with \u{1} and ünïcode"),
            json!({"a": [1, 2.5, true, null], "b": {"c": "d"}, "": ""}),
            json!(["x".repeat(1_000)]),
        ] {
            assert_eq!(json_len(&v), v.to_string().len(), "{v}");
        }
    }
}
