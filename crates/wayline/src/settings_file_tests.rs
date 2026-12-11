// REQ: API-014 (ADR-268; GitHub issue #196) — the settings file: what is written from the stored
// entries, what is left out and said so, and that it reads back through the same types. Nothing
// here touches a node: the fixture is entries and a base configuration, as the backend reads them.

use serde::de::DeserializeOwned;
use serde_json::json;
use wayline_api::ManagedKind;
use wayline_config::Config;

use super::*;
use crate::managed::{Forward, RecordValue};

/// A typed entry from JSON, as the API stored it.
fn t<T: DeserializeOwned>(v: serde_json::Value) -> T {
    serde_json::from_value(v).unwrap()
}

/// A moment well inside the fixture's dates: after `2020`, before `2099`.
const NOW: i64 = 1_800_000_000;
const EXPIRED: &str = "2020-01-01T00:00:00Z";
const FUTURE: &str = "2099-01-01T00:00:00Z";

/// What the config files define on the node the fixture is read on.
fn base() -> Config {
    let mut c = Config::default();
    c.upstream
        .push(t(json!({"name": "file-up", "url": "udp://1.1.1.1"})));
    c.upstream_group
        .push(t(json!({"name": "file-group", "members": ["file-up"]})));
    c.list.push(t(
        json!({"name": "file-list", "url": "https://lists.example/file.txt"}),
    ));
    c.schedule.push(t(
        json!({"name": "file-sched", "action": "block_all", "window": [{"days": ["daily"], "start": "01:00", "end": "02:00"}]}),
    ));
    c.group.push(t(json!({"name": "file-group-g"})));
    c.client
        .push(t(json!({"name": "file-tv", "match": ["10.0.0.9"]})));
    c.record.push(t(
        json!({"name": "file.home.arpa", "type": "A", "value": "10.0.0.2"}),
    ));
    c.rule.push(t(
        json!({"id": "file-rule", "action": "block", "domain": "file.example"}),
    ));
    c.anomaly_mute.push(t(
        json!({"name": "file-mute", "devices": ["10.0.0.9"], "kinds": ["drift"]}),
    ));
    c.route.push(t(
        json!({"match_suffix": ["file.example"], "upstream_group": "file-group"}),
    ));
    c
}

fn set<T>(name: &str, v: serde_json::Value) -> (String, Ovr<T>)
where
    T: DeserializeOwned,
{
    (name.to_owned(), Ovr::Set(t(v)))
}

fn records(name: &str, rows: &[(&str, &str, Option<u32>)]) -> (String, Ovr<Vec<RecordValue>>) {
    let v: Vec<RecordValue> = rows
        .iter()
        .map(|(ty, value, ttl)| t(json!({"type": ty, "value": value, "ttl": ttl})))
        .collect();
    (name.to_owned(), Ovr::Set(v))
}

/// Everything the UI of a node might have stored, each case the export must handle once. The
/// credentials are the strings that start with `SECRET`.
#[allow(clippy::too_many_lines)] // one entry for each case, in the order of the file
fn stored() -> Entries {
    let mut e = Entries::default();
    // Entered out of name order on purpose.
    e.upstreams.push(set(
        "corp-dns",
        json!({"name": "corp-dns", "url": "https://dns.example/dns-query?key=SECRET-QUERY",
            "headers": {"Authorization": "Bearer SECRET-HEADER"},
            "proxy": "socks5://bob:SECRET-PROXY@10.0.0.1:1080"}),
    ));
    e.upstreams
        .push(set("quad", json!({"name": "quad", "url": "tls://9.9.9.9"})));
    e.upstreams.push(set(
        "with-ca",
        json!({"name": "with-ca", "url": "tls://10.0.0.1", "tls_ca": "/etc/ssl/ca.pem"}),
    ));
    e.upstreams.push(set(
        "program",
        json!({"name": "program", "url": "exec:///usr/local/bin/resolve"}),
    ));
    e.upstreams.push(set(
        "mine-only",
        json!({"name": "mine-only", "url": "udp://10.9.9.9", "node_only": true}),
    ));
    e.upstreams.push(set(
        "file-up",
        json!({"name": "file-up", "url": "udp://9.9.9.9"}),
    ));
    e.upstreams.push(("file-hidden".into(), Ovr::Hidden));
    e.upstream_groups.push(set(
        "main",
        json!({"name": "main", "members": ["quad", "corp-dns"]}),
    ));
    e.upstream_groups.push(set(
        "file-group",
        json!({"name": "file-group", "members": ["quad"]}),
    ));
    e.lists.push(set(
        "ads",
        json!({"name": "ads", "url": "https://lists.example/ads.txt?token=SECRET-LIST"}),
    ));
    e.lists.push(set(
        "local-hosts",
        json!({"name": "local-hosts", "path": "/etc/hosts.extra"}),
    ));
    e.lists.push(set(
        "inline",
        json!({"name": "inline", "rules": ["||tracker.example^"]}),
    ));
    e.schedules.push(set(
        "bedtime",
        json!({"name": "bedtime", "action": "block_all",
            "window": [{"days": ["daily"], "start": "21:00", "end": "07:00"}]}),
    ));
    e.groups.push(set(
        "kids",
        json!({"name": "kids", "lists": ["ads"], "schedules": ["bedtime"], "upstreams": "main"}),
    ));
    e.clients.push(set(
        "living-room-tv",
        json!({"name": "living-room-tv", "match": ["aa:bb:cc:dd:ee:ff", "id:tv-1"], "groups": ["kids"]}),
    ));
    e.clients.push(set(
        "file-tv",
        json!({"name": "file-tv", "match": ["10.0.0.99"]}),
    ));
    e.records.push(records(
        "nas.home.arpa",
        &[("A", "192.168.1.5", Some(300)), ("AAAA", "fd00::5", None)],
    ));
    e.records
        .push(records("file.home.arpa", &[("A", "10.9.9.9", None)]));
    e.forwards.push((
        "corp.example".into(),
        Ovr::Set(Forward {
            servers: vec![
                "udp://10.0.0.53".into(),
                "https://u:SECRET-FWD@dns.corp.example/q?t=SECRET-FWD2".into(),
            ],
            stub: false,
        }),
    ));
    e.forwards.push((
        "program.example".into(),
        Ovr::Set(Forward {
            servers: vec!["exec:///bin/resolve".into()],
            stub: false,
        }),
    ));
    e.forwards.push((
        "file.example".into(),
        Ovr::Set(Forward {
            servers: vec!["udp://10.0.0.7".into()],
            stub: false,
        }),
    ));
    e.rules.push(set(
        "r-active",
        json!({"id": "r-active", "action": "block", "domain": "example.org",
            "devices": ["living-room-tv"], "expires": FUTURE, "note": "bedtime",
            "created_by": "alice", "created": "2026-12-01T10:00:00Z"}),
    ));
    e.rules.push(set(
        "r-forever",
        json!({"id": "r-forever", "action": "allow", "domain": "example.net",
            "created_by": "agent:helper", "created": "2026-12-02T10:00:00Z"}),
    ));
    e.rules.push(set(
        "r-old",
        json!({"id": "r-old", "action": "block", "domain": "old.example", "expires": EXPIRED}),
    ));
    e.rules.push(set(
        "file-rule",
        json!({"id": "file-rule", "action": "allow", "domain": "file.example"}),
    ));
    e.anomaly_mutes.push(set(
        "tv-sweep",
        json!({"name": "tv-sweep", "devices": ["living-room-tv"], "kinds": ["rate_spike"],
            "expires": FUTURE}),
    ));
    e.anomaly_mutes.push(set(
        "old-mute",
        json!({"name": "old-mute", "devices": ["living-room-tv"], "kinds": ["drift"],
            "expires": EXPIRED}),
    ));
    e
}

fn input<'a>(entries: &'a Entries, base: &'a Config, kinds: &'a [Kind]) -> Input<'a> {
    Input {
        entries,
        base,
        kinds,
        now: NOW,
        created: "2026-12-10T12:00:00Z".into(),
        from: "0.0.0-test".into(),
        inherited: false,
    }
}

fn export(entries: &Entries, kinds: &[Kind]) -> SettingsFile {
    build(&input(entries, &base(), kinds))
}

fn everything() -> SettingsFile {
    export(&stored(), &Kind::ALL)
}

fn left(kind: &str, name: &str, reason: Reason) -> LeftOut {
    LeftOut {
        kind: kind.into(),
        name: name.into(),
        reason,
    }
}

fn names<T>(rows: &[T], name: impl Fn(&T) -> &str) -> Vec<String> {
    rows.iter().map(|r| name(r).to_owned()).collect()
}

/// REQ: API-014 — the file as it is written, byte for byte: the header, the order of the kinds, the
/// order of the entries, and what each kind's entry looks like. Regenerate with
/// `UPDATE_GOLDEN=1 cargo test -p wayline api_014_export_golden_file`.
#[test]
fn api_014_export_golden_file() {
    let text = render(&everything()).unwrap();
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/settings_file_golden.toml");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &text).unwrap();
    }
    let golden = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(
        text, golden,
        "the settings file changed: if it should, regenerate src/settings_file_golden.toml"
    );
}

/// REQ: API-014 — the same entries give the same bytes (but for `created`), whatever order they
/// were stored in: kinds in the order an import applies them, entries by name, a name's records in
/// the order they were stored.
#[test]
fn api_014_export_header_and_order_are_deterministic() {
    let a = render(&everything()).unwrap();
    let mut shuffled = stored();
    shuffled.upstreams.reverse();
    shuffled.lists.reverse();
    shuffled.rules.reverse();
    shuffled.clients.reverse();
    shuffled.records.reverse();
    shuffled.forwards.reverse();
    let b = render(&export(&shuffled, &Kind::ALL)).unwrap();
    assert_eq!(a, b, "the order they were stored in must not show");

    let f = everything();
    assert_eq!(f.wayline_settings.format, FORMAT);
    assert_eq!(f.wayline_settings.format, 1);
    assert_eq!(
        f.wayline_settings.kinds,
        [
            "upstream",
            "upstream_group",
            "list",
            "schedule",
            "group",
            "client",
            "record",
            "forward",
            "rule",
            "anomaly_mute"
        ]
    );
    assert_eq!(
        names(&f.upstream, |u| u.name.as_str()),
        ["corp-dns", "quad"]
    );
    assert_eq!(names(&f.list, |l| l.name.as_str()), ["ads", "inline"]);
    assert_eq!(names(&f.rule, |r| r.id.as_str()), ["r-active", "r-forever"]);
    // A name's records stay in the order they were stored in.
    assert_eq!(
        names(&f.record, |r| r.rtype.as_str()),
        ["A", "AAAA"],
        "{:?}",
        f.record
    );
    // The file's own order is the kinds' order: what others refer to comes first.
    let at = |needle: &str| a.find(needle).unwrap_or(usize::MAX);
    let order: Vec<usize> = [
        "[[upstream]]",
        "[[upstream_group]]",
        "[[list]]",
        "[[schedule]]",
        "[[group]]",
        "[[client]]",
        "[[record]]",
        "[[forward]]",
        "[[rule]]",
        "[[anomaly_mute]]",
    ]
    .iter()
    .map(|s| at(s))
    .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}\n{a}");
    // `created` is the one line that differs between two exports a day apart.
    let mut later = input(&stored(), &base(), &Kind::ALL).created;
    later.push('x');
    let mut other = everything();
    other.wayline_settings.created = later;
    let c = render(&other).unwrap();
    let diff: Vec<_> = a.lines().zip(c.lines()).filter(|(x, y)| x != y).collect();
    assert_eq!(diff.len(), 1, "{diff:?}");
    assert!(diff[0].0.starts_with("created = "), "{diff:?}");
}

/// REQ: API-014 — a password, a header's value and a query's value are never in the file, and the
/// marker the API shows in their place is not either; the header names the fields they were taken
/// out of. Names, hosts, ports and paths stay.
#[test]
fn api_014_export_never_holds_a_credential_or_the_marker() {
    let f = everything();
    let text = render(&f).unwrap();
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains("(hidden)"), "{text}");
    let up = f
        .upstream
        .iter()
        .find(|u| u.name.as_str() == "corp-dns")
        .unwrap();
    assert_eq!(up.url.as_str(), "https://dns.example/dns-query?key=");
    assert_eq!(
        up.proxy.as_ref().map(SafeString::as_str),
        Some("socks5://10.0.0.1:1080"),
        "the whole user part of an address goes, the name with the password"
    );
    assert_eq!(up.headers.len(), 1, "the header's name stays");
    assert!(
        up.headers.values().all(|v| v.is_empty()),
        "{:?}",
        up.headers
    );
    let ads = f.list.iter().find(|l| l.name.as_str() == "ads").unwrap();
    assert_eq!(
        ads.url.as_ref().map(SafeString::as_str),
        Some("https://lists.example/ads.txt?token=")
    );
    let fwd = f
        .forward
        .iter()
        .find(|x| x.domain.as_str() == "corp.example")
        .unwrap();
    assert_eq!(
        names(&fwd.servers, |s| s.as_str()),
        ["udp://10.0.0.53", "https://dns.corp.example/q?t="]
    );
    let removed = &f.wayline_settings.values_removed;
    let fields = |kind: &str, name: &str| {
        removed
            .iter()
            .find(|r| r.kind == kind && r.name == name)
            .map(|r| r.fields.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        fields("upstream", "corp-dns"),
        ["url", "proxy", "headers.Authorization"]
    );
    assert_eq!(fields("list", "ads"), ["url"]);
    assert_eq!(fields("forward", "corp.example"), ["servers[1]"]);
    assert!(
        fields("upstream", "quad").is_empty(),
        "an upstream without a credential has nothing taken out"
    );
    assert_eq!(removed.len(), 3, "{removed:?}");
    // What stays is what is not a credential: the file names devices and their MACs and client IDs
    // (the docs say so: it is sensitive like a backup).
    assert!(
        text.contains("aa:bb:cc:dd:ee:ff") && text.contains("id:tv-1"),
        "{text}"
    );
}

/// REQ: API-014 — what the file writes reads back through the shared types, and the entries that
/// held no credential are exactly what was stored (a rule without who made it and when).
#[test]
fn api_014_export_round_trips_through_the_shared_types() {
    let entries = stored();
    let file = export(&entries, &Kind::ALL);
    let text = render(&file).unwrap();
    let back = parse(&text).unwrap();
    assert_eq!(back, file, "{text}");
    let was = |name: &str| -> Upstream {
        match entries.upstreams.iter().find(|(n, _)| n == name) {
            Some((_, Ovr::Set(u))) => u.clone(),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(
        back.upstream.iter().find(|u| u.name.as_str() == "quad"),
        Some(&was("quad"))
    );
    let group = match entries.groups.iter().find(|(n, _)| n == "kids") {
        Some((_, Ovr::Set(g))) => g.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(back.group, [group]);
    let device = match entries.clients.iter().find(|(n, _)| n == "living-room-tv") {
        Some((_, Ovr::Set(c))) => c.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(back.client, [device]);
    let rule = match entries.rules.iter().find(|(n, _)| n == "r-active") {
        Some((_, Ovr::Set(r))) => r.clone(),
        other => panic!("{other:?}"),
    };
    let got = back
        .rule
        .iter()
        .find(|r| r.id.as_str() == "r-active")
        .unwrap();
    assert_eq!(got.created_by, None, "who made a rule is not exported");
    assert_eq!(got.created, None, "when a rule was made is not exported");
    assert_eq!(
        RuleConfig {
            created_by: rule.created_by.clone(),
            created: rule.created.clone(),
            ..got.clone()
        },
        rule,
        "everything else about the rule is as stored"
    );
    // Records come back as one table each, owner name first.
    assert_eq!(
        back.record
            .iter()
            .map(|r| (r.name.as_str(), r.rtype.as_str(), r.value.as_str(), r.ttl))
            .collect::<Vec<_>>(),
        [
            ("nas.home.arpa", "A", "192.168.1.5", Some(300)),
            ("nas.home.arpa", "AAAA", "fd00::5", None)
        ]
    );
}

/// REQ: API-014 (review condition 4) — an entry that names a file on this machine is left out
/// whole and said so, for each field: a list's `path`, an upstream's `tls_ca`, `tls_client_cert` and
/// `tls_client_key`. The rest of the file is unaffected.
#[test]
fn api_014_export_leaves_path_valued_fields_out() {
    for field in ["tls_ca", "tls_client_cert", "tls_client_key"] {
        let mut e = Entries::default();
        let mut v = json!({"name": "u", "url": "tls://10.0.0.1"});
        v[field] = json!("/etc/ssl/x.pem");
        e.upstreams.push(set("u", v));
        e.upstreams
            .push(set("ok", json!({"name": "ok", "url": "tls://10.0.0.2"})));
        let f = export(&e, &[Kind::Upstream]);
        assert_eq!(names(&f.upstream, |u| u.name.as_str()), ["ok"], "{field}");
        assert_eq!(
            f.wayline_settings.left_out,
            [left("upstream", "u", Reason::Path)],
            "{field}"
        );
        assert!(!render(&f).unwrap().contains("x.pem"), "{field}");
    }
    let mut e = Entries::default();
    e.lists
        .push(set("l", json!({"name": "l", "path": "/etc/hosts.extra"})));
    let f = export(&e, &[Kind::List]);
    assert!(f.list.is_empty(), "{:?}", f.list);
    assert_eq!(
        f.wayline_settings.left_out,
        [left("list", "l", Reason::Path)]
    );
    assert!(!render(&f).unwrap().contains("hosts.extra"));
}

/// REQ: API-014 (review conditions 1 and 5) — what a config file (or the cluster version a promoted
/// primary builds on, which is in `base`) defines is not exported even when a row of that name is
/// stored; nor a hidden marker, a program upstream, or an entry that belongs to one node. Each is
/// named in the header with its reason.
#[test]
fn api_014_export_leaves_out_what_files_define_and_what_cannot_travel() {
    let f = everything();
    let want = [
        left("upstream", "file-hidden", Reason::Hidden),
        left("upstream", "file-up", Reason::File),
        left("upstream", "mine-only", Reason::NodeOnly),
        left("upstream", "program", Reason::Plugin),
        left("upstream", "with-ca", Reason::Path),
        left("upstream_group", "file-group", Reason::File),
        left("list", "local-hosts", Reason::Path),
        left("client", "file-tv", Reason::File),
        left("record", "file.home.arpa", Reason::File),
        left("forward", "file.example", Reason::File),
        left("forward", "program.example", Reason::Plugin),
        left("rule", "file-rule", Reason::File),
        left("rule", "r-old", Reason::Expired),
        left("anomaly_mute", "old-mute", Reason::Expired),
    ];
    let mut got = f.wayline_settings.left_out.clone();
    let mut want = want.to_vec();
    let key = |l: &LeftOut| (l.kind.clone(), l.name.clone());
    got.sort_by_key(key);
    want.sort_by_key(key);
    assert_eq!(got, want);
    // Nothing of what they hold is in the file (their names are, in the header, with the reason).
    let text = render(&f).unwrap();
    for gone in [
        "exec://",
        "/usr/local/bin/resolve",
        "10.9.9.9",
        "10.0.0.99",
        "10.0.0.7",
        "10.9.9.9",
        "/etc/ssl/ca.pem",
        "/etc/hosts.extra",
        "old.example",
    ] {
        assert!(!text.contains(gone), "{gone}: {text}");
    }
    assert_eq!(
        names(&f.upstream, |u| u.name.as_str()),
        ["corp-dns", "quad"]
    );
    assert_eq!(names(&f.upstream_group, |g| g.name.as_str()), ["main"]);
    assert_eq!(names(&f.client, |c| c.name.as_str()), ["living-room-tv"]);
    assert_eq!(
        names(&f.record, |r| r.name.as_str()),
        ["nas.home.arpa", "nas.home.arpa"]
    );
    assert_eq!(names(&f.forward, |x| x.domain.as_str()), ["corp.example"]);
    assert_eq!(names(&f.rule, |r| r.id.as_str()), ["r-active", "r-forever"]);
    assert_eq!(names(&f.anomaly_mute, |m| m.name.as_str()), ["tv-sweep"]);
    let counts = f.counts();
    assert_eq!(counts.left_out.get("file"), Some(&6), "{counts:?}");
    assert_eq!(counts.left_out.get("expired"), Some(&2), "{counts:?}");
    assert_eq!(counts.exported.get("upstream"), Some(&2));
    assert_eq!(
        counts.exported.get("record"),
        Some(&1),
        "a name counts once"
    );
}

/// REQ: API-014 (review condition 12) — an expired rule or mute is left out, a rule with no expiry
/// and one that expires later are written; a mute is written only when asked for.
#[test]
fn api_014_export_expired_items_and_mutes_default_unticked() {
    let by_default = select(&[]).unwrap();
    assert!(!by_default.contains(&Kind::AnomalyMute), "{by_default:?}");
    assert_eq!(by_default.len(), Kind::ALL.len() - 1);
    let f = export(&stored(), &by_default);
    assert!(f.anomaly_mute.is_empty(), "{:?}", f.anomaly_mute);
    assert!(
        !f.wayline_settings
            .kinds
            .contains(&"anomaly_mute".to_owned()),
        "{:?}",
        f.wayline_settings.kinds
    );
    assert!(
        f.wayline_settings
            .left_out
            .iter()
            .all(|l| l.kind != "anomaly_mute"),
        "a kind that wasn't asked for is not looked at"
    );
    let asked = select(&["anomaly_mute".to_owned()]).unwrap();
    assert_eq!(asked, [Kind::AnomalyMute]);
    let f = export(&stored(), &asked);
    assert_eq!(names(&f.anomaly_mute, |m| m.name.as_str()), ["tv-sweep"]);
    assert_eq!(
        f.wayline_settings.left_out,
        [left("anomaly_mute", "old-mute", Reason::Expired)]
    );
    // The moment decides: the same rule is in a file written before its expiry and out after.
    let e = stored();
    let b = base();
    let mut i = input(&e, &b, &[Kind::Rule]);
    i.now = 4_102_444_800 + 86_400; // 2100-01-02
    let late = build(&i);
    assert_eq!(names(&late.rule, |r| r.id.as_str()), ["r-forever"]);
    assert!(
        late.wayline_settings
            .left_out
            .contains(&left("rule", "r-active", Reason::Expired))
    );
}

/// REQ: API-014 — a request names kinds the file has; a kind that is not there yet, or never, is
/// refused with the reason, and an unknown name is refused with the list. The order is the file's.
#[test]
fn api_014_select_names_the_kinds_the_file_has() {
    assert_eq!(
        select(&["rule".into(), "client".into(), "rule".into()]).unwrap(),
        [Kind::Client, Kind::Rule],
        "in file order, once each"
    );
    let msg = |k: &str| select(&[k.to_owned()]).unwrap_err();
    assert!(msg("alert_rule").contains("yet"), "{}", msg("alert_rule"));
    assert!(msg("router").contains("never"), "{}", msg("router"));
    assert!(msg("outbound_proxy").contains("never"));
    assert!(
        msg("nope").contains("isn't a kind of setting"),
        "{}",
        msg("nope")
    );
    assert!(msg("nope").contains("upstream_group"), "the list of kinds");
    assert!(
        !msg("a\u{1b}[2Jb").contains('\u{1b}'),
        "control characters are not echoed"
    );
}

/// REQ: API-014 (review condition on forgetting a kind) — every kind of managed entry is either in
/// the file, listed as not yet, or never exported: `coverage` has no wildcard, so a kind added to
/// `ManagedKind` does not build until it is placed; this checks the placing.
#[test]
fn api_014_every_managed_kind_is_exported_or_excluded() {
    use Coverage::{Exported, Later, Never};
    let all = [
        (ManagedKind::Record, Exported(Kind::Record)),
        (ManagedKind::Forward, Exported(Kind::Forward)),
        (ManagedKind::Rule, Exported(Kind::Rule)),
        (ManagedKind::Upstream, Exported(Kind::Upstream)),
        (ManagedKind::UpstreamGroup, Exported(Kind::UpstreamGroup)),
        (ManagedKind::List, Exported(Kind::List)),
        (ManagedKind::Group, Exported(Kind::Group)),
        (ManagedKind::Schedule, Exported(Kind::Schedule)),
        (ManagedKind::AnomalyMute, Exported(Kind::AnomalyMute)),
        (ManagedKind::AlertDestination, Later),
        (ManagedKind::AlertRule, Later),
        (ManagedKind::RateLimit, Later),
        (ManagedKind::Exclusions, Later),
        (ManagedKind::Simulate, Later),
        (ManagedKind::KubernetesMap, Later),
        (ManagedKind::Router, Never),
        (ManagedKind::Rollout, Never),
        (ManagedKind::ListenInterfaces, Never),
        (ManagedKind::OutboundProxy, Never),
    ];
    let mut exported = Vec::new();
    for (kind, want) in all {
        assert_eq!(coverage(kind), want, "{kind:?}");
        if let Exported(k) = coverage(kind) {
            // The file's name for the kind is the name the API gives it.
            let api = serde_json::to_value(kind).unwrap();
            assert_eq!(api, json!(k.name()), "{kind:?}");
            exported.push(k);
        }
    }
    // Devices are not a `ManagedKind`: the tenth kind.
    exported.push(Kind::Client);
    exported.sort();
    assert_eq!(
        exported,
        Kind::ALL,
        "every kind of the file is covered once"
    );
}

/// REQ: API-014 — a file from a newer format is refused whole with a message that says so, before
/// its fields are looked at; so is a file with a field or a table this version does not know, one
/// that is not a settings file, and one that is too large. The config loader refuses it too, so it
/// fails closed if dropped into a configuration directory.
#[test]
fn api_014_a_newer_or_unknown_file_is_refused() {
    let good = render(&everything()).unwrap();
    assert!(parse(&good).is_ok());

    let newer = good.replacen("format = 1", "format = 2", 1);
    let e = parse(&newer).unwrap_err();
    assert!(e.contains("newer Wayline"), "{e}");
    // Even when the newer file has what this one does not know.
    let newer = format!("{newer}\n[[widget]]\nname = \"x\"\n");
    assert!(parse(&newer).unwrap_err().contains("newer"));

    let unknown_table = format!("{good}\n[[widget]]\nname = \"x\"\n");
    assert!(parse(&unknown_table).unwrap_err().contains("widget"));
    let unknown_field = good.replacen("[[client]]", "[[client]]\nowner = \"me\"", 1);
    assert!(parse(&unknown_field).unwrap_err().contains("owner"));
    let zero = good.replacen("format = 1", "format = 0", 1);
    assert!(parse(&zero).is_err());
    assert!(parse("[[client]]\nname = \"x\"\nmatch = []\n").is_err());
    assert!(parse("not toml at all [").is_err());
    let big = format!("{good}\n# {}\n", "x".repeat(MAX_BYTES));
    assert!(parse(&big).unwrap_err().contains("at most"));

    let loaded = wayline_config::Loader::new()
        .toml_str("settings.toml", &good)
        .env(Vec::<(String, String)>::new())
        .load();
    assert!(loaded.is_err(), "a settings file is not a configuration");
}

/// REQ: API-014 — the header names no node and no address: the format, the time, the version, the
/// kinds, and what was left out and where values were taken out. It does name entries (`left_out` and
/// `values_removed` carry their kind and name, and a device's name can be a person's): the names the
/// file holds anyway, and the test checks it holds nothing else of them.
#[test]
fn api_014_the_header_names_nothing_private() {
    let text = render(&everything()).unwrap();
    let header: String = text
        .lines()
        .skip_while(|l| !l.starts_with("[wayline_settings]"))
        .take_while(|l| !l.starts_with("[[upstream]]"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(header.contains("format = 1"));
    assert!(header.contains("from = \"0.0.0-test\""));
    for private in ["alice", "http", "10.0.0", "aa:bb", "SECRET"] {
        assert!(
            !header
                .lines()
                .filter(|l| !l.starts_with("name = ") && !l.starts_with("fields"))
                .any(|l| l.contains(private)),
            "{private}: {header}"
        );
    }
}

/// REQ: API-014, CLU-003 (ADR-268) — a primary promoted from a replica says in its header that the
/// entries it inherited from the cluster version are not in the file (they are not rows it stores,
/// so no `left_out` row names them); a node that inherited nothing writes no such field, so its
/// header and file are as before. The field reads back through the shared types.
#[test]
fn api_014_the_header_says_when_inherited_entries_are_not_in_the_file() {
    let (e, b) = (stored(), base());
    let alone = build(&input(&e, &b, &Kind::ALL));
    let alone_text = render(&alone).unwrap();
    assert!(!alone.wayline_settings.inherited_left_out);
    assert!(!alone_text.contains("inherited_left_out"), "{alone_text}");
    let mut i = input(&e, &b, &Kind::ALL);
    i.inherited = true;
    let promoted = build(&i);
    let text = render(&promoted).unwrap();
    assert!(promoted.wayline_settings.inherited_left_out);
    assert!(text.contains("inherited_left_out = true"), "{text}");
    assert_eq!(parse(&text).unwrap(), promoted);
    // Only the header says it: the entries and the rows left out are the same.
    assert_eq!(text.replace("inherited_left_out = true\n", ""), alone_text);
}

/// What the header says was left out, as (kind, name, reason as the file spells it), in the file's
/// order: a test that compares reasons by their spelling, so it says what a reader of the file sees.
fn left_spelled(f: &SettingsFile) -> Vec<(String, String, String)> {
    f.wayline_settings
        .left_out
        .iter()
        .map(|l| {
            let reason = serde_json::to_value(l.reason).unwrap();
            (
                l.kind.clone(),
                l.name.clone(),
                reason.as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn spelled(kind: &str, name: &str, reason: &str) -> (String, String, String) {
    (kind.to_owned(), name.to_owned(), reason.to_owned())
}

/// REQ: API-014 (ADR-268) — no part of a user part is written, in any address the file holds: a token
/// used as the name with a password, with an empty one or with none, a name and a password, and a
/// bare name. The name goes with the password, because either can be the credential. The header lists
/// the field each was taken out of.
#[test]
fn api_014_export_drops_the_whole_user_part_of_every_address() {
    let mut e = Entries::default();
    e.upstreams.push(set(
        "a",
        json!({"name": "a", "url": "https://SECRET1:@h.example/x",
            "proxy": "socks5://TOKEN2:x-oauth-basic@10.0.0.1:1080",
            "relay": "socks5://bare-SECRET3@10.0.0.2:1080"}),
    ));
    e.lists.push(set(
        "l",
        json!({"name": "l", "url": "https://user:pw-SECRET4@lists.example/ads.txt"}),
    ));
    e.forwards.push((
        "corp.example".into(),
        Ovr::Set(Forward {
            servers: vec![
                "https://SECRET5:@dns.example/q".into(),
                "https://bare-SECRET6@dns2.example/q".into(),
                "udp://10.0.0.53".into(),
            ],
            stub: false,
        }),
    ));
    let f = build(&input(
        &e,
        &base(),
        &[Kind::Upstream, Kind::List, Kind::Forward],
    ));
    let text = render(&f).unwrap();
    for secret in ["SECRET", "TOKEN2", "x-oauth-basic", "bare-"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    assert_eq!(f.upstream[0].url.as_str(), "https://h.example/x");
    assert_eq!(
        f.upstream[0].proxy.as_ref().map(SafeString::as_str),
        Some("socks5://10.0.0.1:1080")
    );
    assert_eq!(
        f.upstream[0].relay.as_ref().map(SafeString::as_str),
        Some("socks5://10.0.0.2:1080")
    );
    assert_eq!(
        f.list[0].url.as_ref().map(SafeString::as_str),
        Some("https://lists.example/ads.txt")
    );
    assert_eq!(
        names(&f.forward[0].servers, |s| s.as_str()),
        [
            "https://dns.example/q",
            "https://dns2.example/q",
            "udp://10.0.0.53"
        ]
    );
    let removed: Vec<(&str, &str, Vec<&str>)> = f
        .wayline_settings
        .values_removed
        .iter()
        .map(|r| {
            (
                r.kind.as_str(),
                r.name.as_str(),
                r.fields.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        removed,
        [
            ("upstream", "a", vec!["url", "proxy", "relay"]),
            ("list", "l", vec!["url"]),
            ("forward", "corp.example", vec!["servers[0]", "servers[1]"]),
        ]
    );
}

/// REQ: API-014 (ADR-268) — a fragment is not written (a token can stand there), and a forwarded
/// domain's server without a `scheme://` (which the API accepts: it means plain DNS) is read as the
/// plain DNS address it is: its user part and the values of its query go, and a bare address that has
/// none is as it was. A server that cannot be read as an address (text before a `://` that is not a
/// scheme) leaves its whole entry out, never written as it is. A DNS stamp is kept whole.
#[test]
fn api_014_export_strips_fragments_and_servers_without_a_scheme() {
    let mut e = Entries::default();
    e.upstreams.push(set(
        "frag",
        json!({"name": "frag", "url": "https://h.example/x#SECRET-F1"}),
    ));
    e.lists.push(set(
        "lf",
        json!({"name": "lf", "url": "https://lists.example/a.txt?a=#SECRET-F2"}),
    ));
    e.forwards.push((
        "bare.example".into(),
        Ovr::Set(Forward {
            servers: vec![
                "u:SECRET-B1@10.0.0.53".into(),
                "10.0.0.53?k=SECRET-B2".into(),
                "10.0.0.54".into(),
                "[fd00::5]:53".into(),
                "10.0.0.55#SECRET-B3".into(),
                "sdns://AgcAAAAAAAAABzEuMS4xLjE".into(),
            ],
            stub: false,
        }),
    ));
    e.forwards.push((
        "odd.example".into(),
        Ovr::Set(Forward {
            servers: vec![
                "10.0.0.56".into(),
                "gu:SECRET-B4@dns3.example://x/y?k=SECRET-B5".into(),
            ],
            stub: false,
        }),
    ));
    let f = build(&input(
        &e,
        &base(),
        &[Kind::Upstream, Kind::List, Kind::Forward],
    ));
    let text = render(&f).unwrap();
    assert!(!text.contains("SECRET"), "{text}");
    assert!(!text.contains("dns3.example"), "{text}");
    assert_eq!(f.upstream[0].url.as_str(), "https://h.example/x");
    assert_eq!(
        f.list[0].url.as_ref().map(SafeString::as_str),
        Some("https://lists.example/a.txt?a=")
    );
    assert_eq!(names(&f.forward, |x| x.domain.as_str()), ["bare.example"]);
    assert_eq!(
        names(&f.forward[0].servers, |s| s.as_str()),
        [
            "10.0.0.53",
            "10.0.0.53?k=",
            "10.0.0.54",
            "[fd00::5]:53",
            "10.0.0.55",
            "sdns://AgcAAAAAAAAABzEuMS4xLjE"
        ]
    );
    let fields = |kind: &str, name: &str| {
        f.wayline_settings
            .values_removed
            .iter()
            .find(|r| r.kind == kind && r.name == name)
            .map(|r| r.fields.clone())
            .unwrap_or_default()
    };
    assert_eq!(fields("upstream", "frag"), ["url"]);
    assert_eq!(fields("list", "lf"), ["url"]);
    assert_eq!(
        fields("forward", "bare.example"),
        ["servers[0]", "servers[1]", "servers[4]"]
    );
    assert_eq!(
        left_spelled(&f),
        [spelled("forward", "odd.example", "invalid")]
    );
}

/// REQ: API-014 (ADR-268) — an upstream whose address cannot be read (text before a `://` that is
/// not a scheme, or a bare text with a `@`, `?` or `#`: where its credentials are cannot be told) is
/// left out whole, for each of `url`, `proxy` and `relay`, and so is a list's.
#[test]
fn api_014_export_leaves_out_an_address_it_cannot_read() {
    let mut e = Entries::default();
    for (name, field, value) in [
        ("u1", "url", "gu:SECRET@dns3.example://x/y"),
        ("u2", "proxy", "u:SECRET@10.0.0.1:1080"),
        ("u3", "relay", "10.0.0.2:443?k=SECRET"),
    ] {
        let mut v = json!({"name": name, "url": "tls://10.0.0.9"});
        v[field] = json!(value);
        e.upstreams.push(set(name, v));
    }
    e.upstreams.push(set(
        "fine",
        json!({"name": "fine", "url": "tls://10.0.0.8", "relay": "10.0.0.2:443"}),
    ));
    e.lists.push(set(
        "l1",
        json!({"name": "l1", "url": "lists.example/a.txt?token=SECRET"}),
    ));
    // Review of the export fix round, finding 1: an authority that is empty or ends in a colon has no
    // user part to the readers, and the text after it still carries a credential: the same texts in
    // an upstream's url, a list's url and a forwarded domain's server (which has the plain-DNS
    // default scheme put in front) all leave the entry out.
    for (name, value) in [
        ("u4", "//u:SECRET@h.example/x"),
        ("u5", "https:/u:SECRET@h/x"),
        ("u6", "a://b://u:SECRET@h"),
    ] {
        e.upstreams
            .push(set(name, json!({"name": name, "url": value})));
    }
    e.lists.push(set(
        "l2",
        json!({"name": "l2", "url": "a://b://u:SECRET@h/list.txt"}),
    ));
    for (domain, value) in [
        ("f1.example", "//u:SECRET@h.example/x"),
        ("f2.example", "https:/u:SECRET@h/x"),
        ("f3.example", "a://b://u:SECRET@h"),
    ] {
        e.forwards.push((
            domain.into(),
            Ovr::Set(Forward {
                servers: vec!["10.0.0.9".into(), value.into()],
                stub: false,
            }),
        ));
    }
    let f = build(&input(
        &e,
        &base(),
        &[Kind::Upstream, Kind::List, Kind::Forward],
    ));
    let text = render(&f).unwrap();
    assert!(!text.contains("SECRET"), "{text}");
    assert_eq!(names(&f.upstream, |u| u.name.as_str()), ["fine"]);
    assert!(f.list.is_empty(), "{:?}", f.list);
    assert!(f.forward.is_empty(), "{:?}", f.forward);
    assert_eq!(
        left_spelled(&f),
        [
            spelled("upstream", "u1", "invalid"),
            spelled("upstream", "u2", "invalid"),
            spelled("upstream", "u3", "invalid"),
            spelled("upstream", "u4", "invalid"),
            spelled("upstream", "u5", "invalid"),
            spelled("upstream", "u6", "invalid"),
            spelled("list", "l1", "invalid"),
            spelled("list", "l2", "invalid"),
            spelled("forward", "f1.example", "invalid"),
            spelled("forward", "f2.example", "invalid"),
            spelled("forward", "f3.example", "invalid"),
        ]
    );
}

/// REQ: API-014 (ADR-268; review of the export fix round, finding 1) — the check that leaves out an
/// address with an empty host, or one that ends in a colon, does not touch a forwarded server that is
/// a bare IPv6 address (it ends in colons of its own): it is written as it is.
#[test]
fn api_014_export_keeps_a_bare_ipv6_forward_server_as_written() {
    let mut e = Entries::default();
    e.forwards.push((
        "v6.example".into(),
        Ovr::Set(Forward {
            servers: vec![
                "fd00::5".into(),
                "2001:db8::".into(),
                "[fd00::6]:53".into(),
                "10.0.0.53:53".into(),
            ],
            stub: false,
        }),
    ));
    let f = build(&input(&e, &base(), &[Kind::Forward]));
    assert_eq!(names(&f.forward, |x| x.domain.as_str()), ["v6.example"]);
    assert_eq!(
        names(&f.forward[0].servers, |s| s.as_str()),
        ["fd00::5", "2001:db8::", "[fd00::6]:53", "10.0.0.53:53"]
    );
    assert_eq!(f.wayline_settings.left_out.len(), 0);
    assert_eq!(f.wayline_settings.values_removed.len(), 0);
}

/// REQ: API-014 (ADR-268; review of the export fix round, finding 2) — `exec://`, `unix://` and
/// `recursive://` are opaque to the address reader (no user part is found in them). An opaque text
/// with an `@` in it is left out as `invalid` in every position it can stand in, where it was written
/// as it was: not reachable from a validated configuration today, so this is hardening. The stamp
/// (`sdns://`) stays written whole, and a `recursive://` without an `@` stays.
#[test]
fn api_014_export_leaves_out_an_opaque_address_that_holds_an_at_sign() {
    let mut e = Entries::default();
    for (name, field, value) in [
        ("o1", "url", "recursive://u:SECRET@h"),
        ("o2", "proxy", "exec://u:SECRET@h"),
        ("o3", "relay", "unix://u:SECRET@h"),
        ("o4", "proxy", "RECURSIVE://u:SECRET@h"),
    ] {
        let mut v = json!({"name": name, "url": "tls://10.0.0.9"});
        v[field] = json!(value);
        e.upstreams.push(set(name, v));
    }
    e.upstreams
        .push(set("rec", json!({"name": "rec", "url": "recursive://"})));
    e.upstreams.push(set(
        "stamp",
        json!({"name": "stamp", "url": "tls://10.0.0.8", "relay": "sdns://AgcAAAAAAAAABzEuMS4xLjE"}),
    ));
    e.lists.push(set(
        "lo",
        json!({"name": "lo", "url": "recursive://u:SECRET@h"}),
    ));
    e.forwards.push((
        "o.example".into(),
        Ovr::Set(Forward {
            servers: vec!["recursive://u:SECRET@h".into()],
            stub: false,
        }),
    ));
    let f = build(&input(
        &e,
        &base(),
        &[Kind::Upstream, Kind::List, Kind::Forward],
    ));
    let text = render(&f).unwrap();
    assert!(!text.contains("SECRET"), "{text}");
    assert_eq!(names(&f.upstream, |u| u.name.as_str()), ["rec", "stamp"]);
    assert!(text.contains("sdns://AgcAAAAAAAAABzEuMS4xLjE"), "{text}");
    assert_eq!(
        left_spelled(&f),
        [
            spelled("upstream", "o1", "invalid"),
            spelled("upstream", "o2", "invalid"),
            spelled("upstream", "o3", "invalid"),
            spelled("upstream", "o4", "invalid"),
            spelled("list", "lo", "invalid"),
            spelled("forward", "o.example", "invalid"),
        ]
    );
}

/// REQ: API-014 (ADR-268) — an upstream that runs a program through `args` is left out as `plugin`
/// even when its address is an ordinary one, and nothing of its arguments is written.
#[test]
fn api_014_export_leaves_out_an_upstream_with_args_as_plugin() {
    let mut e = Entries::default();
    e.upstreams.push(set(
        "runs",
        json!({"name": "runs", "url": "udp://10.0.0.1", "args": ["--flag", "SECRET-ARG"]}),
    ));
    e.upstreams.push(set(
        "plain",
        json!({"name": "plain", "url": "udp://10.0.0.2"}),
    ));
    let f = export(&e, &[Kind::Upstream]);
    assert_eq!(names(&f.upstream, |u| u.name.as_str()), ["plain"]);
    assert_eq!(
        f.wayline_settings.left_out,
        [left("upstream", "runs", Reason::Plugin)]
    );
    assert!(!render(&f).unwrap().contains("SECRET-ARG"));
}

/// REQ: API-014 (ADR-268) — an upstream group that belongs to one node is left out as `node_only`.
#[test]
fn api_014_export_leaves_out_a_node_only_upstream_group() {
    let mut e = Entries::default();
    e.upstream_groups.push(set(
        "solo",
        json!({"name": "solo", "members": ["quad"], "node_only": true}),
    ));
    e.upstream_groups.push(set(
        "shared",
        json!({"name": "shared", "members": ["quad"]}),
    ));
    let f = export(&e, &[Kind::UpstreamGroup]);
    assert_eq!(names(&f.upstream_group, |g| g.name.as_str()), ["shared"]);
    assert_eq!(
        f.wayline_settings.left_out,
        [left("upstream_group", "solo", Reason::NodeOnly)]
    );
}

/// REQ: API-014 (ADR-268) — a rule or a mute whose `expires` cannot be read is left out and said so
/// as `invalid` (it is not "expired": nobody knows when it ends); one that ends at the moment of the
/// export or before is `expired`, and one that ends a second later is written.
#[test]
fn api_014_export_leaves_out_a_rule_or_mute_whose_expiry_cannot_be_read() {
    let mut e = Entries::default();
    for (id, at) in [
        ("r-junk", "tomorrow-ish"),
        ("r-empty", ""),
        ("r-now", "2027-01-15T08:00:00Z"),
        ("r-next", "2027-01-15T08:00:01Z"),
    ] {
        e.rules.push(set(
            id,
            json!({"id": id, "action": "block", "domain": "x.example", "expires": at}),
        ));
    }
    for (name, at) in [("m-junk", "next week"), ("m-next", "2027-01-15T08:00:01Z")] {
        e.anomaly_mutes.push(set(
            name,
            json!({"name": name, "devices": ["tv"], "kinds": ["drift"], "expires": at}),
        ));
    }
    let f = export(&e, &[Kind::Rule, Kind::AnomalyMute]);
    assert_eq!(names(&f.rule, |r| r.id.as_str()), ["r-next"]);
    assert_eq!(names(&f.anomaly_mute, |m| m.name.as_str()), ["m-next"]);
    assert_eq!(
        left_spelled(&f),
        [
            spelled("rule", "r-empty", "invalid"),
            spelled("rule", "r-junk", "invalid"),
            spelled("rule", "r-now", "expired"),
            spelled("anomaly_mute", "m-junk", "invalid"),
        ]
    );
}

/// REQ: API-014 (ADR-268) — a stored set that would make a file over the size cap (2 MiB, what an
/// import reads) is an error that says to ask for fewer kinds, never a file cut short.
#[test]
fn api_014_a_stored_set_over_the_cap_is_an_error() {
    let mut e = Entries::default();
    let rules: Vec<String> = vec!["||a-rather-long-tracker.example^".repeat(30); 3000];
    e.lists
        .push(set("big", json!({"name": "big", "rules": rules})));
    let f = export(&e, &[Kind::List]);
    let err = render(&f).unwrap_err();
    assert!(
        err.contains("more than") && err.contains("fewer kinds"),
        "{err}"
    );
    // A set under the cap is a file, and the cap is what `parse` reads.
    let mut small = Entries::default();
    small.lists.push(set(
        "small",
        json!({"name": "small", "rules": vec!["||a.example^"; 100]}),
    ));
    let text = render(&export(&small, &[Kind::List])).unwrap();
    assert!(text.len() < MAX_BYTES && parse(&text).is_ok());
}

/// REQ: API-014 (ADR-268) — every table of the file refuses a field this version does not know, so
/// an import refuses a file from a newer version instead of reading part of it: the header, a
/// `left_out` and a `values_removed` row, a record and a forward (the config's own tables carry
/// their own check).
#[test]
fn api_014_every_table_of_the_file_refuses_unknown_fields() {
    let good = render(&everything()).unwrap();
    assert!(parse(&good).is_ok());
    let mut accepted = Vec::new();
    for table in [
        "[wayline_settings]",
        "[[wayline_settings.left_out]]",
        "[[wayline_settings.values_removed]]",
        "[[record]]",
        "[[forward]]",
    ] {
        assert!(good.contains(table), "the fixture has a {table}");
        let bad = good.replacen(table, &format!("{table}\nowner = \"me\""), 1);
        match parse(&bad) {
            Err(e) if e.contains("owner") => {}
            other => accepted.push(
                format!("{table}: {other:?}")
                    .chars()
                    .take(160)
                    .collect::<String>(),
            ),
        }
    }
    assert!(
        accepted.is_empty(),
        "a table took a field it does not know: {accepted:#?}"
    );
}

/// REQ: API-014 (ADR-268) — an entry with a control character in a value the file would have to
/// write (a record's name, type or value, a forwarded domain or one of its servers) is left out as
/// `invalid`, never written with the value blanked.
#[test]
fn api_014_export_leaves_out_an_entry_with_a_control_character() {
    let mut e = Entries::default();
    e.records
        .push(records("txt.home.arpa", &[("TXT", "line\nbreak", None)]));
    e.records
        .push(records("bad\u{7}.home.arpa", &[("A", "10.0.0.1", None)]));
    e.records
        .push(records("ok.home.arpa", &[("A", "10.0.0.2", None)]));
    for (domain, server) in [
        ("cr.example", "10.0.0.9\r"),
        ("bad\u{1b}.example", "10.0.0.9"),
        ("ok.example", "10.0.0.9"),
    ] {
        e.forwards.push((
            domain.into(),
            Ovr::Set(Forward {
                servers: vec![server.into()],
                stub: false,
            }),
        ));
    }
    let f = export(&e, &[Kind::Record, Kind::Forward]);
    assert_eq!(names(&f.record, |r| r.name.as_str()), ["ok.home.arpa"]);
    assert_eq!(names(&f.forward, |x| x.domain.as_str()), ["ok.example"]);
    let mut got = left_spelled(&f);
    got.sort();
    assert_eq!(
        got,
        [
            spelled("forward", "bad\u{1b}.example", "invalid"),
            spelled("forward", "cr.example", "invalid"),
            spelled("record", "bad\u{7}.home.arpa", "invalid"),
            spelled("record", "txt.home.arpa", "invalid"),
        ]
    );
    let text = render(&f).unwrap();
    assert!(!text.contains("value = \"\""), "{text}");
    assert_eq!(parse(&text).unwrap(), f, "and it reads back");
}

/// REQ: API-014 (ADR-268) — what the config loader does with a settings file: it refuses the file
/// with its header (`[wayline_settings]` is a section it does not know), and with the header taken
/// off a file of tables the configuration also has (`[[client]]`) is an ordinary configuration and
/// loads. The header is what keeps a settings file out of a config directory; the format's own
/// readers refuse a file without it.
#[test]
fn api_014_the_config_loader_refuses_the_headered_file_and_reads_one_without_its_header() {
    let mut e = Entries::default();
    e.clients
        .push(set("tv", json!({"name": "tv", "match": ["10.0.0.9"]})));
    let text = render(&export(&e, &[Kind::Client])).unwrap();
    let load = |t: &str| {
        wayline_config::Loader::new()
            .toml_str("settings.toml", t)
            .env(Vec::<(String, String)>::new())
            .load()
            .map(|_| ())
            .map_err(|e| format!("{e:?}"))
    };
    assert!(load(&text).is_err(), "the headered file is refused");
    let headerless = &text[text.find("[[client]]").unwrap()..];
    assert_eq!(load(headerless), Ok(()), "{headerless}");
    assert!(
        parse(headerless)
            .unwrap_err()
            .contains("not a Wayline settings file"),
        "the format's own reader needs the header"
    );
}

/// REQ: API-014 (ADR-268, review condition 7) — a person who writes an end time by hand may write it
/// as a TOML date-time (`expires = 2030-01-01T00:00:00Z`, no quotes): the reader takes it as its text,
/// in a rule and in a mute. The same date-time anywhere else is still refused, and so is a field the
/// file does not know.
#[test]
fn api_014_a_toml_datetime_in_expires_is_read_as_text() {
    let head = "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T00:00:00Z\"\nfrom = \"0.11.0\"\nkinds = []\n";
    let text = format!(
        "{head}\n[[rule]]\nid = \"r\"\naction = \"block\"\ndomain = \"a.example\"\nexpires = 2030-01-01T00:00:00Z\n\n[[anomaly_mute]]\nname = \"m\"\nkinds = [\"rate_spike\"]\nexpires = 2030-01-01T00:00:00Z\n"
    );
    let file = parse(&text).unwrap();
    assert_eq!(
        file.rule[0]
            .expires
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("2030-01-01T00:00:00Z")
    );
    assert_eq!(
        file.anomaly_mute[0]
            .expires
            .as_ref()
            .map(ToString::to_string)
            .as_deref(),
        Some("2030-01-01T00:00:00Z")
    );
    // A local date-time (no zone) reads as text too, and the importer says it is not a time.
    let local = text.replace("2030-01-01T00:00:00Z", "2030-01-01T00:00:00");
    assert!(parse(&local).is_ok());
    // A date-time in a place that holds no time is still an error, and so is an unknown field.
    let elsewhere =
        format!("{head}\n[[client]]\nname = 2030-01-01T00:00:00Z\nmatch = [\"10.0.0.1\"]\n");
    assert!(parse(&elsewhere).is_err());
    let unknown = text.replace(
        "expires = 2030-01-01T00:00:00Z\n\n[[anomaly_mute]]",
        "expires = 2030-01-01T00:00:00Z\nbogus = 1\n\n[[anomaly_mute]]",
    );
    assert!(parse(&unknown).unwrap_err().contains("bogus"), "{unknown}");
}

/// The smallest header `parse` accepts, for the tests that add entries after it.
const MINIMAL_HEADER: &str = "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T00:00:00Z\"\nfrom = \"0.11.0\"\nkinds = []\n";

/// REQ: API-014 (ADR-268, ADR-269) — the file is read once, by the configuration loader's own path,
/// so a value the types cannot read is named by the key path it is at (the entry's table, its place
/// in the file, and the key), not by a line and a column. A file that is not TOML at all still says
/// where its syntax breaks, since that is found before any type is looked at.
#[test]
fn api_014_a_malformed_value_is_named_by_its_key_path() {
    let cases = [
        // The second upstream: a number where an address goes.
        (
            "[[upstream]]\nname = \"a\"\nurl = \"udp://10.0.0.1\"\n\n[[upstream]]\nname = \"b\"\nurl = 5\n",
            "upstream[1].url",
        ),
        // A string where a list goes.
        (
            "[[client]]\nname = \"a\"\nmatch = [\"10.0.0.1\"]\n\n[[client]]\nname = \"b\"\nmatch = \"10.0.0.2\"\n",
            "client[1].match",
        ),
        // A number where a name of an action goes.
        (
            "[[rule]]\nid = \"r\"\naction = 5\ndomain = \"a.example\"\n",
            "rule[0].action",
        ),
        (
            "[[forward]]\ndomain = \"a.example\"\nservers = \"10.0.0.1\"\n",
            "forward[0].servers",
        ),
    ];
    for (body, path) in cases {
        let text = format!("{MINIMAL_HEADER}\n{body}");
        let e = parse(&text).unwrap_err();
        assert!(e.contains(path), "the error names {path}: {e}");
        assert!(
            e.starts_with("the settings file is not valid"),
            "the error says what it is about: {e}"
        );
        assert!(
            !e.contains("column"),
            "a value the types refuse has no line and column: {e}"
        );
    }
    // The header's own keys are in the path too.
    let header = MINIMAL_HEADER.replace("kinds = []", "kinds = \"rule\"");
    let e = parse(&header).unwrap_err();
    assert!(e.contains("wayline_settings.kinds"), "{e}");

    // A syntax error is found before any type is read, and it still names the line and column.
    let e = parse("not toml at all [").unwrap_err();
    assert!(e.starts_with("not a TOML file"), "{e}");
    assert!(e.contains("line 1") && e.contains("column"), "{e}");
}

/// A rule and a mute that both end at `expires` (written as it is given, quotes or not).
fn expiring_entries(expires: &str) -> String {
    format!(
        "{MINIMAL_HEADER}\n[[rule]]\nid = \"r\"\naction = \"block\"\ndomain = \"a.example\"\nexpires = {expires}\n\n[[anomaly_mute]]\nname = \"m\"\nkinds = [\"rate_spike\"]\nexpires = {expires}\n"
    )
}

/// REQ: API-014 (ADR-268, ADR-269) — an end time written as a string and one written as a TOML
/// date-time (no quotes) read as the same file, in a rule and in a mute, and a date-time keeps the
/// text it was written as. The importer then checks the text as it checks any expiry.
#[test]
fn api_014_an_expiry_as_text_or_as_a_date_time_reads_the_same() {
    let as_text = parse(&expiring_entries("\"2030-01-01T00:00:00Z\"")).unwrap();
    let as_datetime = parse(&expiring_entries("2030-01-01T00:00:00Z")).unwrap();
    assert_eq!(as_text, as_datetime);
    let expires = |f: &SettingsFile| {
        (
            f.rule[0].expires.as_ref().map(ToString::to_string),
            f.anomaly_mute[0].expires.as_ref().map(ToString::to_string),
        )
    };
    let want = Some("2030-01-01T00:00:00Z".to_owned());
    assert_eq!(expires(&as_text), (want.clone(), want));
    // An offset and a fraction of a second, and a local time (no zone), come out as they went in.
    for written in ["2030-01-01T10:30:00.5+02:00", "2030-01-01T10:30:00"] {
        let f = parse(&expiring_entries(written)).unwrap();
        let (rule, mute) = expires(&f);
        assert_eq!(
            (rule.as_deref(), mute.as_deref()),
            (Some(written), Some(written)),
            "{written}"
        );
    }
}

/// REQ: API-014 (ADR-268, ADR-269) — a TOML date-time is read as text in an `expires` and nowhere
/// else. The configuration loader's reading of a table (which the file is read by) would take one for
/// a string wherever a string goes, so the file is checked for them first; each is named by its key
/// path, with or without a date-time in an `expires` elsewhere in the file.
#[test]
fn api_014_a_date_time_outside_expires_is_refused_by_its_key_path() {
    let cases = [
        (
            "[[client]]\nname = 2030-01-01T00:00:00Z\nmatch = [\"10.0.0.1\"]\n",
            "client[0].name",
        ),
        (
            "[[client]]\nname = \"a\"\nmatch = [2030-01-01T00:00:00Z]\n",
            "client[0].match[0]",
        ),
        (
            "[[rule]]\nid = \"r\"\naction = \"block\"\ndomain = \"a.example\"\nnote = 2030-01-01\n",
            "rule[0].note",
        ),
        (
            "[[upstream]]\nname = \"a\"\nurl = \"udp://10.0.0.1\"\n[upstream.headers]\nk = 12:30:00\n",
            "upstream[0].headers.k",
        ),
    ];
    for (body, path) in cases {
        let alone = format!("{MINIMAL_HEADER}\n{body}");
        let e = parse(&alone).unwrap_err();
        assert!(e.contains(path), "{path}: {e}");
        assert!(e.contains("date-time"), "{e}");
        // The same file with an `expires` date-time in a rule is refused the same way.
        let with_expiry = format!(
            "{alone}\n[[rule]]\nid = \"e\"\naction = \"allow\"\ndomain = \"b.example\"\nexpires = 2030-01-01T00:00:00Z\n"
        );
        let e = parse(&with_expiry).unwrap_err();
        assert!(e.contains(path), "{path}: {e}");
    }
    // The header's own keys too.
    let header = MINIMAL_HEADER.replace("\"2026-12-10T00:00:00Z\"", "2026-12-10T00:00:00Z");
    let e = parse(&header).unwrap_err();
    assert!(e.contains("wayline_settings.created"), "{e}");
}

/// REQ: API-014 (ADR-268, ADR-269) — a date-time in `expires` is no reason for a second reading: when
/// the file also has a value the types refuse, the error is that value's, named by its key path.
#[test]
fn api_014_a_date_time_expiry_and_another_fault_name_the_fault() {
    let both = expiring_entries("2030-01-01T00:00:00Z").replace("action = \"block\"", "action = 5");
    let e = parse(&both).unwrap_err();
    assert!(e.contains("rule[0].action"), "{e}");
    assert!(!e.contains("expires"), "{e}");
    // The same fault in a later entry, with the date-time in the first.
    let later = format!(
        "{}\n[[rule]]\nid = \"s\"\naction = \"block\"\ndomain = 7\n",
        expiring_entries("2030-01-01T00:00:00Z")
    );
    let e = parse(&later).unwrap_err();
    assert!(e.contains("rule[1].domain"), "{e}");
}

/// REQ: API-014 (ADR-268, ADR-269) — reading a settings file has a bounded depth: tables nested
/// beyond the limit are an ordinary refusal, wherever in the file they are.
#[test]
fn api_014_a_file_nested_beyond_the_limit_is_refused() {
    let open = format!("{{{}=", vec!["a"; 78].join("."));
    let deep = |levels: usize| format!("{}1{}", open.repeat(levels), "}".repeat(levels));
    for text in [
        format!("x={}\n{MINIMAL_HEADER}", deep(40)),
        format!("{MINIMAL_HEADER}[[group]]\nname = {}\n", deep(79)),
    ] {
        let said = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || parse(&text).map(|_| ()))
            .unwrap()
            .join()
            .expect("reading it ends with an answer")
            .expect_err("refused");
        assert!(said.contains("nested"), "{said}");
    }
}

/// REQ: API-014 (ADR-269) — reading a file costs in proportion to its size, however long its keys
/// are and however many tables sit under them: eight times the file takes about eight times as long,
/// not sixty-four.
#[test]
fn api_014_reading_a_file_costs_in_proportion_to_its_size() {
    let read = |n: usize| {
        let text = format!(
            "{}=[{}]\n{MINIMAL_HEADER}",
            "k".repeat(n),
            vec!["{}"; n / 6].join(",")
        );
        (0..3)
            .map(|_| {
                let started = std::time::Instant::now();
                assert!(parse(&text).is_err(), "an unknown key is refused");
                started.elapsed()
            })
            .min()
            .unwrap_or_default()
    };
    let (small, large) = (read(60_000), read(480_000));
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-4);
    assert!(
        ratio < 24.0,
        "90 KB: {small:?}, 720 KB: {large:?} ({ratio:.1} times)"
    );
}
