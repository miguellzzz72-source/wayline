// REQ: T8.2 (issue 150) — `dhcp_leases_push` checks what a DHCP server pushes (source, count,
// address, MAC, host name), leaves out ended leases, and keeps the rest per source. The router
// task folds the set into the view later, so these read what was stored. All values made up.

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
    n.src
        .pipeline
        .pushed_leases
        .lock()
        .unwrap()
        .get(source)
        .cloned()
}

#[tokio::test]
async fn dhcp_lease_push_refuses_bad_input_and_stores_nothing() {
    let (n, b) = backend();
    let long_host = "a".repeat(254);
    let too_many: Vec<_> = (0..4097).map(|_| ok(1)).collect();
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
async fn dhcp_lease_push_keeps_live_leases_and_counts_ended_ones() {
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
async fn dhcp_lease_push_replaces_a_source_and_an_empty_list_clears_it() {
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
