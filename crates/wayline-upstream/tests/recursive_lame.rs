//! REQ: UPS-006, DNS-012 (ADR-265) — the breaker accounting of a `recursive://` member. A lookup
//! counts as the member being down only when nothing replied at all during the whole lookup; a
//! lookup that fails after at least one server replied (a lame answer, servers of the name's own
//! zone that never reply, a delegation with no server address, a loop or an over-long chain, the
//! lookup's own deadline) counts like a forwarder's SERVFAIL answer: an answer, not an outage.
//! Checked through the real `Upstream`, `Group` and `active_health_checks` code against a small
//! fake DNS tree on loopback addresses: 127.0.0.2 = root, .3 = `example`, .4 = the lame server of
//! every `brokenN.example` (and one of the two servers of `mixedN.example`), .5 = a good server,
//! .6 and .8-.10 = servers that never answer, .7 = an address nothing listens on, .11 = a server
//! whose names are an endless CNAME chain.

#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use wayline_proto::{
    HEADER_LEN, Header, NameBuf, ResponseBuilder, header, parse_query, rcode, read_name, rtype,
};
use wayline_recursor::{Settings, Stub};
use wayline_upstream::health::{Admission, Breaker, Outcome};
use wayline_upstream::{
    Endpoint, Group, Question, Strategy, TlsOptions, Upstream, UpstreamOptions,
};
use tokio::net::UdpSocket;

// ---- a fake DNS tree --------------------------------------------------------------------

/// How the lame server of a broken delegation answers.
#[derive(Clone, Copy, Debug)]
enum Lame {
    ServFail,
    Refused,
    FormErr,
    /// NOERROR, not authoritative, and a referral back up to the root.
    UpwardReferral,
    /// NOERROR, not authoritative, no records at all.
    EmptyNoAa,
}

const LAME_KINDS: [Lame; 5] = [
    Lame::ServFail,
    Lame::Refused,
    Lame::FormErr,
    Lame::UpwardReferral,
    Lame::EmptyNoAa,
];

#[derive(Default)]
struct Reply {
    rc: u16,
    aa: bool,
    an: Vec<u8>,
    na: u16,
    ns: Vec<u8>,
    nn: u16,
    ad: Vec<u8>,
    nd: u16,
}

fn wire(name: &str) -> Vec<u8> {
    NameBuf::from_presentation(name).unwrap().as_wire().to_vec()
}

fn rr(out: &mut Vec<u8>, name: &str, t: u16, ttl: u32, rdata: &[u8]) {
    out.extend(wire(name));
    out.extend(t.to_be_bytes());
    out.extend(1u16.to_be_bytes());
    out.extend(ttl.to_be_bytes());
    out.extend(u16::try_from(rdata.len()).unwrap().to_be_bytes());
    out.extend(rdata);
}

fn soa_rdata(origin: &str) -> Vec<u8> {
    let mut d = wire(&format!("ns.{origin}"));
    d.extend(wire(&format!("admin.{origin}")));
    for v in [1u32, 3600, 600, 86400, 60] {
        d.extend(v.to_be_bytes());
    }
    d
}

/// Adds a referral to `server` (glue 127.0.0.`ip`) for the zone `cut`.
fn refer(r: &mut Reply, cut: &str, server: &str, ip: u8) {
    rr(&mut r.ns, cut, rtype::NS, 3600, &wire(server));
    r.nn += 1;
    rr(&mut r.ad, server, rtype::A, 3600, &[127, 0, 0, ip]);
    r.nd += 1;
}

/// A referral to `server` for `cut` with no glue: the resolver has to look the name up.
fn refer_no_glue(r: &mut Reply, cut: &str, server: &str) {
    rr(&mut r.ns, cut, rtype::NS, 3600, &wire(server));
    r.nn += 1;
}

fn nxdomain(origin: &str) -> Reply {
    let mut r = Reply {
        rc: rcode::NXDOMAIN,
        aa: true,
        ..Reply::default()
    };
    rr(&mut r.ns, origin, rtype::SOA, 60, &soa_rdata(origin));
    r.nn = 1;
    r
}

/// An authoritative answer: one A record for `name`.
fn address(name: &str, ip: [u8; 4]) -> Reply {
    let mut r = Reply {
        aa: true,
        na: 1,
        ..Reply::default()
    };
    rr(&mut r.an, name, rtype::A, 300, &ip);
    r
}

/// An authoritative answer: `name` is an alias of `target`.
fn alias(name: &str, target: &str) -> Reply {
    let mut r = Reply {
        aa: true,
        na: 1,
        ..Reply::default()
    };
    rr(&mut r.an, name, rtype::CNAME, 300, &wire(target));
    r
}

fn encode(query: &[u8], qend: usize, r: &Reply) -> Vec<u8> {
    let mut out = query[..2].to_vec();
    let flags: u16 = 0x8000 | if r.aa { 0x0400 } else { 0 } | r.rc;
    out.extend(flags.to_be_bytes());
    out.extend(1u16.to_be_bytes());
    out.extend(r.na.to_be_bytes());
    out.extend(r.nn.to_be_bytes());
    out.extend(r.nd.to_be_bytes());
    out.extend(&query[HEADER_LEN..qend + 4]);
    out.extend(&r.an);
    out.extend(&r.ns);
    out.extend(&r.ad);
    out
}

/// Serves `answer(qname, qtype)` on `sock` after `delay`, counting the questions it gets. While
/// `online` is false it reads questions and says nothing.
fn serve(
    sock: UdpSocket,
    hits: Arc<AtomicUsize>,
    delay: Duration,
    online: Arc<AtomicBool>,
    answer: impl Fn(&str, u16) -> Reply + Send + 'static,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        loop {
            let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                return;
            };
            let q = &buf[..n];
            let mut name = NameBuf::default();
            let Ok(end) = read_name(q, HEADER_LEN, &mut name) else {
                continue;
            };
            let Some(t) = q.get(end..end + 2) else {
                continue;
            };
            let qtype = u16::from_be_bytes([t[0], t[1]]);
            let qname = name.display().to_string();
            let qname = qname.trim_end_matches('.');
            hits.fetch_add(1, Ordering::Relaxed);
            if !online.load(Ordering::Relaxed) {
                continue;
            }
            let reply = answer(qname, qtype);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let _ = sock.send_to(&encode(q, end, &reply), from).await;
        }
    });
}

/// A server that reads every question and never answers.
fn swallow(sock: UdpSocket) {
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while sock.recv_from(&mut buf).await.is_ok() {}
    });
}

async fn bind(ip: u8, port: u16) -> UdpSocket {
    UdpSocket::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, ip)),
        port,
    ))
    .await
    .unwrap()
}

/// The tree's resolver settings, and what its servers were asked.
struct Tree {
    settings: Settings,
    /// `. NS` questions the root got (what an active check asks).
    root_ns: Arc<AtomicUsize>,
    /// Questions the lame server got.
    lame: Arc<AtomicUsize>,
    /// Questions the root and `example` got (every one of them, `. NS` included).
    upper: Arc<AtomicUsize>,
    /// While false the root and `example` read questions and say nothing (the network is gone).
    online: Arc<AtomicBool>,
}

/// The tree: root -> `example` -> `brokenN.example` (the lame server), `mixedN.example` (the lame
/// server and a good one, 30 ms slower), `silentN.example` (a server that never answers),
/// `closedN.example` (an address nothing listens on), `slowN.example` (four servers that never
/// answer), `noaddrN.example` and `nonetN.example` (a delegation to a server name that has no
/// address: one in `example`, one in a zone that does not exist), `loopN.example` (an endless
/// chain of aliases). `good.example` has an A record; `. NS` is answered by the root.
async fn tree(lame: Lame) -> Tree {
    let root_sock = bind(2, 0).await;
    let port = root_sock.local_addr().unwrap().port();
    let (root_ns, lame_hits, other, upper) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let online = Arc::new(AtomicBool::new(true));
    let always = || Arc::new(AtomicBool::new(true));
    let ns_hits = Arc::clone(&root_ns);
    serve(
        root_sock,
        Arc::clone(&upper),
        Duration::ZERO,
        Arc::clone(&online),
        move |qname, qtype| {
            if qname.is_empty() && qtype == rtype::NS {
                ns_hits.fetch_add(1, Ordering::Relaxed);
                let mut r = Reply {
                    aa: true,
                    na: 1,
                    ..Reply::default()
                };
                rr(&mut r.an, "", rtype::NS, 3600, &wire("a.root-servers.net"));
                r
            } else if qname == "example" || qname.ends_with(".example") {
                let mut r = Reply::default();
                refer(&mut r, "example", "ns.example", 3);
                r
            } else {
                nxdomain("")
            }
        },
    );
    serve(
        bind(3, port).await,
        Arc::clone(&upper),
        Duration::ZERO,
        Arc::clone(&online),
        |qname, _| {
            // The label right below `example` names the delegated zone.
            let labels: Vec<&str> = qname.split('.').collect();
            let zone_label = labels
                .len()
                .checked_sub(2)
                .and_then(|i| labels.get(i))
                .copied()
                .unwrap_or("");
            let cut = format!("{zone_label}.example");
            let mut r = Reply::default();
            // (server name, last octet of its glue address) per delegated zone.
            let servers: &[(&str, u8)] =
                match zone_label.trim_end_matches(|c: char| c.is_ascii_digit()) {
                    _ if qname == "good.example" => {
                        return address("good.example", [192, 0, 2, 7]);
                    }
                    "broken" => &[("ns.lame.example", 4)],
                    "mixed" => &[("ns.lame.example", 4), ("ns.ok.example", 5)],
                    "silent" => &[("ns.silent.example", 6)],
                    "closed" => &[("ns.closed.example", 7)],
                    "solo" => &[("ns.solo.example", 6)],
                    "pair" => &[("ns1.pair.example", 6), ("ns2.pair.example", 8)],
                    "trio" => &[
                        ("ns1.trio.example", 6),
                        ("ns2.trio.example", 8),
                        ("ns3.trio.example", 9),
                    ],
                    "slow" => &[
                        ("ns1.slow.example", 6),
                        ("ns2.slow.example", 8),
                        ("ns3.slow.example", 9),
                        ("ns4.slow.example", 10),
                    ],
                    "loop" => &[("ns.loop.example", 11)],
                    "noaddr" => {
                        refer_no_glue(&mut r, &cut, "ns.gone.example");
                        return r;
                    }
                    "nonet" => {
                        refer_no_glue(&mut r, &cut, "ns.gone.invalid");
                        return r;
                    }
                    _ => return nxdomain("example"),
                };
            for (server, ip) in servers {
                refer(&mut r, &cut, server, *ip);
            }
            r
        },
    );
    serve(
        bind(4, port).await,
        Arc::clone(&lame_hits),
        Duration::ZERO,
        always(),
        move |_, _| match lame {
            Lame::ServFail => Reply {
                rc: rcode::SERVFAIL,
                ..Reply::default()
            },
            Lame::Refused => Reply {
                rc: rcode::REFUSED,
                ..Reply::default()
            },
            Lame::FormErr => Reply {
                rc: rcode::FORMERR,
                ..Reply::default()
            },
            Lame::UpwardReferral => {
                let mut r = Reply::default();
                rr(&mut r.ns, "", rtype::NS, 3600, &wire("a.root-servers.net"));
                r.nn = 1;
                r
            }
            Lame::EmptyNoAa => Reply::default(),
        },
    );
    serve(
        bind(5, port).await,
        Arc::clone(&other),
        Duration::from_millis(30),
        always(),
        |qname, _| address(qname, [192, 0, 2, 9]),
    );
    serve(
        bind(11, port).await,
        Arc::clone(&other),
        Duration::ZERO,
        always(),
        |qname, _| match qname.strip_prefix("x.") {
            Some(rest) => alias(qname, rest),
            None => alias(qname, &format!("x.{qname}")),
        },
    );
    for ip in [6, 8, 9, 10] {
        swallow(bind(ip, port).await);
    }
    Tree {
        settings: Settings {
            roots: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))],
            port,
            prime: false,
            // At least 250 ms: the recursor clamps a server's timeout between that and this.
            server_timeout: Duration::from_millis(300),
            ..Settings::default()
        },
        root_ns,
        lame: lame_hits,
        upper,
        online,
    }
}

// ---- members, groups, questions -----------------------------------------------------------

/// A `recursive://` member (default options: `timeout_ms` 400, so attempts get 3 s here).
fn recursive_member(id: u16, name: &str, settings: Settings) -> Arc<Upstream> {
    let opts = UpstreamOptions {
        recursive: settings,
        ..UpstreamOptions::default()
    };
    Arc::new(
        Upstream::build(
            id,
            name,
            Endpoint::parse("recursive://").unwrap(),
            &opts,
            &TlsOptions::default(),
        )
        .unwrap(),
    )
}

/// A plain forwarder: SERVFAIL for names whose first label starts with `broken` when
/// `servfail_broken`, else (and for all other names) NOERROR with A 192.0.2.1.
async fn forwarder(servfail_broken: bool) -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
            let req = &buf[..n];
            let broken = servfail_broken && req.get(13..19) == Some(b"broken".as_slice());
            let Ok(q) = parse_query(req) else { continue };
            let rc = if broken {
                rcode::SERVFAIL
            } else {
                rcode::NOERROR
            };
            let mut out = [0u8; 512];
            let Ok(mut b) = ResponseBuilder::new(&q, &mut out, rc) else {
                continue;
            };
            if rc == rcode::NOERROR {
                let _ = b.answer_a(300, Ipv4Addr::new(192, 0, 2, 1));
            }
            let Ok(len) = b.finish(None) else { continue };
            let _ = sock.send_to(&out[..len], peer).await;
        }
    });
    addr
}

fn plain_member(id: u16, addr: SocketAddr) -> Arc<Upstream> {
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    Arc::new(Upstream::new(id, format!("plain{id}"), ep, Duration::from_millis(400), 1).unwrap())
}

fn question(name: &str) -> Question {
    Question {
        name: NameBuf::from_presentation(name).unwrap(),
        qtype: rtype::A,
        qclass: 1,
        dnssec_ok: false,
        checking_disabled: false,
        client_subnet: 0,
    }
}

fn kind(up: &Upstream, k: Outcome) -> u64 {
    Outcome::FAILURES
        .iter()
        .zip(up.health.snapshot().failures_by_kind)
        .find(|(x, _)| **x == k)
        .map_or(0, |(_, n)| n)
}

/// One line of a member's health, for assertion messages.
fn snap(up: &Upstream) -> String {
    let s = up.health.snapshot();
    let kinds: Vec<String> = Outcome::FAILURES
        .iter()
        .zip(s.failures_by_kind)
        .filter(|(_, n)| *n > 0)
        .map(|(k, n)| format!("{}={n}", k.label()))
        .collect();
    format!(
        "breaker={:?} consecutive_failures={} requests={} failures={} kinds=[{}] opens[consecutive,rate]={:?}",
        s.breaker,
        up.health.consecutive_failures(),
        s.requests,
        s.failures,
        kinds.join(","),
        s.opens
    )
}

/// The response code of a response.
fn rc(resp: &[u8]) -> u16 {
    u16::from(header::flags(resp).rcode())
}

/// Asks `up` for `name`: the exchange must have produced a response (an error is what a failing
/// upstream gives); returns its code.
async fn rcode_of(up: &Upstream, name: &str, wait: Duration) -> u16 {
    let r = up.exchange(&question(name), wait).await;
    assert!(
        r.is_ok(),
        "{name}: an error, not a response: {r:?}: {}",
        snap(up)
    );
    r.map_or(0, |resp| rc(&resp))
}

/// Asks `up` for `name`: a lame outcome is an error to the group (a client is served by the next
/// member, or by the pipeline's fallback), of the kind the member records as an answer. Compared
/// through `Debug` so that the kind need not be named here.
async fn lame(up: &Upstream, name: &str, wait: Duration) {
    let r = up.exchange(&question(name), wait).await;
    let shown = format!("{r:?}");
    assert!(
        shown == "Err(Lame)",
        "{name}: want the error `Lame`, got {shown}: {}",
        snap(up)
    );
}

/// What `n` outcomes of a lame kind leave behind on a member: they are answers (SERVFAIL, as a
/// forwarder's is), not failures: closed, no failure in a row, not opened, nothing recorded as a
/// timeout, a network error or a bad response, still errors in the rolling window, and the latency
/// they really had (under `bound`, not the attempt's whole timeout).
fn assert_counted_as_answers(up: &Upstream, n: u64, bound: Duration, what: &str) {
    let s = up.health.snapshot();
    assert_eq!(s.breaker, Breaker::Closed, "{what}: {}", snap(up));
    assert_eq!(up.health.consecutive_failures(), 0, "{what}: {}", snap(up));
    assert_eq!(s.opens, [0, 0], "{what}: {}", snap(up));
    assert_eq!(kind(up, Outcome::ServFail), n, "{what}: {}", snap(up));
    for k in [Outcome::Timeout, Outcome::Network, Outcome::BadResponse] {
        assert_eq!(kind(up, k), 0, "{what}: not a {}: {}", k.label(), snap(up));
    }
    assert_eq!(s.failures, n, "{what}: errors in the window: {}", snap(up));
    let ewma = up.health.ewma().unwrap();
    assert!(
        ewma < bound,
        "{what}: latency average {ewma:?} >= {bound:?}"
    );
}

/// What `n` outcomes of nobody replying leave behind: the member is down, by three in a row.
fn assert_counted_as_down(up: &Upstream, n: u64, what: &str) {
    let s = up.health.snapshot();
    assert_eq!(s.breaker, Breaker::Open, "{what}: {}", snap(up));
    assert_eq!(s.opens, [1, 0], "{what}: cause `consecutive`: {}", snap(up));
    assert_eq!(kind(up, Outcome::ServFail), 0, "{what}: {}", snap(up));
    assert_eq!(
        kind(up, Outcome::Timeout) + kind(up, Outcome::Network) + kind(up, Outcome::BadResponse),
        n,
        "{what}: {}",
        snap(up)
    );
}

// ---- the tests ---------------------------------------------------------------------------

/// REQ: UPS-006, DNS-012 — (class 1) three sequential queries for DISTINCT names whose
/// authoritative servers answer lame (each of the five kinds the recursor knows) leave a healthy
/// `recursive://` member's breaker closed, exactly as three SERVFAIL answers from a forwarder do
/// (the control): each is recorded as a SERVFAIL, with the latency it really had, and no count
/// toward the three in a row. To the group each is an error (the client is served by the next
/// member, or by the pipeline's fallback).
#[tokio::test]
async fn ups_006_lame_delegation_answers_count_like_a_forwarders_servfail() {
    let wait = Duration::from_secs(3);

    // Control: a plain forwarder that answers SERVFAIL to three distinct broken names.
    let fwd = plain_member(1, forwarder(true).await);
    for i in 1..=3 {
        let code = rcode_of(&fwd, &format!("broken{i}.example"), wait).await;
        assert_eq!(code, rcode::SERVFAIL);
    }
    assert_eq!(fwd.health.snapshot().breaker, Breaker::Closed);
    assert_eq!(fwd.health.consecutive_failures(), 0);
    assert_eq!(kind(&fwd, Outcome::ServFail), 3);
    let ewma = fwd.health.ewma().unwrap();
    assert!(ewma < wait / 2, "an answer is recorded at its real latency");

    for kind_of_lame in LAME_KINDS {
        let t = tree(kind_of_lame).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        for i in 1..=3u32 {
            lame(&up, &format!("broken{i}.example"), wait).await;
            assert_eq!(
                up.health.snapshot().breaker,
                Breaker::Closed,
                "{kind_of_lame:?} #{i}: {}",
                snap(&up)
            );
        }
        assert_counted_as_answers(&up, 3, wait / 2, &format!("{kind_of_lame:?}"));
        assert!(
            t.lame.load(Ordering::Relaxed) >= 3,
            "{kind_of_lame:?}: the lame authority was asked for each name"
        );
    }
}

/// REQ: UPS-006, DNS-012 — (class 2) servers of the name's own zone that never reply, after the
/// root and `example` replied: an answer, not an outage. Three distinct such zones (a server that
/// says nothing, an address nothing listens on), three names in one such zone (the second and
/// third start at the cut the first one learned, so nothing is heard during the lookup until the
/// cut's parent is asked again), and a lookup that runs into its own deadline while the zone's
/// servers are still being tried: each leaves the breaker closed, with the latency it really had.
#[tokio::test]
async fn ups_006_servers_of_the_zone_that_never_reply_count_as_an_answer() {
    let wait = Duration::from_secs(3);
    for prefix in ["silent", "closed"] {
        let t = tree(Lame::ServFail).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        for i in 1..=3u32 {
            lame(&up, &format!("{prefix}{i}.example"), wait).await;
        }
        assert_counted_as_answers(&up, 3, wait / 2, prefix);
        assert_eq!(
            t.lame.load(Ordering::Relaxed),
            0,
            "{prefix}: the lame server was never involved"
        );
    }

    // One dead zone, three names: the cut is cached from the first.
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    for i in 1..=3u32 {
        lame(&up, &format!("www{i}.silent9.example"), wait).await;
    }
    assert_counted_as_answers(&up, 3, wait / 2, "one dead zone");

    // The lookup's own deadline falls before the zone's four silent servers have all been tried
    // (about 1.2 s): the attempt's time is 900 ms, and the lookup is given all of it, with no
    // timer of the upstream's around it. The first lookup begins at the root and runs to the end of
    // the time; the others begin at the cached cut of `example`, keep a tenth of the time back for
    // asking its parent, and so stop before it (the root and `example` replied: nothing to ask).
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    let short = Duration::from_millis(900);
    for i in 1..=3u32 {
        let t0 = Instant::now();
        lame(&up, &format!("slow{i}.example"), short).await;
        let took = t0.elapsed();
        assert!(
            took < short + Duration::from_millis(100),
            "slow{i}: stopped by the lookup's own deadline: {took:?}"
        );
        if i > 1 {
            assert!(took < short, "slow{i}: the grace was kept back: {took:?}");
        }
    }
    // The first one took what the attempt had: that is what it really took.
    assert_counted_as_answers(
        &up,
        3,
        short + Duration::from_millis(100),
        "deadline after a reply",
    );
}

/// REQ: UPS-006, DNS-012 — (class 2, at the ratios of a real node) three names under ONE zone
/// whose servers (one, two or three of them) never reply: the first starts at the root, the
/// second and third at the cut the first one learned, so nothing is heard during their lookup,
/// and the zone's servers, asked one after another, take longer than the lookup has (a real
/// client query's 2 s budget against 1.2 s per server: two silent servers are 2.4 s, three 3.6 s;
/// only client queries begin at a cached cut, a check asks `. NS` of the root). Here the servers'
/// timeout is 300 ms and the attempt 900 or 600 ms, which makes the same ratios (one server fits,
/// two or three do not). The cut's parent is asked in the time that is left, so the second and
/// third name count as answers, as the first does, and the member stays closed.
#[tokio::test]
async fn ups_006_names_after_the_first_in_a_dead_zone_count_as_answers_at_production_like_ratios() {
    for (prefix, servers, attempt_ms) in [
        ("solo", 1, 900),
        ("pair", 2, 600),
        ("trio", 3, 900),
        ("trio", 3, 600),
    ] {
        let t = tree(Lame::ServFail).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        let wait = Duration::from_millis(attempt_ms);
        for i in 1..=3u32 {
            lame(&up, &format!("www{i}.{prefix}9.example"), wait).await;
        }
        let what = format!("{servers} silent server(s), attempt {attempt_ms} ms");
        // Answers record the time they took, which may be all of the attempt's time here.
        assert_counted_as_answers(&up, 3, wait * 2, &what);
    }
}

/// REQ: UPS-006, DNS-012 — (class 2, deep names) names several labels below the cut of a zone whose
/// servers never reply: a server that says nothing to the minimized question gets the full name
/// too (relaxed mode), so the silent time of each server is doubled and even a one-server zone can
/// run into the lookup's time. The cut is `solo9.example` or `pair9.example`, not the TLD, and the
/// names are three labels below it: the cut's parent is asked, whether the servers fail before the
/// time is out (900 ms, one server: 600 ms) or the time runs out first (600 ms, one server; 900
/// ms, two), and all three names count as answers.
#[tokio::test]
async fn ups_006_deep_names_in_a_dead_zone_count_as_answers() {
    for (prefix, attempt_ms) in [("solo", 600), ("solo", 900), ("pair", 900)] {
        let t = tree(Lame::ServFail).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        let wait = Duration::from_millis(attempt_ms);
        for i in 1..=3u32 {
            lame(&up, &format!("x{i}.y.z.{prefix}9.example"), wait).await;
        }
        let what = format!("deep names, {prefix}, attempt {attempt_ms} ms");
        assert_counted_as_answers(&up, 3, wait * 2, &what);
    }
}

/// REQ: UPS-006, DNS-012, DNS-022 (ADR-265) — a stub zone's servers are the ones the operator
/// chose, and their silence is the upstream being down, as before: three names of a stub zone
/// whose two servers never reply open the member (the public cut of `example` above the zone
/// cached or not), nobody but the stub's servers is asked (no parent question), and the lookup is
/// given all of the attempt's time (no tenth kept back: it runs at least that long).
#[tokio::test]
async fn ups_006_a_stub_zones_silent_servers_are_the_upstream_being_down_and_ask_no_parent() {
    for attempt_ms in [900u64, 600] {
        let t = tree(Lame::ServFail).await;
        let settings = Settings {
            stubs: vec![Stub {
                zone: NameBuf::from_presentation("stubz.example").unwrap(),
                servers: [6, 8]
                    .map(|ip| IpAddr::V4(Ipv4Addr::new(127, 0, 0, ip)))
                    .to_vec(),
            }],
            ..t.settings.clone()
        };
        let up = recursive_member(1, "rec", settings);
        let wait = Duration::from_millis(attempt_ms);
        // The public cut of `example` is cached, above the stub zone.
        assert_eq!(
            rcode_of(&up, "good.example", Duration::from_secs(3)).await,
            rcode::NOERROR
        );
        t.upper.store(0, Ordering::Relaxed);
        for i in 1..=3u32 {
            let t0 = Instant::now();
            let r = up
                .exchange(&question(&format!("www{i}.stubz.example")), wait)
                .await;
            assert!(r.is_err(), "www{i}: {r:?}");
            // Two silent servers at 300 ms each: 600 ms, whatever ends the lookup.
            assert!(
                t0.elapsed() >= Duration::from_millis(600).min(wait),
                "attempt {attempt_ms} ms, www{i}: all of the time: {:?}",
                t0.elapsed()
            );
        }
        assert_counted_as_down(&up, 3, &format!("stub zone, attempt {attempt_ms} ms"));
        assert_eq!(
            t.upper.load(Ordering::Relaxed),
            0,
            "attempt {attempt_ms} ms: the root and `example` were not asked for the stub zone"
        );
    }
}

/// REQ: UPS-006, DNS-012 — (class 3) a delegation to server names that resolve to nothing (a name
/// in `example` that does not exist; a name in a zone that does not exist) leaves nothing to ask,
/// after the root and `example` replied: an answer, not an outage.
#[tokio::test]
async fn ups_006_a_delegation_without_server_addresses_counts_as_an_answer() {
    let wait = Duration::from_secs(3);
    for prefix in ["noaddr", "nonet"] {
        let t = tree(Lame::ServFail).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        for i in 1..=3u32 {
            lame(&up, &format!("{prefix}{i}.example"), wait).await;
        }
        assert_counted_as_answers(&up, 3, wait / 2, prefix);
    }
}

/// REQ: UPS-006, DNS-012 — (class 4) a name that is an endless chain of aliases ends at the
/// recursor's limit after its servers replied for every link: an answer, not an outage.
#[tokio::test]
async fn ups_006_a_loop_counts_as_an_answer() {
    let wait = Duration::from_secs(3);
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    for i in 1..=3u32 {
        lame(&up, &format!("loop{i}.example"), wait).await;
    }
    assert_counted_as_answers(&up, 3, wait / 2, "loop");
}

/// REQ: UPS-006, DNS-012 — (class 5) when NOTHING replies during the lookup the failure is still
/// the member's: three such names open the breaker, so a member with no connectivity is benched
/// (and the check's `. NS` decides when it recovers). Three ways to hear nothing: the root's
/// address has nothing listening; the root and `example` fall silent after a first name resolved,
/// so that names start at the cached cut and the parent asked about it is silent too; and four
/// silent roots, which run into the lookup's own deadline with nothing heard.
#[tokio::test]
async fn ups_006_nothing_replying_anywhere_still_benches_a_recursive_member() {
    let wait = Duration::from_secs(3);

    // The root's address has nothing listening.
    let t = tree(Lame::ServFail).await;
    let settings = Settings {
        roots: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 7))],
        ..t.settings.clone()
    };
    let up = recursive_member(1, "rec", settings);
    for i in 1..=3u32 {
        let r = up
            .exchange(&question(&format!("name{i}.example")), wait)
            .await;
        assert!(r.is_err(), "name{i}: {r:?}");
    }
    assert_counted_as_down(&up, 3, "no root");
    assert_eq!(
        up.health.admit(Instant::now()),
        Admission::No,
        "benched, not a probe yet: {}",
        snap(&up)
    );

    // The network goes away after one name resolved: the cuts of `example` are cached.
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    assert_eq!(rcode_of(&up, "good.example", wait).await, rcode::NOERROR);
    t.online.store(false, Ordering::Relaxed);
    for i in 1..=3u32 {
        let r = up
            .exchange(&question(&format!("off{i}.example")), wait)
            .await;
        assert!(r.is_err(), "off{i}: {r:?}");
    }
    assert_eq!(kind(&up, Outcome::ServFail), 0, "{}", snap(&up));
    assert_eq!(up.health.snapshot().breaker, Breaker::Open, "{}", snap(&up));
    assert_eq!(up.health.snapshot().opens, [1, 0], "{}", snap(&up));

    // The same with a cached cut of two silent servers, at the ratios of the test above: the
    // zone's servers, then the cut's parent (the network is gone) say nothing, a timeout each.
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    let mid = Duration::from_millis(600);
    lame(&up, "www1.pair9.example", mid).await;
    t.online.store(false, Ordering::Relaxed);
    for i in 2..=4u32 {
        let r = up
            .exchange(&question(&format!("www{i}.pair9.example")), mid)
            .await;
        assert!(r.is_err(), "www{i}: {r:?}");
    }
    assert_eq!(kind(&up, Outcome::ServFail), 1, "{}", snap(&up));
    assert_eq!(kind(&up, Outcome::Timeout), 3, "{}", snap(&up));
    assert_eq!(up.health.snapshot().breaker, Breaker::Open, "{}", snap(&up));
    assert_eq!(up.health.snapshot().opens, [1, 0], "{}", snap(&up));

    // Four silent roots: the lookup's own deadline falls with nothing heard, a timeout.
    let settings = Settings {
        roots: [6, 8, 9, 10]
            .map(|ip| IpAddr::V4(Ipv4Addr::new(127, 0, 0, ip)))
            .to_vec(),
        ..t.settings.clone()
    };
    let up = recursive_member(1, "rec", settings);
    let short = Duration::from_millis(900);
    for i in 1..=3u32 {
        let r = up
            .exchange(&question(&format!("name{i}.example")), short)
            .await;
        assert!(r.is_err(), "name{i}: {r:?}");
    }
    assert_counted_as_down(&up, 3, "silent roots");
    assert_eq!(kind(&up, Outcome::Timeout), 3, "{}", snap(&up));
}

/// REQ: UPS-006, DNS-012 — a zone with one lame server and one good one still resolves (the
/// recursor goes on to the next server), and the member records plain successes.
#[tokio::test]
async fn ups_006_a_zone_with_one_lame_and_one_good_server_still_resolves() {
    let wait = Duration::from_secs(3);
    for kind_of_lame in LAME_KINDS {
        let t = tree(kind_of_lame).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        for i in 1..=3u32 {
            let resp = up
                .exchange(&question(&format!("mixed{i}.example")), wait)
                .await
                .unwrap();
            assert_eq!(rc(&resp), rcode::NOERROR, "{kind_of_lame:?} #{i}");
            assert_eq!(
                Header::parse(&resp).unwrap().ancount,
                1,
                "{kind_of_lame:?} #{i}"
            );
        }
        let s = up.health.snapshot();
        assert_eq!(s.breaker, Breaker::Closed, "{kind_of_lame:?}");
        assert_eq!(
            (s.requests, s.failures),
            (3, 0),
            "{kind_of_lame:?}: {}",
            snap(&up)
        );
        // The good server is 30 ms slower, so from the second name on the lame one is asked
        // first: the walk past it really happened.
        assert!(
            t.lame.load(Ordering::Relaxed) >= 1,
            "{kind_of_lame:?}: the lame server was asked"
        );
    }
}

/// REQ: UPS-006, DNS-012 — the rolling-window rule is unchanged: more than half of at least 10
/// outcomes being errors opens a member, and a lame answer is an error in the window. With
/// `F F S F F S F F S F` (F = a lame name, S = a good one) the three-in-a-row rule has nothing to
/// count, and the window opens the breaker at the tenth outcome, as `rate`. Exactly half
/// (`S F` ten times) stays closed.
#[tokio::test]
async fn ups_006_lame_answers_still_open_a_recursive_member_by_the_rolling_window() {
    let wait = Duration::from_secs(3);
    let t = tree(Lame::ServFail).await;
    let up = recursive_member(1, "rec", t.settings.clone());
    let mut broken = 0;
    for (n, c) in "FFSFFSFFSF".chars().enumerate() {
        if c == 'F' {
            broken += 1;
            lame(&up, &format!("broken{broken}.example"), wait).await;
        } else {
            let code = rcode_of(&up, "good.example", wait).await;
            assert_eq!(code, rcode::NOERROR);
        }
        assert_eq!(up.health.consecutive_failures(), 0, "{}", snap(&up));
        if n + 1 < 10 {
            assert_eq!(
                up.health.snapshot().breaker,
                Breaker::Closed,
                "outcome #{}: {}",
                n + 1,
                snap(&up)
            );
        }
    }
    assert_eq!(up.health.snapshot().breaker, Breaker::Open, "{}", snap(&up));
    assert_eq!(up.health.snapshot().opens, [0, 1], "opened by `rate`");

    let up = recursive_member(1, "rec", t.settings.clone());
    for i in 0..10 {
        assert_eq!(rcode_of(&up, "good.example", wait).await, rcode::NOERROR);
        lame(&up, &format!("broken{}.example", 100 + i), wait).await;
    }
    assert_eq!(
        up.health.snapshot().breaker,
        Breaker::Closed,
        "{}",
        snap(&up)
    );
}

/// REQ: UPS-006, DNS-012 — in a group, a lame name moves to the next member at once (it is an
/// error, as before, and as a forwarder's SERVFAIL leads to the next member), and the recursive
/// member stays closed; a group of one has nothing to move to and fails.
#[tokio::test]
async fn ups_006_a_lame_name_falls_through_to_the_next_member_and_leaves_the_first_closed() {
    let t = tree(Lame::Refused).await;
    let rec = recursive_member(1, "rec", t.settings.clone());
    let other = plain_member(2, forwarder(false).await);
    // A measured 600 ms makes the other member's hedge delay its full 400 ms attempt timeout, so
    // that it is started only when the recursive member fails, never by the hedge timer.
    other
        .health
        .record(true, Duration::from_millis(600), Instant::now());
    let two = Group::new(
        "two",
        vec![Arc::clone(&rec), Arc::clone(&other)],
        Strategy::Failover,
    );
    for i in 1..=3u32 {
        let a = two
            .resolve(
                question(&format!("broken{i}.example")),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(
            (a.upstream_id, a.attempts),
            (2, 2),
            "the client is served by the second member after one attempt at the first"
        );
        assert_eq!(rc(&a.bytes), rcode::NOERROR);
        assert_eq!(rec.health.snapshot().requests, u64::from(i));
        assert_eq!(rec.health.consecutive_failures(), 0, "{}", snap(&rec));
        assert_eq!(
            rec.health.snapshot().breaker,
            Breaker::Closed,
            "{}",
            snap(&rec)
        );
    }
    assert_eq!(rec.health.snapshot().opens, [0, 0]);
    // The authority said REFUSED; the member records a lame name as a SERVFAIL answer.
    assert_eq!(kind(&rec, Outcome::ServFail), 3, "{}", snap(&rec));
    assert_eq!(kind(&rec, Outcome::BadResponse), 0, "{}", snap(&rec));

    // A group of one has nothing to move to: the query fails, as it did when a lame name was a
    // failure (the pipeline serves a stale answer, else SERVFAIL with EDE 22); the member stays
    // closed and in service.
    let t = tree(Lame::ServFail).await;
    let rec = recursive_member(1, "rec", t.settings.clone());
    let one = Group::new("one", vec![Arc::clone(&rec)], Strategy::Failover);
    for i in 1..=4u32 {
        let r = one
            .resolve(
                question(&format!("broken{i}.example")),
                Duration::from_secs(2),
            )
            .await;
        assert!(r.is_err(), "broken{i}: a failed group, not an answer");
    }
    assert_eq!(
        rec.health.snapshot().breaker,
        Breaker::Closed,
        "{}",
        snap(&rec)
    );
    let a = one
        .resolve(question("good.example"), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(rc(&a.bytes), rcode::NOERROR);
    assert_eq!(rec.health.snapshot().requests, 5);
}

/// REQ: UPS-006, DNS-012 — with the active check loop running, names of classes 1-4 (a lame
/// answer, a zone nobody answers for, no server address, a loop) never bench the member, so there
/// is nothing for the check to close and no open/closed cycle: the breaker stays closed (also over
/// two ticks of the loop, which would take the half-open probe of a benched member), no backoff
/// is pending (the clock seam: a query 11 s from now is admitted as an ordinary query, not as the
/// half-open probe), and the root is never asked the check's `. NS`. Ten failures of ten would open
/// it by the rolling window, so this stays at nine outcomes.
#[tokio::test]
async fn ups_006_the_check_loop_has_no_cycle_to_close_for_classes_1_to_4() {
    let wait = Duration::from_secs(3);
    for prefix in ["broken", "closed", "noaddr", "loop"] {
        let t = tree(Lame::Refused).await;
        let up = recursive_member(1, "rec", t.settings.clone());
        assert!(up.stub_liveness().await.is_none(), "not a stub upstream");
        for i in 1..=3u32 {
            lame(&up, &format!("{prefix}{i}.example"), wait).await;
        }
        // The loop starts after the first questions so that its first tick finds the member
        // used (an unused one is checked at once).
        let checks = tokio::spawn(wayline_upstream::active_health_checks(
            vec![Arc::clone(&up)],
            wayline_upstream::HEALTH_CHECK_INTERVAL,
        ));
        for i in 4..=9u32 {
            lame(&up, &format!("{prefix}{i}.example"), wait).await;
            assert_eq!(
                up.health.snapshot().breaker,
                Breaker::Closed,
                "{prefix}: {}",
                snap(&up)
            );
        }
        // Waiting for the breaker to open must run out: bounded, no fixed sleep.
        let opened = tokio::time::timeout(2 * wayline_upstream::BENCH_CHECK_TICK, async {
            while up.health.snapshot().breaker == Breaker::Closed {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        checks.abort();
        assert!(opened.is_err(), "{prefix}: never benched: {}", snap(&up));
        assert_counted_as_answers(&up, 9, wait / 2, prefix);
        assert_eq!(
            up.health.admit(Instant::now() + Duration::from_secs(11)),
            Admission::Yes,
            "{prefix}: no backoff pending"
        );
        assert_eq!(
            t.root_ns.load(Ordering::Relaxed),
            0,
            "{prefix}: no check had anything to probe"
        );
    }
}
