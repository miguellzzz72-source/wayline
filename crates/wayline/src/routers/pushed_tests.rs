// REQ: T8.2, API-010, FLT-006, CLU-002 (ADR-248) — the sets DHCP servers on other hosts push: how
// they are kept (replace, clear, expire, stale), how they take part in the leases view (the fixed
// order, names only for a source the admin did not list, identification for one that is), and how
// they travel in `devices.names`. Time is injected (monotonic instants); the task test is the
// only one that waits, and only for the task's own 5 second check. All values made up.

use std::time::Instant;

use super::pushed::{MAX_ENTRIES, MAX_SOURCES, PUSH_TTL, Refused, Row};
use super::*;
use crate::devices::{Names, PeerMacs, eligible, router_bindings};

fn ip(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, n)
}

fn mac(n: u8) -> String {
    format!("aa:bb:cc:00:00:{n:02x}")
}

/// A device: MAC tail, address tail, host name.
fn dev(m: u8, last: u8, host: &str) -> Device {
    (mac(m), ip(last), Some(host.to_owned()))
}

fn row(d: Device) -> Row {
    Row {
        device: d,
        until: None,
    }
}

fn rows(d: Vec<Device>) -> Vec<Row> {
    d.into_iter().map(row).collect()
}

/// The view of `routers` and the pushed sets in `p` at `now`, with the sources `trusted` listed
/// and the routers in `stale` silent: the leases, and the addresses a pushed set won.
fn view_of(
    routers: &HashMap<String, Polled>,
    p: &PushedLeases,
    trusted: &[&str],
    stale: &[&str],
    now: Instant,
) -> (Leases, HashSet<Ipv4Addr>) {
    let trusted: Vec<String> = trusted.iter().map(|s| (*s).to_owned()).collect();
    let pushed = pushed_parts(&p.snapshot(), &trusted, now);
    let stale: HashSet<String> = stale.iter().map(|s| (*s).to_owned()).collect();
    let view = ArcSwap::from_pointee(Leases::new());
    let won = rebuild(routers, &pushed, &view, &stale);
    ((**view.load()).clone(), won)
}

fn name_at(v: &Leases, n: u8) -> Option<&str> {
    v.get(&ip(n)).and_then(|l| l.hostname.as_deref())
}

#[test]
fn api_010_a_push_replaces_the_sources_set_and_an_empty_list_clears_it() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    assert_eq!(
        p.replace("a", rows(vec![dev(1, 1, "old"), dev(2, 2, "two")]), t0),
        Ok(true)
    );
    assert_eq!(p.replace("a", rows(vec![dev(1, 1, "new")]), t0), Ok(true));
    assert_eq!(p.get("a").unwrap().len(), 1);
    let before = p.generation;
    assert_eq!(
        p.replace(
            "a",
            rows(vec![dev(1, 1, "new")]),
            t0 + Duration::from_secs(60)
        ),
        Ok(false),
        "the same list again only moves the clock"
    );
    assert_eq!(p.generation, before, "and asks for no rebuild");
    assert_eq!(p.replace("b", rows(vec![dev(3, 3, "b")]), t0), Ok(true));
    assert_eq!(p.replace("a", vec![], t0), Ok(true));
    assert!(p.get("a").is_none());
    assert!(p.get("b").is_some(), "another source is left alone");
    assert_eq!(p.replace("a", vec![], t0), Ok(false), "nothing to clear");
}

#[test]
fn api_010_a_set_not_pushed_within_an_hour_is_forgotten() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("a", rows(vec![dev(1, 1, "tv")]), t0).unwrap();
    let before = p.generation;
    p.tick(t0 + PUSH_TTL);
    assert!(p.get("a").is_some(), "an hour exactly is still within it");
    p.tick(t0 + PUSH_TTL + Duration::from_secs(1));
    assert!(p.get("a").is_none());
    assert!(p.generation > before, "running out is a change");
    let after = p.generation;
    p.tick(t0 + PUSH_TTL + Duration::from_secs(2));
    assert_eq!(p.generation, after, "and only once");
}

#[test]
fn flt_006_a_set_not_pushed_within_fifteen_minutes_names_but_identifies_nothing() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("x", rows(vec![dev(1, 1, "tv")]), t0).unwrap();
    let (v, _) = view_of(&HashMap::new(), &p, &["x"], &[], t0);
    assert!(eligible(&v[&ip(1)]).is_some(), "fresh: it identifies");
    let g = p.generation;
    p.tick(t0 + Duration::from_secs(STALE_AFTER_S));
    assert_eq!(p.generation, g, "fifteen minutes exactly is still fresh");
    let later = t0 + Duration::from_secs(STALE_AFTER_S + 1);
    p.tick(later);
    assert!(p.generation > g, "going stale is a change");
    let (v, _) = view_of(&HashMap::new(), &p, &["x"], &[], later);
    let l = &v[&ip(1)];
    assert_eq!(
        l.hostname.as_deref(),
        Some("tv"),
        "it still names the address"
    );
    assert!(l.stale && l.unsure && eligible(l).is_none(), "{l:?}");
    // Pushed again, it is fresh.
    p.replace("x", rows(vec![dev(1, 1, "tv")]), later).unwrap();
    let (v, _) = view_of(&HashMap::new(), &p, &["x"], &[], later);
    assert!(eligible(&v[&ip(1)]).is_some());
}

#[test]
fn api_010_a_lease_that_ends_stops_naming_its_address() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    let ends = |d: Device, s: u64| Row {
        device: d,
        until: Some(t0 + Duration::from_secs(s)),
    };
    p.replace(
        "a",
        vec![ends(dev(1, 1, "short"), 60), row(dev(2, 2, "open"))],
        t0,
    )
    .unwrap();
    let g = p.generation;
    p.tick(t0 + Duration::from_secs(59));
    assert_eq!(p.generation, g, "not yet");
    let at = t0 + Duration::from_secs(60);
    p.tick(at);
    assert!(p.generation > g, "an ended lease is a change");
    let (v, _) = view_of(&HashMap::new(), &p, &["a"], &[], at);
    assert_eq!(name_at(&v, 1), None, "the ended lease names nothing");
    assert_eq!(name_at(&v, 2), Some("open"));
    // Another push of the same list brings it back with its new end.
    p.replace(
        "a",
        vec![ends(dev(1, 1, "short"), 600), row(dev(2, 2, "open"))],
        at,
    )
    .unwrap();
    let (v, _) = view_of(&HashMap::new(), &p, &["a"], &[], at);
    assert_eq!(name_at(&v, 1), Some("short"));
}

#[test]
fn api_010_a_push_is_bounded_by_sources_and_by_entries() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    for i in 0..MAX_SOURCES {
        p.replace(&format!("s{i}"), rows(vec![dev(1, 1, "h")]), t0)
            .unwrap();
    }
    assert_eq!(
        p.replace("one-more", rows(vec![dev(1, 1, "h")]), t0),
        Err(Refused::Sources)
    );
    assert!(p.get("one-more").is_none());
    assert_eq!(
        p.replace("s0", rows(vec![dev(2, 2, "h")]), t0),
        Ok(true),
        "a held source replaces"
    );
    // An empty push frees a place; so does a set that ran out.
    p.replace("s1", vec![], t0).unwrap();
    p.replace("one-more", rows(vec![dev(1, 1, "h")]), t0)
        .unwrap();
    let late = t0 + PUSH_TTL + Duration::from_secs(1);
    p.replace("later", rows(vec![dev(1, 1, "h")]), late)
        .unwrap();
    assert_eq!(p.entries(), 1, "the others ran out and no longer count");

    let many = |n: usize| -> Vec<Row> {
        (0..n)
            .map(|i| row(dev(1, u8::try_from(i % 250).unwrap() + 1, "h")))
            .collect()
    };
    let mut p = PushedLeases::default();
    p.replace("a", many(MAX_ENTRIES - 10), t0).unwrap();
    assert_eq!(
        p.replace("b", many(11), t0),
        Err(Refused::Entries {
            elsewhere: MAX_ENTRIES - 10
        })
    );
    p.replace("b", many(10), t0).unwrap();
    assert_eq!(p.entries(), MAX_ENTRIES);
    assert!(
        p.replace("a", many(MAX_ENTRIES - 10), t0).is_ok(),
        "a source's own old set does not count against its new one"
    );
    assert!(p.replace("a", many(MAX_ENTRIES - 9), t0).is_err());
}

#[test]
fn t8_2_reading_the_sets_copies_no_rows_and_a_quiet_tick_asks_for_nothing() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("a", rows(vec![dev(1, 1, "tv"), dev(2, 2, "nas")]), t0)
        .unwrap();
    let (first, second) = (p.snapshot(), p.snapshot());
    assert!(
        std::sync::Arc::ptr_eq(&first[0].1, &second[0].1),
        "the rows are shared, not cloned"
    );
    let g = p.generation;
    for s in 1..5 {
        p.tick(t0 + Duration::from_secs(s));
    }
    assert_eq!(p.generation, g, "nothing changed, nothing to rebuild");
}

#[test]
fn flt_006_a_router_row_wins_an_address_from_a_pushed_one_whatever_its_name() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("x", rows(vec![dev(1, 1, "pushed")]), t0).unwrap();
    for name in ["a", "opnsense", "UniFi", "1gate", "push/x", "unifi", "z"] {
        let routers = HashMap::from([(name.to_owned(), Polled::now(vec![dev(1, 1, "router")]))]);
        for trusted in [&["x"][..], &[]] {
            let (v, won) = view_of(&routers, &p, trusted, &[], t0);
            assert_eq!(name_at(&v, 1), Some("router"), "a router called {name:?}");
            assert!(
                !won.contains(&ip(1)),
                "and the address is not a pushed one's"
            );
        }
    }
}

#[test]
fn flt_006_the_order_of_the_parts_is_fixed() {
    let at = |host: &str| Polled::now(vec![dev(1, 1, host)]);
    let pushed = |host: &str, stale: bool| PushedPart {
        polled: at(host),
        stale,
    };
    let order = |routers: &[(&str, &str)], stale: &[&str], sets: &[(&str, &str, bool)]| {
        let routers: HashMap<String, Polled> = routers
            .iter()
            .map(|(n, h)| ((*n).to_owned(), at(h)))
            .collect();
        let sets: HashMap<String, PushedPart> = sets
            .iter()
            .map(|(n, h, s)| ((*n).to_owned(), pushed(h, *s)))
            .collect();
        let stale: HashSet<String> = stale.iter().map(|s| (*s).to_owned()).collect();
        let view = ArcSwap::from_pointee(Leases::new());
        rebuild(&routers, &sets, &view, &stale);
        view.load()[&ip(1)].hostname.clone().unwrap()
    };
    // Low to high: a stale pushed set, a stale router, a fresh pushed set, a fresh router.
    assert_eq!(
        order(
            &[("r", "stale-router")],
            &["r"],
            &[("p", "stale-set", true)]
        ),
        "stale-router"
    );
    assert_eq!(
        order(
            &[("r", "stale-router")],
            &["r"],
            &[("p", "fresh-set", false)]
        ),
        "fresh-set"
    );
    assert_eq!(
        order(&[("r", "fresh-router")], &[], &[("p", "fresh-set", false)]),
        "fresh-router"
    );
    // Among pushed sets, by name: the later one wins.
    assert_eq!(
        order(&[], &[], &[("a", "from-a", false), ("b", "from-b", false)]),
        "from-b"
    );
    // Among routers, by name, as before.
    assert_eq!(
        order(&[("a", "from-a"), ("b", "from-b")], &[], &[]),
        "from-b"
    );
}

#[test]
fn flt_006_a_router_named_like_a_pushed_source_keeps_its_rows() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("x", rows(vec![dev(2, 2, "pushed")]), t0).unwrap();
    let routers = HashMap::from([("push/x".to_owned(), Polled::now(vec![dev(1, 1, "router")]))]);
    let (v, _) = view_of(&routers, &p, &["x"], &[], t0);
    assert_eq!(name_at(&v, 1), Some("router"), "the router's row stays");
    assert_eq!(name_at(&v, 2), Some("pushed"), "and so does the pushed one");
}

#[test]
fn flt_006_a_source_the_admin_did_not_list_names_devices_and_never_identifies() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace(
        "x",
        rows(vec![
            dev(1, 1, "tv"),
            (mac(2), ip(2), None),
            dev(3, 3, "nas"),
        ]),
        t0,
    )
    .unwrap();
    // A router connects one of the addresses.
    let routers = HashMap::from([("r".to_owned(), Polled::now(vec![dev(9, 3, "router-nas")]))]);

    let (v, won) = view_of(&routers, &p, &[], &[], t0);
    assert_eq!(name_at(&v, 1), Some("tv"), "the name is used");
    assert!(v.get(&ip(2)).is_none(), "a row with no name names nothing");
    assert_eq!(
        name_at(&v, 3),
        Some("router-nas"),
        "a router's row is not taken"
    );
    let l = &v[&ip(1)];
    assert!(
        l.offline && l.mac.is_empty(),
        "carried as a name only: {l:?}"
    );
    assert!(eligible(l).is_none());
    let b = router_bindings(&v, &PeerMacs::default());
    assert_eq!(b.own.len(), 1, "only the router's row binds: {b:?}");
    assert!(b.own.contains_key(&ip(3)) && !b.tombstones.contains(&ip(1)));
    assert_eq!(b.unsure, 0, "and nothing is withheld because of the push");
    assert_eq!(won, HashSet::from([ip(1)]));

    // Listed, the same set binds its MACs (and a row without a name still does).
    let (v, won) = view_of(&routers, &p, &["x"], &[], t0);
    assert_eq!(name_at(&v, 1), Some("tv"));
    let l = &v[&ip(1)];
    assert!(
        !l.offline && eligible(l) == Some([0xaa, 0xbb, 0xcc, 0, 0, 1]),
        "{l:?}"
    );
    let b = router_bindings(&v, &PeerMacs::default());
    assert_eq!(b.own.get(&ip(1)), Some(&[0xaa, 0xbb, 0xcc, 0, 0, 1]));
    assert_eq!(b.own.get(&ip(2)), Some(&[0xaa, 0xbb, 0xcc, 0, 0, 2]));
    assert_eq!(won, HashSet::from([ip(1), ip(2)]));
}

#[test]
fn flt_006_conflicting_macs_make_an_address_unsure_for_a_listed_source_only() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace("x", rows(vec![dev(1, 1, "pushed")]), t0).unwrap();
    let routers = HashMap::from([("r".to_owned(), Polled::now(vec![dev(2, 1, "router")]))]);
    // Listed: the router and the source disagree about who holds the address: nobody is
    // identified there, on either side.
    let (v, _) = view_of(&routers, &p, &["x"], &[], t0);
    assert!(
        v[&ip(1)].unsure && eligible(&v[&ip(1)]).is_none(),
        "{:?}",
        v[&ip(1)]
    );
    // Not listed: its MACs are not looked at, so the router's binding stays sure.
    let (v, _) = view_of(&routers, &p, &[], &[], t0);
    assert!(!v[&ip(1)].unsure, "{:?}", v[&ip(1)]);
    assert!(eligible(&v[&ip(1)]).is_some());
    // One MAC at two addresses of a listed source is shared, as in a router's list.
    let mut q = PushedLeases::default();
    q.replace("x", rows(vec![dev(1, 1, "a"), dev(1, 2, "b")]), t0)
        .unwrap();
    let (v, _) = view_of(&HashMap::new(), &q, &["x"], &[], t0);
    assert!(v[&ip(1)].unsure && v[&ip(2)].unsure);
}

#[test]
fn api_010_the_check_stores_canonical_macs_and_leaves_out_what_no_device_has() {
    use wayline_api::model::DhcpLeaseIn;
    let l = |mac: &str, ip: &str, host: Option<&str>, exp: u64| DhcpLeaseIn {
        mac: mac.into(),
        ip: ip.into(),
        hostname: host.map(str::to_owned),
        expires_unix_seconds: exp,
    };
    let (now, t0) = (1_000_000, Instant::now());
    let c = pushed::check(
        &[
            l("AA-BB-CC-DD-EE-01", "10.0.0.1", Some(" tv "), 0),
            l("aa:bb:cc:dd:ee:02", "10.0.0.2", Some("*"), now + 90),
            l("aa:bb:cc:dd:ee:03", "10.0.0.3", None, now),
            l("aa:bb:cc:dd:ee:04", "127.0.0.1", None, 0),
            l("00:00:00:00:00:00", "10.0.0.5", None, 0),
            l("aa:bb:cc:dd:ee:06", "10.0.0.6", None, u64::MAX),
        ],
        now,
        t0,
    )
    .unwrap();
    assert_eq!((c.skipped_expired, c.skipped_unusable), (1, 2));
    let kept: Vec<_> = c.rows.iter().map(|r| r.device.clone()).collect();
    assert_eq!(
        kept,
        [
            ("aa:bb:cc:dd:ee:01".to_owned(), ip(1), Some("tv".to_owned())),
            ("aa:bb:cc:dd:ee:02".to_owned(), ip(2), None),
            ("aa:bb:cc:dd:ee:06".to_owned(), ip(6), None),
        ]
    );
    assert_eq!(c.rows[1].until, Some(t0 + Duration::from_secs(90)));
    assert_eq!(c.rows[0].until, None);
    assert!(c.rows[2].until.is_none() || c.rows[2].until.is_some_and(|u| u > t0));
    for bad in [
        "+a:bb:cc:dd:ee:01",
        "aa:bb:cc:dd:ee",
        "aa:bb-cc:dd:ee:01",
        "aa.bb.cc.dd.ee.01",
        "gg:bb:cc:dd:ee:01",
    ] {
        assert!(
            pushed::check(&[l(bad, "10.0.0.1", None, 0)], now, t0).is_err(),
            "{bad}"
        );
    }
}

/// REQ: CLU-002, API-010 (ADR-248) — the pushed rows are in this node's `devices.names` answer (so
/// the other members learn the names), marked like a router's.
#[test]
fn clu_002_the_exchange_carries_the_pushed_rows() {
    let src = crate::http::tests::sources();
    let t0 = Instant::now();
    {
        let mut p = src.pipeline.pushed_leases.lock().unwrap();
        p.replace("x", rows(vec![dev(1, 1, "tv"), dev(2, 2, "nas")]), t0)
            .unwrap();
    }
    let pushed = pushed_parts(
        &src.pipeline.pushed_leases.lock().unwrap().snapshot(),
        &["x".to_owned()],
        t0,
    );
    rebuild_view(
        &src,
        &HashMap::new(),
        &pushed,
        &src.pipeline.router_leases,
        &HashSet::new(),
    );
    let names: Names =
        serde_json::from_slice(&crate::devices::own(&src.pipeline).unwrap()).unwrap();
    assert!(names.vetted);
    assert_eq!(names.routers[&ip(1)].hostname.as_deref(), Some("tv"));
    assert_eq!(names.routers[&ip(2)].mac, mac(2));
    assert_eq!(
        *src.pipeline.pushed_leases.lock().unwrap().won(),
        HashSet::from([ip(1), ip(2)]),
        "the pipeline knows which addresses are pushed ones"
    );
}

/// REQ: CLU-002, T8.2 (ADR-207, ADR-248) — when the answer has to be trimmed to the cluster frame,
/// a router's rows (with their names) stay and the pushed rows give way, even when the pushed ones
/// have the lower addresses; without the pushed set's addresses (how the answer was made before)
/// the router's names are what is lost.
#[test]
fn clu_002_pushed_rows_give_way_to_a_routers_in_a_full_exchange() {
    let t0 = Instant::now();
    let long = |c: char| c.to_string().repeat(253);
    // Three sources at the cap in all (2,048 rows, longest names), low addresses.
    let mut p = PushedLeases::default();
    let per = MAX_ENTRIES / 3;
    for (k, source) in ["a", "b", "c"].into_iter().enumerate() {
        let set: Vec<Device> = (0..per)
            .map(|i| {
                (
                    format!("aa:bb:cc:{:02x}:{:02x}:{:02x}", k + 1, i / 256, i % 256),
                    Ipv4Addr::new(
                        10,
                        u8::try_from(k).unwrap(),
                        u8::try_from(i / 250).unwrap(),
                        u8::try_from(i % 250 + 1).unwrap(),
                    ),
                    Some(long(char::from(b'a' + u8::try_from(k).unwrap()))),
                )
            })
            .collect();
        p.replace(source, rows(set), t0).unwrap();
    }
    // One router with 1,500 rows, named, at higher addresses.
    let router: Seen = (0..1500u32)
        .map(|i| {
            (
                format!("aa:bb:cc:02:{:02x}:{:02x}", (i >> 8) & 0xff, i & 0xff),
                Ipv4Addr::new(
                    192,
                    168,
                    u8::try_from(i / 250).unwrap(),
                    u8::try_from(i % 250 + 1).unwrap(),
                ),
                Some(long('r')),
            )
        })
        .collect();
    let routers = HashMap::from([("udm".to_owned(), Polled::now(router.clone()))]);
    let (v, won) = view_of(&routers, &p, &["a", "b", "c"], &[], t0);
    assert_eq!(v.len(), 1500 + per * 3);
    let limit = crate::devices::MAX_OWN_FRAME;
    let router_names = |raw: &[u8]| -> usize {
        let n: Names = serde_json::from_slice(raw).unwrap();
        router
            .iter()
            .filter(|d| n.routers.get(&d.1).is_some_and(|l| l.hostname.is_some()))
            .count()
    };
    let with = crate::devices::encode_own(v.clone(), Leases::new(), &won, limit).unwrap();
    assert!(with.len() <= limit);
    assert_eq!(router_names(&with), 1500, "every router row keeps its name");
    let n: Names = serde_json::from_slice(&with).unwrap();
    assert!(
        router.iter().all(|d| n.routers.contains_key(&d.1)),
        "and its place"
    );
    let without = crate::devices::encode_own(v, Leases::new(), &HashSet::new(), limit).unwrap();
    assert!(
        router_names(&without) < 1500,
        "before: pushed rows at lower addresses took the names ({})",
        router_names(&without)
    );
}

/// Waits (at most 40 seconds) until `ok`.
async fn wait_for(what: &str, ok: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(40);
    while !ok() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// REQ: T8.2, FLT-006 (ADR-248) — the task folds a push with no `[[router]]` configured, and a
/// reload that lists the source changes what the held set does (names only, then identification)
/// without a new push; a reload does not forget the set. The only test that waits: for the task's
/// own 5 second check.
#[tokio::test]
async fn t8_2_the_task_folds_pushes_with_no_router_and_follows_the_listed_sources() {
    let src = Arc::new(crate::http::tests::sources());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run(
        Arc::clone(&src),
        Arc::clone(&src.pipeline.router_leases),
        stop_rx,
        false,
    ));
    let leases = &src.pipeline.router_leases;
    src.pipeline
        .pushed_leases
        .lock()
        .unwrap()
        .replace("x", rows(vec![dev(1, 1, "tv")]), Instant::now())
        .unwrap();
    wait_for("a push to show with no router", || {
        leases.load().contains_key(&ip(1))
    })
    .await;
    let l = leases.load()[&ip(1)].clone();
    assert!(
        l.offline && l.mac.is_empty(),
        "not listed: names only: {l:?}"
    );

    // A reload that lists the source.
    let mut cfg = (**src.config.load()).clone();
    cfg.clients.dhcp_push_sources = vec!["x".to_owned()];
    src.config.store(Arc::new(cfg));
    wait_for("the listed source to identify", || {
        leases
            .load()
            .get(&ip(1))
            .is_some_and(|l| eligible(l).is_some())
    })
    .await;
    assert_eq!(leases.load()[&ip(1)].mac, mac(1));
    assert_eq!(
        src.pipeline
            .pushed_leases
            .lock()
            .unwrap()
            .get("x")
            .unwrap()
            .len(),
        1,
        "the reload kept the set"
    );
    // And a reload that unlists it again.
    let mut cfg = (**src.config.load()).clone();
    cfg.clients.dhcp_push_sources.clear();
    src.config.store(Arc::new(cfg));
    wait_for("the unlisted source to stop identifying", || {
        leases.load().get(&ip(1)).is_some_and(|l| l.offline)
    })
    .await;
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}
