// REQ: FLT-006, API-010, T8.2, CLU-002, CLU-004, OBS-005 (ADR-267, issue 150) — the reader of a
// dnsmasq lease file: the settle rule, the failure table, the owner and mode check, the store's own
// budget for a file's set, how the set takes part in the leases view and in the cluster exchange,
// the log limiter, the metrics, and the task (reload, stalled read, runtime drop). Time is injected:
// the entry is a pure state machine given a look and a clock, so the rules are tested with no file,
// thread or sleep; the tests of the task wait only for its own look (20 ms here). All values made up.

// "Nothing" is what several of these tests mean: they say so with `is_empty`.
#![allow(clippy::assert_is_empty)]

use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use arc_swap::ArcSwap;

use super::super::pushed::{MAX_ENTRIES, MAX_SOURCES, PUSH_TTL, Refused, Row};
use super::*;
use crate::devices::{Leases, Names, eligible};
use crate::routers::{Polled, pushed_parts, rebuild, rebuild_view};

/// The wall clock the tests start at (a Unix time).
const WALL: u64 = 1_765_000_000;
const KEY: &str = "file:dnsmasq";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ip(n: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 0, 0, n)
}

fn mac(n: u8) -> String {
    format!("aa:bb:cc:00:00:{n:02x}")
}

/// A device as a lease file's row becomes one: MAC tail, address tail, host name.
fn d(m: u8, last: u8, name: &str) -> Device {
    (mac(m), ip(last), Some(name.to_owned()))
}

/// A lease file with these (MAC tail, address tail, name) leases, each ending a day from `WALL`.
fn leases(rows: &[(u8, u8, &str)]) -> String {
    rows.iter()
        .map(|(m, last, name)| format!("{} {} {} {name} *\n", WALL + 86_400, mac(*m), ip(*last)))
        .collect::<Vec<_>>()
        .concat()
}

/// Like [`leases`], but each lease ends a day after the real clock: the task test reads with it.
fn leases_now(rows: &[(u8, u8, &str)]) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    rows.iter()
        .map(|(m, last, name)| format!("{} {} {} {name} *\n", now + 86_400, mac(*m), ip(*last)))
        .collect::<Vec<_>>()
        .concat()
}

fn stamp(len: u64, uid: u32, mode: u32) -> Stamp {
    Stamp {
        modified: Some(SystemTime::UNIX_EPOCH + secs(len)),
        len,
        owner: Some(Owner { uid, gid: 0, mode }),
    }
}

/// A file as root's `dnsmasq` writes it: owned by root, mode 0644.
fn root_file(len: u64) -> Stamp {
    stamp(len, 0, 0o100_644)
}

#[allow(clippy::unnecessary_wraps)] // the shape `Entry::apply` takes
fn took(text: &str, st: Stamp) -> Result<Look, ReadError> {
    Ok(Look::Read(Opened {
        bytes: text.as_bytes().to_vec(),
        stamp: st,
    }))
}

/// Lines that say something above debug level.
fn loud(said: &[Say]) -> usize {
    said.iter().filter(|s| s.level != Level::Debug).count()
}

/// A node's store and status, and a clock `t0` + seconds with a wall clock to match.
struct Rig {
    t0: Instant,
    store: Mutex<PushedLeases>,
    status: LeaseFileStatus,
    euid: Option<u32>,
}

impl Rig {
    fn new() -> Self {
        Self::with_euid(Some(1000))
    }

    fn with_euid(euid: Option<u32>) -> Self {
        Self {
            t0: Instant::now(),
            store: Mutex::default(),
            status: LeaseFileStatus::default(),
            euid,
        }
    }

    fn at(&self, s: u64) -> Instant {
        self.t0 + secs(s)
    }

    fn cx(&self, s: u64) -> Cx<'_> {
        Cx {
            now: self.at(s),
            now_unix: WALL + s,
            euid: self.euid,
            store: &self.store,
            status: &self.status,
        }
    }

    /// The live devices of the entry's set at second `s` (none: no set).
    fn held(&self, s: u64) -> Vec<Device> {
        self.store
            .lock()
            .unwrap()
            .live_devices(KEY, self.at(s))
            .unwrap_or_default()
    }

    /// The `identify` stored with the set (`None`: no set).
    fn identify(&self) -> Option<bool> {
        self.store
            .lock()
            .unwrap()
            .snapshot()
            .iter()
            .find(|s| s.source == KEY)
            .and_then(|s| s.identify)
    }

    /// The leases view at second `s`, the way the router task builds it (no router, no pusher).
    fn view(&self, s: u64) -> Leases {
        let parts = pushed_parts(&self.store.lock().unwrap().snapshot(), &[], self.at(s));
        let view = ArcSwap::from_pointee(Leases::new());
        rebuild(&HashMap::new(), &parts, &view, &HashSet::new());
        (**view.load()).clone()
    }
}

fn entry(identify: bool) -> Entry {
    Entry::new("dnsmasq", "/tmp/dhcp.leases", identify)
}

fn row(device: Device) -> Row {
    Row {
        device,
        until: None,
    }
}

// ---------------------------------------------------------------------------------------------
// The settle rule
// ---------------------------------------------------------------------------------------------

/// REQ: FLT-006 (ADR-267) — the first read after a start has nothing to lose: it is applied at once.
#[test]
fn flt_006_the_first_read_after_start_is_applied_at_once() {
    let rig = Rig::new();
    let mut e = entry(false);
    let said = e.apply(
        took(&leases(&[(1, 1, "tv"), (2, 2, "nas")]), root_file(10)),
        &rig.cx(0),
    );
    assert_eq!(rig.held(0), vec![d(1, 1, "tv"), d(2, 2, "nas")]);
    assert_eq!(loud(&said), 1, "the first set is announced once: {said:?}");
    assert_eq!(said[0].level, Level::Info);
    let st = rig.status.get("dnsmasq").unwrap();
    assert!(st.up && st.leases == 2 && !st.identifies && st.last_ok.is_some());
}

/// REQ: FLT-006 (ADR-267) — a renewal (dnsmasq rewrites the whole file, every lease's end moves) and
/// a new device are applied at once, with no hold: only the devices are compared, never the ends.
#[test]
fn flt_006_a_renewal_or_a_new_device_is_applied_without_a_hold() {
    let rig = Rig::new();
    let mut e = entry(false);
    let base = [(1, 1, "tv"), (2, 2, "nas")];
    e.apply(took(&leases(&base), root_file(10)), &rig.cx(0));
    let g0 = rig.store.lock().unwrap().generation;
    // Every end moved a bit: the same devices.
    let renewed: String = base
        .iter()
        .map(|(m, l, n)| format!("{} {} {} {n} *\n", WALL + 90_000, mac(*m), ip(*l)))
        .collect::<Vec<_>>()
        .concat();
    e.apply(took(&renewed, root_file(11)), &rig.cx(5));
    assert_eq!(
        rig.store.lock().unwrap().generation,
        g0,
        "a renewal asks for no rebuild"
    );
    // A third device arrives.
    e.apply(
        took(
            &leases(&[(1, 1, "tv"), (2, 2, "nas"), (3, 3, "cam")]),
            root_file(12),
        ),
        &rig.cx(10),
    );
    assert_eq!(rig.held(10).len(), 3, "added at once");
    assert!(rig.store.lock().unwrap().generation > g0);
}

/// REQ: FLT-006 (ADR-267) — a read that removes or changes a row is held until the next look says
/// the same: a file that is cut (a prefix) and then whole again never shrinks the set, and a removal
/// that stays is taken at the second look.
#[test]
fn flt_006_a_changed_file_is_taken_only_when_two_looks_agree() {
    let rig = Rig::new();
    let mut e = entry(false);
    let whole = leases(&[(1, 1, "tv"), (2, 2, "nas"), (3, 3, "cam")]);
    let prefix = leases(&[(1, 1, "tv")]);
    e.apply(took(&whole, root_file(30)), &rig.cx(0));
    // A prefix (dnsmasq is rewriting), then the whole file again: nothing was lost in between.
    e.apply(took(&prefix, root_file(10)), &rig.cx(5));
    assert_eq!(rig.held(5).len(), 3, "held, not applied");
    e.apply(took(&whole, root_file(30)), &rig.cx(10));
    assert_eq!(rig.held(10).len(), 3);
    // A removal that stays: the first look holds, the second agrees.
    e.apply(took(&prefix, root_file(10)), &rig.cx(15));
    assert_eq!(rig.held(15).len(), 3);
    e.apply(took(&prefix, root_file(10)), &rig.cx(20));
    assert_eq!(rig.held(20), vec![d(1, 1, "tv")]);
    // A change of a row (the device got another address) is a removal and an addition: held too.
    e.apply(took(&leases(&[(1, 9, "tv")]), root_file(11)), &rig.cx(25));
    assert_eq!(rig.held(25), vec![d(1, 1, "tv")]);
    e.apply(took(&leases(&[(1, 9, "tv")]), root_file(11)), &rig.cx(30));
    assert_eq!(rig.held(30), vec![d(1, 9, "tv")]);
}

/// REQ: FLT-006 (ADR-267) — a file that keeps changing is applied at the sixth good read at the
/// latest, so a busy network is delayed, not starved.
#[test]
fn flt_006_a_file_that_keeps_changing_is_taken_at_the_sixth_look() {
    let rig = Rig::new();
    let mut e = entry(false);
    e.apply(
        took(&leases(&[(1, 1, "tv"), (2, 2, "nas")]), root_file(20)),
        &rig.cx(0),
    );
    for i in 1..=5u64 {
        e.apply(
            took(&leases(&[(1, 1, &format!("n{i}"))]), root_file(i)),
            &rig.cx(5 * i),
        );
        assert_eq!(rig.held(5 * i).len(), 2, "look {i}: still held");
    }
    e.apply(took(&leases(&[(1, 1, "n6")]), root_file(6)), &rig.cx(30));
    assert_eq!(rig.held(30), vec![d(1, 1, "n6")], "the sixth is taken");
}

/// REQ: FLT-006 (ADR-267) — the sixth look never applies a read that failed the torn, empty or parse
/// checks: those do not count, and the set stays whatever came before.
#[test]
fn flt_006_the_sixth_look_never_applies_a_read_that_failed_a_check() {
    let rig = Rig::new();
    let mut e = entry(false);
    e.apply(
        took(&leases(&[(1, 1, "tv"), (2, 2, "nas")]), root_file(20)),
        &rig.cx(0),
    );
    for i in 1..=5u64 {
        e.apply(
            took(&leases(&[(1, 1, &format!("n{i}"))]), root_file(i)),
            &rig.cx(5 * i),
        );
    }
    // Eight looks that fail one check each: none applies, none moves the count.
    let failures: Vec<Result<Look, ReadError>> = vec![
        took("", root_file(0)),
        took(
            "1765400000 aa:bb:cc:00:00:01 192.168.1.20 cut",
            root_file(1),
        ),
        took("this is not a lease file\n", root_file(2)),
        took(
            &format!("43200 {} 10.0.0.1 ended *\n", mac(9)),
            root_file(3),
        ),
        Err(ReadError::NotFound),
        Err(ReadError::Timeout),
        took("", root_file(0)),
        took("garbage\n", root_file(4)),
    ];
    for (i, f) in failures.into_iter().enumerate() {
        e.apply(f, &rig.cx(30 + 5 * u64::try_from(i).unwrap()));
        assert_eq!(rig.held(60).len(), 2, "failure {i} changed the set");
    }
    // The sixth good read is still the one that applies.
    e.apply(took(&leases(&[(1, 1, "n6")]), root_file(6)), &rig.cx(80));
    assert_eq!(rig.held(80), vec![d(1, 1, "n6")]);
}

/// REQ: FLT-006 (ADR-267) — a lease that ended by its own end is not a removal: dnsmasq dropped it
/// from the file, and the set held already stopped naming it.
#[test]
fn flt_006_a_row_that_ended_is_not_a_removal() {
    let rig = Rig::new();
    let mut e = entry(false);
    let text = format!(
        "{} {} {} short *\n{} {} {} long *\n",
        WALL + 60,
        mac(1),
        ip(1),
        WALL + 86_400,
        mac(2),
        ip(2)
    );
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    assert_eq!(rig.held(0).len(), 2);
    assert_eq!(rig.held(61), vec![d(2, 2, "long")], "ended by its own end");
    // The next read has only the live lease: no hold needed.
    e.apply(took(&leases(&[(2, 2, "long")]), root_file(11)), &rig.cx(65));
    assert_eq!(rig.held(65), vec![d(2, 2, "long")]);
    assert!(e.plan(rig.at(66), REREAD).last.is_some());
}

// ---------------------------------------------------------------------------------------------
// Failures keep the set
// ---------------------------------------------------------------------------------------------

/// REQ: FLT-006 (ADR-267) — an empty file never clears a set held (dnsmasq truncates and then writes,
/// and a failed write leaves the file empty or cut for up to a minute), however many looks agree; a
/// file cut mid-line over and over is a failed read (`torn`) and is not trusted as empty either; the
/// whole file brings the set back. With no set held, an empty file is simply an empty set.
#[test]
fn flt_006_an_empty_file_keeps_the_set_and_a_persistently_cut_file_is_not_trusted_as_empty() {
    let rig = Rig::new();
    let mut e = entry(false);
    let whole = leases(&[(1, 1, "tv"), (2, 2, "nas")]);
    e.apply(took(&whole, root_file(40)), &rig.cx(0));
    // Empty, three looks in a row: two agreeing looks do not make it a set.
    for i in 1..=3u64 {
        let said = e.apply(took("", root_file(0)), &rig.cx(5 * i));
        assert_eq!(rig.held(5 * i).len(), 2, "empty look {i} kept the set");
        assert!(!rig.status.get("dnsmasq").unwrap().up);
        if i == 1 {
            assert!(said.iter().any(|s| s.text.contains("empty")), "{said:?}");
        }
    }
    // A cut first line, again and again: not an empty set, and said after a few looks.
    let cut = "1765400000 aa:bb:cc:00:00:01 10.0.0.1 t";
    let mut said_torn = false;
    for i in 1..=5u64 {
        let said = e.apply(took(cut, root_file(7)), &rig.cx(20 + 5 * i));
        said_torn |= said.iter().any(|s| s.text.contains("torn"));
        assert_eq!(rig.held(50).len(), 2);
    }
    assert!(said_torn, "a cut file that stays is said, once");
    // The whole file again.
    let said = e.apply(took(&whole, root_file(40)), &rig.cx(60));
    assert_eq!(rig.held(60).len(), 2);
    assert!(rig.status.get("dnsmasq").unwrap().up);
    assert!(
        said.iter().all(|s| s.level == Level::Debug),
        "the first line used the hour: {said:?}"
    );

    // Nothing held: empty is an empty set, not a failure.
    let rig = Rig::new();
    let mut e = entry(false);
    e.apply(took("", root_file(0)), &rig.cx(0));
    assert!(rig.held(0).is_empty());
    assert!(rig.status.get("dnsmasq").unwrap().up);
}

/// REQ: FLT-006 (ADR-267) — a missing file keeps the last set: it stops identifying 15 minutes
/// after the last good read and is forgotten after an hour (the store's own clocks), and leases
/// with an end stop earlier; the failure is said once, then at most hourly.
#[test]
fn flt_006_a_missing_file_keeps_the_set_which_stops_identifying_at_15_minutes_and_is_forgotten_at_an_hour()
 {
    let rig = Rig::new();
    let mut e = entry(true);
    e.apply(took(&leases(&[(1, 1, "tv")]), root_file(10)), &rig.cx(0));
    assert_eq!(rig.identify(), Some(true));
    let mut said_all = Vec::new();
    for s in (5..=900).step_by(5) {
        said_all.extend(e.apply(Err(ReadError::NotFound), &rig.cx(s)));
        rig.store.lock().unwrap().tick(rig.at(s));
    }
    let l = rig.view(900)[&ip(1)].clone();
    assert!(
        eligible(&l).is_some(),
        "fifteen minutes exactly still identifies"
    );
    rig.store.lock().unwrap().tick(rig.at(901));
    let l = rig.view(901)[&ip(1)].clone();
    assert_eq!(l.hostname.as_deref(), Some("tv"), "it still names");
    assert!(l.stale && eligible(&l).is_none(), "and identifies nothing");
    // The first line of the hour went to the first set; the failure is said once, at debug.
    assert_eq!(loud(&said_all), 0, "{said_all:?}");
    assert_eq!(
        said_all
            .iter()
            .filter(|s| s.text.contains("not_found"))
            .count(),
        1,
        "said once, not every look: {said_all:?}"
    );
    rig.store.lock().unwrap().tick(rig.at(3600));
    assert!(
        rig.store
            .lock()
            .unwrap()
            .live_devices(KEY, rig.at(3600))
            .is_some(),
        "an hour exactly is still held"
    );
    rig.store.lock().unwrap().tick(rig.at(3601));
    assert!(
        rig.store
            .lock()
            .unwrap()
            .live_devices(KEY, rig.at(3601))
            .is_none()
    );
    // The next good read brings it back at once (nothing held, nothing to lose).
    e.apply(took(&leases(&[(1, 1, "tv")]), root_file(11)), &rig.cx(3602));
    assert_eq!(rig.held(3602).len(), 1);
}

/// REQ: FLT-006 (ADR-267) — a quiet healthy file: the periodic read (every minute, whatever the stamp
/// says) calls `replace` even when nothing changed, so the set never goes stale at 15 minutes.
#[test]
fn flt_006_an_unchanged_file_keeps_the_set_fresh_past_15_minutes() {
    let rig = Rig::new();
    let mut e = entry(true);
    let text = leases(&[(1, 1, "tv")]);
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    let g = rig.store.lock().unwrap().generation;
    for s in (60..=3000).step_by(60) {
        // The plan says a read is due once a minute has passed.
        assert!(e.plan(rig.at(s), REREAD).force, "{s}: a read is due");
        e.apply(took(&text, root_file(10)), &rig.cx(s));
        let mut p = rig.store.lock().unwrap();
        p.tick(rig.at(s));
        assert!(!p.snapshot()[0].stale, "stale at {s}");
        assert_eq!(p.generation, g, "an identical read asks for no rebuild");
    }
    // And between reads the stat alone does not force one.
    assert!(!e.plan(rig.at(3030), REREAD).force);
    assert!(rig.view(3000)[&ip(1)].hostname.is_some());
}

/// REQ: FLT-006 (ADR-267) — what each look asks of the reader: a read of whatever the stamp says
/// when nothing was read yet, when a held read waits for its second look, when the last line was
/// cut, when the last look failed, and when a minute has passed since the last read; otherwise
/// only the stat (a quiet healthy file costs nothing).
#[test]
fn flt_006_the_plan_reads_when_a_read_waits_or_was_cut_or_failed_or_is_a_minute_old() {
    let rig = Rig::new();
    let mut e = entry(false);
    let p = e.plan(rig.at(0), REREAD);
    assert!(p.force && p.last.is_none(), "nothing read yet: read");
    e.apply(
        took(&leases(&[(1, 1, "tv"), (2, 2, "nas")]), root_file(30)),
        &rig.cx(0),
    );
    assert!(!e.plan(rig.at(5), REREAD).force, "quiet: only the stat");
    assert!(!e.plan(rig.at(59), REREAD).force);
    assert!(e.plan(rig.at(60), REREAD).force, "a minute: read");
    // A removal is held: the next look reads whatever the stamp says, to give its second look.
    let one = leases(&[(1, 1, "tv")]);
    e.apply(took(&one, root_file(10)), &rig.cx(5));
    assert_eq!(rig.held(5).len(), 2);
    assert!(
        e.plan(rig.at(10), REREAD).force,
        "a held read waits for its second look, with the minute far off"
    );
    e.apply(took(&one, root_file(10)), &rig.cx(10));
    assert_eq!(rig.held(10).len(), 1, "the second look took it");
    assert!(!e.plan(rig.at(15), REREAD).force, "settled: quiet again");
    // A cut last line: the next look reads again, and the whole file settles it.
    e.apply(
        took("1765400000 aa:bb:cc:00:00:01 10.0.0.1 t", root_file(7)),
        &rig.cx(15),
    );
    assert!(
        e.plan(rig.at(20), REREAD).force,
        "a cut file is read again at the next look"
    );
    e.apply(took(&one, root_file(10)), &rig.cx(20));
    assert!(!e.plan(rig.at(25), REREAD).force, "whole again: quiet");
    // A failed look (a read that came to nothing, or none): the next look reads too.
    e.apply(Err(ReadError::Permission), &rig.cx(25));
    assert!(
        e.plan(rig.at(30), REREAD).force,
        "a look that failed is followed by a read"
    );
    e.apply(took("", root_file(0)), &rig.cx(30));
    assert!(
        e.plan(rig.at(35), REREAD).force,
        "so is a read that came to nothing"
    );
    e.apply(took(&one, root_file(10)), &rig.cx(35));
    assert!(!e.plan(rig.at(40), REREAD).force, "and a good read ends it");
}

/// REQ: OBS-005, FLT-006 (ADR-267) — `wayline_dhcp_file_up` is back at 1 at the first look the
/// file works again, not at the minute's re-read: after a failed look the next look reads whatever
/// the stamp says, so a file that comes back with the stamp it had (a permission put right, a mount
/// that returned) is taken at once.
#[test]
fn obs_005_the_up_gauge_returns_at_the_first_look_the_file_works_again() {
    let rig = Rig::new();
    let mut e = entry(false);
    let text = leases(&[(1, 1, "tv")]);
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    let up = || rig.status.get("dnsmasq").unwrap().up;
    assert!(up());
    e.apply(Err(ReadError::Permission), &rig.cx(5));
    assert!(!up());
    // The file is readable again with the stamp it had: the look is a read, so it is taken.
    let plan = e.plan(rig.at(10), REREAD);
    assert!(plan.force, "a read follows a failed look");
    assert_eq!(plan.last, Some(root_file(10)));
    e.apply(took(&text, root_file(10)), &rig.cx(10));
    assert!(up(), "up again at the first look the file works");
    assert_eq!(
        rig.status.get("dnsmasq").unwrap().last_ok,
        Some(rig.at(10)),
        "and the age counts from it"
    );
    assert!(
        !e.plan(rig.at(15), REREAD).force,
        "and the reads are quiet again"
    );
}

/// REQ: FLT-006 (ADR-267) — the periodic read works the lease ends out again from the clock: a router
/// whose wall clock stepped (it was set late) has leases that now look ended dropped and the rest
/// re-timed, within a minute and a look.
#[test]
fn flt_006_the_periodic_read_recomputes_lease_ends_after_a_clock_step() {
    let rig = Rig::new();
    let mut e = entry(false);
    let text = format!(
        "{} {} {} a *\n{} {} {} b *\n",
        WALL + 1000,
        mac(1),
        ip(1),
        WALL + 7200,
        mac(2),
        ip(2)
    );
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    assert_eq!(rig.held(0).len(), 2);
    // At second 60 the wall clock reads an hour later.
    let stepped = |s: u64| Cx {
        now: rig.at(s),
        now_unix: WALL + 3600 + s,
        euid: rig.euid,
        store: &rig.store,
        status: &rig.status,
    };
    e.apply(took(&text, root_file(10)), &stepped(60));
    assert_eq!(rig.held(60).len(), 2, "a removal waits for a second look");
    e.apply(took(&text, root_file(10)), &stepped(65));
    assert_eq!(
        rig.held(65),
        vec![d(2, 2, "b")],
        "`a` has ended by the new clock"
    );
    // `b` now ends 3,540 seconds after second 60 (7,200 - 3,660), not 7,200 after second 0.
    let until = rig.store.lock().unwrap().snapshot()[0].rows[0]
        .until
        .unwrap();
    assert_eq!(until, rig.at(65) + secs(WALL + 7200 - (WALL + 3665)));
}

// ---------------------------------------------------------------------------------------------
// The owner and mode of the file
// ---------------------------------------------------------------------------------------------

/// REQ: FLT-006 (ADR-267) — with `identify = true` the MACs identify devices only when the opened
/// file is owned by root or by the user the node runs as and group and others cannot write it; a
/// file another user owns (even mode 0644, or reached through a symlink in a shared folder) is names
/// only, with one line saying why. An unknown node user honours root's files only.
#[test]
fn flt_006_a_file_owned_by_another_user_is_names_only() {
    let text = leases(&[(1, 1, "tv")]);
    for (uid, mode, euid, want) in [
        (0, 0o100_644, Some(1000), true),
        (1000, 0o100_644, Some(1000), true),
        (1000, 0o100_600, Some(1000), true),
        (1001, 0o100_644, Some(1000), false),
        (1001, 0o100_600, Some(1000), false),
        (1000, 0o100_664, Some(1000), false),
        (1000, 0o100_646, Some(1000), false),
        (0, 0o100_666, Some(1000), false),
        (1000, 0o100_644, None, false),
        (0, 0o100_644, None, true),
    ] {
        assert_eq!(
            trusted(&stamp(1, uid, mode), euid),
            want,
            "uid {uid} mode {mode:o} node {euid:?}"
        );
        let rig = Rig::with_euid(euid);
        let mut e = entry(true);
        let said = e.apply(took(&text, stamp(10, uid, mode)), &rig.cx(0));
        assert_eq!(rig.identify(), Some(want), "uid {uid} mode {mode:o}");
        assert_eq!(rig.status.get("dnsmasq").unwrap().identifies, want);
        assert_eq!(
            said.iter()
                .any(|s| s.level == Level::Warn
                    && s.text.contains("not a regular file owned by root")),
            !want,
            "{said:?}"
        );
        // The view says the same: connected rows with MACs, or names only.
        let l = rig.view(0)[&ip(1)].clone();
        assert_eq!(!l.offline, want, "{l:?}");
        assert_eq!(l.hostname.as_deref(), Some("tv"), "it names either way");
    }
    // A stamp with no owner (a platform that cannot say) is never trusted.
    assert!(!trusted(
        &Stamp {
            modified: None,
            len: 0,
            owner: None
        },
        Some(0)
    ));
    // An entry that does not ask for MACs never identifies, whoever owns the file.
    let rig = Rig::new();
    let mut e = entry(false);
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    assert_eq!(rig.identify(), Some(false));
}

/// REQ: FLT-006 (ADR-267) — a `chmod` changes no modification time, so the owner and mode are part of
/// the stamp: a file made group-writable stops identifying at the next look (the same devices, no
/// hold, no wait for the minute's re-read), and identifies again when made right.
#[test]
fn flt_006_a_chmod_stops_identification_within_one_look() {
    let rig = Rig::new();
    let mut e = entry(true);
    let text = leases(&[(1, 1, "tv")]);
    e.apply(took(&text, stamp(10, 1000, 0o100_644)), &rig.cx(0));
    assert_eq!(rig.identify(), Some(true));
    assert!(!rig.view(0)[&ip(1)].offline);
    let g = rig.store.lock().unwrap().generation;
    // The stamp differs only in the mode: the reader reads again (see the real-file test below).
    let said = e.apply(took(&text, stamp(10, 1000, 0o100_664)), &rig.cx(5));
    assert_eq!(rig.identify(), Some(false));
    assert!(rig.view(5)[&ip(1)].offline, "names only now");
    assert!(
        rig.store.lock().unwrap().generation > g,
        "the view is rebuilt"
    );
    assert_eq!(rig.held(5).len(), 1, "the rows did not wait for a hold");
    // Said, but the hour's one line went to the first set: debug (the metric says it at any level).
    assert!(
        said.iter()
            .any(|s| s.text.contains("not a regular file owned by root")),
        "said why: {said:?}"
    );
    assert!(!rig.status.get("dnsmasq").unwrap().identifies);
    // Made right again.
    e.apply(took(&text, stamp(10, 1000, 0o100_644)), &rig.cx(10));
    assert_eq!(rig.identify(), Some(true));
}

/// REQ: FLT-006 (ADR-267) — a `chmod` (or a change of owner) that arrives in the same look as a read
/// that fails a check (an empty file, a file that is not a lease file, a file in which every lease
/// has ended) takes identification away at once, as it does with a good read: the set held stays
/// (it came from a read that was trusted), but its MAC addresses identify nothing from this look
/// on, in the view and in `wayline_dhcp_file_leases{identifies}` alike. The next good read at a
/// right mode brings it back.
#[test]
fn flt_006_a_chmod_with_an_empty_or_garbled_read_stops_identification() {
    let good = leases(&[(1, 1, "tv")]);
    let ended = format!("43200 {} 10.0.0.1 ended *\n", mac(9));
    let failing = [
        ("an empty file", ""),
        (
            "a file that is not a lease file",
            "this is not a lease file\n",
        ),
        ("a file in which every lease has ended", ended.as_str()),
    ];
    for (what, text) in failing {
        // The mode is made group-writable, or the file is given to another user.
        for (uid, mode) in [(1000, 0o100_664), (1001, 0o100_644)] {
            let why = format!("{what}, owner {uid}, mode {mode:o}");
            let rig = Rig::new();
            let mut e = entry(true);
            e.apply(took(&good, stamp(10, 1000, 0o100_644)), &rig.cx(0));
            assert_eq!(rig.identify(), Some(true), "{why}");
            assert!(!rig.view(0)[&ip(1)].offline, "{why}");
            let g = rig.store.lock().unwrap().generation;
            let said = e.apply(took(text, stamp(10, uid, mode)), &rig.cx(5));
            assert_eq!(
                rig.identify(),
                Some(false),
                "{why}: the store still identifies"
            );
            assert!(
                rig.view(5)[&ip(1)].offline,
                "{why}: the view still identifies"
            );
            assert!(
                rig.store.lock().unwrap().generation > g,
                "{why}: the view is rebuilt"
            );
            assert_eq!(rig.held(5), vec![d(1, 1, "tv")], "{why}: the set stays");
            let st = rig.status.get("dnsmasq").unwrap();
            assert!(!st.identifies && !st.up, "{why}: the metrics say {st:?}");
            assert!(
                said.iter().any(|s| s.text.contains("could not be read")),
                "{why}: the failure is said: {said:?}"
            );
            // Made right again, but the read still gives no set: a read that gives none can take
            // identification away, never give it back (the rows held came from an earlier read).
            let g = rig.store.lock().unwrap().generation;
            e.apply(took(text, stamp(12, 1000, 0o100_644)), &rig.cx(7));
            assert_eq!(
                rig.identify(),
                Some(false),
                "{why}: a read that gives no set does not give it back"
            );
            assert!(!rig.status.get("dnsmasq").unwrap().identifies, "{why}");
            assert_eq!(rig.store.lock().unwrap().generation, g, "{why}: no rebuild");
            // The next good read, at a right mode, brings identification back.
            e.apply(took(&good, stamp(11, 1000, 0o100_644)), &rig.cx(10));
            assert_eq!(rig.identify(), Some(true), "{why}");
            assert!(rig.status.get("dnsmasq").unwrap().identifies, "{why}");
            assert!(rig.status.get("dnsmasq").unwrap().up, "{why}");
        }
    }
}

/// REQ: FLT-006 (ADR-267) — the same for a read that ends on a cut line (`dnsmasq` is writing): it is
/// not a failure yet, and its stamp is not noted (the next look reads again), but a `chmod` that came
/// with it takes identification away at once, and a cut line does not give it back.
#[test]
fn flt_006_a_chmod_with_a_cut_last_line_stops_identification() {
    let rig = Rig::new();
    let mut e = entry(true);
    let good = leases(&[(1, 1, "tv")]);
    let cut = "1765400000 aa:bb:cc:00:00:01 10.0.0.1 t";
    e.apply(took(&good, stamp(10, 1000, 0o100_644)), &rig.cx(0));
    assert_eq!(rig.identify(), Some(true));
    let g = rig.store.lock().unwrap().generation;
    e.apply(took(cut, stamp(10, 1000, 0o100_664)), &rig.cx(5));
    assert_eq!(rig.identify(), Some(false), "the store");
    assert!(rig.view(5)[&ip(1)].offline, "the view");
    assert!(!rig.status.get("dnsmasq").unwrap().identifies, "the metric");
    assert!(rig.store.lock().unwrap().generation > g);
    assert!(
        rig.status.get("dnsmasq").unwrap().up,
        "a cut line is not a failure yet"
    );
    assert!(e.plan(rig.at(10), REREAD).force, "and the next look reads");
    // Made right again, still cut: not given back. Whole: back.
    e.apply(took(cut, stamp(11, 1000, 0o100_644)), &rig.cx(10));
    assert_eq!(rig.identify(), Some(false));
    e.apply(took(&good, stamp(12, 1000, 0o100_644)), &rig.cx(15));
    assert_eq!(rig.identify(), Some(true));
    assert!(rig.status.get("dnsmasq").unwrap().identifies);
}

/// REQ: FLT-006 (ADR-267) — a `chmod` that arrives in the same look as a removal (a read that is
/// held for its second look) takes identification away at once too: the rows wait, the trust does
/// not. The second look then applies the removal and the set still names only.
#[test]
fn flt_006_a_chmod_with_a_removal_in_the_same_look_stops_identification_at_once() {
    let rig = Rig::new();
    let mut e = entry(true);
    e.apply(
        took(
            &leases(&[(1, 1, "tv"), (2, 2, "nas")]),
            stamp(20, 1000, 0o100_644),
        ),
        &rig.cx(0),
    );
    assert_eq!(rig.identify(), Some(true));
    let one = leases(&[(1, 1, "tv")]);
    e.apply(took(&one, stamp(10, 1000, 0o100_664)), &rig.cx(5));
    assert_eq!(
        rig.held(5).len(),
        2,
        "the removal is held for a second look"
    );
    assert_eq!(rig.identify(), Some(false), "the downgrade is not");
    let v = rig.view(5);
    assert!(
        v[&ip(1)].offline && v[&ip(2)].offline,
        "both rows name only now"
    );
    assert!(!rig.status.get("dnsmasq").unwrap().identifies);
    // The second look agrees: the removal is applied, and the file is still names only.
    e.apply(took(&one, stamp(10, 1000, 0o100_664)), &rig.cx(10));
    assert_eq!(rig.held(10), vec![d(1, 1, "tv")]);
    assert_eq!(rig.identify(), Some(false));
}

/// REQ: FLT-006 (ADR-267) — a read held for its second look can take identification away from the
/// set held, but never give it back: the rows held were read while the file was not trusted, and
/// only a good read that replaces them decides a grant. Three looks: trusted (rows applied); made
/// group-writable (the same rows applied, flag false); made right again together with a removal
/// (held: the rows wait, and so does the grant, in the store, the view and the metric alike). The
/// look that confirms the removal applies it and grants.
#[test]
fn flt_006_a_held_read_never_gives_identification_back_to_rows_read_untrusted() {
    let rig = Rig::new();
    let mut e = entry(true);
    let two = leases(&[(1, 1, "tv"), (2, 2, "nas")]);
    let one = leases(&[(1, 1, "tv")]);
    e.apply(took(&two, stamp(20, 1000, 0o100_644)), &rig.cx(0));
    assert_eq!(rig.identify(), Some(true));
    // A chmod to 0664 with the same rows: applied at once, the flag false.
    e.apply(took(&two, stamp(20, 1000, 0o100_664)), &rig.cx(5));
    assert_eq!(rig.identify(), Some(false));
    // Made right again in the look that also removes a row: held.
    e.apply(took(&one, stamp(10, 1000, 0o100_644)), &rig.cx(10));
    assert_eq!(rig.held(10).len(), 2, "the removal waits for a second look");
    assert_eq!(
        rig.identify(),
        Some(false),
        "a held read does not grant what the untrusted read took away"
    );
    assert!(!rig.status.get("dnsmasq").unwrap().identifies, "the metric");
    let v = rig.view(10);
    assert!(
        v[&ip(1)].offline && v[&ip(2)].offline,
        "both rows name only"
    );
    // A look that holds again (a different change) still gives nothing back.
    let other = leases(&[(2, 2, "nas")]);
    e.apply(took(&other, stamp(11, 1000, 0o100_644)), &rig.cx(15));
    assert_eq!(rig.held(15).len(), 2, "held again");
    assert_eq!(rig.identify(), Some(false));
    // The look that confirms a change applies it, and that read decides: trusted, so identifying.
    e.apply(took(&other, stamp(11, 1000, 0o100_644)), &rig.cx(20));
    assert_eq!(rig.held(20), vec![d(2, 2, "nas")]);
    assert_eq!(rig.identify(), Some(true));
    assert!(rig.status.get("dnsmasq").unwrap().identifies);
    assert!(!rig.view(20)[&ip(2)].offline);
}

/// REQ: FLT-006 (ADR-267) — a reload that flips `identify` on a file that has not changed takes
/// effect at the next look with no read (and it bumps the generation, so the view is rebuilt: the
/// store's `same` check includes the flag); a downgrade is not held behind a read waiting for its
/// second look.
#[test]
fn flt_006_flipping_identify_on_an_unchanged_file_changes_the_view_within_a_check() {
    let rig = Rig::new();
    let mut e = entry(false);
    let text = leases(&[(1, 1, "tv"), (2, 2, "nas")]);
    e.apply(took(&text, root_file(10)), &rig.cx(0));
    assert!(rig.view(0)[&ip(1)].offline && rig.view(0)[&ip(1)].mac.is_empty());
    let g = rig.store.lock().unwrap().generation;
    e.set_identify(true);
    e.apply(Ok(Look::Same(root_file(10))), &rig.cx(5));
    assert_eq!(rig.identify(), Some(true));
    assert!(rig.store.lock().unwrap().generation > g);
    let l = rig.view(5)[&ip(1)].clone();
    assert!(eligible(&l).is_some(), "{l:?}");
    assert_eq!(l.mac, mac(1));
    // An identical read after the flip is still "the same devices", yet the flag moved the view.
    e.set_identify(false);
    let g = rig.store.lock().unwrap().generation;
    e.apply(took(&text, root_file(10)), &rig.cx(10));
    assert!(rig.store.lock().unwrap().generation > g);
    assert_eq!(rig.identify(), Some(false));
    // A removal waits for its second look, the downgrade does not.
    e.set_identify(true);
    e.apply(took(&text, root_file(10)), &rig.cx(15));
    assert_eq!(rig.identify(), Some(true));
    e.apply(took(&leases(&[(1, 1, "tv")]), root_file(11)), &rig.cx(20));
    assert_eq!(rig.held(20).len(), 2, "the removal is held");
    e.set_identify(false);
    e.apply(Ok(Look::Same(root_file(11))), &rig.cx(21));
    assert_eq!(rig.identify(), Some(false), "applied at once");
    assert_eq!(rig.held(21).len(), 2, "while the rows still wait");
}

/// REQ: FLT-006 (ADR-267) — a reload that sets `identify = false` is applied at the next look even
/// when that look fails with no stamp (the file is missing, unreadable, not a regular file, too
/// big, cut while it was read, or the read timed out): the set held stops identifying at once and
/// not after the 15 minutes of its stale clock. Such a look gives nothing back either: a reload to
/// `true` during the outage waits for a good read, which decides.
#[test]
fn flt_006_a_reload_to_identify_false_is_applied_while_the_file_cannot_be_read() {
    for err in [
        ReadError::NotFound,
        ReadError::Permission,
        ReadError::NotRegular,
        ReadError::TooBig,
        ReadError::Torn,
        ReadError::Timeout,
        ReadError::Io,
    ] {
        let rig = Rig::new();
        let mut e = entry(true);
        let text = leases(&[(1, 1, "tv"), (2, 2, "nas")]);
        e.apply(took(&text, root_file(10)), &rig.cx(0));
        assert_eq!(rig.identify(), Some(true), "{err:?}");
        assert!(!rig.view(0)[&ip(1)].offline, "{err:?}");
        let g = rig.store.lock().unwrap().generation;
        // The reload, then a look that fails.
        e.set_identify(false);
        e.apply(Err(err), &rig.cx(5));
        assert_eq!(rig.identify(), Some(false), "{err:?}: the store");
        let v = rig.view(5);
        assert!(v[&ip(1)].offline && v[&ip(2)].offline, "{err:?}: the view");
        assert!(
            !rig.status.get("dnsmasq").unwrap().identifies,
            "{err:?}: the metric"
        );
        assert!(
            rig.store.lock().unwrap().generation > g,
            "{err:?}: the view is rebuilt"
        );
        assert_eq!(rig.held(5).len(), 2, "{err:?}: the rows stay");
        // A reload back to `true` while the file is still unreadable gives nothing back.
        e.set_identify(true);
        e.apply(Err(err), &rig.cx(10));
        assert_eq!(rig.identify(), Some(false), "{err:?}: not given back");
        assert!(rig.view(10)[&ip(1)].offline, "{err:?}");
        // The next good read decides.
        e.apply(took(&text, root_file(10)), &rig.cx(15));
        assert_eq!(rig.identify(), Some(true), "{err:?}: a good read grants");
        assert!(rig.status.get("dnsmasq").unwrap().identifies, "{err:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// The log limiter and the metrics
// ---------------------------------------------------------------------------------------------

/// REQ: OBS-005, CLU-004 (ADR-267) — one limiter per entry for the first set, failures and
/// recoveries: the first line is free, then at most one an hour above debug; a file that flaps
/// between missing and present logs nothing above debug in that hour, recovery counts toward it, a
/// failure that goes on says nothing more until the hour is over, and no line carries a name or MAC.
#[test]
fn obs_005_one_limiter_covers_the_first_set_failures_and_recoveries() {
    let rig = Rig::new();
    let mut e = entry(false);
    let text = leases(&[(1, 1, "secret-host-name")]);
    let mut all: Vec<Say> = Vec::new();
    let first = e.apply(took(&text, root_file(1)), &rig.cx(0));
    assert_eq!(
        first.iter().map(|s| s.level).collect::<Vec<_>>(),
        [Level::Info]
    );
    all.extend(first);
    let mut flap_loud = 0;
    for i in 0..10u64 {
        let t = 10 + i * 60;
        let missing = e.apply(Err(ReadError::NotFound), &rig.cx(t));
        flap_loud += loud(&missing);
        let back = e.apply(took(&text, root_file(2 + i)), &rig.cx(t + 5));
        flap_loud += loud(&back);
        all.extend(missing);
        all.extend(back);
    }
    assert_eq!(flap_loud, 0, "the first line used the hour");
    // After the hour a failure warns again, and the recovery after it is debug.
    let down = e.apply(Err(ReadError::NotFound), &rig.cx(3700));
    assert_eq!(
        down.iter().map(|s| s.level).collect::<Vec<_>>(),
        [Level::Warn]
    );
    let up = e.apply(took(&text, root_file(99)), &rig.cx(3705));
    assert_eq!(
        up.iter().map(|s| s.level).collect::<Vec<_>>(),
        [Level::Debug]
    );
    // A failure that goes on is said once (at debug, the hour is used) and then not at all, until
    // an hour has passed since the last line.
    let again = e.apply(Err(ReadError::Permission), &rig.cx(4000));
    assert_eq!(loud(&again), 0);
    for s in [4005, 4010, 5000, 7000] {
        assert!(e.apply(Err(ReadError::Permission), &rig.cx(s)).is_empty());
    }
    let reminder = e.apply(Err(ReadError::Permission), &rig.cx(3700 + 3600));
    assert_eq!(
        reminder.iter().map(|s| s.level).collect::<Vec<_>>(),
        [Level::Warn]
    );
    all.extend(down);
    all.extend(up);
    all.extend(again);
    all.extend(reminder);
    for s in &all {
        assert!(
            !s.text.contains("secret-host-name") && !s.text.contains("aa:bb:cc"),
            "{s:?}"
        );
    }
}

/// REQ: OBS-005 (ADR-267) — `wayline_dhcp_file_up`, `_leases` (with whether the MACs identify) and
/// `_age_seconds` (left out before the first good read), one set of samples per entry.
#[test]
fn obs_005_the_lease_file_metrics_say_up_leases_and_age() {
    let rig = Rig::new();
    let render = |at: u64| {
        let mut w = PromWriter::new();
        rig.status.render(&mut w, rig.at(at));
        w.finish()
    };
    assert_eq!(render(0), "", "nothing while no entry exists");
    let mut e = entry(true);
    e.apply(Err(ReadError::NotFound), &rig.cx(0));
    let before = render(0);
    assert!(
        before.contains("wayline_dhcp_file_up{source=\"dnsmasq\"} 0"),
        "{before}"
    );
    assert!(
        !before.contains("age_seconds{"),
        "no age before a good read: {before}"
    );
    e.apply(
        took(&leases(&[(1, 1, "tv"), (2, 2, "nas")]), root_file(10)),
        &rig.cx(10),
    );
    let text = render(100);
    assert!(
        text.contains("wayline_dhcp_file_up{source=\"dnsmasq\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("wayline_dhcp_file_leases{source=\"dnsmasq\",identifies=\"true\"} 2"),
        "{text}"
    );
    assert!(
        text.contains("wayline_dhcp_file_age_seconds{source=\"dnsmasq\"} 90"),
        "{text}"
    );
    e.apply(Err(ReadError::Io), &rig.cx(20));
    assert!(render(20).contains("wayline_dhcp_file_up{source=\"dnsmasq\"} 0"));
    e.clear(&rig.cx(30));
    assert_eq!(render(30), "", "a removed entry leaves no samples");
    assert!(rig.held(30).is_empty());
}

// ---------------------------------------------------------------------------------------------
// The store: a file's set has a budget of its own
// ---------------------------------------------------------------------------------------------

fn many(n: usize, tag: u8) -> Vec<Row> {
    (0..n)
        .map(|i| {
            row((
                format!("aa:bb:cc:{tag:02x}:{:02x}:{:02x}", i / 256, i % 256),
                Ipv4Addr::new(
                    10,
                    tag,
                    u8::try_from(i / 250).unwrap(),
                    u8::try_from(i % 250 + 1).unwrap(),
                ),
                Some("h".to_owned()),
            ))
        })
        .collect()
}

/// REQ: FLT-006, API-010 (ADR-267) — the sets read from lease files (four at most) have 2,048 leases
/// each, apart from the pushes' eight sources and 2,048: neither side takes the other's room; a
/// push cannot name a file's set (`file:<name>` is reserved), and the store refuses a file key that
/// is not one. The cluster exchange trims whatever does not fit its frame.
#[test]
fn flt_006_each_file_entry_has_its_own_budget_and_a_push_cannot_use_or_starve_it() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    // Four files at the cap each.
    for (i, n) in ["a", "b", "c", "d"].into_iter().enumerate() {
        assert_eq!(
            p.replace_file(
                &file_key(n),
                many(MAX_ENTRIES, u8::try_from(i).unwrap() + 1),
                false,
                t0
            ),
            Ok(true)
        );
    }
    // The pushes still have all of theirs: eight sources, 2,048 leases.
    for i in 0..MAX_SOURCES {
        assert_eq!(
            p.replace(&format!("s{i}"), many(MAX_ENTRIES / MAX_SOURCES, 9), t0),
            Ok(true)
        );
    }
    assert_eq!(p.replace("ninth", many(1, 9), t0), Err(Refused::Sources));
    assert_eq!(
        p.replace("s0", many(MAX_ENTRIES / MAX_SOURCES + 1, 9), t0),
        Err(Refused::Entries {
            elsewhere: MAX_ENTRIES / MAX_SOURCES * 7
        })
    );
    // And the files are not touched by a full house of pushers.
    assert_eq!(
        p.replace_file(&file_key("a"), many(10, 5), false, t0),
        Ok(true)
    );
    assert_eq!(
        p.replace_file(&file_key("e"), many(MAX_ENTRIES, 6), false, t0),
        Ok(true),
        "a fifth key is the validation's to refuse, not the store's"
    );
    assert_eq!(
        p.replace_file(&file_key("a"), many(MAX_ENTRIES + 1, 5), false, t0),
        Err(Refused::Entries { elsewhere: 0 })
    );
    // The reserved names.
    assert_eq!(p.replace("file:a", many(1, 9), t0), Err(Refused::Reserved));
    assert_eq!(p.replace("file:zzz", vec![], t0), Err(Refused::Reserved));
    assert_eq!(
        p.replace_file("dnsmasq", many(1, 9), false, t0),
        Err(Refused::Reserved)
    );
    // Clearing a file's set, and the pushers' own clock, are independent.
    assert_eq!(p.replace_file(&file_key("a"), vec![], false, t0), Ok(true));
    assert_eq!(p.replace_file(&file_key("a"), vec![], false, t0), Ok(false));
    p.tick(t0 + PUSH_TTL + secs(1));
    assert!(
        p.live_devices(&file_key("b"), t0 + PUSH_TTL + secs(1))
            .is_none(),
        "forgotten after an hour like a push"
    );
}

/// REQ: FLT-006 (ADR-267) — a held set's flag moves with `set_identify` only for a file's set.
#[test]
fn flt_006_set_identify_moves_a_files_flag_and_nothing_else() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace_file(&file_key("a"), many(2, 1), false, t0)
        .unwrap();
    p.replace("pushed", many(2, 2), t0).unwrap();
    let g = p.generation;
    assert!(p.set_identify(&file_key("a"), true));
    assert!(!p.set_identify(&file_key("a"), true), "already so");
    assert!(
        !p.set_identify("pushed", true),
        "a push is decided by the list"
    );
    assert!(!p.set_identify(&file_key("missing"), true));
    assert_eq!(p.generation, g + 1);
    let flags: HashMap<String, Option<bool>> = p
        .snapshot()
        .into_iter()
        .map(|s| (s.source, s.identify))
        .collect();
    assert_eq!(flags["file:a"], Some(true));
    assert_eq!(flags["pushed"], None);
}

/// REQ: FLT-006, OBS-005 (ADR-267) — what the metrics read from the store: how many leases of a set
/// have not ended (counted under the lock, the same as the live devices, without copying them) and
/// whether the set's MAC addresses may identify devices (what the view uses; false with no set).
#[test]
fn flt_006_the_store_counts_live_leases_and_says_whether_a_set_identifies() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    let ends_in = |m: u8, s: Option<u64>| Row {
        device: d(m, m, "x"),
        until: s.map(|s| t0 + secs(s)),
    };
    let rows = vec![
        ends_in(1, Some(60)),
        ends_in(2, Some(120)),
        ends_in(3, None),
    ];
    p.replace_file(&file_key("a"), rows, true, t0).unwrap();
    for (s, live) in [(0, 3), (59, 3), (60, 2), (119, 2), (120, 1), (100_000, 1)] {
        let now = t0 + secs(s);
        assert_eq!(p.live_count(&file_key("a"), now), live, "at {s}");
        assert_eq!(
            Some(live),
            p.live_devices(&file_key("a"), now).map(|v| v.len()),
            "the same as the live devices, at {s}"
        );
    }
    assert_eq!(p.live_count(&file_key("missing"), t0), 0, "no set: none");
    assert!(p.identifies(&file_key("a")));
    assert!(p.set_identify(&file_key("a"), false));
    assert!(!p.identifies(&file_key("a")));
    assert!(!p.identifies(&file_key("missing")), "no set: no");
    p.replace("pushed", many(1, 2), t0).unwrap();
    assert!(!p.identifies("pushed"), "a push is decided by the list");
}

// ---------------------------------------------------------------------------------------------
// The view and the exchange
// ---------------------------------------------------------------------------------------------

/// A router part claiming `last` with this MAC tail and name.
fn router_with(rows: &[(u8, u8, &str)]) -> HashMap<String, Polled> {
    HashMap::from([(
        "udm".to_owned(),
        Polled {
            now: rows.iter().map(|(m, l, n)| d(*m, *l, n)).collect(),
            offline: Vec::new(),
            not_current: HashSet::new(),
        },
    )])
}

/// REQ: FLT-006 (ADR-267) — a file's set names devices and identifies nothing unless its `identify`
/// was stored true; names only means offline rows with no MAC, like an unlisted pusher's.
#[test]
fn flt_006_a_file_names_devices_and_identifies_nothing_unless_identify_is_on() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    let rows = vec![row(d(1, 1, "tv")), row(d(2, 2, "nas"))];
    p.replace_file(&file_key("dnsmasq"), rows.clone(), false, t0)
        .unwrap();
    let view = |p: &PushedLeases| {
        let parts = pushed_parts(&p.snapshot(), &["file:dnsmasq".to_owned()], t0);
        let v = ArcSwap::from_pointee(Leases::new());
        rebuild(&HashMap::new(), &parts, &v, &HashSet::new());
        (**v.load()).clone()
    };
    let v = view(&p);
    let tv = &v[&ip(1)];
    assert!(tv.offline && tv.mac.is_empty(), "names only: {tv:?}");
    assert_eq!(tv.hostname.as_deref(), Some("tv"));
    assert!(eligible(tv).is_none());
    // The pusher list names nothing a file could use, and listing the key changes nothing.
    p.replace_file(&file_key("dnsmasq"), rows, true, t0)
        .unwrap();
    let v = view(&p);
    let tv = &v[&ip(1)];
    assert!(!tv.offline && eligible(tv).is_some(), "{tv:?}");
    assert_eq!(tv.mac, mac(1));
}

/// REQ: FLT-006 (ADR-267) — with `identify` the MAC binds its address, and a MAC at two addresses (a
/// device that moved before its old lease ended) makes both `unsure` and identifies neither.
#[test]
fn flt_006_identify_binds_the_mac_and_a_mac_at_two_addresses_binds_neither() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace_file(
        &file_key("dnsmasq"),
        vec![
            row(d(1, 1, "old-address")),
            row(d(1, 9, "new-address")),
            row(d(2, 2, "nas")),
        ],
        true,
        t0,
    )
    .unwrap();
    let parts = pushed_parts(&p.snapshot(), &[], t0);
    let v = ArcSwap::from_pointee(Leases::new());
    rebuild(&HashMap::new(), &parts, &v, &HashSet::new());
    let v = (**v.load()).clone();
    assert!(v[&ip(1)].unsure && v[&ip(9)].unsure);
    assert!(eligible(&v[&ip(1)]).is_none() && eligible(&v[&ip(9)]).is_none());
    assert!(eligible(&v[&ip(2)]).is_some(), "the other device is bound");
}

/// REQ: FLT-006 (ADR-267) — the order is fixed: a fresh router's row wins an address from a file's,
/// a file's (fresh) from a router that went silent and from a stale set, and a file and a pusher
/// among themselves by name; whatever the router or the file is called.
#[test]
fn flt_006_a_fresh_router_row_wins_an_address_from_a_file_row_and_the_order_stays_fixed() {
    let t0 = Instant::now();
    let mut p = PushedLeases::default();
    p.replace_file(
        &file_key("dnsmasq"),
        vec![
            row(d(1, 1, "from-file")),
            row(d(2, 2, "from-file")),
            row(d(3, 3, "from-file")),
        ],
        true,
        t0,
    )
    .unwrap();
    p.replace("zeta", vec![row(d(4, 3, "from-pusher"))], t0)
        .unwrap();
    let routers = router_with(&[(5, 1, "from-router")]);
    let build = |routers: &HashMap<String, Polled>, silent: &[&str]| {
        let parts = pushed_parts(&p.snapshot(), &["zeta".to_owned()], t0);
        let stale: HashSet<String> = silent.iter().map(|s| (*s).to_owned()).collect();
        let v = ArcSwap::from_pointee(Leases::new());
        rebuild(routers, &parts, &v, &stale);
        (**v.load()).clone()
    };
    let v = build(&routers, &[]);
    let name = |v: &Leases, n: u8| v[&ip(n)].hostname.clone();
    assert_eq!(
        name(&v, 1).as_deref(),
        Some("from-router"),
        "a fresh router wins"
    );
    assert_eq!(name(&v, 2).as_deref(), Some("from-file"));
    assert_eq!(
        name(&v, 3).as_deref(),
        Some("from-pusher"),
        "`zeta` follows `file:dnsmasq` by name"
    );
    // The same router, silent for 15 minutes: the file's row wins.
    let v = build(&routers, &["udm"]);
    assert_eq!(name(&v, 1).as_deref(), Some("from-file"));
}

/// REQ: CLU-002, FLT-006 (ADR-267) — a file's rows are in this node's `devices.names` answer (so the
/// other members learn the names), recorded as pushed rows, marked like a router's.
#[test]
fn clu_002_the_exchange_carries_a_files_rows() {
    let src = crate::http::tests::sources();
    let t0 = Instant::now();
    src.pipeline
        .pushed_leases
        .lock()
        .unwrap()
        .replace_file(
            &file_key("dnsmasq"),
            vec![row(d(1, 1, "tv")), row(d(2, 2, "nas"))],
            true,
            t0,
        )
        .unwrap();
    let pushed = pushed_parts(
        &src.pipeline.pushed_leases.lock().unwrap().snapshot(),
        &[],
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
        HashSet::from([ip(1), ip(2)])
    );
}

/// A set at the cap ([`MAX_ENTRIES`] rows) of `10.<k>.x.y` addresses, each with a 253-byte host name.
fn full_set(k: usize) -> Vec<Row> {
    let name = char::from(b'a' + u8::try_from(k).unwrap())
        .to_string()
        .repeat(253);
    (0..MAX_ENTRIES)
        .map(|i| {
            row((
                format!("aa:bb:cc:{:02x}:{:02x}:{:02x}", k + 1, i / 256, i % 256),
                Ipv4Addr::new(
                    10,
                    u8::try_from(k).unwrap(),
                    u8::try_from(i / 250).unwrap(),
                    u8::try_from(i % 250 + 1).unwrap(),
                ),
                Some(name.clone()),
            ))
        })
        .collect()
}

/// REQ: CLU-002 (ADR-267, ADR-207) — what the exchange keeps when four files and the pushes are all
/// at their caps (10,240 rows, the most it can carry) and a router adds 1,500 rows, every host name
/// 253 bytes long. The order is the one of ADR-207, which the files do not change: every row
/// (routers' first, then the pushed and file rows) is kept bare before any host name is put back,
/// routers' names first. So (1) a router's rows and MACs are never cut: at a quarter of the frame
/// the file rows are what gives way, and (2) in the whole frame, where every row fits bare, it is a
/// router's host names that run out before any file row is cut (no file row is named at all). That
/// is a limit, not a goal: restoring a router's names before keeping the file rows would be a change
/// of ADR-207 (ADR-267, open for the owner); if it is made, this test is what changes.
#[test]
fn clu_002_a_files_rows_give_way_to_a_routers_in_a_full_exchange() {
    const ROUTER_ROWS: u32 = 1_500;
    let t0 = Instant::now();
    let long = |c: char| c.to_string().repeat(253);
    let mut p = PushedLeases::default();
    for (k, n) in ["a", "b", "c", "d"].into_iter().enumerate() {
        p.replace_file(&file_key(n), full_set(k), true, t0).unwrap();
    }
    p.replace("pusher", full_set(4), t0).unwrap();
    let router: Vec<Device> = (0..ROUTER_ROWS)
        .map(|i| {
            (
                format!("aa:bb:cc:ee:{:02x}:{:02x}", (i >> 8) & 0xff, i & 0xff),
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
    let routers = HashMap::from([(
        "udm".to_owned(),
        Polled {
            now: router.clone(),
            offline: Vec::new(),
            not_current: HashSet::new(),
        },
    )]);
    let parts = pushed_parts(&p.snapshot(), &[], t0);
    let v = ArcSwap::from_pointee(Leases::new());
    let won = rebuild(&routers, &parts, &v, &HashSet::new());
    let v = (**v.load()).clone();
    let others = 5 * MAX_ENTRIES;
    assert_eq!(v.len(), router.len() + others);
    // What an answer of `limit` bytes keeps: (router rows kept with their own MAC, file and pushed
    // rows kept, router host names kept, file and pushed host names kept).
    let shape = |limit: usize| {
        let out = crate::devices::encode_own(v.clone(), Leases::new(), &won, limit).unwrap();
        assert!(out.len() <= limit, "the answer is trimmed to the frame");
        let n: Names = serde_json::from_slice(&out).unwrap();
        let kept = router
            .iter()
            .filter(|d| n.routers.get(&d.1).is_some_and(|l| l.mac == d.0))
            .count();
        let named = router
            .iter()
            .filter(|d| n.routers.get(&d.1).is_some_and(|l| l.hostname.is_some()))
            .count();
        let other_rows = n.routers.keys().filter(|ip| ip.octets()[0] == 10).count();
        let other_names = n
            .routers
            .iter()
            .filter(|(ip, l)| ip.octets()[0] == 10 && l.hostname.is_some())
            .count();
        (kept, other_rows, named, other_names)
    };
    // (1) A quarter of the frame: far less than the rows need even without names (a bare row is
    // 51 bytes and twice its address's length, there are 11,740), and more than the router rows
    // alone need (1,500 of them at 80 bytes). The router's rows are all kept, with their MACs;
    // the file and pushed rows are what is cut; and no name is left for any of them.
    let (kept, other_rows, named, other_names) = shape(crate::devices::MAX_OWN_FRAME / 4);
    assert_eq!(
        kept,
        router.len(),
        "every router row keeps its place and MAC"
    );
    assert!(
        0 < other_rows && other_rows < others,
        "some file rows are kept and some are cut: {other_rows} of {others}"
    );
    assert!(
        named < router.len() && other_names == 0,
        "no file row is named while a router's name is cut: {other_names} file rows and {named} routers named"
    );
    // (2) The whole frame (a bare row of any kind is under 100 bytes, so all 11,740 fit): not one
    // row is cut and no file row is named, while a router's host names run out. This is the limit
    // ADR-267 says plainly: the names of a router can be cut before a file's rows are, and its
    // rows and MACs never are.
    let (kept, other_rows, named, other_names) = shape(crate::devices::MAX_OWN_FRAME);
    assert_eq!(
        kept,
        router.len(),
        "every router row keeps its place and MAC"
    );
    assert_eq!(other_rows, others, "no file row is cut in the whole frame");
    assert!(
        0 < named && named < router.len(),
        "some router names are cut, and some are not: {named} of {}",
        router.len()
    );
    assert_eq!(
        other_names, 0,
        "no file row is named: routers' names come first"
    );
}

/// REQ: FLT-006 (ADR-267) — the first line of a configuration says who reads what and whether MACs
/// count, and says that `identify` does nothing while `router_macs` is off.
#[test]
fn flt_006_the_start_line_says_whether_the_macs_count() {
    let names = entry(false).start_line(true);
    assert_eq!(names.level, Level::Info);
    assert!(
        names.text.contains("/tmp/dhcp.leases") && names.text.contains("host names only"),
        "{names:?}"
    );
    let ident = entry(true).start_line(true);
    assert!(
        ident.text.contains("MAC addresses identify devices"),
        "{ident:?}"
    );
    let off = entry(true).start_line(false);
    assert!(
        off.text.contains("router_macs") && off.text.contains("no effect"),
        "{off:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Real files
// ---------------------------------------------------------------------------------------------

/// REQ: FLT-006, CLU-004 (ADR-267) — a directory, a device file and a missing path are refused (no
/// read, the early metadata check), a dangling symlink is `not_found`, and a symlink to a regular
/// file is read, with the target's owner in the stamp.
#[test]
fn flt_006_a_directory_and_a_device_file_are_refused_and_a_symlink_to_a_file_is_read() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        read_file(dir.path(), None, true).unwrap_err(),
        ReadError::NotRegular
    );
    assert_eq!(
        read_file(Path::new("/dev/null"), None, true).unwrap_err(),
        ReadError::NotRegular
    );
    assert_eq!(
        read_file(&dir.path().join("missing"), None, true).unwrap_err(),
        ReadError::NotFound
    );
    let file = dir.path().join("dhcp.leases");
    std::fs::write(&file, leases(&[(1, 1, "tv")])).unwrap();
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let Look::Read(o) = read_file(&link, None, false).unwrap() else {
            panic!("a symlink to a regular file is read");
        };
        assert_eq!(o.bytes, leases(&[(1, 1, "tv")]).as_bytes());
        let Look::Read(direct) = read_file(&file, None, false).unwrap() else {
            panic!("read");
        };
        assert_eq!(o.stamp, direct.stamp, "the stamp is the target's");
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        assert_eq!(
            read_file(&dangling, None, true).unwrap_err(),
            ReadError::NotFound
        );
        let a = dir.path().join("loop-a");
        let b = dir.path().join("loop-b");
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        assert!(read_file(&a, None, true).is_err(), "a loop is no file");
    }
}

/// REQ: FLT-006, CLU-004 (ADR-267) — a file of exactly 1 MiB is read, one byte more is refused
/// before it is read (the length is asked for first, and the read itself is capped); nothing larger
/// is ever held.
#[test]
fn flt_006_a_file_over_1_mib_is_not_read_beyond_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big");
    let cap = usize::try_from(MAX_FILE_BYTES).unwrap();
    std::fs::write(&file, vec![b'\n'; cap]).unwrap();
    let Look::Read(o) = read_file(&file, None, true).unwrap() else {
        panic!("read");
    };
    assert_eq!(o.bytes.len(), cap);
    std::fs::write(&file, vec![b'\n'; cap + 1]).unwrap();
    assert_eq!(read_file(&file, None, true).unwrap_err(), ReadError::TooBig);
}

/// REQ: FLT-006 (ADR-267) — the stamp has the owner and mode in it: a `chmod` (no new modification
/// time) makes the next look read again instead of saying "unchanged", and the stamp read says the
/// file is no longer trusted.
#[cfg(unix)]
#[test]
fn flt_006_a_chmod_changes_the_stamp_so_a_read_follows() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("dhcp.leases");
    std::fs::write(&file, leases(&[(1, 1, "tv")])).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let Look::Read(first) = read_file(&file, None, false).unwrap() else {
        panic!("read");
    };
    assert!(
        matches!(
            read_file(&file, Some(&first.stamp), false),
            Ok(Look::Same(_))
        ),
        "unchanged, no read"
    );
    assert!(
        matches!(
            read_file(&file, Some(&first.stamp), true),
            Ok(Look::Read(_))
        ),
        "a read that is forced is a read"
    );
    let euid = current_euid();
    assert!(euid.is_some(), "/proc/self says who this test runs as");
    assert!(
        trusted(&first.stamp, euid),
        "a file of this user, mode 0644"
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
    let Look::Read(changed) = read_file(&file, Some(&first.stamp), false).unwrap() else {
        panic!("a chmod must be read again");
    };
    assert!(!trusted(&changed.stamp, euid), "writable by others");
}

// ---------------------------------------------------------------------------------------------
// The task
// ---------------------------------------------------------------------------------------------

/// The files of the mock: by path, their bytes and stamp.
type Files = HashMap<PathBuf, (Vec<u8>, Stamp)>;

/// What a test stands in for the file system: files by path, each with a stamp that changes with
/// every `put`, and a count of the reads that happened.
#[derive(Clone, Default)]
struct MockFs {
    files: Arc<Mutex<Files>>,
    version: Arc<AtomicU64>,
    reads: Arc<AtomicUsize>,
}

impl MockFs {
    fn put(&self, path: &str, text: &str, uid: u32, mode: u32) {
        let v = self.version.fetch_add(1, Ordering::SeqCst) + 1;
        let st = Stamp {
            modified: Some(SystemTime::UNIX_EPOCH + secs(v)),
            len: u64::try_from(text.len()).unwrap(),
            owner: Some(Owner { uid, gid: 0, mode }),
        };
        self.files
            .lock()
            .unwrap()
            .insert(PathBuf::from(path), (text.as_bytes().to_vec(), st));
    }

    fn env(&self, euid: Option<u32>) -> Env {
        let fs = self.clone();
        Env {
            read: Arc::new(move |path, last, force| {
                let files = fs.files.lock().unwrap();
                let (bytes, st) = files.get(path).ok_or(ReadError::NotFound)?;
                if !force && last == Some(st) {
                    return Ok(Look::Same(st.clone()));
                }
                fs.reads.fetch_add(1, Ordering::SeqCst);
                Ok(Look::Read(Opened {
                    bytes: bytes.clone(),
                    stamp: st.clone(),
                }))
            }),
            euid,
            now_unix: Arc::new(|| WALL),
        }
    }
}

fn fast() -> Timing {
    Timing {
        look: Duration::from_millis(20),
        reread: Duration::from_secs(60),
        read_timeout: Duration::from_secs(5),
    }
}

/// Waits (at most 40 seconds) until `ok`.
async fn wait_for(what: &str, ok: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(40);
    while !ok() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn set_entries(src: &crate::http::Sources, entries: &[(&str, &str, bool)]) {
    let mut cfg = (**src.config.load()).clone();
    cfg.dnsmasq_leases = entries
        .iter()
        .map(|(name, path, identify)| wayline_config::DnsmasqLeases {
            path: wayline_config::SafeString::new(*path).unwrap(),
            name: wayline_config::SafeString::new(*name).unwrap(),
            identify: *identify,
        })
        .collect();
    src.config.store(Arc::new(cfg));
}

fn held_names(src: &crate::http::Sources, key: &str) -> Option<Vec<Device>> {
    src.pipeline
        .pushed_leases
        .lock()
        .unwrap()
        .live_devices(key, Instant::now())
}

/// REQ: FLT-006, API-010 (ADR-267) — the task is always there: started with no entry it idles, and a
/// reload that adds the first one is read within a look; a changed `identify` reaches the stored set
/// with no new read; a changed path or a removed entry clears the set at once; and the file's own
/// changes (a rewrite in place that first empties it) are followed.
#[tokio::test]
async fn flt_006_an_entry_added_by_a_reload_is_read_and_a_removed_one_is_cleared() {
    let src = Arc::new(crate::http::tests::sources());
    let fs = MockFs::default();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run_with(
        Arc::clone(&src),
        stop_rx,
        fast(),
        fs.env(Some(1000)),
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fs.reads.load(Ordering::SeqCst), 0, "idle with no entry");
    assert!(held_names(&src, KEY).is_none());

    fs.put(
        "/tmp/dhcp.leases",
        &leases(&[(1, 1, "tv"), (2, 2, "nas")]),
        0,
        0o100_644,
    );
    set_entries(&src, &[("dnsmasq", "/tmp/dhcp.leases", false)]);
    wait_for("the first entry to be read", || {
        held_names(&src, KEY).is_some()
    })
    .await;
    assert_eq!(held_names(&src, KEY).unwrap().len(), 2);
    let identify = || {
        src.pipeline
            .pushed_leases
            .lock()
            .unwrap()
            .snapshot()
            .iter()
            .find(|s| s.source == KEY)
            .and_then(|s| s.identify)
    };
    assert_eq!(identify(), Some(false));
    let reads = fs.reads.load(Ordering::SeqCst);

    // identify flipped by a reload: no new read, the stored flag follows.
    set_entries(&src, &[("dnsmasq", "/tmp/dhcp.leases", true)]);
    wait_for("identify to reach the set", || identify() == Some(true)).await;
    assert_eq!(fs.reads.load(Ordering::SeqCst), reads, "no new read for it");

    // The file is rewritten in place: new devices are taken at once.
    fs.put(
        "/tmp/dhcp.leases",
        &leases(&[(1, 1, "tv"), (2, 2, "nas"), (3, 3, "cam")]),
        0,
        0o100_644,
    );
    wait_for("a new device", || {
        held_names(&src, KEY).is_some_and(|d| d.len() == 3)
    })
    .await;

    // A path change clears at once; the new path is then read.
    set_entries(&src, &[("dnsmasq", "/tmp/other.leases", true)]);
    wait_for("the set to clear", || held_names(&src, KEY).is_none()).await;
    fs.put(
        "/tmp/other.leases",
        &leases(&[(7, 7, "other")]),
        0,
        0o100_644,
    );
    wait_for("the new path to be read", || {
        held_names(&src, KEY).is_some_and(|d| d == [d_(7, 7, "other")])
    })
    .await;

    // Removed: cleared, and its metrics go.
    set_entries(&src, &[]);
    wait_for("the entry to go", || held_names(&src, KEY).is_none()).await;
    wait_for("its status to go", || {
        src.pipeline.lease_files.get("dnsmasq").is_none()
    })
    .await;
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}

/// `d` under another name, for use inside closures that shadow it.
fn d_(m: u8, last: u8, name: &str) -> Device {
    d(m, last, name)
}

/// REQ: FLT-006, CLU-004 (ADR-267) — a read that never returns (a dead mount) times out; the entry
/// is failing, no second read starts while the first is stuck, another entry is held up by one time
/// limit at most (the first look) and not after, and the late answer is taken when it comes. Real
/// time with a 300 ms limit: the reads are threads, which a paused clock would race.
#[tokio::test]
async fn flt_006_a_stalled_read_times_out_and_no_second_read_starts() {
    let src = Arc::new(crate::http::tests::sources());
    let fs = MockFs::default();
    fs.put("/tmp/ok.leases", &leases(&[(2, 2, "fine")]), 0, 0o100_644);
    let calls = Arc::new(AtomicUsize::new(0));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let inner = fs.env(Some(1000)).read;
    let env = Env {
        read: {
            let calls = Arc::clone(&calls);
            Arc::new(move |path, last, force| {
                if path == Path::new("/tmp/stuck.leases") {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // A dead mount: parked until the test lets go.
                    let _ = release_rx.lock().unwrap().recv();
                    return Ok(Look::Read(Opened {
                        bytes: leases(&[(1, 1, "late")]).into_bytes(),
                        stamp: root_file(1),
                    }));
                }
                inner(path, last, force)
            })
        },
        euid: Some(1000),
        now_unix: Arc::new(|| WALL),
    };
    set_entries(
        &src,
        &[
            ("stuck", "/tmp/stuck.leases", false),
            ("dnsmasq", "/tmp/ok.leases", false),
        ],
    );
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let timing = Timing {
        look: Duration::from_millis(20),
        reread: Duration::from_secs(60),
        read_timeout: Duration::from_millis(300),
    };
    let task = tokio::spawn(run_with(Arc::clone(&src), stop_rx, timing, env));
    wait_for("the other entry to be read", || {
        held_names(&src, KEY).is_some()
    })
    .await;
    // Many looks (20 ms each) pass while the first read is stuck.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "no second read while the first is stuck"
    );
    assert_eq!(
        src.pipeline.lease_files.get("stuck").map(|s| s.up),
        Some(false)
    );
    assert_eq!(
        held_names(&src, KEY).unwrap(),
        vec![d_(2, 2, "fine")],
        "the other entry was read"
    );
    // The mount comes back: the late answer is taken.
    release_tx.send(()).unwrap();
    wait_for("the late answer", || {
        held_names(&src, "file:stuck").is_some()
    })
    .await;
    assert_eq!(
        src.pipeline.lease_files.get("stuck").map(|s| s.up),
        Some(true)
    );
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}

/// REQ: CLU-004, OPS-007 (ADR-267) — dropping the runtime while a read is parked returns at once: the
/// read has a thread of its own (a detached `std::thread`), not a blocking task, which a runtime
/// would wait for at drop, holding the process after "stopped".
#[test]
fn clu_004_dropping_the_runtime_with_a_parked_read_returns_promptly() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let src = Arc::new(crate::http::tests::sources());
    set_entries(&src, &[("dnsmasq", "/tmp/dead-mount.leases", false)]);
    let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let env = Env {
        read: Arc::new(move |_, _, _| {
            let _ = started_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
            Err(ReadError::Io)
        }),
        euid: None,
        now_unix: Arc::new(|| WALL),
    };
    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    rt.spawn(run_with(Arc::clone(&src), stop_rx, fast(), env));
    started_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the read started");
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        drop(rt);
        let _ = done_tx.send(());
    });
    let dropped = done_rx.recv_timeout(Duration::from_secs(20));
    let _ = release_tx.send(());
    assert!(
        dropped.is_ok(),
        "the runtime waited for a parked read when it was dropped"
    );
}

/// REQ: FLT-006, API-010, T8.2 (ADR-267) — the whole path on a real file: the task reads it as this
/// user (a file this user owns, mode 0644, so `identify` counts), names the devices, follows an
/// in-place truncate-and-rewrite (the file empty for a moment, then whole), stops identifying when
/// the file is made group-writable, and keeps the names when the file goes away.
#[cfg(unix)]
#[tokio::test]
async fn t8_2_the_lease_file_task_names_devices_from_a_real_file_and_follows_a_reload() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dhcp.leases");
    let path_str = path.to_str().unwrap().to_owned();
    std::fs::write(&path, leases_now(&[(1, 1, "tv"), (2, 2, "nas")])).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let src = Arc::new(crate::http::tests::sources());
    set_entries(&src, &[("dnsmasq", &path_str, true)]);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run_with(
        Arc::clone(&src),
        stop_rx,
        fast(),
        Env::production(),
    ));
    let identify = || {
        src.pipeline
            .pushed_leases
            .lock()
            .unwrap()
            .snapshot()
            .iter()
            .find(|s| s.source == KEY)
            .and_then(|s| s.identify)
    };
    wait_for("the file to be read", || {
        held_names(&src, KEY).is_some_and(|d| d.len() == 2)
    })
    .await;
    assert_eq!(identify(), Some(true), "this user's file, mode 0644");

    // In place: truncate (an empty file), then write everything, and a new device.
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.flush().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            held_names(&src, KEY).unwrap().len(),
            2,
            "an empty file kept the set"
        );
        f.write_all(leases_now(&[(1, 1, "tv"), (2, 2, "nas"), (3, 3, "cam")]).as_bytes())
            .unwrap();
        f.flush().unwrap();
    }
    wait_for("the rewrite", || {
        held_names(&src, KEY).is_some_and(|d| d.len() == 3)
    })
    .await;

    // Made group-writable: names only, within a look.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).unwrap();
    wait_for("the chmod", || identify() == Some(false)).await;
    assert_eq!(held_names(&src, KEY).unwrap().len(), 3, "the names stay");
    let said = src.pipeline.lease_files.get("dnsmasq").unwrap();
    assert!(said.up && !said.identifies);

    // The file goes away: the set stays (it ages by the store's clocks), the entry is failing.
    std::fs::remove_file(&path).unwrap();
    wait_for("the failure", || {
        src.pipeline
            .lease_files
            .get("dnsmasq")
            .is_some_and(|s| !s.up)
    })
    .await;
    assert_eq!(held_names(&src, KEY).unwrap().len(), 3);
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}
