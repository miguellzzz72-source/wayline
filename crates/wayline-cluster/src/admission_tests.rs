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

fn seat(id: u64, g: &str, progress: Progress, born: u64) -> Seat {
    Seat {
        id,
        group: group(g),
        progress,
        born,
        closing: false,
    }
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
    let seats = [
        seat(1, "10.0.0.1", Progress::NoHello, 1),
        seat(2, "10.0.0.2", Progress::Served, 2),
    ];
    assert_eq!(choose(&seats, group("10.0.0.1"), 3, 2), Decision::Room);
    assert_eq!(choose(&[], group("10.0.0.1"), 1, 1), Decision::Room);
}

/// REQ: CLU-001 — the per-address check comes first: an address group at its share ends one of
/// its own places (the least progress, then the oldest), even while the pool has room, and even
/// when another group holds places with less progress.
#[test]
fn clu_001_an_address_at_its_share_ends_its_own_place_with_the_least_progress() {
    let seats = [
        seat(1, "10.0.0.9", Progress::NoHello, 1),
        seat(2, "10.0.0.1", Progress::Served, 2),
        seat(3, "10.0.0.1", Progress::InTls, 3),
        seat(4, "10.0.0.1", Progress::InTls, 4),
    ];
    assert_eq!(choose(&seats, group("10.0.0.1"), 100, 3), Decision::End(3));
    let served = [
        seat(1, "10.0.0.1", Progress::Served, 5),
        seat(2, "10.0.0.1", Progress::Served, 4),
    ];
    assert_eq!(choose(&served, group("10.0.0.1"), 100, 2), Decision::End(2));
}

/// REQ: CLU-001 — a full pool ends a place with the least progress first: no whole `ClientHello`,
/// then a TLS handshake under way, then no whole request, then a connection that made one (every
/// tier in turn, each from a group of its own).
#[test]
fn clu_001_a_full_pool_ends_a_place_with_the_least_progress_first() {
    let mut seats = vec![
        seat(1, "10.0.0.4", Progress::Served, 1),
        seat(2, "10.0.0.3", Progress::NoRequest, 2),
        seat(3, "10.0.0.2", Progress::InTls, 3),
        seat(4, "10.0.0.1", Progress::NoHello, 4),
    ];
    for want in [4, 3, 2, 1] {
        assert_eq!(
            choose(&seats, group("10.0.0.9"), seats.len(), 8),
            Decision::End(want)
        );
        seats.retain(|s| s.id != want);
    }
}

/// REQ: CLU-001 — among the places with the least progress, the one of the address group that
/// holds the most places in the pool ends (places of any progress count toward that), and in that
/// group the oldest; a single connection from another address outlives them.
#[test]
fn clu_001_among_equal_progress_the_address_holding_the_most_places_ends_first() {
    let seats = [
        seat(1, "10.0.0.1", Progress::NoRequest, 1),
        seat(2, "10.0.0.2", Progress::NoRequest, 5),
        seat(3, "10.0.0.2", Progress::NoRequest, 3),
        seat(4, "10.0.0.3", Progress::NoRequest, 2),
        seat(5, "10.0.0.3", Progress::Served, 4),
        seat(6, "10.0.0.3", Progress::Served, 6),
    ];
    // 10.0.0.3 holds 3 places, 10.0.0.2 holds 2, 10.0.0.1 one: 10.0.0.3's only place at the
    // least progress ends, though 10.0.0.1's is older.
    assert_eq!(choose(&seats, group("10.0.0.9"), 6, 8), Decision::End(4));
    let seats = [
        seat(1, "10.0.0.1", Progress::NoRequest, 1),
        seat(2, "10.0.0.2", Progress::NoRequest, 5),
        seat(3, "10.0.0.2", Progress::NoRequest, 3),
    ];
    assert_eq!(choose(&seats, group("10.0.0.9"), 3, 8), Decision::End(3));
}

/// REQ: CLU-001 — between address groups that hold as many places, the oldest place with the
/// least progress ends.
#[test]
fn clu_001_ties_end_the_oldest_place() {
    let seats = [
        seat(1, "10.0.0.1", Progress::InTls, 7),
        seat(2, "10.0.0.2", Progress::InTls, 3),
        seat(3, "10.0.0.3", Progress::InTls, 9),
    ];
    assert_eq!(choose(&seats, group("10.0.0.4"), 3, 8), Decision::End(2));
}

/// REQ: CLU-001, CLU-004 — a place told to close holds its place until its socket is closed, so it
/// counts toward both limits, but it is never chosen again; when every place that could make room
/// is closing, or as many places as the pool holds are closing, the new connection is closed.
#[test]
fn clu_001_closing_places_count_but_are_not_chosen_again() {
    let mut seats = vec![
        seat(1, "10.0.0.1", Progress::NoHello, 1),
        seat(2, "10.0.0.2", Progress::Served, 2),
    ];
    seats[0].closing = true;
    assert_eq!(choose(&seats, group("10.0.0.3"), 2, 8), Decision::End(2));
    assert_eq!(choose(&seats, group("10.0.0.1"), 8, 1), Decision::Full);
    seats[1].closing = true;
    assert_eq!(choose(&seats, group("10.0.0.3"), 2, 8), Decision::Full);
    assert_eq!(
        choose(&seats, group("10.0.0.3"), 3, 8),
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
    second.signal().advance(Progress::InTls);
    let third = a.enter(ip("10.0.0.3"), 3).unwrap();
    assert!(
        first.signal().is_closing(),
        "the one with no ClientHello yet"
    );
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
    assert_eq!(moved.signal().progress(), Progress::NoRequest);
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

/// REQ: CLU-001, CLU-004 — a flood from six other addresses, each new connection closing an
/// older one, never closes the only connection of another address: not in the TLS pool (each
/// address ends its own places), not in the unauthenticated pool (the flooding addresses hold the
/// most places). Flood connections that are told to close close at once here.
#[test]
fn clu_001_a_flood_from_other_addresses_ends_only_its_own_places() {
    let a = Admission::new((256, 32), (64, 16));
    let legit_tls = a.enter(ip("127.0.0.1"), 0).unwrap();
    legit_tls.signal().advance(Progress::InTls);
    let legit = a.enter(ip("127.0.0.1"), 1).unwrap().promote().unwrap();
    let mut flood: Vec<Place> = Vec::new();
    for n in 0..20_000u64 {
        let from = ip(&format!("127.0.0.{}", 2 + n % 6));
        let Some(p) = a.enter(from, 2 + n) else {
            panic!("a new connection was turned away at {n}");
        };
        let p = if n.is_multiple_of(2) {
            p
        } else if let Ok(moved) = p.promote() {
            moved
        } else {
            continue;
        };
        flood.push(p);
        flood.retain(|p| !p.signal().is_closing());
        assert!(!legit_tls.signal().is_closing(), "at {n}");
        assert!(!legit.signal().is_closing(), "at {n}");
        let (tls, unauthenticated) = a.held();
        assert!(
            tls <= 256 && unauthenticated <= 64,
            "{tls} {unauthenticated} at {n}"
        );
    }
    drop((flood, legit, legit_tls));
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
