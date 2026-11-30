//! REQ: CLU-001, CLU-004 — the places of the cluster port's connections without a member
//! certificate, as data: which place ends when a pool is full, and the pools' bookkeeping under
//! races. No sockets, no clock.

use std::net::IpAddr;

use super::*;

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

fn group(s: &str) -> Group {
    Group::of(ip(s))
}

fn seat(id: u64, g: &str, born: u64) -> Seat {
    Seat {
        id,
        group: group(g),
        born,
        closing: false,
    }
}

/// [`choose`] on `seats`, with what they hold counted from them (a pool keeps these counts as its
/// places come and go; the [`Admission`] tests check that they match).
fn pick(seats: &[Seat], group: Group, max: usize, per_group: usize) -> Decision {
    let mut held = Held::default();
    for s in seats {
        held.places += 1;
        held.closing += usize::from(s.closing);
        *held.by_group.entry(s.group).or_insert(0) += 1;
    }
    choose(seats.iter().copied(), &held, group, max, per_group)
}

/// REQ: CLU-001 — an IPv4 address is one group, an IPv4-mapped IPv6 address counts as its IPv4
/// address, and IPv6 addresses group by /64.
#[test]
fn clu_001_connections_count_per_address_group() {
    assert_eq!(group("192.0.2.9"), group("::ffff:192.0.2.9"));
    assert_ne!(group("192.0.2.9"), group("192.0.2.10"));
    assert_eq!(
        group("2001:db8:1:2::1"),
        group("2001:db8:1:2:aaaa:bbbb:cccc:dddd")
    );
    assert_ne!(group("2001:db8:1:2::1"), group("2001:db8:1:3::1"));
    assert_ne!(group("::1"), group("127.0.0.1"));
}

/// REQ: CLU-001 — below both limits a new connection gets a place, and nothing ends.
#[test]
fn clu_001_a_pool_with_room_takes_a_new_connection() {
    let seats = [seat(1, "10.0.0.1", 1), seat(2, "10.0.0.2", 2)];
    assert_eq!(pick(&seats, group("10.0.0.1"), 3, 2), Decision::Room);
    assert_eq!(pick(&[], group("10.0.0.1"), 1, 1), Decision::Room);
}

/// REQ: CLU-001 — the per-address check comes first: an address group at its share ends its own
/// oldest place, even while the pool has room, and even when another group holds older places.
#[test]
fn clu_001_an_address_at_its_share_ends_its_own_oldest_place() {
    let seats = [
        seat(1, "10.0.0.9", 1),
        seat(2, "10.0.0.1", 4),
        seat(3, "10.0.0.1", 2),
        seat(4, "10.0.0.1", 3),
    ];
    assert_eq!(pick(&seats, group("10.0.0.1"), 100, 3), Decision::End(3));
}

/// REQ: CLU-001 — when the pool is full, a place of the address group that holds the most places
/// ends, the oldest of that group's; a single place from another address outlives them, however
/// old it is. In turn: the heaviest group's oldest, until the weights tie and the oldest goes.
#[test]
fn clu_001_the_address_holding_the_most_places_ends_first_then_the_oldest() {
    let mut seats = vec![
        seat(1, "10.0.0.1", 1),
        seat(2, "10.0.0.2", 5),
        seat(3, "10.0.0.2", 3),
        seat(4, "10.0.0.3", 2),
        seat(5, "10.0.0.3", 4),
        seat(6, "10.0.0.3", 6),
    ];
    // 10.0.0.3 holds 3, 10.0.0.2 2, 10.0.0.1 one: 10.0.0.3's oldest, though 10.0.0.1's is older.
    // Then 10.0.0.2 and 10.0.0.3 hold two each: the older of their oldest (10.0.0.2's, born 3).
    // Then 10.0.0.3 holds two: its oldest (born 4). Then one each: the oldest, 10.0.0.1's.
    for want in [4, 3, 5, 1] {
        assert_eq!(
            pick(&seats, group("10.0.0.9"), seats.len(), 8),
            Decision::End(want)
        );
        seats.retain(|s| s.id != want);
    }
}

/// REQ: CLU-001, CLU-004 — in the TLS pool, a newcomer (a node joining or a member reconnecting,
/// before its `ClientHello` is read) outlives the older places of addresses that hold more: with
/// the pool full of places from five other addresses, 1,000 more arrivals from them never end it.
#[test]
fn clu_001_a_newcomer_in_its_handshake_outlives_older_places_of_heavier_addresses() {
    let a = Admission::new((256, 64), (64, 16));
    let mut others: Vec<Place> = Vec::new();
    let arrive = |n: u64, others: &mut Vec<Place>| {
        let from = ip(&format!("127.0.0.{}", 2 + n % 5));
        others.push(a.enter(from, n).unwrap());
        others.retain(|p| !p.signal().is_closing());
    };
    for n in 0..256 {
        arrive(n, &mut others);
    }
    assert_eq!(a.held(), (256, 0), "full");
    let newcomer = a.enter(ip("127.0.0.1"), 256).unwrap();
    for n in 257..1_257 {
        arrive(n, &mut others);
        assert!(!newcomer.signal().is_closing(), "at {n}");
    }
    assert_eq!(a.held(), (256, 0));
}

/// REQ: CLU-001 — in the unauthenticated pool a newcomer (say a node joining, between the end of
/// its handshake and its request, or while its answer is made) outlives the older places of
/// addresses that hold more, whether those made a request or not: with the pool full of places
/// from five other addresses, 1,000 more arrivals from them never end it.
#[test]
fn clu_001_a_newcomer_after_tls_outlives_older_places_of_heavier_addresses() {
    let a = Admission::new((256, 32), (64, 16));
    let mut others: Vec<Place> = Vec::new();
    let arrive = |n: u64, others: &mut Vec<Place>| {
        let from = ip(&format!("127.0.0.{}", 2 + n % 5));
        let place = a.enter(from, n).unwrap().promote().unwrap();
        others.push(place);
        others.retain(|p| !p.signal().is_closing());
    };
    for n in 0..64 {
        arrive(n, &mut others);
    }
    assert_eq!(a.held(), (0, 64), "full");
    let newcomer = a.enter(ip("127.0.0.1"), 64).unwrap().promote().unwrap();
    for n in 65..1_065 {
        arrive(n, &mut others);
        assert!(!newcomer.signal().is_closing(), "at {n}");
    }
    assert_eq!(a.held(), (0, 64));
}

/// REQ: CLU-001 — between address groups that hold as many places, the oldest place ends.
#[test]
fn clu_001_ties_end_the_oldest_place() {
    let seats = [
        seat(1, "10.0.0.1", 7),
        seat(2, "10.0.0.2", 3),
        seat(3, "10.0.0.3", 9),
    ];
    assert_eq!(pick(&seats, group("10.0.0.4"), 3, 8), Decision::End(2));
}

/// REQ: CLU-001, CLU-004 — a place told to close holds its place until its socket is closed, so it
/// counts toward both limits, but it is never chosen again; when every place that could make room
/// is closing, or as many places as the pool holds are closing, the new connection is closed.
#[test]
fn clu_001_closing_places_count_but_are_not_chosen_again() {
    let mut seats = vec![seat(1, "10.0.0.1", 1), seat(2, "10.0.0.2", 2)];
    seats[0].closing = true;
    assert_eq!(pick(&seats, group("10.0.0.3"), 2, 8), Decision::End(2));
    assert_eq!(pick(&seats, group("10.0.0.1"), 8, 1), Decision::Full);
    seats[1].closing = true;
    assert_eq!(pick(&seats, group("10.0.0.3"), 2, 8), Decision::Full);
    assert_eq!(
        pick(&seats, group("10.0.0.3"), 3, 8),
        Decision::Room,
        "room under the limit while fewer places than the pool holds are closing"
    );
}

/// REQ: CLU-001 — through [`Admission`]: a full TLS pool tells its victim to close, which keeps its
/// place until its guard is dropped; a place told to close can't move on to the unauthenticated
/// pool, and its own guard gives its TLS place back exactly once; a moved place's old guard frees
/// nothing; a member's place given back after its handshake leaves both pools as they were.
#[test]
fn clu_001_a_close_racing_a_move_neither_leaks_nor_frees_a_place_twice() {
    let a = Admission::new((2, 2), (1, 1));
    let first = a.enter(ip("10.0.0.1"), 1).unwrap();
    let second = a.enter(ip("10.0.0.2"), 2).unwrap();
    let third = a.enter(ip("10.0.0.3"), 3).unwrap();
    assert!(first.signal().is_closing(), "the oldest (weights tie)");
    assert!(!second.signal().is_closing() && !third.signal().is_closing());
    assert_eq!(a.held(), (3, 0), "the closing one keeps its place");
    // Its handshake ends just as it is told to close: it doesn't move on, and keeps its TLS
    // place until its guard (dropped after its socket) gives it back.
    let first = first.promote().unwrap_err();
    assert_eq!(a.held(), (3, 0));
    drop(first);
    assert_eq!(a.held(), (2, 0), "its own guard gave its TLS place back");
    let moved = second.promote().unwrap();
    assert_eq!(a.held(), (1, 1));
    // The unauthenticated pool holds one: the next one moving in closes the first.
    let next = third.promote().unwrap();
    assert!(moved.signal().is_closing());
    assert_eq!(a.held(), (0, 2));
    drop(moved);
    assert_eq!(a.held(), (0, 1));
    drop(next);
    assert_eq!(a.held(), (0, 0));
    // A member gives its TLS place back after its handshake and holds none.
    let member = a.enter(ip("10.0.0.4"), 4).unwrap();
    drop(member);
    assert_eq!(a.held(), (0, 0));
}

/// REQ: CLU-001, CLU-004 — connections from eleven other addresses, each new one closing an older
/// one, fill both pools (eleven addresses' shares are more than either pool holds, so the whole
/// pool's rule decides, not only the per-address one) and never close the connections of another
/// address, neither its place in the TLS pool nor its place in the unauthenticated pool: the other
/// addresses hold the most places. The other connections that are told to close close at once
/// here.
#[test]
fn clu_001_many_connections_from_other_addresses_end_only_their_own_places() {
    let a = Admission::new((256, 32), (64, 16));
    let mine_tls = a.enter(ip("127.0.0.1"), 0).unwrap();
    let mine = a.enter(ip("127.0.0.1"), 1).unwrap().promote().unwrap();
    let mut others: Vec<Place> = Vec::new();
    let (mut tls_full, mut unauthenticated_full) = (false, false);
    for n in 0..20_000u64 {
        let from = ip(&format!("127.0.0.{}", 2 + n % 11));
        let Some(p) = a.enter(from, 2 + n) else {
            panic!("a new connection was turned away at {n}");
        };
        // Every other one stays in the TLS pool; the rest finish their handshake without a member
        // certificate and move to the unauthenticated pool.
        let p = if n.is_multiple_of(2) {
            p
        } else {
            match p.promote() {
                Ok(moved) => moved,
                Err(_) => continue,
            }
        };
        others.push(p);
        let (tls, unauthenticated) = a.held();
        tls_full |= tls >= 256;
        unauthenticated_full |= unauthenticated >= 64;
        others.retain(|p| !p.signal().is_closing());
        assert!(!mine_tls.signal().is_closing(), "at {n}");
        assert!(!mine.signal().is_closing(), "at {n}");
        let (tls, unauthenticated) = a.held();
        assert!(
            tls <= 256 && unauthenticated <= 64,
            "{tls} {unauthenticated} at {n}"
        );
    }
    assert!(tls_full && unauthenticated_full, "both pools were full");
    drop((others, mine, mine_tls));
    assert_eq!(a.held(), (0, 0));
}

/// REQ: CLU-001 — many threads entering, moving and leaving at once leave both pools empty, and
/// never hold more places than the limits allow (closing ones included, at most twice that).
#[test]
fn clu_001_places_are_given_back_under_concurrent_churn() {
    let a = Admission::new((16, 4), (8, 2));
    std::thread::scope(|s| {
        for t in 0..8u64 {
            let a = &a;
            s.spawn(move || {
                let mut held = Vec::new();
                for n in 0..2_000u64 {
                    let Some(p) = a.enter(ip(&format!("10.0.0.{}", 1 + (n + t) % 5)), n) else {
                        continue;
                    };
                    match n % 3 {
                        0 => held.push(p),
                        1 => {
                            if let Ok(m) = p.promote() {
                                held.push(m);
                            }
                        }
                        _ => drop(p),
                    }
                    held.retain(|p: &Place| !p.signal().is_closing());
                    if held.len() > 4 {
                        held.remove(0);
                    }
                    let (tls, unauthenticated) = a.held();
                    assert!(
                        tls <= 32 && unauthenticated <= 16,
                        "{tls} {unauthenticated}"
                    );
                }
            });
        }
    });
    assert_eq!(a.held(), (0, 0));
}

/// REQ: CLU-001 — a connection waiting on its place's signal wakes when it is told to close, and
/// one that looks after it was told finds out at once.
#[tokio::test]
async fn clu_001_a_place_told_to_close_wakes_its_connection() {
    let a = Admission::new((1, 1), (1, 1));
    let old = a.enter(ip("10.0.0.1"), 1).unwrap();
    let waiting = tokio::spawn(async move {
        old.signal().closed().await;
        old
    });
    tokio::task::yield_now().await;
    let _new = a.enter(ip("10.0.0.1"), 2).unwrap();
    let old = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
        .await
        .expect("woken")
        .unwrap();
    old.signal().closed().await;
    assert!(old.signal().is_closing());
}
