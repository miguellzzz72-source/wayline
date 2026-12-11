//! REQ: FLT-006, FLT-017, OBS-001 (ADR-238) — a client named by a trusted forwarder's ECS option:
//! who is identified, filtered and logged, and what still goes by the forwarder's own address.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use wayline_cache::{Cache, CachePolicy};
use wayline_net::{QueryHandler, RequestMeta, Response, Transport};
use wayline_policy::{GroupOrigin, LocalData, Pod, Workload, WorkloadTable};
use wayline_proto::consts::opt;
use wayline_proto::{EdnsOut, NameBuf, ResponseBuilder, build_query, parse_query, rcode, rtype};
use wayline_telemetry::Status;
use wayline_telemetry::event::{QueryEvent, Record};
use wayline_telemetry::ring::Drainer;
use wayline_upstream::Router;
use tokio::net::UdpSocket;

use super::tests::install_lists;
use super::{Handler, Pipeline, Policy, Settings};

/// The forwarder the configurations below list, and one they don't.
const FORWARDER: &str = "192.168.1.1";
const STRANGER: &str = "192.168.1.2";

/// A pipeline and its one reader of query events.
struct Node {
    p: Arc<Pipeline>,
    events: Drainer,
}

/// A node that trusts [`FORWARDER`]'s ECS; `toml` goes on in the `[clients]` table.
fn node(toml: &str) -> Node {
    let p = trusting(FORWARDER, toml);
    let events = p.telemetry.drainer();
    Node { p, events }
}

/// A node with the default `[clients]`: no forwarder is listed.
fn default_node(toml: &str) -> Node {
    let p = pipeline_of(toml);
    let events = p.telemetry.drainer();
    Node { p, events }
}

fn trusting(forwarder: &str, toml: &str) -> Arc<Pipeline> {
    pipeline_of(&format!(
        "[clients]\ntrust_edns_ecs_from = [\"{forwarder}/32\"]\n{toml}"
    ))
}

fn pipeline_of(toml: &str) -> Arc<Pipeline> {
    let cfg: wayline_config::Config = wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config;
    let (local, _) = LocalData::from_config(&cfg);
    Pipeline::new(
        Settings::default(),
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::from_config(&cfg).unwrap()),
        Policy::from_config(&cfg, local),
    )
}

/// One EDNS option on the wire.
fn option(code: u16, data: &[u8]) -> Vec<u8> {
    let len = u16::try_from(data.len()).unwrap();
    [&code.to_be_bytes(), &len.to_be_bytes(), data].concat()
}

/// The ECS option that names the host `ip`, in the family it is written in.
fn ecs(ip: &str) -> Vec<u8> {
    let data = match ip.parse().unwrap() {
        IpAddr::V4(v4) => [&[0, 1, 32, 0], v4.octets().as_slice()].concat(),
        IpAddr::V6(v6) => [&[0, 2, 128, 0], v6.octets().as_slice()].concat(),
    };
    option(opt::ECS, &data)
}

/// A query for `name` A with these EDNS `options` (the OPT record is the last).
fn query(name: &str, options: &[u8]) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let e = Some(EdnsOut::new(1232));
    let len = build_query(&mut buf, 1, &n, rtype::A, 1, true, e).unwrap();
    let mut q = buf[..len].to_vec();
    q[len - 2..].copy_from_slice(&u16::try_from(options.len()).unwrap().to_be_bytes());
    q.extend_from_slice(options);
    assert!(parse_query(&q).is_ok());
    q
}

fn handle(p: &Arc<Pipeline>, sender: &str, req: &[u8], out: &mut [u8]) -> Response {
    let meta = RequestMeta {
        peer: format!("{sender}:5353").parse().unwrap(),
        local: None,
        transport: Transport::Udp,
        client_id: None,
    };
    Handler(Arc::clone(p)).handle(req, &meta, out)
}

/// The event of the query `sender` sends for `name` with these EDNS `options`, answered at once.
fn ask(n: &mut Node, sender: &str, name: &str, options: &[u8]) -> QueryEvent {
    let mut out = [0u8; 4096];
    assert!(
        !matches!(
            handle(&n.p, sender, &query(name, options), &mut out),
            Response::Deferred(_)
        ),
        "answered at once"
    );
    let mut event = None;
    n.events.drain(|r| {
        if let Record::Query(e, _) = r {
            event = Some(e);
        }
    });
    event.expect("the query is logged")
}

fn logged(e: &QueryEvent) -> IpAddr {
    Ipv6Addr::from(e.client_ip).to_canonical()
}

fn group(n: &Node, e: &QueryEvent) -> String {
    n.p.current().policy.clients.groups()[usize::from(e.group)]
        .name
        .to_string()
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

const GROUPS: &str = r#"
[[group]]
name = "management"
networks = ["192.168.1.0/24"]

[[group]]
name = "lab"
networks = ["192.168.5.0/24", "fd00:5::/64"]

[[record]]
name = "argo.example.test"
type = "A"
value = "192.168.5.100"
"#;

#[test]
fn flt_006_trusted_ecs_names_the_client() {
    let mut n = node(GROUPS);
    for (sender, client, seen, in_group) in [
        (FORWARDER, "192.168.5.2", "192.168.5.2", "lab"),
        (FORWARDER, "fd00:5::2", "fd00:5::2", "lab"),
        (FORWARDER, "::ffff:192.168.5.2", "192.168.5.2", "lab"),
        // A device on the forwarder's link.
        (FORWARDER, "fe80::2", "fe80::2", "default"),
        (FORWARDER, "169.254.7.8", "169.254.7.8", "default"),
        // Not listed: the option says nothing, whatever it names.
        (STRANGER, "192.168.5.2", STRANGER, "management"),
        (STRANGER, FORWARDER, STRANGER, "management"),
        ("192.168.5.3", STRANGER, "192.168.5.3", "lab"),
    ] {
        let e = ask(&mut n, sender, "argo.example.test", &ecs(client));
        assert_eq!(
            (e.status, logged(&e), &*group(&n, &e)),
            (Status::Local, ip(seen), in_group),
            "{sender} for {client}"
        );
    }
}

/// REQ: FLT-006, DNS-014 (ADR-238) — with the default `[clients]` (no forwarder listed), a query
/// that carries an ECS option is identified, limited and logged exactly as without it.
#[test]
fn flt_006_without_a_listed_forwarder_ecs_changes_nothing() {
    let mut n = default_node(&format!(
        "[ratelimit]\nqueries = 2\nwindow_secs = 3600\nexempt = []\n{GROUPS}"
    ));
    for (client, status) in [
        ("192.168.5.2", Status::Local),
        ("192.168.5.3", Status::Local),
        ("192.168.5.4", Status::RateLimited),
        ("::ffff:192.168.5.5", Status::RateLimited),
    ] {
        let e = ask(&mut n, FORWARDER, "argo.example.test", &ecs(client));
        // The sender is the client: its group, its bucket, its address in the log.
        assert_eq!(
            (e.status, logged(&e), &*group(&n, &e)),
            (status, ip(FORWARDER), "management"),
            "{client}"
        );
    }
    // And the same with no option at all.
    let mut m = default_node(&format!(
        "[ratelimit]\nqueries = 2\nwindow_secs = 3600\nexempt = []\n{GROUPS}"
    ));
    let plain: Vec<_> = (0..4)
        .map(|_| ask(&mut m, FORWARDER, "argo.example.test", &[]).status)
        .collect();
    let named: Vec<_> = (0..4)
        .map(|_| ask(&mut n, FORWARDER, "argo.example.test", &ecs("192.168.5.9")).status)
        .collect();
    let limited = [
        Status::Local,
        Status::Local,
        Status::RateLimited,
        Status::RateLimited,
    ];
    assert_eq!(plain, limited);
    assert_eq!(
        named,
        [Status::RateLimited; 4],
        "its bucket is already used up"
    );
}

#[test]
fn flt_006_unusable_ecs_is_the_forwarders_own_query() {
    let mut n = node(GROUPS);
    let mut cases = vec![
        Vec::new(),
        option(opt::ECS, &[0, 1, 24, 0, 192, 168, 5]),
        option(opt::ECS, &[0, 1, 32, 24, 192, 168, 5, 2]),
        option(opt::ECS, &[0, 1, 0, 0]),
        [ecs("192.168.5.2"), ecs("192.168.5.3")].concat(),
    ];
    // Addresses that can't be a client.
    cases.extend(
        [
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "127.0.0.53",
            "::1",
            "::ffff:127.0.0.1",
            "224.0.0.251",
            "ff02::fb",
            "255.255.255.255",
            "0.1.2.3",
            "240.0.0.1",
            "::127.0.0.1",
            "::192.168.5.2",
            // The analytics' keys: of a workload, of a device, of a forged address.
            "100::1",
            "100:0:0:1::1",
            "100:0:0:ffff::",
        ]
        .map(ecs),
    );
    for options in cases {
        let e = ask(&mut n, FORWARDER, "argo.example.test", &options);
        assert_eq!(
            (logged(&e), &*group(&n, &e)),
            (ip(FORWARDER), "management"),
            "{options:02x?}"
        );
    }
}

const FILTERED: &str = r#"
[[list]]
name = "ads"
rules = ["||x^"]

[[group]]
name = "default"
lists = []

[[group]]
name = "kids"
lists = ["ads"]

[[client]]
name = "tablet"
match = ["192.168.5.2", "aa:bb:cc:dd:ee:01"]
groups = ["kids"]
"#;

#[test]
fn flt_006_trusted_ecs_selects_the_clients_filter() {
    let mut n = node(FILTERED);
    install_lists(
        &n.p,
        &[(
            "ads",
            "||ads.example.com^\n||mine.example.com^$client=192.168.5.2\n",
        )],
    );
    for name in ["ads.example.com", "mine.example.com"] {
        // The address form of the option doesn't matter to a rule.
        for client in ["192.168.5.2", "::ffff:192.168.5.2"] {
            let e = ask(&mut n, FORWARDER, name, &ecs(client));
            assert_eq!(e.status, Status::Blocked, "{name} for {client}");
        }
        // Its neighbour behind the same forwarder, the forwarder, and a sender that isn't listed.
        for (sender, options) in [
            (FORWARDER, ecs("192.168.5.3")),
            (FORWARDER, Vec::new()),
            (STRANGER, ecs("192.168.5.2")),
        ] {
            let e = ask(&mut n, sender, name, &options);
            assert_eq!(
                e.status,
                Status::Refused,
                "{name}: no upstream, not blocked"
            );
        }
    }
}

#[test]
fn flt_006_edns_mac_is_trusted_by_the_sender() {
    let mac = option(opt::DNSMASQ_MAC, &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
    let options = [ecs("192.168.1.9"), mac].concat();
    for (trusted, status) in [
        // The client the forwarder names may send a MAC; the forwarder may not.
        ("192.168.1.9/32", Status::Refused),
        ("192.168.1.1/32", Status::Blocked),
    ] {
        let mut n = node(&format!(
            "trust_edns_mac_from = [\"{trusted}\"]\n{FILTERED}"
        ));
        install_lists(&n.p, &[("ads", "||ads.example.com^\n")]);
        let e = ask(&mut n, FORWARDER, "ads.example.com", &options);
        assert_eq!(e.status, status, "{trusted}");
        assert_eq!(
            logged(&e),
            ip("192.168.1.9"),
            "the log keeps the ECS address"
        );
    }
}

#[test]
fn flt_006_access_goes_by_the_sender_not_the_ecs() {
    let mut n = node(&format!(
        "[access]\nallowed_networks = [\"192.168.1.0/24\"]\n{GROUPS}"
    ));
    // The forwarder may ask, for a client that itself may not.
    let e = ask(&mut n, FORWARDER, "argo.example.test", &ecs("192.168.5.2"));
    assert_eq!(e.status, Status::Local);
    // A sender outside the networks isn't let in by the client it names, and the refusal is its
    // own.
    let mut n = node(&format!(
        "[access]\nallowed_networks = [\"192.168.5.0/24\"]\n{GROUPS}"
    ));
    let e = ask(&mut n, FORWARDER, "argo.example.test", &ecs("192.168.5.2"));
    assert_eq!(
        (e.status, logged(&e), &*group(&n, &e)),
        (Status::Refused, ip(FORWARDER), "management"),
    );
}

/// A failover drill of the client: the queries forwarded for it are dropped, and those of a
/// listed forwarder that may not ask are refused, not counted against the client.
#[test]
fn flt_006_a_drill_of_the_client_leaves_a_refused_forwarder_alone() {
    for (allowed, status, seen) in [
        ("192.168.0.0/16", Status::Drilled, "192.168.5.2"),
        ("192.168.5.0/24", Status::Refused, FORWARDER),
    ] {
        let mut n = node(&format!(
            "[access]\nallowed_networks = [\"{allowed}\"]\n{GROUPS}"
        ));
        let targets = crate::drill::Targets {
            ips: [ip("192.168.5.2")].into(),
            ..Default::default()
        };
        n.p.drill.set(targets, u64::MAX);
        let e = ask(&mut n, FORWARDER, "argo.example.test", &ecs("192.168.5.2"));
        assert_eq!((e.status, logged(&e)), (status, ip(seen)), "{allowed}");
    }
}

#[test]
fn flt_006_rate_limit_goes_by_the_named_client() {
    let mut n = node(&format!(
        "[ratelimit]\nqueries = 2\nwindow_secs = 3600\nexempt = []\n{GROUPS}"
    ));
    let mut ask_for = |sender: &str, client: &str| {
        let e = ask(&mut n, sender, "argo.example.test", &ecs(client));
        (e.status, logged(&e))
    };
    let busy = ip("192.168.5.2");
    assert_eq!(ask_for(FORWARDER, "192.168.5.2"), (Status::Local, busy));
    assert_eq!(ask_for(FORWARDER, "192.168.5.2"), (Status::Local, busy));
    for _ in 0..30 {
        let limited = ask_for(FORWARDER, "192.168.5.2");
        assert_eq!(limited, (Status::RateLimited, busy));
    }
    // Its own limit also when it asks directly.
    let direct = ask_for("192.168.5.2", "192.168.5.2");
    assert_eq!(direct, (Status::RateLimited, busy));
    // The others have theirs, until the forwarder's share (10 clients' limits) is used up.
    for last in 3..21 {
        let (status, _) = ask_for(FORWARDER, &format!("192.168.5.{last}"));
        assert_eq!(status, Status::Local, "{last}");
    }
    assert_eq!(ask_for(FORWARDER, "192.168.5.21").0, Status::RateLimited);
    // A name from a sender that isn't listed counts for nothing.
    assert_eq!(ask_for(STRANGER, "192.168.5.2").0, Status::Local);
    assert_eq!(ask_for(STRANGER, "192.168.5.3").0, Status::Local);
    assert_eq!(ask_for(STRANGER, "192.168.5.4").0, Status::RateLimited);
}

#[test]
fn flt_017_trusted_ecs_names_the_pods_workload() {
    let mut n = node(
        r#"
[[list]]
name = "ads"
rules = ["||x^"]

[[group]]
name = "default"
lists = []

[[group]]
name = "media"
lists = ["ads"]
"#,
    );
    install_lists(
        &n.p,
        &[(
            "ads",
            "||ads.example.com^\n||mine.example.com^$client='media/deploy/jellyfin'\n",
        )],
    );
    n.p.workloads.replace(WorkloadTable::new(vec![Workload {
        namespace: "media".into(),
        kind: "deploy".into(),
        name: "jellyfin".into(),
        text: "media/deploy/jellyfin".into(),
        key: wayline_telemetry::workload::key("media/deploy/jellyfin"),
        group: Some("media".into()),
        origin: GroupOrigin::None,
        pods: vec![Pod {
            name: "jellyfin-a".into(),
            ips: vec![ip("10.42.0.5")],
            deleted_s: None,
        }],
        labels: Vec::new(),
    }]));
    for name in ["ads.example.com", "mine.example.com"] {
        let e = ask(&mut n, FORWARDER, name, &ecs("10.42.0.5"));
        assert_eq!(
            (e.status, logged(&e), &*group(&n, &e)),
            (Status::Blocked, ip("10.42.0.5"), "media"),
            "{name}"
        );
        let e = ask(&mut n, FORWARDER, name, &ecs("10.42.0.6"));
        assert_eq!((e.status, &*group(&n, &e)), (Status::Refused, "default"));
        let e = ask(&mut n, STRANGER, name, &ecs("10.42.0.5"));
        assert_eq!((e.status, &*group(&n, &e)), (Status::Refused, "default"));
    }
}

/// An upstream on 127.0.0.1 that answers every A question with a CNAME to `cdn.example.net` and
/// its address, and sends the ECS option of each question it gets.
async fn upstream() -> (u16, tokio::sync::mpsc::UnboundedReceiver<Option<Vec<u8>>>) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = sock.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok((len, from)) = sock.recv_from(&mut buf).await {
            let Ok(q) = parse_query(&buf[..len]) else {
                continue;
            };
            let sent = q.edns.as_ref().and_then(|e| e.option(opt::ECS));
            let _ = tx.send(sent.map(<[u8]>::to_vec));
            let target = NameBuf::from_presentation("cdn.example.net").unwrap();
            let mut out = [0u8; 1024];
            let mut b = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
            b.answer_rdata(None, rtype::CNAME, 300, target.as_wire())
                .unwrap();
            b.answer_rdata(Some(&target), rtype::A, 300, &[198, 51, 100, 7])
                .unwrap();
            let n = b.finish(None).unwrap();
            let _ = sock.send_to(&out[..n], from).await;
        }
    });
    (port, rx)
}

/// The answer to a query, deferred or not.
async fn answer(p: &Arc<Pipeline>, sender: &str, req: &[u8]) -> Vec<u8> {
    let mut out = [0u8; 4096];
    match handle(p, sender, req, &mut out) {
        Response::Ready(len) => out[..len].to_vec(),
        Response::Deferred(f) => tokio::time::timeout(Duration::from_secs(10), f)
            .await
            .expect("answered in time")
            .expect("an answer"),
        _ => panic!("an answer"),
    }
}

fn has_address(answer: &[u8], ip: Ipv4Addr) -> bool {
    answer.windows(4).any(|w| w == ip.octets())
}

/// With `ecs = "client"` the upstream hears the named client's subnet (a private one, nothing);
/// the option itself goes neither up nor back; answers are cached per subnet, and their CNAME
/// targets are inspected for the client, on the miss and from the cache.
#[tokio::test]
async fn flt_006_the_upstream_hears_the_named_clients_subnet() {
    const CDN: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);
    let (port, mut asked) = upstream().await;
    let p = trusting(
        "8.8.4.4",
        &format!(
            r#"
[access]
allowed_networks = ["0.0.0.0/0"]

[[upstream]]
name = "u"
url = "udp://127.0.0.1:{port}"
ecs = "client"

[[upstream_group]]
name = "default"
members = ["u"]
{FILTERED}"#
        )
        .replace("192.168.5.2", "9.9.9.9"),
    );
    install_lists(&p, &[("ads", "||cdn.example.net^\n")]);

    // A client without the list first: the answer is cached as it came.
    let free = answer(&p, "8.8.4.4", &query("www.example.com", &ecs("9.9.9.8"))).await;
    assert!(has_address(&free, CDN));
    let sent = asked.recv().await.unwrap().expect("ecs = client");
    assert_eq!(sent[..4], [0, 1, 24, 0], "a /24");
    assert_eq!(
        sent[4..],
        [9, 9, 9],
        "the client's subnet, not the forwarder's"
    );
    let echo = ecs("9.9.9.8");
    assert!(!free.windows(echo.len()).any(|w| w == echo), "not echoed");
    // The client with the list: blocked by the CNAME's target, from the cache and on a miss.
    for name in ["www.example.com", "www2.example.com"] {
        let blocked = answer(&p, "8.8.4.4", &query(name, &ecs("9.9.9.9"))).await;
        assert!(!has_address(&blocked, CDN), "{name}");
    }
    let sent = asked.recv().await.unwrap().expect("ecs = client");
    assert_eq!(
        sent[4..],
        [9, 9, 9],
        "one upstream query more, the same subnet"
    );
    assert!(asked.try_recv().is_err(), "the second client's was a hit");
    // Another subnet isn't answered from that cache entry; a private one isn't sent, nor is the
    // forwarder's in its place; an option that names no one leaves the forwarder's.
    for (options, sent) in [
        (ecs("9.9.8.1"), Some([0, 1, 24, 0, 9, 9, 8])),
        (ecs("192.168.7.1"), None),
        (Vec::new(), Some([0, 1, 24, 0, 8, 8, 4])),
    ] {
        answer(&p, "8.8.4.4", &query("www.example.com", &options)).await;
        let got = asked.recv().await.unwrap();
        assert_eq!(got.as_deref(), sent.as_ref().map(<[u8; 7]>::as_slice));
    }
}
