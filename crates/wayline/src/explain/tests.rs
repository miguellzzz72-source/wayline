use std::collections::HashMap;
use std::sync::Arc;

use wayline_cache::{Cache, CachePolicy};
use wayline_filter::compile::{CompileOptions, ListData, ListInput, compile};
use wayline_filter::matcher::{Lookup, Matcher};
use wayline_filter::parse::ListOptions;
use wayline_filter::snapshot::Snapshot;
use wayline_net::{QueryHandler, RequestMeta, Response, Transport};
use wayline_policy::LocalData;
use wayline_proto::{EdnsOut, rtype};
use wayline_upstream::Router;

use super::*;
use crate::pipeline::{Handler, Pipeline, Policy, Settings};

const CONFIG: &str = r#"
[access]
allowed_networks = ["10.0.0.0/8", "127.0.0.0/8"]

[[upstream]]
name = "u"
url = "udp://127.0.0.1:9"
[[upstream]]
name = "lan-dns"
url = "udp://127.0.0.1:10"
[[upstream_group]]
name = "default"
members = ["u"]
[[upstream_group]]
name = "lan"
members = ["lan-dns"]
[[route]]
match_suffix = ["corp.example"]
upstream_group = "lan"

[[record]]
name = "nas.home.arpa"
type = "A"
value = "10.0.0.10"

[[list]]
name = "ads"
rules = ["||ads.example.com^", "||tracker.example.net^", "||corp.example^"]
[[list]]
name = "ok"
kind = "allow"
rules = ["ok.tracker.example.net"]
[[list]]
name = "strict"
rules = ["||social.example^"]

[[group]]
name = "default"
lists = ["ads", "ok"]

[[group]]
name = "kids"
lists = ["ads", "ok", "strict"]
block_mode = "nxdomain"
priority = 10

[[client]]
name = "tablet"
match = ["10.0.0.5", "aa:bb:cc:dd:ee:01"]
groups = ["kids"]
"#;

/// A pipeline over `CONFIG` with every list compiled, plus the list sources.
fn setup() -> (Arc<Pipeline>, HashMap<String, Vec<u8>>) {
    setup_with("")
}

/// The same, with `extra` appended to `CONFIG`.
fn setup_with(extra: &str) -> (Arc<Pipeline>, HashMap<String, Vec<u8>>) {
    let cfg = wayline_config::Loader::new()
        .toml_str("t.toml", format!("{CONFIG}{extra}"))
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let (local, report) = LocalData::from_config(&cfg);
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let p = Pipeline::new(
        Settings::default(),
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::from_config(&cfg).unwrap()),
        Policy::from_config(&cfg, local),
    );
    let mut sources = HashMap::new();
    let inputs = cfg
        .list
        .iter()
        .map(|l| {
            let text: String = l.rules.iter().flat_map(|r| [r.as_str(), "\n"]).collect();
            sources.insert(l.name.to_string(), text.clone().into_bytes());
            ListInput {
                name: l.name.to_string(),
                options: ListOptions {
                    kind: l.kind,
                    match_mode: l.match_mode,
                },
                source_hash: wayline_filter::fetch::content_hash(text.as_bytes()),
                size: text.len() as u64,
                data: ListData::Bytes(text.into_bytes()),
            }
        })
        .collect();
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("snap");
    compile(inputs, &out, &CompileOptions::default()).unwrap();
    let snap = Arc::new(Snapshot::open(&out).unwrap());
    let m = Matcher::with_lookup(Some(snap), Lookup::Indexed).unwrap();
    p.set_filter(Some(Arc::new(m)));
    (p, sources)
}

fn ask(p: &Pipeline, sources: &HashMap<String, Vec<u8>>, name: &str, client: &str) -> Explanation {
    let req = Request {
        name,
        qtype: rtype::A,
        client: client.parse().unwrap(),
        mac: None,
        client_id: None,
        site: None,
    };
    p.explain(&req, |n| sources.get(n).cloned()).unwrap()
}

/// What the real pipeline does with the same query: answered now (with the response), or
/// deferred to an upstream.
fn served(p: &Arc<Pipeline>, name: &str, client: &str) -> Option<Vec<u8>> {
    let n = NameBuf::from_presentation(name).unwrap();
    let mut q = [0u8; 512];
    let len = build_query(&mut q, 7, &n, rtype::A, 1, true, Some(EdnsOut::new(1232))).unwrap();
    let meta = RequestMeta {
        peer: format!("{client}:1000").parse().unwrap(),
        local: None,
        transport: Transport::Udp,
        client_id: None,
    };
    let mut out = [0u8; 4096];
    match Handler(Arc::clone(p)).handle(&q[..len], &meta, &mut out) {
        Response::Ready(len) => Some(out[..len].to_vec()),
        _ => None,
    }
}

fn contains(msg: &[u8], needle: &[u8]) -> bool {
    msg.windows(needle.len()).any(|w| w == needle)
}

/// REQ: DNS-019, UPS-007 (ADR-187) — routes of every kind, added to `CONFIG`: none; a group's own
/// upstreams (for the device at 10.0.0.7); routes without a suffix (`match_group`, `match_qtype`,
/// `.`), which match every name; routes for `resolver.arpa` and a name below it; and a route for
/// `arpa`, which covers `resolver.arpa` from above.
const ROUTES: [(&str, &str); 9] = [
    ("no route", ""),
    (
        "the group's own upstreams",
        "[[group]]\nname = \"tv\"\nupstreams = \"lan\"\n\
         [[client]]\nname = \"tv\"\nmatch = [\"10.0.0.7\"]\ngroups = [\"tv\"]\n",
    ),
    (
        "a match_group route",
        "[[route]]\nmatch_group = [\"kids\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a match_qtype route",
        "[[route]]\nmatch_qtype = [\"A\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a route for `.`",
        "[[route]]\nmatch_suffix = [\".\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a route for resolver.arpa",
        "[[route]]\nmatch_suffix = [\"Resolver.ARPA.\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a route for _dns.resolver.arpa",
        "[[route]]\nmatch_suffix = [\"_dns.resolver.arpa\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a route for arpa",
        "[[route]]\nmatch_suffix = [\"arpa\"]\nupstream_group = \"lan\"\n",
    ),
    (
        "a route for resolver.arpa and the group kids",
        "[[route]]\nmatch_suffix = [\"resolver.arpa\"]\nmatch_group = [\"kids\"]\nupstream_group = \"lan\"\n",
    ),
];

#[test]
fn flt_013_explain_agrees_with_the_pipeline() {
    let names = [
        "ads.example.com",
        "x.tracker.example.net",
        "ok.tracker.example.net",
        "social.example",
        "www.example.org",
        "nas.home.arpa",
        "host.corp.example",
        "localhost",
        // REQ: DNS-019 (ADR-187) — answered here, not forwarded, unless a route for it or a name
        // below it covers it.
        "_dns.resolver.arpa",
        "resolver.arpa",
        "8.8.8.8.in-addr.arpa",
        // REQ: DNS-019 (ADR-014, ADR-199) — answered here unless an explicit `[[route]]` covers
        // it; a group's own upstreams don't.
        "20.1.168.192.in-addr.arpa",
    ];
    // REQ: DNS-019, UPS-007 (ADR-187) — with routes of every kind.
    for (routes, extra) in ROUTES {
        let (p, sources) = setup_with(extra);
        for client in ["10.0.0.5", "10.0.0.7", "10.0.0.9", "192.0.2.1"] {
            for name in names {
                let e = ask(&p, &sources, name, client);
                let answer = served(&p, name, client);
                let label = format!(
                    "{routes}: {name} from {client}: {:?} ({})",
                    e.outcome, e.summary
                );
                match e.outcome {
                    Outcome::Resolved | Outcome::Allowed => {
                        assert!(
                            answer.is_none(),
                            "{label}: pipeline answered without forwarding"
                        );
                    }
                    Outcome::Blocked => {
                        let a = answer.unwrap_or_else(|| panic!("{label}: pipeline forwarded"));
                        let list = &e.block.as_ref().unwrap().list;
                        assert!(
                            contains(&a, format!("blocked by list {list}").as_bytes()),
                            "{label}"
                        );
                    }
                    Outcome::Local | Outcome::Special | Outcome::Refused => {
                        assert!(answer.is_some(), "{label}: pipeline forwarded");
                    }
                }
            }
        }
    }
}

// REQ: DNS-019, UPS-007, FLT-013 (ADR-187) — explain says what the pipeline does with
// `_dns.resolver.arpa` for routes of every kind: forwarded only by a route for `resolver.arpa`
// (in any case) or a name below it; any other route (a group's own upstreams, `match_group`,
// `match_qtype`, `.`, `arpa`) sends the device's other names to its upstream group and leaves
// this one answered here.
#[test]
fn dns_019_explain_forwards_resolver_arpa_only_by_a_route_for_it_or_below() {
    const HERE: Option<&str> = None;
    const LAN: Option<&str> = Some("lan");
    const CLIENTS: [&str; 3] = ["10.0.0.5", "10.0.0.7", "10.0.0.9"];
    // By `ROUTES`: the upstream group `_dns.resolver.arpa` goes to from each of `CLIENTS` (`HERE`:
    // answered here), and a (client, name) the routes do send to `lan`.
    let want = [
        ([HERE; 3], None),
        ([HERE; 3], Some(("10.0.0.7", "www.example.org"))),
        ([HERE; 3], Some(("10.0.0.5", "www.example.org"))),
        ([HERE; 3], Some(("10.0.0.9", "www.example.org"))),
        ([HERE; 3], Some(("10.0.0.9", "www.example.org"))),
        ([LAN; 3], None),
        ([LAN; 3], None),
        ([HERE; 3], Some(("10.0.0.9", "8.8.8.8.in-addr.arpa"))),
        ([LAN, HERE, HERE], None),
    ];
    let mut wrong = Vec::new();
    for ((routes, extra), (ddr, routed)) in ROUTES.into_iter().zip(want) {
        let (p, sources) = setup_with(extra);
        for (client, want) in CLIENTS.into_iter().zip(ddr) {
            let e = ask(&p, &sources, "_dns.resolver.arpa", client);
            let got = match e.outcome {
                Outcome::Special if e.route.is_none() && e.summary.contains("RFC 9462") => HERE,
                Outcome::Resolved => e.route.as_ref().map(|r| r.group.as_str()),
                _ => Some("another outcome"),
            };
            if got != want {
                wrong.push(format!(
                    "{routes}: _dns.resolver.arpa from {client}: {:?} ({}), expected {want:?}",
                    e.outcome, e.summary
                ));
            }
        }
        if let Some((client, name)) = routed {
            let e = ask(&p, &sources, name, client);
            let group = e.route.as_ref().map(|r| r.group.as_str());
            if group != LAN {
                wrong.push(format!(
                    "{routes}: {name} from {client}: {group:?}, expected the route's lan"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// REQ: DNS-019, FLT-013 (ADR-187) — explain says what the pipeline does with `resolver.arpa`:
// answered here with no records, and forwarded when a route covers it.
#[test]
fn dns_019_explain_says_resolver_arpa_is_answered_here() {
    let (p, sources) = setup();
    let e = ask(&p, &sources, "_dns.resolver.arpa", "10.0.0.9");
    assert_eq!(e.outcome, Outcome::Special, "{}", e.summary);
    assert!(e.summary.contains("RFC 9462"), "{}", e.summary);
    assert!(e.route.is_none(), "not forwarded");
    let (p, sources) =
        setup_with("[[route]]\nmatch_suffix = [\"resolver.arpa\"]\nupstream_group = \"lan\"\n");
    let e = ask(&p, &sources, "_dns.resolver.arpa", "10.0.0.9");
    assert_eq!(e.outcome, Outcome::Resolved, "{}", e.summary);
    assert_eq!(e.route.as_ref().unwrap().group, "lan");
}

/// REQ: API-011, FLT-013, UPS-007, DNS-019 (ADR-199, GitHub issue #114) — explain says what chose
/// the upstream group: the client group's own upstreams, a `[[route]]`, or the default group, in
/// the text of `wayline explain` and in the field the API and the web UI read. A private reverse
/// lookup from a device whose group has its own upstreams is answered here, and the summary says
/// that those upstreams don't get it.
#[test]
fn api_011_explain_names_a_groups_own_upstreams() {
    let text = |e: &Explanation| {
        let mut out = Vec::new();
        render(e, "A", &[], &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    // The tv (10.0.0.7) is in `tv`, whose own upstreams are `lan`.
    let (p, sources) = setup_with(ROUTES[1].1);
    let e = ask(&p, &sources, "www.example.org", "10.0.0.7");
    assert_eq!(e.outcome, Outcome::Resolved, "{}", e.summary);
    let route = |e: &Explanation| {
        e.route
            .as_ref()
            .map(|r| (r.group.clone(), r.routed, r.source))
    };
    assert_eq!(route(&e), Some(("lan".into(), true, "group_upstreams")));
    // The JSON of `wayline explain --json` (the API copies the field as it is).
    let json = serde_json::to_value(&e).unwrap();
    assert_eq!(json["route"]["source"], "group_upstreams", "{json}");
    let t = text(&e);
    assert!(
        t.contains("route    upstream group lan (the client group's own upstreams)"),
        "{t}"
    );
    assert!(!t.contains("[[route]]"), "{t}");
    // The tablet's group `kids`, by a `match_group` route; and a device in no group, by default.
    let (p, sources) = setup_with(ROUTES[2].1);
    let e = ask(&p, &sources, "www.example.org", "10.0.0.5");
    assert_eq!(route(&e), Some(("lan".into(), true, "route")));
    let t = text(&e);
    assert!(
        t.contains("route    upstream group lan (by [[route]])"),
        "{t}"
    );
    let e = ask(&p, &sources, "www.example.org", "10.0.0.9");
    assert_eq!(route(&e), Some(("default".into(), false, "default")));
    let t = text(&e);
    assert!(
        t.contains("route    upstream group default (default)"),
        "{t}"
    );
    // A private reverse lookup from the tv: answered here, and the summary says why.
    let (p, sources) = setup_with(ROUTES[1].1);
    let req = Request {
        name: "20.1.168.192.in-addr.arpa",
        qtype: rtype::PTR,
        client: "10.0.0.7".parse().unwrap(),
        mac: None,
        client_id: None,
        site: None,
    };
    let e = p.explain(&req, |n| sources.get(n).cloned()).unwrap();
    assert_eq!(e.outcome, Outcome::Special, "{}", e.summary);
    assert!(e.route.is_none(), "not forwarded");
    assert!(
        e.summary.contains("RFC 6303") && e.summary.contains("own upstreams (lan)"),
        "{}",
        e.summary
    );
}

#[test]
fn flt_013_explain_names_client_groups_rules_and_route() {
    let (p, sources) = setup();
    // The tablet (kids group) is blocked by `ads`, which also matches for the default group.
    let e = ask(&p, &sources, "x.ads.example.com", "10.0.0.5");
    assert_eq!(e.outcome, Outcome::Blocked);
    assert_eq!(e.client.device.as_deref(), Some("tablet"));
    assert_eq!(e.client.identified_by, "ip");
    assert_eq!(e.client.groups, ["kids"]);
    let block = e.block.as_ref().unwrap();
    assert_eq!(
        (block.list.as_str(), block.mode),
        ("ads", BlockMode::Nxdomain)
    );
    let rule = &e.filter.as_ref().unwrap().rules[0];
    assert!(rule.winner && rule.enabled);
    assert_eq!(rule.name.as_deref(), Some("ads.example.com"));
    assert_eq!(rule.lines[0].line, 1);
    assert_eq!(rule.lines[0].text, "||ads.example.com^");
    assert!(e.route.is_none(), "blocked queries aren't forwarded");

    // The allowlist wins for the tablet; the block rule is listed below it.
    let e = ask(&p, &sources, "ok.tracker.example.net", "10.0.0.5");
    assert_eq!(e.outcome, Outcome::Allowed);
    let rules = &e.filter.as_ref().unwrap().rules;
    assert_eq!((rules[0].list.as_str(), rules[0].winner), ("ok", true));
    assert_eq!((rules[1].list.as_str(), rules[1].winner), ("ads", false));
    assert_eq!(e.route.as_ref().unwrap().group, "default");

    // A name routed to the LAN group, blocked for nobody... except `ads` covers corp.example.
    let e = ask(&p, &sources, "host.corp.example", "10.0.0.9");
    assert_eq!(e.outcome, Outcome::Blocked);
    let e = ask(&p, &sources, "www.example.org", "10.0.0.9");
    assert_eq!(e.outcome, Outcome::Resolved);
    assert_eq!(e.client.identified_by, "default");
    assert_eq!(e.filter.as_ref().unwrap().rules.len(), 0);

    // Recognized by MAC at another address.
    let req = Request {
        name: "social.example",
        qtype: rtype::A,
        client: "10.0.0.77".parse().unwrap(),
        mac: Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]),
        client_id: None,
        site: None,
    };
    let e = p.explain(&req, |n| sources.get(n).cloned()).unwrap();
    assert_eq!(e.client.identified_by, "neighbor_mac");
    assert_eq!(e.client.mac.as_deref(), Some("aa:bb:cc:dd:ee:01"));
    assert_eq!(e.outcome, Outcome::Blocked);

    // Outside allowed_networks.
    assert_eq!(
        ask(&p, &sources, "ads.example.com", "192.0.2.1").outcome,
        Outcome::Refused
    );
    assert_eq!(
        ask(&p, &sources, "nas.home.arpa", "10.0.0.9").outcome,
        Outcome::Local
    );
}

/// REQ: FLT-013, FLT-006 (ADR-238) — a client outside `allowed_networks` is answered through a
/// listed forwarder that may ask, and the explanation says it is refused directly.
#[test]
fn flt_006_explain_answers_a_forwarders_client() {
    let direct = |e: &Explanation| e.notes.iter().any(|n| n.contains("asking directly"));
    let trust = |nets: &str| setup_with(&format!("[clients]\ntrust_edns_ecs_from = {nets}\n"));
    let (p, sources) = trust(r#"["10.0.0.53"]"#);
    let e = ask(&p, &sources, "ads.example.com", "192.0.2.1");
    assert_eq!(e.outcome, Outcome::Blocked, "{}", e.summary);
    assert!(direct(&e), "{:?}", e.notes);
    let e = ask(&p, &sources, "nas.home.arpa", "192.0.2.1");
    assert_eq!(e.outcome, Outcome::Local);
    // Nothing to say for a client that may ask; and no forwarder can name this one.
    assert!(!direct(&ask(&p, &sources, "ads.example.com", "10.0.0.9")));
    let e = ask(&p, &sources, "ads.example.com", "224.0.0.251");
    assert_eq!(e.outcome, Outcome::Refused);
    // A forwarder that may not ask; a network with one that may.
    let (p, sources) = trust(r#"["192.0.2.53"]"#);
    let e = ask(&p, &sources, "ads.example.com", "192.0.2.1");
    assert_eq!((e.outcome, direct(&e)), (Outcome::Refused, false));
    let (p, sources) = trust(r#"["8.0.0.0/5"]"#);
    let e = ask(&p, &sources, "ads.example.com", "192.0.2.1");
    assert_eq!(e.outcome, Outcome::Blocked);
}

#[test]
fn flt_013_routes_and_pause_are_explained() {
    let (p, sources) = setup();
    // `strict` is only in the kids group: the default group doesn't use it.
    let e = ask(&p, &sources, "social.example", "10.0.0.9");
    assert_eq!(e.outcome, Outcome::Resolved);
    let r = &e.filter.as_ref().unwrap().rules[0];
    assert_eq!((r.list.as_str(), r.enabled), ("strict", false));
    // Pausing the kids group lets the tablet through, and says so.
    let until = unix_now() + 600;
    p.pause.pause_group("kids", until);
    let e = ask(&p, &sources, "social.example", "10.0.0.5");
    assert_eq!(e.outcome, Outcome::Resolved);
    assert_eq!(e.paused_until, Some(until));
    assert!(e.summary.contains("paused"), "{}", e.summary);
    assert!(served(&p, "social.example", "10.0.0.5").is_none());
}

#[test]
fn flt_013_explain_serializes_for_the_api() {
    let (p, sources) = setup();
    let e = ask(&p, &sources, "ads.example.com", "10.0.0.5");
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["outcome"], "blocked");
    assert_eq!(v["block"]["mode"], "nxdomain");
    assert_eq!(v["filter"]["rules"][0]["tier"], "block");
    assert_eq!(v["filter"]["rules"][0]["kind"], "domain");
    assert_eq!(v["filter"]["rules"][0]["scope"], "subtree");
    assert_eq!(v["client"]["groups"][0], "kids");
}

#[test]
fn flt_013_bad_names_are_errors() {
    let (p, sources) = setup();
    let req = Request {
        name: &"a".repeat(300),
        qtype: rtype::A,
        client: "10.0.0.5".parse().unwrap(),
        mac: None,
        client_id: None,
        site: None,
    };
    assert!(p.explain(&req, |n| sources.get(n).cloned()).is_err());
}

/// REQ: FLT-005, FLT-013 (T6.12, ADR-067) — explain names the quick rule that decides, before
/// the lists, and agrees with the pipeline.
#[test]
fn flt_005_explain_shows_quick_rules_first() {
    let (p, sources) = setup_with(
        r#"
[[rule]]
id = "tablet-ads"
action = "allow"
domain = "ads.example.com"
devices = ["tablet"]
note = "tablet game"

[[rule]]
id = "kids-org"
action = "block"
domain = "example.org"
groups = ["kids"]
"#,
    );
    let e = ask(&p, &sources, "ads.example.com", "10.0.0.5");
    assert_eq!(e.outcome, Outcome::Allowed, "{}", e.summary);
    assert!(
        e.summary.contains("quick rule (tablet game, for tablet)"),
        "{}",
        e.summary
    );
    assert!(
        served(&p, "ads.example.com", "10.0.0.5").is_none(),
        "the pipeline forwards it too"
    );
    // Another device: the list still blocks.
    assert_eq!(
        ask(&p, &sources, "ads.example.com", "10.0.0.9").outcome,
        Outcome::Blocked
    );

    let e = ask(&p, &sources, "www.example.org", "10.0.0.5");
    assert_eq!(e.outcome, Outcome::Blocked, "{}", e.summary);
    assert!(
        e.block
            .as_ref()
            .unwrap()
            .list
            .starts_with("quick rule: example.org, for kids")
    );
    let answer = served(&p, "www.example.org", "10.0.0.5").expect("the pipeline answers it");
    assert!(contains(&answer, b"quick rule"));
    assert_eq!(
        ask(&p, &sources, "www.example.org", "10.0.0.9").outcome,
        Outcome::Resolved
    );
}

/// REQ: FLT-010, FLT-013 — a block-everything schedule that's on shows up in the
/// explanation, as the pipeline applies it.
#[test]
fn flt_013_schedules_are_explained() {
    let extra = r#"
[[group]]
name = "night"
networks = ["10.0.3.0/24"]
schedules = ["always"]

[[schedule]]
name = "always"
action = "block_all"
tz = "UTC"
window = [{ days = ["daily"], start = "00:00", end = "23:59" }]
"#;
    let (p, sources) = setup_with(extra);
    let cfg = wayline_config::Loader::new()
        .toml_str("t.toml", format!("{CONFIG}{extra}"))
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let compiled = wayline_config::schedule::compile(&cfg);
    let clients = wayline_policy::ClientTable::from_config(&cfg);
    p.schedules
        .store(Arc::new(crate::pipeline::ScheduleNow::compute(
            &cfg,
            &compiled,
            clients.groups(),
            1_791_237_600, // Monday 2026-10-05 22:00 UTC: inside the window
        )));
    p.set_filter(None);
    let answer = served(&p, "www.example.org", "10.0.3.5").expect("the pipeline blocks it");
    assert!(contains(&answer, b"blocked by schedule always"));
    let e = ask(&p, &sources, "www.example.org", "10.0.3.5");
    assert_eq!(e.outcome, Outcome::Blocked, "{}", e.summary);
    assert!(e.summary.contains("schedule always"), "{}", e.summary);
    // Other groups are unaffected, in both.
    assert!(served(&p, "www.example.org", "10.0.0.9").is_none());
    assert_eq!(
        ask(&p, &sources, "www.example.org", "10.0.0.9").outcome,
        Outcome::Resolved
    );
}

/// REQ: DNS-018, FLT-013 — a name in an authoritative zone is local data in the
/// explanation too, for the groups that see the zone.
#[test]
fn flt_013_zones_are_explained() {
    let extra = r#"
[[group]]
name = "office"
networks = ["10.0.4.0/24"]

[[zone]]
name = "corp.example"
groups = ["office"]
[[zone.record]]
name = "intranet.corp.example"
type = "A"
value = "10.10.0.5"
"#;
    let cfg = wayline_config::Loader::new()
        .toml_str("t.toml", format!("{CONFIG}{extra}"))
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let (local, _) = LocalData::from_config(&cfg);
    let mut policy = Policy::from_config(&cfg, local);
    policy.zones = Arc::new(crate::server::load_zones(&cfg).unwrap());
    let p = Pipeline::new(
        Settings::default(),
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::from_config(&cfg).unwrap()),
        policy,
    );
    let sources = HashMap::new();
    let answer = served(&p, "intranet.corp.example", "10.0.4.5").expect("answered locally");
    assert!(contains(&answer, &[10, 10, 0, 5]));
    let e = ask(&p, &sources, "intranet.corp.example", "10.0.4.5");
    assert_eq!(e.outcome, Outcome::Local, "{}", e.summary);
    // Outside the office the zone isn't visible.
    assert_eq!(
        ask(&p, &sources, "intranet.corp.example", "10.0.0.9").outcome,
        Outcome::Resolved
    );
}

/// REQ: FLT-013, FLT-014, FLT-011 — list `$dnsrewrite` rules (which win over blocking), the
/// group's own rewrites, and safe search are in the explanation, and each outcome agrees with
/// what the pipeline does with the same query: answered locally, or sent on with a CNAME.
#[test]
fn flt_013_rewrites_and_safe_search_are_explained() {
    let extra = r#"
[[list]]
name = "rw"
rules = [
  "||rw.example^$dnsrewrite=192.0.2.55",
  "||both.example^",
  "||both.example^$dnsrewrite=NOERROR;A;192.0.2.66",
  "||nx.example^$dnsrewrite=NXDOMAIN",
  "||cn.example^$dnsrewrite=target.example",
]

[[group]]
name = "home"
networks = ["10.0.6.0/24"]
lists = ["rw"]
safe_search = true
[[group.rewrite]]
domain = "nas.lan.example"
answer = "192.168.1.10"
[[group.rewrite]]
domain = "tv.example"
answer = "cdn.example"
"#;
    let (p, sources) = setup_with(extra);
    let home = "10.0.6.5";
    // (name, outcome, text in the summary, bytes in the pipeline's local answer or None when
    // the query goes on to an upstream with a CNAME)
    let cases: [(&str, Outcome, &str, Option<&[u8]>); 7] = [
        (
            "www.rw.example",
            Outcome::Local,
            "192.0.2.55",
            Some(&[192, 0, 2, 55]),
        ),
        (
            "both.example",
            Outcome::Local,
            "192.0.2.66",
            Some(&[192, 0, 2, 66]),
        ),
        ("nx.example", Outcome::Local, "NXDOMAIN", Some(&[])),
        (
            "cn.example",
            Outcome::Resolved,
            "CNAME target.example",
            None,
        ),
        (
            "nas.lan.example",
            Outcome::Local,
            "192.168.1.10",
            Some(&[192, 168, 1, 10]),
        ),
        ("tv.example", Outcome::Resolved, "CNAME cdn.example", None),
        (
            "www.google.com",
            Outcome::Resolved,
            "forcesafesearch.google.com",
            None,
        ),
    ];
    for (name, outcome, text, local) in cases {
        let e = ask(&p, &sources, name, home);
        assert_eq!(e.outcome, outcome, "{name}: {}", e.summary);
        assert!(e.summary.contains(text), "{name}: {}", e.summary);
        let answer = served(&p, name, home);
        match (local, answer) {
            (Some(bytes), Some(a)) => assert!(
                bytes.is_empty() || contains(&a, bytes),
                "{name}: the pipeline's answer"
            ),
            (None, None) => {}
            (l, a) => panic!(
                "{name}: explain says {outcome:?} but the pipeline gave {a:?} (expected local: {l:?})"
            ),
        }
    }
    // The rcode answer really is NXDOMAIN in the pipeline.
    assert_eq!(served(&p, "nx.example", home).unwrap()[3] & 0x0F, 3);
    // A group without these lists, rewrites, or safe search sees none of it, in both.
    for name in ["www.rw.example", "nas.lan.example", "www.google.com"] {
        let e = ask(&p, &sources, name, "10.0.0.9");
        assert_eq!(e.outcome, Outcome::Resolved, "{name}: {}", e.summary);
        assert!(served(&p, name, "10.0.0.9").is_none(), "{name}");
    }
}

// REQ: FLT-013, FLT-006 (ADR-183) — the MAC a router (this node's, or another full member's)
// reported for the client identifies it as the device named by that MAC, and the explanation says
// so (`router_mac`) and where the MAC comes from: `router`, `peer`, or `neighbor` for the kernel's.
#[test]
fn flt_013_explain_says_a_router_mac_identified_the_client() {
    use wayline_policy::MacTable;
    let (p, sources) = setup();
    let mac = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01];
    let ip: IpAddr = "10.0.0.78".parse().unwrap();
    let e = ask(&p, &sources, "social.example", "10.0.0.78");
    assert_eq!(e.client.identified_by, "default");
    assert_eq!((e.client.mac.as_deref(), e.client.mac_from), (None, None));
    for (table, by, from) in [
        (
            MacTable::from_sources([], [(ip, mac)], [], 0),
            "router_mac",
            "router",
        ),
        (
            MacTable::from_sources([], [], [(ip, mac)], 0),
            "router_mac",
            "peer",
        ),
        (
            MacTable::from_sources([(ip, mac)], [], [], 0),
            "neighbor_mac",
            "neighbor",
        ),
    ] {
        p.neighbors.swap(table);
        let e = ask(&p, &sources, "social.example", "10.0.0.78");
        assert_eq!(e.client.identified_by, by, "{from}");
        assert_eq!(e.client.mac_from, Some(from), "{by}");
        assert_eq!(e.client.mac.as_deref(), Some("aa:bb:cc:dd:ee:01"), "{from}");
        assert_eq!(e.client.device.as_deref(), Some("tablet"), "{from}");
        assert_eq!(
            e.outcome,
            Outcome::Blocked,
            "the tablet's group applies: {from}"
        );
    }
    // The command line's JSON names the source too.
    let e = ask(&p, &sources, "social.example", "10.0.0.78");
    assert_eq!(
        serde_json::to_value(&e.client).unwrap()["mac_from"],
        "neighbor"
    );
}

// REQ: FLT-013 (ADR-183) — a MAC the caller gives is `given`: it identifies the client as before
// (`neighbor_mac`, the table that explain makes for it), even where the node's own table holds
// another MAC for the address.
#[test]
fn flt_013_a_given_mac_is_reported_as_given() {
    use wayline_policy::MacTable;
    let (p, sources) = setup();
    let ip: IpAddr = "10.0.0.78".parse().unwrap();
    p.neighbors.swap(MacTable::from_sources(
        [],
        [(ip, [0x02, 0, 0, 0, 0, 0x99])],
        [],
        0,
    ));
    let req = Request {
        name: "social.example",
        qtype: rtype::A,
        client: ip,
        mac: Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]),
        client_id: None,
        site: None,
    };
    let e = p.explain(&req, |n| sources.get(n).cloned()).unwrap();
    assert_eq!(e.client.identified_by, "neighbor_mac");
    assert_eq!(e.client.mac_from, Some("given"));
    assert_eq!(e.client.mac.as_deref(), Some("aa:bb:cc:dd:ee:01"));
    assert_eq!(e.client.device.as_deref(), Some("tablet"));
}
