//! REQ: OBS-041 (ADR-225 decision 15) tests: the distinct-clients set of a closed 5-minute slot,
//! built on the telemetry thread from the analytics' per-client table, and never at privacy level
//! 2 and above.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::client_key::ClientKey;
use crate::client_slots::{CLOSE_GRACE_S, MAX_CLOSED};
use crate::clients::{SetBody, flags, parse_section};
use crate::event::{Name, Record};
use crate::last_hour::{MAX_CLIENTS, SLOT_S};
use crate::{Aggregates, Hub, Proto, QueryEvent, Status};

/// A slot number (`1_800_000_000 / 300`): everything below is built from it.
const S0: u64 = 6_000_000;

fn key() -> ClientKey {
    ClientKey::derive(&[9u8; 32])
}

/// Seconds `off` into `slot`.
fn t(slot: u64, off: u64) -> u64 {
    slot * SLOT_S + off
}

fn ip(n: u32) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[10] = 0xff;
    a[11] = 0xff;
    a[12..16].copy_from_slice(&(0x0a00_0000 + n).to_be_bytes());
    a
}

fn event(ts_s: u64, client: [u8; 16]) -> QueryEvent {
    QueryEvent {
        ts_us: ts_s * 1_000_000,
        client_ip: client,
        client_ref: 0,
        group: 0,
        qtype: 1,
        qclass: 1,
        rcode: Some(0),
        status: Status::Forwarded,
        proto: Proto::Udp,
        flags: 0x8180,
        rule: None,
        upstream: 0,
        attempts: 0,
        t_total_us: 100,
        t_upstream_us: 0,
        t_dnssec_us: 0,
        resp_size: 64,
        answers: 1,
    }
}

const NAME: &[u8] = b"\x01a\x07example\x00";

fn record(ts_s: u64, client: [u8; 16]) -> Record {
    Record::Query(event(ts_s, client), Name::from_wire(NAME))
}

/// An aggregator whose process started at `started_s`.
fn agg(started_s: u64) -> Aggregates {
    let mut a = Aggregates::new();
    a.set_client_slots_start(started_s);
    a
}

/// `n` clients (numbered from `first`) ask once in `slot`, as the analytics get them at `level`.
fn ask(a: &mut Aggregates, level: u8, slot: u64, first: u32, n: u32) {
    for i in 0..n {
        a.record_private(
            &record(t(slot, 20 + u64::from(i % 200)), ip(first + i)),
            level,
        );
    }
}

/// One tick at `now_s` with the key and no drops.
fn tick(a: &mut Aggregates, now_s: u64, level: u8) {
    a.close_client_slots_with(now_s, level, || Some(key()), || 0);
}

/// Ticks every 60 s over `[from_s, to_s]`, as the thread does 25 ms apart: each slot gets its
/// first tick, and each closes at its first tick past the grace.
fn run(a: &mut Aggregates, from_s: u64, to_s: u64, level: u8) {
    let mut now = from_s;
    while now <= to_s {
        tick(a, now, level);
        now += 60;
    }
    tick(a, to_s, level);
}

/// What is closed: slot, estimate, flags.
fn built(a: &Aggregates) -> Vec<(u64, u32, u8)> {
    a.client_slots()
        .closed()
        .map(|c| (c.slot, c.n, parse_section(&c.section).unwrap().flags))
        .collect()
}

fn slots(a: &Aggregates) -> Vec<u64> {
    built(a).into_iter().map(|(s, _, _)| s).collect()
}

// REQ: OBS-041 — a slot closes once it has ended and the grace has passed, with the clients
// that asked in it, counted once each.
#[test]
fn obs_041_a_closed_slot_holds_its_clients() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 3);
    ask(&mut a, 0, S0, 1, 3); // the same three again
    ask(&mut a, 0, S0 + 1, 2, 2);
    run(&mut a, t(S0, 0), t(S0 + 1, 100), 0);
    assert_eq!(
        slots(&a),
        [S0],
        "slot S0 ended 100 s ago, S0 + 1 is still open"
    );
    assert_eq!(built(&a)[0].1, 3);
    run(&mut a, t(S0 + 1, 100), t(S0 + 2, CLOSE_GRACE_S - 1), 0);
    assert_eq!(slots(&a), [S0], "not before the grace has passed");
    tick(&mut a, t(S0 + 2, CLOSE_GRACE_S), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0, 3), (S0 + 1, 2)]
    );
    // The set under it is a valid section of this key, holding the slot's clients.
    let c = a.client_slots().closed().next().unwrap();
    let set = parse_section(&c.section).unwrap();
    assert_eq!(set.kid, key().kid());
    let SetBody::Sketch(s) = set.body else {
        panic!("a sketch")
    };
    let mut expect = crate::clients::Sketch::new();
    for i in 1..=3 {
        expect.insert_hash(key().hash(&ip(i)));
    }
    assert_eq!(*s, expect);
    assert_eq!(c.n, 3);
}

// REQ: OBS-041 — a slot is closed from the analytics' own keys, after the privacy transform and
// the client-ID and workload keys: devices that sent from many addresses are one client.
#[test]
fn obs_041_a_set_is_built_only_after_the_privacy_transform() {
    let hub = Hub::new(1 << 16);
    let device = crate::client_id::key("phone-a");
    hub.switch_client_ids(0, vec![(1, device)]);
    let mut drainer = hub.drainer();
    for i in 0..30u32 {
        // One device (client_ref 1) from 30 transport addresses; two plain hosts.
        let mut e = event(t(S0, 30 + u64::from(i)), ip(100 + i));
        e.client_ref = 1;
        hub.emit_query(&e, NAME);
    }
    hub.emit_query(&event(t(S0, 90), ip(1)), NAME);
    hub.emit_query(&event(t(S0, 91), ip(2)), NAME);
    assert_eq!(hub.drain_once(&mut drainer), 32);
    let mut agg = hub.aggregates();
    agg.set_client_slots_start(t(S0 - 50, 0));
    run(&mut agg, t(S0, 0), t(S0 + 1, 60), 0);
    assert_eq!(
        built(&agg).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0, 3)]
    );
}

// REQ: OBS-041 — the all-zero key (what the analytics hold at privacy level 2 and above) is not a
// client, even when it is reached at level 0.
#[test]
fn obs_041_the_zero_key_is_never_counted() {
    let mut a = agg(t(S0 - 50, 0));
    a.record_private(&record(t(S0, 5), [0u8; 16]), 0);
    run(&mut a, t(S0, 0), t(S0 + 1, 60), 0);
    assert!(
        built(&a).is_empty(),
        "a slot with only the zero key has no clients"
    );
    a.record_private(&record(t(S0 + 1, 5), [0u8; 16]), 0);
    ask(&mut a, 0, S0 + 1, 1, 2);
    run(&mut a, t(S0 + 1, 100), t(S0 + 2, 60), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 1, 2)]
    );
}

// REQ: OBS-041 (ADR-225, `obs_041_no_client_series_at_privacy_2`) — at query-log privacy level 2
// the analytics hold one zero key: 100 clients and 10,000 events leave no set, and not at level 0
// afterwards either (the slot is hidden); the next slot at level 0 is built.
#[test]
fn obs_041_no_client_series_at_privacy_2() {
    let hub = Hub::new(1 << 18);
    hub.set_privacy(2);
    let mut drainer = hub.drainer();
    for i in 0..10_000u64 {
        let c = u32::try_from(i % 100).unwrap();
        hub.emit_query(&event(t(S0, 5 + i % 280), ip(c)), NAME);
        if i % 1_000 == 999 {
            hub.drain_once(&mut drainer);
        }
    }
    hub.drain_once(&mut drainer);
    let mut agg = hub.aggregates();
    agg.set_client_slots_start(t(S0 - 50, 0));
    // The table holds one key: the zero key.
    assert_eq!(agg.last_hour_counts(t(S0, 290)).len(), 1);
    run(&mut agg, t(S0, 0), t(S0 + 1, 100), 2);
    assert!(built(&agg).is_empty(), "no set at level 2");
    assert!(agg.client_slots().closed().next().is_none());
    // The level is lowered 100 s into the next slot: both slots stay out (that one had a tick at
    // level 2), and the one after is built.
    ask(&mut agg, 0, S0 + 1, 1, 5);
    ask(&mut agg, 0, S0 + 2, 1, 5);
    run(&mut agg, t(S0 + 1, 100), t(S0 + 3, 60), 0);
    assert_eq!(
        built(&agg).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 2, 5)]
    );
}

// REQ: OBS-041 — the level is raised: what was closed is dropped (a history of a level the
// operator has since hidden isn't kept), and nothing the writer hasn't taken yet is left to take.
#[test]
fn obs_041_raising_the_level_drops_what_was_closed() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 4);
    run(&mut a, t(S0, 0), t(S0 + 1, 60), 0);
    assert_eq!(slots(&a), [S0]);
    tick(&mut a, t(S0 + 1, 90), 2);
    assert!(built(&a).is_empty(), "the ring is dropped");
    assert!(
        a.client_slots_since(None).is_empty(),
        "nothing is left for the writer"
    );
}

// REQ: OBS-041 — the level goes from 0 to 2 in the middle of a slot: that slot has real keys for
// part of it and the zero key for the rest, and is never built (at either level).
#[test]
fn obs_041_level_0_to_2_in_a_slot_builds_nothing() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 5);
    a.record_private(&record(t(S0, 200), ip(9)), 2);
    run(&mut a, t(S0, 0), t(S0 + 2, 0), 2);
    assert!(built(&a).is_empty(), "closed at level 2: nothing");
    // The level stays 2 for the next slots too, and the ring stays empty.
    ask(&mut a, 2, S0 + 1, 1, 5);
    run(&mut a, t(S0 + 2, 0), t(S0 + 3, 60), 2);
    assert!(built(&a).is_empty(), "still level 2");
    // And once it goes back to 0 the slots of level 2 are not rebuilt from the table.
    run(&mut a, t(S0 + 3, 60), t(S0 + 3, 200), 0);
    assert!(built(&a).is_empty(), "not rebuilt at level 0");
}

// REQ: OBS-041 — the level goes from 2 to 0 in the middle of a slot: the zero key is in that
// slot's table, real keys came after, and the slot is not built; the next one is.
#[test]
fn obs_041_level_2_to_0_in_a_slot_hides_that_slot() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 2, S0, 1, 5); // zero key
    ask(&mut a, 0, S0, 1, 5); // real keys, same slot
    ask(&mut a, 0, S0 + 1, 1, 4);
    run(&mut a, t(S0, 0), t(S0 + 2, 60), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 1, 4)]
    );
}

// REQ: OBS-041 — the level is raised and lowered again with no query between: the thread's tick
// at level 2 hides the slot the clock is in, so the real keys from before are not built.
#[test]
fn obs_041_a_raise_and_a_drop_with_no_query_between_hides_the_slot() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 5);
    tick(&mut a, t(S0, 100), 0);
    tick(&mut a, t(S0, 150), 2); // the level is 2 for one tick, and no query comes
    tick(&mut a, t(S0, 200), 0);
    ask(&mut a, 0, S0 + 1, 1, 3);
    run(&mut a, t(S0, 200), t(S0 + 2, 60), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 1, 3)],
        "slot S0 is hidden, S0 + 1 is built"
    );
    // The same without the tick at level 2: built.
    let mut b = agg(t(S0 - 50, 0));
    ask(&mut b, 0, S0, 1, 5);
    run(&mut b, t(S0, 0), t(S0 + 1, 60), 0);
    assert_eq!(slots(&b), [S0]);
}

// REQ: OBS-041 — a process that starts at level 2 builds nothing in the slot it started in, and
// whatever happens after; one that starts at level 0 after a process that ran at level 2 builds
// its start slot as partial and no slot before it (the table holds those only from the replay).
#[test]
fn obs_041_a_restart_at_level_2_and_a_restart_at_level_0_after_it() {
    // Restart at 2: queries at level 2 in the start slot, the level lowered inside it.
    let mut a = agg(t(S0, 100));
    ask(&mut a, 2, S0, 1, 5);
    tick(&mut a, t(S0, 120), 2);
    ask(&mut a, 0, S0, 10, 5);
    ask(&mut a, 0, S0 + 1, 1, 3);
    run(&mut a, t(S0, 130), t(S0 + 2, 60), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 1, 3)]
    );

    // Restart at 0 after a process at level 2: the query log held no addresses, so the replay
    // adds nothing real; live queries in the start slot give a partial set.
    let mut b = agg(t(S0, 100));
    for i in 0..4u64 {
        // Replayed queries (before the start, last hour): the earlier slots.
        let e = event(t(S0 - 3 + i, 50), ip(40 + u32::try_from(i).unwrap()));
        b.replay_hours(t(S0, 100), &e, &Name::from_wire(NAME));
    }
    ask(&mut b, 0, S0, 1, 3);
    ask(&mut b, 0, S0 + 1, 1, 3);
    run(&mut b, t(S0, 100), t(S0 + 2, 60), 0);
    let got = built(&b);
    assert_eq!(
        got.iter().map(|x| x.0).collect::<Vec<_>>(),
        [S0, S0 + 1],
        "no slot before the start"
    );
    assert_eq!(
        got[0].2 & flags::PARTIAL,
        flags::PARTIAL,
        "the start slot is partial"
    );
    assert_eq!(got[1].2 & flags::PARTIAL, 0, "the next one is whole");
}

// REQ: OBS-041 — the level is raised while the query log is replayed after a start: the
// replayed clients' slots are before the start and never built, and the start slot is hidden.
#[test]
fn obs_041_a_raise_during_the_replay_leaves_every_replayed_slot_out() {
    let mut a = agg(t(S0, 100));
    for i in 0..6u32 {
        let e = event(t(S0 - 6 + u64::from(i), 40), ip(50 + i));
        a.replay_hours(t(S0, 100), &e, &Name::from_wire(NAME));
    }
    tick(&mut a, t(S0, 110), 0);
    tick(&mut a, t(S0, 120), 2); // the level is raised during the replay
    tick(&mut a, t(S0, 130), 0); // and lowered again
    for i in 0..3u32 {
        let e = event(t(S0, 140), ip(60 + i));
        a.replay_hours(t(S0, 150), &e, &Name::from_wire(NAME));
    }
    ask(&mut a, 0, S0 + 1, 1, 2);
    run(&mut a, t(S0, 150), t(S0 + 3, 60), 0);
    assert_eq!(
        built(&a).iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(),
        [(S0 + 1, 2)],
        "the replayed slots and the start slot are out"
    );
}

// REQ: OBS-041 — the start slot is a lower bound and its flag says so; the slot after it isn't.
#[test]
fn obs_041_the_slot_after_a_restart_is_partial() {
    let mut a = agg(t(S0, 150));
    ask(&mut a, 0, S0, 1, 2);
    ask(&mut a, 0, S0 + 1, 1, 2);
    run(&mut a, t(S0, 150), t(S0 + 2, 60), 0);
    let got = built(&a);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].2, flags::PARTIAL);
    assert_eq!(got[1].2, 0);
}

// REQ: OBS-041 — a slot closes without a new event (an idle network), once.
#[test]
fn obs_041_an_idle_slot_still_closes() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 4);
    tick(&mut a, t(S0, 100), 0);
    tick(&mut a, t(S0 + 1, 5), 0);
    assert!(built(&a).is_empty(), "inside the grace");
    tick(&mut a, t(S0 + 1, CLOSE_GRACE_S), 0);
    assert_eq!(slots(&a), [S0]);
    // Hours of silence: nothing new, nothing closed twice.
    for k in 1..40u64 {
        tick(&mut a, t(S0 + 1 + k, 100), 0);
    }
    assert_eq!(slots(&a), [S0]);
}

// REQ: OBS-041 — a slot is counted capped when the table refused a client during it, from a mark
// per slot: a refusal in the slot after it (which comes in before it closes) doesn't erase it,
// and a slot of 3,950 clients with no refusal is never capped.
#[test]
fn obs_041_a_slot_at_the_cap_is_marked() {
    let mut a = agg(t(S0 - 50, 0));
    // Slot S0: the table fills, one more is refused.
    ask(&mut a, 0, S0, 1, u32::try_from(MAX_CLIENTS).unwrap() + 1);
    // Slot S0 + 1: new clients keep being refused (the table is full of the earlier slot's), and
    // a few are known ones.
    ask(&mut a, 0, S0 + 1, 1, 50);
    ask(&mut a, 0, S0 + 1, 9_000, 20);
    run(&mut a, t(S0, 0), t(S0 + 1, 8), 0);
    // S0 + 1 has begun, and its refusals are in the table; S0 hasn't closed (the grace).
    run(&mut a, t(S0 + 1, 8), t(S0 + 2, 60), 0);
    let got = built(&a);
    assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), [S0, S0 + 1]);
    assert_eq!(
        got[0].2 & flags::CAPPED,
        flags::CAPPED,
        "S0: a refusal in it"
    );
    assert_eq!(
        got[1].2 & flags::CAPPED,
        flags::CAPPED,
        "S0 + 1: its own refusals"
    );
    // 4,096 clients (the table's cap): the estimate's standard error is 2.9 %, and 3,700 is more
    // than three of them below it.
    assert!(got[0].1 > 3_700, "{}", got[0].1);

    // 3,950 clients and no refusal: not capped.
    let mut b = agg(t(S0 - 50, 0));
    ask(&mut b, 0, S0, 1, 3_950);
    run(&mut b, t(S0, 0), t(S0 + 1, 60), 0);
    let got = built(&b);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].2 & flags::CAPPED, 0, "no refusal, so not capped");
    assert!(got[0].1 > 3_500 && got[0].1 < 4_400, "{}", got[0].1);

    // A refusal in the next slot, with the first slot still open for its grace, leaves the first
    // slot's mark alone: the first isn't capped, the second is.
    let mut c = agg(t(S0 - 50, 0));
    ask(&mut c, 0, S0, 1, 3_950);
    ask(&mut c, 0, S0 + 1, 10_000, 300); // fills the table and is refused past it
    run(&mut c, t(S0, 0), t(S0 + 2, 60), 0);
    let got = built(&c);
    assert_eq!(got.iter().map(|x| x.0).collect::<Vec<_>>(), [S0, S0 + 1]);
    assert_eq!(got[0].2 & flags::CAPPED, 0, "S0 lost nobody");
    assert_eq!(got[1].2 & flags::CAPPED, flags::CAPPED);
}

// REQ: OBS-041 — a slot in which events were dropped is a lower bound: the drop counter at the
// slot's first tick is compared with the one at its close; drops before the slot don't count; the
// counter is read when a slot starts and when one closes, never per tick.
#[test]
fn obs_041_dropped_events_make_a_slot_lossy() {
    let drops = AtomicU64::new(7);
    let reads = AtomicU64::new(0);
    let tick = |a: &mut Aggregates, now_s: u64| {
        a.close_client_slots_with(
            now_s,
            0,
            || Some(key()),
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                drops.load(Ordering::Relaxed)
            },
        );
    };
    // The process started at the beginning of S0 (so S0 is `partial` too, which is no matter here).
    let mut a = agg(t(S0, 0));
    // Slot S0: no drops during it (7 dropped before it); slot S0 + 1: drops during it.
    ask(&mut a, 0, S0, 1, 3);
    ask(&mut a, 0, S0 + 1, 1, 3);
    ask(&mut a, 0, S0 + 2, 1, 3);
    tick(&mut a, t(S0, 1));
    for k in 0..200 {
        tick(&mut a, t(S0, 2 + k));
    }
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "one read for the slot's start, none per tick"
    );
    tick(&mut a, t(S0 + 1, 1));
    tick(&mut a, t(S0 + 1, CLOSE_GRACE_S)); // closes S0
    drops.store(9, Ordering::Relaxed); // two events dropped inside S0 + 1
    tick(&mut a, t(S0 + 2, 1));
    tick(&mut a, t(S0 + 2, CLOSE_GRACE_S)); // closes S0 + 1
    tick(&mut a, t(S0 + 3, 1));
    tick(&mut a, t(S0 + 3, CLOSE_GRACE_S)); // closes S0 + 2
    let got = built(&a);
    assert_eq!(
        got.iter().map(|x| x.0).collect::<Vec<_>>(),
        [S0, S0 + 1, S0 + 2]
    );
    assert_eq!(got[0].2 & flags::LOSSY, 0, "no drops during S0");
    assert_eq!(got[1].2 & flags::LOSSY, flags::LOSSY, "drops during S0 + 1");
    assert_eq!(got[2].2 & flags::LOSSY, 0, "none during S0 + 2");
    // A slot whose start was never seen (the thread stalled over it) can't be told: a lower bound.
    let mut b = agg(t(S0 - 50, 0));
    ask(&mut b, 0, S0, 1, 3);
    b.close_client_slots_with(t(S0 + 1, 100), 0, || Some(key()), || 0);
    assert_eq!(built(&b)[0].2 & flags::LOSSY, flags::LOSSY);
}

// REQ: OBS-041 — `Hub::dropped_total` sums what every ring dropped, with no allocation of names.
#[test]
fn obs_041_dropped_total_sums_the_rings() {
    let hub = Hub::new(1);
    assert_eq!(hub.dropped_total(), 0);
    // A tiny ring: most of these are dropped.
    for i in 0..200u32 {
        hub.emit_query(&event(t(S0, 5), ip(i)), NAME);
    }
    let by_ring: u64 = hub.ring_stats().iter().map(|(_, _, d)| *d).sum();
    assert!(by_ring > 0);
    assert_eq!(hub.dropped_total(), by_ring);
}

// REQ: OBS-041 — nothing is added per event: folding events closes nothing and reads neither the
// key nor the drop counter; a tick that closes nothing reads neither either.
#[test]
fn obs_041_closing_adds_no_work_per_event() {
    let mut a = agg(t(S0, 0));
    ask(&mut a, 0, S0, 1, 200);
    assert_eq!(a.client_slots().closed().len(), 0);
    let reads = AtomicU64::new(0);
    let keys = AtomicU64::new(0);
    for now in [t(S0, 1), t(S0, 100), t(S0, 200), t(S0, 290)] {
        a.close_client_slots_with(
            now,
            0,
            || {
                keys.fetch_add(1, Ordering::Relaxed);
                Some(key())
            },
            || {
                reads.fetch_add(1, Ordering::Relaxed);
                0
            },
        );
    }
    assert_eq!(
        keys.load(Ordering::Relaxed),
        0,
        "no key read while no slot closes"
    );
    assert_eq!(
        reads.load(Ordering::Relaxed),
        1,
        "one counter read for the slot's start"
    );
}

// REQ: OBS-041 — no key, no set: nothing is built (a hash of an address without a key is a way to
// test who was online), the state says why, and the slots passed over aren't built later.
#[test]
fn obs_041_no_set_without_a_key() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 4);
    ask(&mut a, 0, S0 + 1, 1, 4);
    a.close_client_slots_with(t(S0, 100), 0, || None, || 0);
    a.close_client_slots_with(t(S0 + 1, 100), 0, || None, || 0);
    assert!(built(&a).is_empty(), "no key, no set");
    assert!(a.client_slots().no_key());
    // A key arrives: the next slot is built, the earlier ones are not.
    run(&mut a, t(S0 + 1, 100), t(S0 + 2, 60), 0);
    assert!(!a.client_slots().no_key());
    assert_eq!(slots(&a), [S0 + 1]);
}

// REQ: OBS-041 — slots before the process started are never closed from the table, and a clock set
// back never closes a slot twice.
#[test]
fn obs_041_a_slot_is_closed_once_and_never_before_the_start() {
    let mut a = agg(t(S0, 100));
    // Clients of three slots before the start, as a replay leaves them.
    for s in [S0 - 3, S0 - 2, S0 - 1] {
        let e = event(t(s, 40), ip(1));
        a.replay_hours(t(S0, 100), &e, &Name::from_wire(NAME));
    }
    ask(&mut a, 0, S0, 1, 2);
    run(&mut a, t(S0, 100), t(S0 + 1, 100), 0);
    assert_eq!(slots(&a), [S0]);
    // The clock is set back an hour, and runs again over the same slots: nothing is closed again.
    run(&mut a, t(S0 - 12, 0), t(S0 + 1, 50), 0);
    assert_eq!(slots(&a), [S0]);
    // And a stall: a step of ten days closes nothing out of the table's window, and doesn't loop.
    tick(&mut a, t(S0 + 3_000, 100), 0);
    assert_eq!(slots(&a), [S0]);
    ask(&mut a, 0, S0 + 3_000, 1, 2);
    run(&mut a, t(S0 + 3_000, 100), t(S0 + 3_001, 60), 0);
    assert_eq!(slots(&a), [S0, S0 + 3_000]);
}

// REQ: OBS-041 — a clock that jumps by millions of slots (a Pi with no hardware clock: its first
// step from NTP is decades) closes at most the 13 slots the table can hold and never loops over the
// empty ones in between; a clock set back by as many looks at no slot, never moves the next slot
// to close back, and closes nothing twice when it runs forward again.
#[test]
fn obs_041_a_clock_step_of_millions_of_slots_closes_at_most_13_slots_and_never_loops() {
    const ERA_1970: u64 = 3;
    let mut a = agg(t(ERA_1970, 0));
    ask(&mut a, 0, ERA_1970, 1, 5);
    run(&mut a, t(ERA_1970, 0), t(ERA_1970 + 1, 60), 0);
    assert_eq!(slots(&a), [ERA_1970]);
    let before = a.client_slots().examined();
    // The clock is set: six million slots at once.
    tick(&mut a, t(S0, 100), 0);
    let looked = a.client_slots().examined() - before;
    assert!(
        looked <= 13,
        "a step of {S0} slots looked at {looked} slots"
    );
    assert_eq!(slots(&a), [ERA_1970], "nothing in the gap");
    // The same distance back: no slot is looked at, none is closed, and the next slot to close
    // stays where it was.
    let at = a.client_slots().examined();
    tick(&mut a, t(ERA_1970 + 5, 100), 0);
    run(&mut a, t(ERA_1970 + 5, 100), t(ERA_1970 + 9, 60), 0);
    assert_eq!(
        a.client_slots().examined(),
        at,
        "a clock set back looks at no slot"
    );
    assert_eq!(slots(&a), [ERA_1970]);
    // Forward again: the slots after the step close once each, also when the clock is set back four
    // slots and runs over them again.
    ask(&mut a, 0, S0 + 1, 1, 3);
    ask(&mut a, 0, S0 + 2, 1, 3);
    run(&mut a, t(S0, 100), t(S0 + 4, 60), 0);
    run(&mut a, t(S0, 100), t(S0 + 4, 60), 0);
    assert_eq!(slots(&a), [ERA_1970, S0 + 1, S0 + 2]);
}

// REQ: OBS-041 — the slot a thread resumes in after a stall of more than a slot (its rings may have
// dropped events before its first tick there, which no counter read can attribute) is a lower bound,
// and so are the slots on either side of it that closed whole.
#[test]
fn obs_041_the_slot_a_stalled_thread_resumes_in_is_partial() {
    let mut a = agg(t(S0 - 50, 0));
    ask(&mut a, 0, S0, 1, 3);
    run(&mut a, t(S0, 0), t(S0, 200), 0);
    // Three slots with no tick; the thread is back in S0 + 4.
    ask(&mut a, 0, S0 + 4, 1, 3);
    ask(&mut a, 0, S0 + 5, 1, 3);
    run(&mut a, t(S0 + 4, 20), t(S0 + 6, 60), 0);
    let got: Vec<(u64, u8)> = built(&a)
        .into_iter()
        .map(|(slot, _, f)| (slot, f & flags::PARTIAL))
        .collect();
    assert_eq!(
        got,
        [(S0, 0), (S0 + 4, flags::PARTIAL), (S0 + 5, 0)],
        "the slot the thread resumed in is partial, the ones before and after are whole"
    );
    // A gap of exactly one slot between two ticks (the next slot's first tick) is the ordinary case.
    let mut b = agg(t(S0 - 50, 0));
    ask(&mut b, 0, S0 + 1, 1, 3);
    tick(&mut b, t(S0, 290), 0);
    run(&mut b, t(S0 + 1, 5), t(S0 + 2, 60), 0);
    assert_eq!(
        built(&b)
            .iter()
            .map(|x| x.2 & flags::PARTIAL)
            .collect::<Vec<_>>(),
        [0]
    );
}

// REQ: OBS-041 — the hub follows a step of the wall clock (a Pi that sets it from NTP once DNS
// answers): the slot the clock is in afterwards may be missing the clients stamped before the step,
// so it closes as a lower bound; the next one is whole.
#[test]
fn obs_041_the_slot_a_clock_step_lands_in_is_partial() {
    let mut a = agg(t(S0 - 50, 0));
    run(&mut a, t(S0, 0), t(S0, 100), 0);
    ask(&mut a, 0, S0 + 1, 1, 3);
    ask(&mut a, 0, S0 + 2, 1, 3);
    tick(&mut a, t(S0 + 1, 100), 0);
    a.client_slots_clock_step(t(S0 + 1, 100));
    run(&mut a, t(S0 + 1, 100), t(S0 + 3, 60), 0);
    assert_eq!(
        built(&a)
            .into_iter()
            .map(|(slot, _, f)| (slot, f & flags::PARTIAL))
            .collect::<Vec<_>>(),
        [(S0 + 1, flags::PARTIAL), (S0 + 2, 0)]
    );
}

// REQ: OBS-041 — the thread does that itself: when its hub follows a step of the clock, the slot the
// clock is in is marked (the wiring of `resync_clock` to the slots, not only the marking).
#[test]
fn obs_041_the_thread_marks_the_slot_a_clock_step_lands_in() {
    let hub = Hub::new(1 << 16);
    // The hub's clock runs an hour ahead of the wall clock: the thread's first tick follows it back.
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(0));
    assert!(
        hub.resync_to(wall + 3_600_000_000, Instant::now())
            .is_some()
    );
    let aggregator = hub
        .spawn_aggregator(Duration::from_millis(5), None)
        .unwrap();
    let now_slot = |hub: &Arc<Hub>| hub.ts_us(Instant::now()) / 1_000_000 / SLOT_S;
    let mut marked = Vec::new();
    for _ in 0..400 {
        marked = hub.aggregates().client_slots().partial_slots().collect();
        if !marked.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(marked.len(), 1, "the slot of the clock after the step");
    assert!(
        marked[0].abs_diff(now_slot(&hub)) <= 1,
        "{marked:?} {}",
        now_slot(&hub)
    );
    drop(aggregator);
}

// REQ: OBS-041 — the ring keeps the last 48 hours (576 slots), oldest dropped first.
#[test]
fn obs_041_the_ring_keeps_48_hours() {
    let mut a = agg(t(S0 - 50, 0));
    let total = u64::try_from(MAX_CLOSED).unwrap() + 24;
    for s in 0..total {
        ask(&mut a, 0, S0 + s, 1, 2);
        run(&mut a, t(S0 + s, 60), t(S0 + s + 1, 60), 0);
    }
    let got = slots(&a);
    assert_eq!(got.len(), MAX_CLOSED);
    assert_eq!(got[0], S0 + 24, "the oldest 24 closed slots are gone");
    assert_eq!(*got.last().unwrap(), S0 + total - 1);
    // What the writer asks for: the slots after the one it has.
    assert_eq!(a.client_slots_since(Some(S0 + total - 3)).len(), 2);
    assert_eq!(a.client_slots_since(None).len(), MAX_CLOSED);
}

// REQ: OBS-041 — the thread: at privacy level 2 every tick hides the slot the clock is in (so a
// raise and a drop with no query between leaves it out), and at level 0 it hides nothing.
#[test]
fn obs_041_the_thread_hides_the_slot_every_tick_at_level_2() {
    let hub = Hub::new(1 << 16);
    hub.set_privacy(2);
    let aggregator = hub
        .spawn_aggregator(Duration::from_millis(5), None)
        .unwrap();
    let now_slot = |hub: &Arc<Hub>| hub.ts_us(Instant::now()) / 1_000_000 / SLOT_S;
    let mut hidden = None;
    for _ in 0..400 {
        hidden = hub.aggregates().client_slots().hidden_through();
        if hidden.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let hidden = hidden.expect("the thread's tick at level 2 hid a slot");
    assert!(
        hidden >= now_slot(&hub) - 1 && hidden <= now_slot(&hub) + 1,
        "{hidden}"
    );
    // Back at level 0: it no longer moves (the slot is a slot ahead only when the clock is).
    hub.set_privacy(0);
    std::thread::sleep(Duration::from_millis(60));
    let before = hub.aggregates().client_slots().hidden_through();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(hub.aggregates().client_slots().hidden_through(), before);
    drop(aggregator);
}

// REQ: OBS-041 — the thread at privacy level 0: a slot that has ended and waited out the grace
// becomes a stored set, through the call the thread makes (the clock in seconds, the level, the
// key, the drop counter), not only through the closing logic the other tests drive by hand.
#[test]
fn obs_041_the_thread_closes_a_slot_at_level_0() {
    let _key = crate::client_key::TEST_KEY_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    crate::client_key::set_master_key(&[9u8; 32]);
    let hub = Hub::new(1 << 16);
    let now_slot = hub.ts_us(Instant::now()) / 1_000_000 / SLOT_S;
    // Five clients asked in a slot that ended a slot or two ago; the process started before it.
    let slot = now_slot - 2;
    hub.aggregates().set_client_slots_start(t(slot - 3, 0));
    for i in 0..5u32 {
        hub.emit_query(&event(t(slot, 20 + u64::from(i)), ip(i)), NAME);
    }
    let aggregator = hub
        .spawn_aggregator(Duration::from_millis(5), None)
        .unwrap();
    let mut closed = Vec::new();
    for _ in 0..400 {
        closed = hub
            .aggregates()
            .client_slots()
            .closed()
            .map(|c| {
                let bits = parse_section(&c.section).map_or(0, |set| set.flags);
                (c.slot, c.n, bits)
            })
            .collect();
        if !closed.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(aggregator);
    assert_eq!(closed.len(), 1, "one slot closed: {closed:?}");
    assert_eq!(closed[0].0, slot);
    assert_eq!(closed[0].1, 5, "its five clients");
    // The thread never saw this slot start (it was over before the thread began), so no drop counter
    // was taken for it and the set says it may be missing clients; the process started before the
    // slot and the table never filled, so it is neither partial nor capped.
    assert_eq!(closed[0].2, flags::LOSSY, "the flags of the set");
}

// ---------------------------------------------------------------------------------------------
// Numbers for the benchmark (`#[ignore]`: run with `--ignored --nocapture`, release builds for
// the figures that count).

/// Records one tick drains at 100,000 queries a second with the thread's 25 ms period.
const TICK_RECORDS: u32 = 2_500;

/// What a hub with `n` clients' queries in the slot `S0` takes to drain them and to close the slot,
/// and what the tick that closes it takes: its own drain of `TICK_RECORDS` more records (repeat
/// clients, as a busy slot's last tick has) and the close, together under the aggregator's lock.
struct Times {
    drain: Duration,
    close: Duration,
    tick: Duration,
    estimate: u32,
}

fn drain_and_close(n: u32) -> Times {
    let hub = Hub::new(1 << 22);
    let mut drainer = hub.drainer();
    for i in 0..n {
        hub.emit_query(&event(t(S0, 5 + u64::from(i % 280)), ip(i)), NAME);
    }
    let t0 = Instant::now();
    let records = hub.drain_once(&mut drainer);
    let drain = t0.elapsed();
    assert_eq!(records, usize::try_from(n).unwrap());
    {
        let mut agg = hub.aggregates();
        agg.set_client_slots_start(t(S0 - 50, 0));
        agg.close_client_slots_with(t(S0, 100), 0, || Some(key()), || 0);
    }
    // The last tick of the slot: more queries from clients already in the table are drained, and
    // the slot closes, in one pass.
    for i in 0..TICK_RECORDS {
        hub.emit_query(
            &event(t(S0, 290 + u64::from(i % 9)), ip(i % n.max(1))),
            NAME,
        );
    }
    let t1 = Instant::now();
    let records = hub.drain_once(&mut drainer);
    assert_eq!(records, usize::try_from(TICK_RECORDS).unwrap());
    let mut agg = hub.aggregates();
    let t2 = Instant::now();
    agg.close_client_slots_with(t(S0 + 1, CLOSE_GRACE_S), 0, || Some(key()), || 0);
    let end = Instant::now();
    Times {
        drain,
        close: end - t2,
        tick: end - t1,
        estimate: agg.client_slots().closed().next().map_or(0, |c| c.n),
    }
}

// REQ: OBS-041 — how long the telemetry thread's drain of 4,096 pre-encoded clients and the close
// of their slot take, alone and as the tick that does both takes them (the burst the close adds to a
// tick: the drain of the tick's own records, then the close, one after the other under the lock),
// and the estimate it ends with.
#[test]
#[ignore = "numbers for the benchmark: run with --release --ignored --nocapture"]
fn obs_041_bench_drain_and_close_time_for_4096_clients() {
    for n in [100u32, 1_000, 4_096] {
        let mut best_close = Duration::MAX;
        let mut worst_close = Duration::ZERO;
        let mut worst_tick = Duration::ZERO;
        let mut best_tick = Duration::MAX;
        let mut drain = Duration::ZERO;
        let mut est = 0;
        for _ in 0..20 {
            let times = drain_and_close(n);
            best_close = best_close.min(times.close);
            worst_close = worst_close.max(times.close);
            best_tick = best_tick.min(times.tick);
            worst_tick = worst_tick.max(times.tick);
            drain = times.drain;
            est = times.estimate;
        }
        eprintln!(
            "obs_041 bench: {n} clients: drain {drain:?} ({:?} a record), close best {best_close:?} worst {worst_close:?}, estimate {est}; \
             the closing tick ({TICK_RECORDS} records drained, then the close) best {best_tick:?} worst {worst_tick:?}",
            drain / n
        );
        if !cfg!(debug_assertions) && n == 4_096 {
            assert!(worst_close < Duration::from_millis(10), "{worst_close:?}");
            assert!(worst_tick < Duration::from_millis(10), "{worst_tick:?}");
        }
    }
}

// REQ: OBS-041 — the ring's memory: the bytes of a closed slot at 30, 100, 1,000 and 4,096 clients
// and of a full ring of 576 slots, and the size of the types.
#[test]
#[ignore = "numbers for the benchmark: run with --ignored --nocapture"]
fn obs_041_bench_memory_of_the_ring_per_slot() {
    eprintln!(
        "obs_041 memory: size_of Sketch {} B, ClosedSlot {} B, Counts {} B",
        std::mem::size_of::<crate::clients::Sketch>(),
        std::mem::size_of::<crate::client_slots::ClosedSlot>(),
        std::mem::size_of::<crate::agg::Counts>(),
    );
    for n in [30u32, 100, 1_000, 4_000] {
        // Twelve slots measure the bytes of one; the ring holds 576 of them.
        let mut a = agg(t(S0 - 50, 0));
        for s in 0..12 {
            ask(&mut a, 0, S0 + s, 1, n);
            run(&mut a, t(S0 + s, 60), t(S0 + s + 1, 60), 0);
        }
        let section: usize = a.client_slots().closed().map(|c| c.section.len()).sum();
        let count = a.client_slots().closed().len();
        // Each slot: its section, the struct, and the allocator's own bookkeeping (16 B).
        let per_slot =
            section / count + std::mem::size_of::<crate::client_slots::ClosedSlot>() + 16;
        eprintln!(
            "obs_041 memory: {n} clients: {} B of section per slot, about {per_slot} B with the struct; 576 slots about {} KiB",
            section / count,
            per_slot * MAX_CLOSED / 1024
        );
        // The worst case is dense sets: about 460 KiB for the 576 slots.
        assert!(
            per_slot * MAX_CLOSED < 480 * 1024,
            "{}",
            per_slot * MAX_CLOSED
        );
    }
}

// REQ: OBS-041 — `Hub::privacy` returns the live privacy level set by `Hub::set_privacy`.
#[test]
fn obs_041_hub_privacy_reflects_live_level() {
    let hub = Hub::new(64 * 1024);
    assert_eq!(hub.privacy(), 0);
    hub.set_privacy(2);
    assert_eq!(hub.privacy(), 2);
    hub.set_privacy(3);
    assert_eq!(hub.privacy(), 3);
    hub.set_privacy(1);
    assert_eq!(hub.privacy(), 1);
}
