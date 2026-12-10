// REQ: T8.2, API-010, FLT-006 (ADR-248) — `dhcp_leases_push` checks what a DHCP server pushes
// (source, count, address, MAC, host name), leaves out ended leases and rows no device has, bounds
// the sources and entries it holds, and keeps the rest per source. The router task folds the set
// into the view later (`routers/pushed_tests.rs`), so these read what was stored. All values made up.

use wayline_api::Backend as _;
use wayline_api::model::{DhcpLeaseIn, DhcpLeasePush};

use super::local_access_tests::Node;

fn lease(mac: &str, ip: &str, host: Option<&str>, exp: u64) -> DhcpLeaseIn {
    DhcpLeaseIn {
        mac: mac.into(),
        ip: ip.into(),
        hostname: host.map(str::to_owned),
        expires_unix_seconds: exp,
    }
}

fn ok(mac_tail: u8) -> DhcpLeaseIn {
    lease(
        &format!("aa:bb:cc:dd:ee:{mac_tail:02x}"),
        "192.168.1.20",
        Some("tv"),
        0,
    )
}

fn push(source: &str, leases: Vec<DhcpLeaseIn>) -> DhcpLeasePush {
    DhcpLeasePush {
        source: source.into(),
        leases,
    }
}

fn backend() -> (Node, super::ApiBackend) {
    let n = Node::new(wayline_config::Config::default());
    let b = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    (n, b)
}

fn stored(n: &Node, source: &str) -> Option<Vec<(String, std::net::Ipv4Addr, Option<String>)>> {
    n.src.pipeline.pushed_leases.lock().unwrap().get(source)
}

#[tokio::test]
async fn api_010_dhcp_push_refuses_bad_input_and_stores_nothing() {
    let (n, b) = backend();
    let long_host = "a".repeat(254);
    let too_many: Vec<_> = (0..2049).map(|_| ok(1)).collect();
    let cases: Vec<(DhcpLeasePush, &str)> = vec![
        (push("", vec![]), "source"),
        (push(&"s".repeat(65), vec![]), "source"),
        (push("has space", vec![]), "source"),
        (push("s", too_many), "at most"),
        (
            push("s", vec![lease("aa:bb:cc:dd:ee:ff", "300.1.1.1", None, 0)]),
            "leases[0].ip",
        ),
        (
            push("s", vec![lease("aa:bb:cc:dd:ee:ff", "::1", None, 0)]),
            "leases[0].ip",
        ),
        (
            push("s", vec![ok(1), lease("nope", "10.0.0.1", None, 0)]),
            "leases[1].mac",
        ),
        (
            push(
                "s",
                vec![
                    lease("aa:bb:cc:dd:ee:ff", "10.0.0.1", None, 0),
                    lease("+a:bb:cc:dd:ee:01", "10.0.0.2", None, 0),
                ],
            ),
            "leases[1].mac",
        ),
        (
            push(
                "s",
                vec![lease("aa:bb:cc:dd:ee:ff", "10.0.0.1", Some("a\u{7}b"), 0)],
            ),
            "hostname",
        ),
        (
            push(
                "s",
                vec![lease("aa:bb:cc:dd:ee:ff", "10.0.0.1", Some(&long_host), 0)],
            ),
            "hostname",
        ),
    ];
    for (p, part) in cases {
        let e = b.dhcp_leases_push(p).expect_err(part);
        assert!(format!("{e:?}").contains(part), "{part}: {e:?}");
    }
    assert!(stored(&n, "s").is_none());
}

#[tokio::test]
async fn api_010_dhcp_push_keeps_live_leases_and_counts_ended_ones() {
    let (n, b) = backend();
    let now = b.now_unix_seconds();
    let done = b
        .dhcp_leases_push(push(
            "dnsmasq-main",
            vec![
                lease("aa:bb:cc:dd:ee:01", "192.168.1.20", Some(" tv "), now + 600),
                lease("aa-bb-cc-dd-ee-02", "192.168.1.21", Some("*"), 0),
                lease("aa:bb:cc:dd:ee:03", "192.168.1.22", Some(""), 0),
                lease("aa:bb:cc:dd:ee:04", "192.168.1.23", None, now + 1),
                lease("aa:bb:cc:dd:ee:05", "192.168.1.24", Some("old"), now - 10),
                lease("aa:bb:cc:dd:ee:06", "192.168.1.25", Some("edge"), now),
            ],
        ))
        .unwrap();
    assert_eq!((done.accepted, done.skipped_expired), (4, 2));
    assert_eq!(done.source, "dnsmasq-main");
    let kept = stored(&n, "dnsmasq-main").unwrap();
    let names: Vec<_> = kept
        .iter()
        .map(|(_, ip, h)| (ip.to_string(), h.clone()))
        .collect();
    assert_eq!(
        names,
        [
            ("192.168.1.20".to_owned(), Some("tv".to_owned())),
            ("192.168.1.21".to_owned(), None),
            ("192.168.1.22".to_owned(), None),
            ("192.168.1.23".to_owned(), None),
        ]
    );
}

#[tokio::test]
async fn api_010_dhcp_push_replaces_a_source_and_an_empty_list_clears_it() {
    let (n, b) = backend();
    b.dhcp_leases_push(push("a", vec![ok(1), ok(2)])).unwrap();
    b.dhcp_leases_push(push("b", vec![ok(3)])).unwrap();
    assert_eq!(stored(&n, "a").unwrap().len(), 2);
    b.dhcp_leases_push(push("a", vec![ok(4)])).unwrap();
    assert_eq!(stored(&n, "a").unwrap().len(), 1);
    let done = b.dhcp_leases_push(push("a", vec![])).unwrap();
    assert_eq!(done.accepted, 0);
    assert!(stored(&n, "a").is_none());
    assert_eq!(
        stored(&n, "b").unwrap().len(),
        1,
        "another source is left alone"
    );
}

// REQ: API-010, T8.2 (ADR-248) — at most eight sources hold a set at once (a ninth is a 400 that
// names the cap and stores nothing; a source that already holds one can still replace it).
#[tokio::test]
async fn api_010_dhcp_push_caps_the_number_of_sources() {
    let (n, b) = backend();
    for i in 0..8 {
        b.dhcp_leases_push(push(&format!("s{i}"), vec![ok(1)]))
            .unwrap();
    }
    let e = b
        .dhcp_leases_push(push("s8", vec![ok(1)]))
        .expect_err("a ninth source");
    assert!(
        format!("{e:?}").contains("at most 8 sources"),
        "the cap is named: {e:?}"
    );
    assert!(stored(&n, "s8").is_none());
    b.dhcp_leases_push(push("s3", vec![ok(2), ok(3)])).unwrap();
    assert_eq!(stored(&n, "s3").unwrap().len(), 2, "a held source replaces");
    b.dhcp_leases_push(push("s3", vec![])).unwrap();
    b.dhcp_leases_push(push("s8", vec![ok(1)]))
        .expect("a cleared source frees its place");
}

// REQ: API-010, FLT-006 (ADR-267) — a push cannot name the set a `[[dnsmasq_leases]]` file holds
// (`file:<name>`): the source check refuses a `:` (this pins that, which already held), so no push
// replaces, clears or collides with one, whatever the lease file's name is; the set read from the
// file is not touched by a refused push (and the store refuses the key too, whatever the API
// checked: `routers::lease_reader_tests`).
#[tokio::test]
async fn api_010_a_push_cannot_name_a_lease_files_set() {
    let (n, b) = backend();
    let held = crate::routers::pushed::Row {
        device: (
            "aa:bb:cc:dd:ee:09".to_owned(),
            "192.168.1.9".parse().unwrap(),
            Some("from-file".to_owned()),
        ),
        until: None,
    };
    n.src
        .pipeline
        .pushed_leases
        .lock()
        .unwrap()
        .replace_file("file:dnsmasq", vec![held], false, std::time::Instant::now())
        .unwrap();
    for source in ["file:dnsmasq", "file:other", "file:"] {
        for leases in [vec![ok(1)], vec![]] {
            let e = b.dhcp_leases_push(push(source, leases)).expect_err(source);
            assert!(format!("{e:?}").contains("source"), "{source}: {e:?}");
        }
    }
    assert_eq!(
        stored(&n, "file:dnsmasq").unwrap().len(),
        1,
        "the file's set is untouched"
    );
    assert!(stored(&n, "file:other").is_none());
}

// REQ: API-010, T8.2 (ADR-248) — at most 2,048 entries across all sources (the replaced set does
// not count against itself); over it is a 400 that names the cap and keeps the last sets.
#[tokio::test]
async fn api_010_dhcp_push_caps_the_total_entries() {
    let (n, b) = backend();
    let rows = |from: u32, count: u32| -> Vec<DhcpLeaseIn> {
        (from..from + count)
            .map(|i| {
                lease(
                    &format!("aa:bb:cc:dd:{:02x}:{:02x}", (i >> 8) & 0xff, i & 0xff),
                    &format!("10.1.{}.{}", (i >> 8) & 0xff, (i & 0xff).max(1)),
                    Some("h"),
                    0,
                )
            })
            .collect()
    };
    b.dhcp_leases_push(push("a", rows(1, 1000))).unwrap();
    b.dhcp_leases_push(push("b", rows(1001, 1000))).unwrap();
    let e = b
        .dhcp_leases_push(push("c", rows(2001, 100)))
        .expect_err("3,100 entries");
    assert!(
        format!("{e:?}").contains("at most 2048 entries"),
        "the cap is named: {e:?}"
    );
    assert!(stored(&n, "c").is_none());
    // `a` replaces its own 1,000 with 1,048: 2,048 in all, which fits; one more does not.
    b.dhcp_leases_push(push("a", rows(1, 1048))).unwrap();
    assert!(b.dhcp_leases_push(push("a", rows(1, 1049))).is_err());
    assert_eq!(stored(&n, "a").unwrap().len(), 1048, "the last set stays");
    assert!(
        b.dhcp_leases_push(push("a", rows(1, 2049))).is_err(),
        "one push over the cap"
    );
}

// REQ: API-010, FLT-006 (ADR-248) — the MAC is stored as the parsed bytes in lower case
// (`aa:bb:cc:dd:ee:ff`), whatever form it came in; a form of another length is a 400.
#[tokio::test]
async fn api_010_dhcp_push_stores_the_mac_in_canonical_form() {
    let (n, b) = backend();
    let l = |mac: &str, last: u8| lease(mac, &format!("192.168.1.{last}"), Some("h"), 0);
    b.dhcp_leases_push(push(
        "s",
        vec![
            l("AA-BB-CC-DD-EE-01", 1),
            l(" aa:bb:cc:dd:ee:02 ", 2),
            l("Aa:Bb:Cc:Dd:Ee:03", 3),
        ],
    ))
    .unwrap();
    let macs: Vec<String> = stored(&n, "s").unwrap().into_iter().map(|d| d.0).collect();
    assert_eq!(
        macs,
        [
            "aa:bb:cc:dd:ee:01",
            "aa:bb:cc:dd:ee:02",
            "aa:bb:cc:dd:ee:03"
        ]
    );
    for bad in [
        "+a:bb:cc:dd:ee:04",
        "0a:0b:0c:0d:0e:005",
        "a:b:c:d:e:f",
        &format!("aa:bb:cc:dd:ee:{}", "0".repeat(2000)),
    ] {
        let e = b
            .dhcp_leases_push(push("t", vec![l(bad, 4)]))
            .expect_err(bad);
        assert!(format!("{e:?}").contains("leases[0].mac"), "{bad}: {e:?}");
    }
    assert!(stored(&n, "t").is_none());
}

// REQ: API-010, FLT-006 (ADR-248) — an address no client has (loopback, unspecified, multicast,
// broadcast) or a MAC no device has (all zero, multicast) is left out of the set, not stored.
#[tokio::test]
async fn api_010_dhcp_push_leaves_out_what_no_device_has() {
    let (n, b) = backend();
    let done = b
        .dhcp_leases_push(push(
            "s",
            vec![
                lease("aa:bb:cc:dd:ee:01", "127.0.0.1", Some("loop"), 0),
                lease("aa:bb:cc:dd:ee:02", "0.0.0.0", Some("any"), 0),
                lease("aa:bb:cc:dd:ee:03", "224.0.0.251", Some("mcast"), 0),
                lease("aa:bb:cc:dd:ee:04", "255.255.255.255", Some("bcast"), 0),
                lease("00:00:00:00:00:00", "192.168.1.5", Some("zero"), 0),
                lease("01:00:5e:00:00:fb", "192.168.1.6", Some("mcastmac"), 0),
                lease("aa:bb:cc:dd:ee:07", "192.168.1.7", Some("fine"), 0),
            ],
        ))
        .unwrap();
    assert_eq!(done.accepted, 1);
    let kept = stored(&n, "s").unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].2.as_deref(), Some("fine"));
}

// REQ: API-010 (ADR-248) — a host name is plain text: control characters and the invisible
// format characters that reorder or hide text (bidi overrides, zero-width marks) are refused.
#[tokio::test]
async fn api_010_dhcp_push_refuses_format_characters_in_a_host_name() {
    let (n, b) = backend();
    for name in [
        "a\u{202e}b",
        "a\u{200b}b",
        "a\u{2066}b",
        "\u{feff}a",
        "a\u{200f}",
    ] {
        let e = b
            .dhcp_leases_push(push(
                "s",
                vec![lease("aa:bb:cc:dd:ee:01", "10.0.0.1", Some(name), 0)],
            ))
            .expect_err(name);
        assert!(format!("{e:?}").contains("hostname"), "{name:?}: {e:?}");
    }
    assert!(stored(&n, "s").is_none());
    b.dhcp_leases_push(push(
        "s",
        vec![lease("aa:bb:cc:dd:ee:01", "10.0.0.1", Some("büro-tv"), 0)],
    ))
    .expect("letters outside ASCII are fine");
}

// REQ: API-010, FLT-006 (ADR-248) — the answer says whether the source identifies devices (it is
// listed in `[clients] dhcp_push_sources`) and whether the set changed (the same list again is not
// a change), and counts what was left out.
#[tokio::test]
async fn api_010_dhcp_push_says_whether_the_source_identifies_and_whether_it_changed() {
    let mut cfg = wayline_config::Config::default();
    cfg.clients.dhcp_push_sources = vec!["listed".to_owned()];
    let n = Node::new(cfg);
    let b = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    let first = b
        .dhcp_leases_push(push("listed", vec![ok(1), ok(2)]))
        .unwrap();
    assert!(first.identifies && first.changed, "{first:?}");
    let again = b
        .dhcp_leases_push(push("listed", vec![ok(1), ok(2)]))
        .unwrap();
    assert!(again.identifies && !again.changed, "{again:?}");
    let other = b.dhcp_leases_push(push("listed", vec![ok(1)])).unwrap();
    assert!(other.changed);
    let unlisted = b.dhcp_leases_push(push("other", vec![ok(3)])).unwrap();
    assert!(!unlisted.identifies && unlisted.changed, "{unlisted:?}");
    let now = b.now_unix_seconds();
    let counted = b
        .dhcp_leases_push(push(
            "other",
            vec![
                lease("aa:bb:cc:dd:ee:04", "10.0.0.4", Some("h"), now - 1),
                lease("aa:bb:cc:dd:ee:05", "0.0.0.0", Some("h"), 0),
                lease("aa:bb:cc:dd:ee:06", "10.0.0.6", Some("h"), 0),
            ],
        ))
        .unwrap();
    assert_eq!(
        (
            counted.accepted,
            counted.skipped_expired,
            counted.skipped_unusable
        ),
        (1, 1, 1)
    );
    // A listing that arrives with a reload applies to the next push.
    let mut cfg = (**n.src.config.load()).clone();
    cfg.clients.dhcp_push_sources.push("other".to_owned());
    n.src.config.store(std::sync::Arc::new(cfg));
    assert!(
        b.dhcp_leases_push(push("other", vec![ok(3)]))
            .unwrap()
            .identifies
    );
}

// REQ: API-010, FLT-006 (ADR-248) — the answer reports what will really happen: with
// `[clients] router_macs` off no MAC identifies a device, so a listed source says `identifies:
// false` too.
#[tokio::test]
async fn api_010_dhcp_push_identifies_is_false_while_router_macs_is_off() {
    let mut cfg = wayline_config::Config::default();
    cfg.clients.dhcp_push_sources = vec!["listed".to_owned()];
    cfg.clients.router_macs = false;
    let n = Node::new(cfg);
    let b = super::ApiBackend {
        src: std::sync::Arc::clone(&n.src),
    };
    let off = b.dhcp_leases_push(push("listed", vec![ok(1)])).unwrap();
    assert!(!off.identifies, "{off:?}");
    // Switching it on with a reload applies to the next push.
    let mut cfg = (**n.src.config.load()).clone();
    cfg.clients.router_macs = true;
    n.src.config.store(std::sync::Arc::new(cfg));
    let on = b.dhcp_leases_push(push("listed", vec![ok(1)])).unwrap();
    assert!(on.identifies, "{on:?}");
}
