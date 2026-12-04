//! REQ: OBS-041 (ADR-225, ADR-227) — unit tests for distinct-clients wire parts, bounds,
//! trim-first order, hostile-input validation, cross-node merging, and schema fields.

use std::collections::BTreeSet;
use std::ops::Range as StdRange;

use wayline_telemetry::client_key::ClientKey;
use wayline_telemetry::clients::{self, MAX_CLIENTS, Sketch, encode_section, flags};

use super::super::clients::{count_invalid_sets, decode_set, encode_set};
use super::super::parts::{
    LastClientSlot, MAX_CLIENT_SET_B64, OverviewPart, PART_BYTES, PART_CLIENT_BYTES,
    PART_CLIENT_SLOTS, PartClients,
};
use super::*;

fn key(byte: u8) -> ClientKey {
    ClientKey::derive(&[byte; 32])
}

fn client_ip(i: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[12..16].copy_from_slice(&i.to_be_bytes());
    b[10] = 0xff;
    b[11] = 0xff;
    b
}

fn sketch_for(k: &ClientKey, range: StdRange<u32>) -> Sketch {
    let mut s = Sketch::new();
    for i in range {
        s.insert_hash(k.hash(&client_ip(i)));
    }
    s
}

fn section_b64(k: &ClientKey, range: StdRange<u32>, fl: u8) -> (u32, String) {
    let s = sketch_for(k, range);
    let est = s.estimate().min(u32::try_from(MAX_CLIENTS).unwrap());
    let sec = encode_section(k.kid(), fl, &s);
    (est, encode_set(&sec))
}

fn part_with_slot_answers(id: &str, plan: &Plan, indices: &[usize]) -> OverviewPart {
    let mut p = part(id);
    p.series.answers = vec![None; plan.buckets()];
    for &i in indices {
        p.series.answers[i] = Some(100);
    }
    p
}

fn inputs_range(
    range: Range,
    parts: Vec<(&str, OverviewPart)>,
    missing: Vec<MissingNode>,
) -> Inputs {
    let plan = Plan::new(range, NOW);
    let mut i = inputs(parts, view(false, vec![]), health(vec![]));
    i.range = range;
    i.plan = plan;
    i.missing = missing;
    i
}

// REQ: OBS-041 (ADR-225, ADR-227) — a set never appears in `TimeBucket` (golden key set).
#[test]
fn obs_041_a_set_is_never_in_a_time_bucket_or_an_existing_read() {
    let v = serde_json::to_value(TimeBucket::default()).unwrap();
    let keys: BTreeSet<String> = v.as_object().unwrap().keys().cloned().collect();
    assert!(
        !keys.contains("clients")
            && !keys.contains("clientSets")
            && !keys.contains("clientsOrMore")
            && !keys.contains("sets"),
        "TimeBucket must never hold client sets: {keys:?}"
    );
    // Golden key set of TimeBucket.
    let expected: BTreeSet<&str> = [
        "blockedByGroup",
        "byGroup",
        "byQtype",
        "byRcode",
        "byStatus",
        "slow",
        "startUnixSeconds",
        "total",
        "upstreamFailures",
        "upstreamQueries",
    ]
    .into_iter()
    .collect();
    for k in &expected {
        assert!(keys.contains(*k), "missing expected key {k} in {keys:?}");
    }
    assert_eq!(
        keys.len(),
        expected.len(),
        "unexpected keys in TimeBucket: {keys:?}"
    );
}

// REQ: OBS-041 — two nodes seeing overlapping devices merge by register max without double
// counting; 1h repeats a 5-minute slot across its 5 one-minute buckets and leaves the open slot
// null.
#[test]
fn obs_041_series_merge_without_double_counting() {
    let k = key(0x11);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let slot_idx = plan.buckets() - 2; // newest closed 5-minute slot before NOW
    let slot_s = times[slot_idx];

    // Node A sees 0..300, Node B sees 200..500 -> union is 500 distinct clients (NOT 600).
    let (na, seta) = section_b64(&k, 0..300, 0);
    let (nb, setb) = section_b64(&k, 200..500, 0);
    let mk = |id: &str, n: u32, set: String| {
        let mut p = part_with_slot_answers(id, &plan, &[slot_idx]);
        let mut ns = vec![0; plan.buckets()];
        let mut st = vec![0; plan.buckets()];
        let mut sets = vec![String::new(); plan.buckets()];
        ns[slot_idx] = n;
        st[slot_idx] = 1;
        sets[slot_idx] = set.clone();
        p.clients = Some(PartClients {
            step_s: 300,
            first_slot_s: times[0],
            n: ns,
            st,
            flags: vec![0; plan.buckets()],
            sets,
            thinned: false,
            last: Some(LastClientSlot {
                slot_s,
                n,
                flags: 0,
                set,
            }),
            why: None,
        });
        p
    };
    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", mk("a", na, seta)), ("b", mk("b", nb, setb))],
        vec![],
    ));
    let series = o.series.as_ref().unwrap();
    let merged = series.clients[slot_idx].expect("merged slot count");
    assert!(
        (450..=550).contains(&merged),
        "union of 0..300 and 200..500 should be ~500, not 600: got {merged}"
    );
    assert!(!series.clients_or_more[slot_idx], "exact union");
    assert!(
        series.clients[plan.buckets() - 1].is_none(),
        "open slot is null"
    );
    assert!(o.signals.clients.available);
    assert_eq!(o.signals.clients.active, Some(merged));
    assert_eq!(o.signals.clients.peak, Some(merged));
    assert_eq!(o.signals.clients.window_seconds, 300);
    assert!(!o.signals.clients.or_more);
    assert!(!o.signals.clients.saturated);
    assert_eq!(o.signals.clients.note, None);

    // 1h range: one 5-minute slot repeats across all 5 minute buckets inside it; open slot is null.
    let plan1h = Plan::new(Range::Hour, NOW);
    let t1 = plan1h.times();
    let first_slot_1h = t1[0] - t1[0] % 300;
    let closed_slot_1h = first_slot_1h + 300; // fully inside [t1[0], NOW)
    let (n1, set1) = section_b64(&k, 0..42, 0);
    let mut p1 = part("a");
    p1.series.answers = vec![Some(10); plan1h.buckets()];
    p1.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: first_slot_1h,
        n: vec![0, n1],
        st: vec![0, 1],
        flags: vec![0, 0],
        sets: vec![String::new(), set1.clone()],
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: closed_slot_1h,
            n: n1,
            flags: 0,
            set: set1,
        }),
        why: None,
    });
    let o1 = assemble(inputs_range(Range::Hour, vec![("a", p1)], vec![]));
    let s1 = o1.series.as_ref().unwrap();
    let in_slot: Vec<usize> = t1
        .iter()
        .enumerate()
        .filter(|(_, t)| **t >= closed_slot_1h && **t < closed_slot_1h + 300)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(in_slot.len(), 5);
    for idx in in_slot {
        assert_eq!(s1.clients[idx], Some(u64::from(n1)), "minute {idx}");
        assert!(!s1.clients_or_more[idx]);
    }
    assert!(
        s1.clients[plan1h.buckets() - 1].is_none(),
        "open slot in 1h is null"
    );
}

// REQ: OBS-041 (ADR-227) — clamping at 4,096 and cap rule: `orMore` and `saturated` come ONLY
// from `flags::CAPPED` (refusal in that slot), never from `estimate >= 4096`; a small slot in a
// full table keeps its own estimate with `orMore = true`.
#[test]
fn obs_041_a_slot_at_4096_shows_4096_or_more() {
    let k = key(0x22);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    // Build a sketch whose raw estimate is >= 4,096 (insert 5,000 clients).
    let big_sketch = sketch_for(&k, 0..5_000);
    assert!(big_sketch.estimate() >= 4_096, "fixture must exceed 4096");
    let big_uncapped = encode_set(&encode_section(k.kid(), 0, &big_sketch));
    let big_capped = encode_set(&encode_section(k.kid(), flags::CAPPED, &big_sketch));
    let (small_n, small_capped) = section_b64(&k, 0..200, flags::CAPPED);

    // Case 1: estimate >= 4,096 WITHOUT `flags::CAPPED` -> clamped to 4,096, NOT `orMore`, NOT
    // `saturated`.
    let mut p_uncapped = part_with_slot_answers("a", &plan, &[10]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut fl = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[10] = 4_096;
    st[10] = 1;
    sets[10] = big_uncapped.clone();
    p_uncapped.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: fl.clone(),
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[10],
            n: 4_096,
            flags: 0,
            set: big_uncapped,
        }),
        why: None,
    });
    let o_uncapped = assemble(inputs_range(
        Range::SixHours,
        vec![("a", p_uncapped)],
        vec![],
    ));
    let s_u = o_uncapped.series.as_ref().unwrap();
    assert_eq!(s_u.clients[10], Some(4_096), "clamped to 4,096");
    assert!(
        !s_u.clients_or_more[10],
        "estimate >= 4,096 without refusal must NOT set orMore"
    );
    assert!(!o_uncapped.signals.clients.saturated);
    assert!(!o_uncapped.signals.clients.or_more);

    // Case 2: slot 10 capped at 5,000 -> 4,096 + orMore; slot 11 small (200) capped -> ~200 +
    // orMore (NOT 4,096).
    let mut p_capped = part_with_slot_answers("a", &plan, &[10, 11]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[10] = 4_096;
    st[10] = 2;
    fl[10] = flags::CAPPED;
    sets[10] = big_capped.clone();
    n[11] = small_n;
    st[11] = 2;
    fl[11] = flags::CAPPED;
    sets[11] = small_capped;
    p_capped.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: fl,
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[10],
            n: 4_096,
            flags: flags::CAPPED,
            set: big_capped,
        }),
        why: None,
    });
    let o_capped = assemble(inputs_range(Range::SixHours, vec![("a", p_capped)], vec![]));
    let s_c = o_capped.series.as_ref().unwrap();
    assert_eq!(s_c.clients[10], Some(4_096));
    assert!(s_c.clients_or_more[10]);
    let v11 = s_c.clients[11].unwrap();
    assert!(
        (170..=230).contains(&v11),
        "small capped slot keeps its own estimate (~200), not 4096: got {v11}"
    );
    assert!(s_c.clients_or_more[11]);
    assert!(o_capped.signals.clients.saturated);
    assert!(o_capped.signals.clients.or_more);
}

// REQ: OBS-041 — a peer without sets (older build: `clients: None`) that answered queries in a
// slot makes that slot a lower bound (`orMore`), never 0; a slot where only that peer answered is
// null, never 0; note is `clients_partial`.
#[test]
fn obs_041_a_peer_without_sets_gives_an_or_more_never_a_zero() {
    let k = key(0x33);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let (na, seta) = section_b64(&k, 0..50, 0);

    let mut pa = part_with_slot_answers("a", &plan, &[20]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[20] = na;
    st[20] = 1;
    sets[20] = seta.clone();
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[20],
            n: na,
            flags: 0,
            set: seta,
        }),
        why: None,
    });

    // Older peer B: `clients: None`, had answers in slots 20 and 21.
    let mut pb = part_with_slot_answers("b", &plan, &[20, 21]);
    pb.recent = recent(50, 0, 0);
    pb.clients = None;

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa), ("b", pb)],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[20], Some(u64::from(na)));
    assert!(s.clients_or_more[20], "peer without sets -> lower bound");
    assert_eq!(s.clients[21], None, "no node has a set -> null, never 0");
    assert!(o.signals.clients.available);
    assert!(o.signals.clients.or_more);
    let note = o
        .signals
        .clients
        .note
        .as_ref()
        .expect("clients_partial note");
    assert_eq!(note.code, "clients_partial");
    assert_eq!(note.params.get("nodes"), Some(&CodedParam::Int(1)));
    assert_eq!(note.params.get("of"), Some(&CodedParam::Int(2)));
}

// REQ: OBS-041 — a missing node makes every slot and the active count a lower bound.
#[test]
fn obs_041_a_missing_node_makes_the_series_a_lower_bound() {
    let k = key(0x44);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let (na, seta) = section_b64(&k, 0..60, 0);

    let mut pa = part_with_slot_answers("a", &plan, &[30]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[30] = na;
    st[30] = 1;
    sets[30] = seta.clone();
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[30],
            n: na,
            flags: 0,
            set: seta,
        }),
        why: None,
    });

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa)],
        vec![MissingNode {
            node: "beta".into(),
            reason: "timeout".into(),
        }],
    ));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[30], Some(u64::from(na)));
    assert!(s.clients_or_more[30]);
    assert!(o.signals.clients.or_more);
    let note = o
        .signals
        .clients
        .note
        .as_ref()
        .expect("clients_partial note");
    assert_eq!(note.code, "clients_partial");
    assert_eq!(note.params.get("nodes"), Some(&CodedParam::Int(1)));
    assert_eq!(note.params.get("of"), Some(&CodedParam::Int(2)));
}

// REQ: OBS-041 (ADR-227) — over 7 days with two nodes (hour counts only, no sketches), each hour
// takes the max of the nodes' counts and says "at least" (`clientsOrMore = true`, note
// `clients_at_least`), and the open hour is always a lower bound.
#[test]
fn obs_041_seven_days_with_two_nodes_say_at_least() {
    let k = key(0x55);
    let plan = Plan::new(Range::Week, NOW);
    let times = plan.times();
    let (la, set_la) = section_b64(&k, 0..30, 0);
    let (lb, set_lb) = section_b64(&k, 20..50, 0);
    let last_slot_s = NOW - NOW % 300 - 300;
    let mk = |id: &str, h_count: u32, last_n: u32, last_set: String| {
        let mut p = part_with_slot_answers(id, &plan, &[10, 167]);
        let mut n = vec![0; plan.buckets()];
        let mut st = vec![0; plan.buckets()];
        n[10] = h_count;
        st[10] = 1;
        n[167] = 15;
        st[167] = 1;
        p.clients = Some(PartClients {
            step_s: 3600,
            first_slot_s: times[0],
            n,
            st,
            flags: vec![0; plan.buckets()],
            sets: Vec::new(),
            thinned: false,
            last: Some(LastClientSlot {
                slot_s: last_slot_s,
                n: last_n,
                flags: 0,
                set: last_set,
            }),
            why: None,
        });
        p
    };
    let o = assemble(inputs_range(
        Range::Week,
        vec![
            ("a", mk("a", 80, la, set_la)),
            ("b", mk("b", 120, lb, set_lb)),
        ],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[10], Some(120), "max of 80 and 120");
    assert!(s.clients_or_more[10], "7d with two nodes is a lower bound");
    assert!(s.clients_or_more[167], "open hour is always a lower bound");
    assert_eq!(o.signals.clients.window_seconds, 3600);
    assert!(o.signals.clients.or_more);
    assert!(
        o.signals
            .clients
            .active
            .is_some_and(|v| (40..=60).contains(&v)),
        "active comes from merged last 5-minute slot: {:?}",
        o.signals.clients.active
    );
    assert_eq!(
        o.signals.clients.note.as_ref().map(|c| c.code.as_str()),
        Some("clients_at_least")
    );
}

// REQ: OBS-041 (ADR-227) — over 7 days with one node, closed unflagged hours are exact (not
// lower bounds); the open hour containing NOW is still marked a lower bound.
#[test]
fn obs_041_seven_days_with_one_node_are_exact() {
    let plan = Plan::new(Range::Week, NOW);
    let times = plan.times();
    let last_slot_s = NOW - NOW % 300 - 300;
    let mut p = part_with_slot_answers("a", &plan, &[10, 167]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    n[10] = 75;
    st[10] = 1;
    n[167] = 12;
    st[167] = 1;
    p.clients = Some(PartClients {
        step_s: 3600,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: last_slot_s,
            n: 12,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let o = assemble(inputs_range(Range::Week, vec![("a", p)], vec![]));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[10], Some(75));
    assert!(!s.clients_or_more[10], "closed hour on one node is exact");
    assert_eq!(s.clients[167], Some(12));
    assert!(s.clients_or_more[167], "open hour is never complete");
    assert_eq!(o.signals.clients.window_seconds, 3600);
    assert_eq!(o.signals.clients.active, Some(12));
    assert!(!o.signals.clients.or_more);
}

// REQ: OBS-041 — masked traffic keeps the series (it counts source addresses) and says so via
// `masked = true` and `clients_masked`.
#[test]
fn obs_041_masked_clients_keep_the_series_and_say_so() {
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let mut p = part_with_slot_answers("a", &plan, &[15]);
    p.masked = true;
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    n[15] = 3;
    st[15] = 1;
    p.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[15],
            n: 3,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let o = assemble(inputs_range(Range::SixHours, vec![("a", p)], vec![]));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[15], Some(3), "series is kept when masked");
    assert!(!s.clients_or_more[15]);
    assert!(o.signals.clients.available);
    assert!(o.signals.clients.masked);
    assert_eq!(
        o.signals.clients.note.as_ref().map(|c| c.code.as_str()),
        Some("clients_masked")
    );
}

// REQ: OBS-041 — mixed privacy levels across nodes (one at 0 with sets, one at 2) hide the whole
// series.
#[test]
fn obs_041_mixed_privacy_hides_the_series() {
    let k = key(0x66);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let (na, seta) = section_b64(&k, 0..50, 0);
    let mut pa = part_with_slot_answers("a", &plan, &[20]);
    pa.privacy = 0;
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[20] = na;
    st[20] = 1;
    sets[20] = seta.clone();
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[20],
            n: na,
            flags: 0,
            set: seta,
        }),
        why: None,
    });
    let mut pb = part_with_slot_answers("b", &plan, &[20]);
    pb.privacy = 2;
    pb.clients = None;

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa), ("b", pb)],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    assert!(s.clients.iter().all(Option::is_none));
    assert!(s.clients_or_more.iter().all(|b| !*b));
    assert!(!o.signals.clients.available);
    assert_eq!(o.signals.clients.active, None);
    assert_eq!(o.signals.clients.peak, None);
    let note = o.signals.clients.note.as_ref().expect("clients_privacy");
    assert_eq!(note.code, "clients_privacy");
    assert_eq!(note.params.get("privacyLevel"), Some(&CodedParam::Int(2)));
}

// REQ: OBS-041 (ADR-227) — sets are grouped by `kid` per slot: same-key sets merge cleanly,
// while sets under another key are grouped separately and reported as lower bounds (max of
// groups), never merged together and never dropped.
#[test]
fn obs_041_sets_with_another_key_are_not_merged() {
    let k1 = key(0x71);
    let k2 = key(0x72);
    assert_ne!(k1.kid(), k2.kid());
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();

    // Slot 10: A(k1: 0..60) + B(k2: 0..90) -> NOT merged (would look like ~150); max group (~90)
    // with orMore = true.
    // Slot 11: A(k1: 0..50) + B(k1: 25..75 -> union ~75) + C(k2: 0..40) -> k1 group ~75 vs k2
    // group ~40 -> max (~75) with orMore = true.
    // Slot 12: A(k2: 0..40) + B(k2: 20..60) -> same key k2 -> union ~60 with orMore = false!
    let alpha_10 = section_b64(&k1, 0..60, 0);
    let beta_10 = section_b64(&k2, 0..90, 0);
    let alpha_11 = section_b64(&k1, 0..50, 0);
    let beta_11 = section_b64(&k1, 25..75, 0);
    let gamma_11 = section_b64(&k2, 0..40, 0);
    let alpha_12 = section_b64(&k2, 0..40, 0);
    let beta_12 = section_b64(&k2, 20..60, 0);

    let mk = |id: &str, entries: &[(usize, u32, String)]| {
        let idx: Vec<usize> = entries.iter().map(|(i, _, _)| *i).collect();
        let mut p = part_with_slot_answers(id, &plan, &idx);
        let mut n = vec![0; plan.buckets()];
        let mut st = vec![0; plan.buckets()];
        let mut sets = vec![String::new(); plan.buckets()];
        for (i, count, s) in entries {
            n[*i] = *count;
            st[*i] = 1;
            sets[*i] = s.clone();
        }
        p.clients = Some(PartClients {
            step_s: 300,
            first_slot_s: times[0],
            n,
            st,
            flags: vec![0; plan.buckets()],
            sets,
            thinned: false,
            last: None,
            why: None,
        });
        p
    };

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![
            (
                "a",
                mk(
                    "a",
                    &[
                        (10, alpha_10.0, alpha_10.1),
                        (11, alpha_11.0, alpha_11.1),
                        (12, alpha_12.0, alpha_12.1),
                    ],
                ),
            ),
            (
                "b",
                mk(
                    "b",
                    &[
                        (10, beta_10.0, beta_10.1),
                        (11, beta_11.0, beta_11.1),
                        (12, beta_12.0, beta_12.1),
                    ],
                ),
            ),
            ("c", mk("c", &[(11, gamma_11.0, gamma_11.1)])),
        ],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    let v10 = s.clients[10].expect("slot 10");
    assert!(
        (80..=105).contains(&v10),
        "slot 10 must be max group (~90), not union across keys (~150): {v10}"
    );
    assert!(s.clients_or_more[10], "mixed keys -> lower bound");

    let v11 = s.clients[11].expect("slot 11");
    assert!(
        (65..=85).contains(&v11),
        "slot 11 merges within k1 (~75) and takes max against k2 (~40): {v11}"
    );
    assert!(s.clients_or_more[11], "mixed keys -> lower bound");

    let v12 = s.clients[12].expect("slot 12");
    assert!(
        (50..=70).contains(&v12),
        "slot 12 same key merges cleanly (~60): {v12}"
    );
    assert!(!s.clients_or_more[12], "same key in slot 12 -> exact");
}

// REQ: OBS-041, OBS-045, CLU-004 (ADR-227) — a part at every cap with 288 dense client sets stays
// within 256 KiB as JSON, for plain ASCII and for multibyte / control-character texts; and a
// quiet part with 288 dense sets caps its sets at 48 KiB keeping the newest slots.
#[test]
fn obs_041_a_part_with_sets_stays_within_256_kib() {
    let k = key(0x88);
    let (_, dense) = section_b64(&k, 0..1_000, 0);
    assert_eq!(dense.len(), MAX_CLIENT_SET_B64);

    let full_clients = || PartClients {
        step_s: 300,
        first_slot_s: NOW - NOW % 300 - 288 * 300,
        n: vec![1_000; PART_CLIENT_SLOTS],
        st: vec![1; PART_CLIENT_SLOTS],
        flags: vec![0; PART_CLIENT_SLOTS],
        sets: vec![dense.clone(); PART_CLIENT_SLOTS],
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: NOW - NOW % 300 - 300,
            n: 1_000,
            flags: 0,
            set: dense.clone(),
        }),
        why: None,
    };

    // Quiet part: 48 KiB policy cap keeps the newest sets and clears the older ones.
    let mut quiet = part("a");
    quiet.clients = Some(full_clients());
    let q_cut = quiet.bounded(MAX_BUCKETS);
    let qc = q_cut.clients.as_ref().unwrap();
    assert!(qc.thinned, "288 dense sets exceed 48 KiB -> thinned");
    let kept_bytes: usize = qc
        .sets
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.len() + 3)
        .sum();
    assert!(
        kept_bytes <= PART_CLIENT_BYTES && kept_bytes > 0,
        "kept_bytes={kept_bytes}"
    );
    assert!(qc.sets[0].is_empty(), "oldest set dropped");
    assert!(
        !qc.sets[PART_CLIENT_SLOTS - 1].is_empty(),
        "newest set kept"
    );
    assert_eq!(qc.n.len(), PART_CLIENT_SLOTS, "counts stay");

    // All-caps part + 288 dense sets, in ASCII and in multibyte / control characters.
    for ch in [None, Some('\u{1D11E}'), Some('\u{1}')] {
        let mut p = match ch {
            None => part_at_the_caps(),
            Some(c) => filled(part_at_the_caps(), c),
        };
        p.clients = Some(full_clients());
        let cut = p.bounded(MAX_BUCKETS);
        let bytes = serde_json::to_vec(&cut).unwrap().len();
        assert!(
            bytes <= PART_BYTES,
            "ch={ch:?}: {bytes} bytes > {PART_BYTES}"
        );
        assert!(!cut.reasons.is_empty(), "most serious reason stays");
    }
}

// REQ: OBS-041, CLU-004 (ADR-227) — when a part exceeds 256 KiB, client sets thin FIRST (before
// markers, reasons, peers, or upstreams), keeping the counts and the most serious reason intact.
#[test]
fn obs_041_sets_thin_before_anything_with_a_level() {
    let k = key(0x99);
    let (_, dense) = section_b64(&k, 0..1_000, 0);
    let mut p = part_at_the_caps();
    // Baseline all-caps part is ~235-240 KiB, leaving ~16 KiB headroom. Adding 48 KiB of dense
    // sets pushes it over 256 KiB, so sets must thin before a single marker or reason is dropped!
    p.reasons.insert(0, reason("severe", "servfail_rate", None));
    p.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: NOW - NOW % 300 - 288 * 300,
        n: vec![1_000; PART_CLIENT_SLOTS],
        st: vec![1; PART_CLIENT_SLOTS],
        flags: vec![0; PART_CLIENT_SLOTS],
        sets: vec![dense.clone(); PART_CLIENT_SLOTS],
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: NOW - NOW % 300 - 300,
            n: 1_000,
            flags: 0,
            set: dense,
        }),
        why: None,
    });
    let cut = p.bounded(MAX_BUCKETS);
    let bytes = serde_json::to_vec(&cut).unwrap().len();
    assert!(bytes <= PART_BYTES, "{bytes} bytes");
    let c = cut.clients.as_ref().unwrap();
    assert!(c.thinned);
    let kept_sets = c.sets.iter().filter(|s| !s.is_empty()).count();
    assert!(
        kept_sets < 46,
        "sets thinned below the 48 KiB cap to stay within 256 KiB (kept {kept_sets})"
    );
    // Markers and reasons were untouched while sets gave way.
    assert_eq!(
        cut.markers.len(),
        PART_MARKERS,
        "markers stay while sets thin"
    );
    assert_eq!(
        cut.reasons.len(),
        PART_REASONS,
        "reasons stay while sets thin"
    );
    assert_eq!(cut.reasons[0].level, "severe");
    assert_eq!(c.n.len(), PART_CLIENT_SLOTS, "counts stay");
}

// REQ: OBS-041, OBS-045 — a summary with populated `signals.clients` (`windowSeconds`, `orMore`,
// `note`) still fits within 4 KB (`SUMMARY_BYTES`).
#[test]
fn obs_041_a_summary_still_fits_4_kb() {
    let plan = Plan::new(Range::Week, NOW);
    let times = plan.times();
    let mut p = part_at_the_caps();
    p.masked = true;
    p.clients = Some(PartClients {
        step_s: 3600,
        first_slot_s: times[0],
        n: vec![250; plan.buckets()],
        st: vec![1; plan.buckets()],
        flags: vec![flags::CAPPED; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: NOW - NOW % 300 - 300,
            n: 250,
            flags: flags::CAPPED,
            set: String::new(),
        }),
        why: None,
    });
    let mut i = inputs_range(Range::Week, vec![("a", p)], vec![]);
    i.detail = Detail::Summary;
    let o = assemble(i);
    assert!(o.signals.clients.available);
    assert_eq!(o.signals.clients.window_seconds, 3600);
    assert!(o.signals.clients.or_more);
    assert!(o.signals.clients.saturated);
    let bytes = serde_json::to_vec(&HealthSummary::from(&o)).unwrap().len();
    assert!(bytes <= SUMMARY_BYTES, "{bytes} bytes");
}

// REQ: OBS-041 — OpenAPI schema exposes the additive fields (`windowSeconds`, `orMore`,
// `clientsOrMore`).
#[test]
fn obs_041_the_schema_has_the_new_fields() {
    use utoipa::OpenApi as _;
    let doc = serde_json::to_value(crate::ApiDoc::openapi()).unwrap();
    let schemas = doc["components"]["schemas"].as_object().unwrap();
    let cs = schemas["ClientsSignal"]["properties"].as_object().unwrap();
    assert!(cs.contains_key("windowSeconds"), "{cs:?}");
    assert!(cs.contains_key("orMore"), "{cs:?}");
    let os = schemas["OverviewSeries"]["properties"].as_object().unwrap();
    assert!(os.contains_key("clientsOrMore"), "{os:?}");
}

// REQ: OBS-041 (ADR-227) — hostile peer inputs in `PartClients` are bounded, clamped, or refused
// without ever panicking.
#[test]
fn obs_041_hostile_part_clients_are_bounded_and_refused() {
    let k = key(0xaa);
    // 1. Bad base64, oversized base64, count section masquerading as sketch, invalid rank/order.
    assert!(decode_set("").is_none());
    assert!(decode_set("!!!not-base64!!!").is_none());
    assert!(decode_set(&"A".repeat(MAX_CLIENT_SET_B64 + 4)).is_none());
    let count_sec = encode_set(&clients::count_section(k.kid(), 0, 50));
    assert!(
        decode_set(&count_sec).is_none(),
        "KIND_COUNT must never decode as a sketch"
    );
    // Rank 56 in sparse body.
    let bad_rank = encode_set(&[1, clients::KIND_SPARSE, 1, 0, 0, 1, 0, 56, 0]);
    assert!(decode_set(&bad_rank).is_none());
    // Unsorted sparse indexes (idx 5 then idx 5).
    let unsorted = encode_set(&[
        1,
        clients::KIND_SPARSE,
        1,
        0,
        0,
        2,
        0,
        (5u16 << 6 | 1).to_le_bytes()[0],
        (5u16 << 6 | 1).to_le_bytes()[1],
        (5u16 << 6 | 1).to_le_bytes()[0],
        (5u16 << 6 | 1).to_le_bytes()[1],
    ]);
    assert!(decode_set(&unsorted).is_none());
    // Short dense body.
    let short_dense = encode_set(&[1, clients::KIND_DENSE, 1, 0, 0, 0, 0, 0]);
    assert!(decode_set(&short_dense).is_none());

    // 2. Bad `step_s` or misaligned `first_slot_s` drops `clients`.
    for (step_s, first_slot_s) in [(0, 0), (60, 600), (300, 301), (3600, 3900)] {
        let mut p = part("bad");
        p.clients = Some(PartClients {
            step_s,
            first_slot_s,
            n: vec![10],
            st: vec![1],
            ..PartClients::default()
        });
        assert!(
            p.bounded(MAX_BUCKETS).clients.is_none(),
            "step={step_s} first={first_slot_s}"
        );
    }

    // 3. Oversized arrays, n > 4096, unknown flag bits, invalid sets are clamped/truncated.
    let mut p = part("hostile");
    p.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: NOW - NOW % 300 - 300 * 10,
        n: vec![999_999; 5_000],
        st: vec![1; 5_000],
        flags: vec![0xF0; 5_000],
        sets: vec![bad_rank; 5_000],
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: NOW - NOW % 300 - 300,
            n: 999_999,
            flags: 0xF0,
            set: "A".repeat(MAX_CLIENT_SET_B64 + 8),
        }),
        why: Some("x".repeat(500)),
    });
    let cut = p.bounded(MAX_BUCKETS);
    let c = cut.clients.as_ref().unwrap();
    assert_eq!(c.n.len(), PART_CLIENT_SLOTS);
    assert!(c.n.iter().all(|v| *v == 4_096), "counts clamped to 4,096");
    assert!(c.flags.iter().all(|f| *f == 0), "unknown flag bits masked");
    assert_eq!(c.last.as_ref().unwrap().n, 4_096);
    assert_eq!(c.last.as_ref().unwrap().set, "");
    assert!(c.why.as_ref().unwrap().chars().count() <= parts::PART_NAME);
}

// REQ: OBS-041 — when a node has no privacy key (`why: "no_key"`), `clients_not_recorded` reports
// `reason = "no_key"`.
#[test]
fn obs_041_no_key_reports_clients_not_recorded_with_reason() {
    let plan = Plan::new(Range::SixHours, NOW);
    let mut p = part("a");
    p.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: plan.from_s,
        why: Some("no_key".into()),
        ..PartClients::default()
    });
    let o = assemble(inputs_range(Range::SixHours, vec![("a", p)], vec![]));
    assert!(!o.signals.clients.available);
    let note = o.signals.clients.note.as_ref().expect("note");
    assert_eq!(note.code, "clients_not_recorded");
    assert_eq!(
        note.params.get("reason"),
        Some(&CodedParam::Text("no_key".into()))
    );
}

// REQ: OBS-041 — Memo separates live privacy levels so raising privacy never serves a cached
// level-0 answer.
#[tokio::test]
async fn obs_041_memo_separates_live_privacy_levels() {
    let memo = Memo::default();
    let k0 = (Range::SixHours, Detail::Full, String::new(), 0);
    let k2 = (Range::SixHours, Detail::Full, String::new(), 2);
    let a0 = memo.get(k0, |_turn| async { an_answer() }).await.unwrap();
    let a2 = memo.get(k2, |_turn| async { an_answer() }).await.unwrap();
    assert!(
        !Arc::ptr_eq(&a0, &a2),
        "level 0 and level 2 must not share a cached overview"
    );
}

// REQ: OBS-041 (ADR-227) — two-node summary mode (`series_sets = false`, `last` exact union):
// `peak` comes from a count-only multi-node slot (lower bound), so `signals.clients.orMore` must
// be true even when `active` is an exact union.
#[test]
fn obs_041_summary_peak_from_two_nodes_sets_signal_or_more() {
    let k = key(0x51);
    let plan = Plan::new(Range::Day, NOW);
    let times = plan.times();
    let peak_idx = 100; // 15+ hours ago, well closed
    let last_idx = plan.buckets() - 2; // newest closed 5-minute slot
    let last_s = times[last_idx];
    let (alpha_last_n, alpha_last_set) = section_b64(&k, 0..20, 0);
    let (beta_last_n, beta_last_set) = section_b64(&k, 10..30, 0);

    let mk = |id: &str, peak_n: u32, last_n: u32, last_set: String| {
        let mut p = part(id);
        let mut n = vec![0; plan.buckets()];
        let mut st = vec![0; plan.buckets()];
        n[peak_idx] = peak_n;
        st[peak_idx] = 1;
        n[last_idx] = last_n;
        st[last_idx] = 1;
        p.clients = Some(PartClients {
            step_s: 300,
            first_slot_s: times[0],
            n,
            st,
            flags: vec![0; plan.buckets()],
            sets: Vec::new(), // detail=summary omits per-slot sketches
            thinned: false,
            last: Some(LastClientSlot {
                slot_s: last_s,
                n: last_n,
                flags: 0,
                set: last_set,
            }),
            why: None,
        });
        p
    };

    let mut i = inputs_range(
        Range::Day,
        vec![
            ("a", mk("a", 100, alpha_last_n, alpha_last_set)),
            ("b", mk("b", 100, beta_last_n, beta_last_set)),
        ],
        vec![],
    );
    i.detail = Detail::Summary;
    let o = assemble(i);
    assert!(o.signals.clients.available);
    assert_eq!(o.signals.clients.peak, Some(100));
    assert!(
        o.signals
            .clients
            .active
            .is_some_and(|v| (25..=35).contains(&v)),
        "exact union of 0..20 and 10..30: {:?}",
        o.signals.clients.active
    );
    assert!(
        o.signals.clients.or_more,
        "peak is a two-node count-only lower bound, so signals.clients.orMore must be true"
    );
    assert_eq!(
        o.signals.clients.note.as_ref().map(|c| c.code.as_str()),
        Some("clients_at_least")
    );
}

// REQ: OBS-041 (ADR-227) — an old `last` slot (4 hours old, older than three 5-minute slots) must
// not be reported as `active` ("now"): `active` is `None` while `peak` stays on a range that
// covers the old slot, and on a 1h range (older than the range) `available` is false.
#[test]
fn obs_041_stale_last_slot_is_not_reported_as_active() {
    let plan6 = Plan::new(Range::SixHours, NOW);
    let t6 = plan6.times();
    let old_idx = 24; // 4 hours before NOW
    let old_s = t6[old_idx];
    assert!(NOW - old_s >= 4 * 3600 - 300);

    let mut p6 = part_with_slot_answers("a", &plan6, &[old_idx]);
    let mut n = vec![0; plan6.buckets()];
    let mut st = vec![0; plan6.buckets()];
    n[old_idx] = 42;
    st[old_idx] = 1;
    p6.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: t6[0],
        n,
        st,
        flags: vec![0; plan6.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: old_s,
            n: 42,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let o6 = assemble(inputs_range(Range::SixHours, vec![("a", p6)], vec![]));
    assert!(o6.signals.clients.available);
    assert_eq!(
        o6.signals.clients.active, None,
        "a 4-hour-old slot must not be shown as active"
    );
    assert_eq!(o6.signals.clients.peak, Some(42));

    // Same 4-hour-old `last` on a 1h range: older than the range, so neither active nor peak.
    let plan1 = Plan::new(Range::Hour, NOW);
    let mut p1 = part("a");
    p1.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: plan1.from_s - plan1.from_s % 300,
        n: vec![0; 12],
        st: vec![0; 12],
        flags: vec![0; 12],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: old_s,
            n: 42,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let o1 = assemble(inputs_range(Range::Hour, vec![("a", p1)], vec![]));
    assert!(!o1.signals.clients.available);
    assert_eq!(o1.signals.clients.active, None);
    assert_eq!(o1.signals.clients.peak, None);
}

// REQ: OBS-041, CLU-004 (ADR-227) — a peer sending a `last.slot_s` in the future (> now + 1 slot)
// cannot hijack `signals.clients.active` from honest peers.
#[test]
fn obs_041_future_peer_last_slot_cannot_hijack_active() {
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let honest_s = NOW - NOW % 300 - 300;
    let future_s = NOW - NOW % 300 + 3600;

    let mut pa = part("a");
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n: vec![0; plan.buckets()],
        st: vec![0; plan.buckets()],
        flags: vec![0; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: honest_s,
            n: 25,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let mut pb = part("b");
    pb.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n: vec![0; plan.buckets()],
        st: vec![0; plan.buckets()],
        flags: vec![0; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: future_s,
            n: 4_000,
            flags: 0,
            set: String::new(),
        }),
        why: None,
    });
    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa), ("b", pb.clone())],
        vec![],
    ));
    assert_eq!(
        o.signals.clients.active,
        Some(25),
        "future peer last.slot_s must be ignored/clamped"
    );
    // `OverviewPart::bounded_at` also drops a future `last.slot_s` (> now + 300).
    let bounded_pb = pb.bounded_at(plan.buckets(), NOW);
    assert!(
        bounded_pb.clients.as_ref().unwrap().last.is_none(),
        "bounded_at drops peer last.slot_s beyond now + 300"
    );
}

// REQ: OBS-041 (ADR-227) — a part with `clients: Some` whose slot has `st == 0` while that part
// answered queries in that slot marks the merged slot as a lower bound (`orMore = true`), never 0.
#[test]
fn obs_041_st_zero_with_answers_in_slot_marks_or_more() {
    let k = key(0x52);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let idx = plan.buckets() - 2;
    let (na, seta) = section_b64(&k, 0..40, 0);

    let mut pa = part_with_slot_answers("a", &plan, &[idx]);
    let mut n = vec![0; plan.buckets()];
    let mut st = vec![0; plan.buckets()];
    let mut sets = vec![String::new(); plan.buckets()];
    n[idx] = na;
    st[idx] = 1;
    sets[idx] = seta.clone();
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n,
        st,
        flags: vec![0; plan.buckets()],
        sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[idx],
            n: na,
            flags: 0,
            set: seta,
        }),
        why: None,
    });

    // Peer B has `clients: Some(...)`, answered in `idx`, but has `st[idx] == 0` (no set for it).
    let mut pb = part_with_slot_answers("b", &plan, &[idx]);
    pb.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n: vec![0; plan.buckets()],
        st: vec![0; plan.buckets()],
        flags: vec![0; plan.buckets()],
        sets: Vec::new(),
        thinned: false,
        last: None,
        why: None,
    });

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa), ("b", pb)],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[idx], Some(u64::from(na)));
    assert!(
        s.clients_or_more[idx],
        "st == 0 with answers on another node must mark slot as lower bound"
    );
    assert!(o.signals.clients.or_more);
}

// REQ: OBS-041, CLU-004 (ADR-227) — an invalid sketch string inside a peer part never panics
// during merge, falls back to the peer's clamped count with `orMore = true`, and is counted by
// `count_invalid_sets`.
#[test]
fn obs_041_invalid_sketch_in_merge_falls_back_to_count_with_or_more() {
    let k = key(0x53);
    let plan = Plan::new(Range::SixHours, NOW);
    let times = plan.times();
    let idx = plan.buckets() - 2;
    let (alpha_n, alpha_set) = section_b64(&k, 0..30, 0);

    let mut pa = part_with_slot_answers("a", &plan, &[idx]);
    let mut alpha_counts = vec![0; plan.buckets()];
    let mut alpha_states = vec![0; plan.buckets()];
    let mut alpha_sets = vec![String::new(); plan.buckets()];
    alpha_counts[idx] = alpha_n;
    alpha_states[idx] = 1;
    alpha_sets[idx] = alpha_set.clone();
    pa.clients = Some(PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n: alpha_counts,
        st: alpha_states,
        flags: vec![0; plan.buckets()],
        sets: alpha_sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[idx],
            n: alpha_n,
            flags: 0,
            set: alpha_set,
        }),
        why: None,
    });

    // Peer B sends a malformed base64 sketch in the series and an oversized sketch in `last`.
    let mut pb = part_with_slot_answers("b", &plan, &[idx]);
    let mut beta_counts = vec![0; plan.buckets()];
    let mut beta_states = vec![0; plan.buckets()];
    let mut beta_sets = vec![String::new(); plan.buckets()];
    beta_counts[idx] = 70;
    beta_states[idx] = 1;
    beta_sets[idx] = "!!!corrupt-sketch!!!".into();
    let pb_clients = PartClients {
        step_s: 300,
        first_slot_s: times[0],
        n: beta_counts,
        st: beta_states,
        flags: vec![0; plan.buckets()],
        sets: beta_sets,
        thinned: false,
        last: Some(LastClientSlot {
            slot_s: times[idx],
            n: 70,
            flags: 0,
            set: "A".repeat(MAX_CLIENT_SET_B64 + 4),
        }),
        why: None,
    };
    assert_eq!(count_invalid_sets(&pb_clients), 2);
    pb.clients = Some(pb_clients);

    let o = assemble(inputs_range(
        Range::SixHours,
        vec![("a", pa), ("b", pb)],
        vec![],
    ));
    let s = o.series.as_ref().unwrap();
    assert_eq!(s.clients[idx], Some(70), "falls back to max count (70)");
    assert!(
        s.clients_or_more[idx],
        "invalid sketch in merge must set orMore"
    );
    assert_eq!(o.signals.clients.active, Some(70));
    assert!(o.signals.clients.or_more);
}

// REQ: OBS-041 — timing of building, bounding, and merging 3 nodes × 288 slots (24 h) at 30,
// 100, and 1,000 clients per slot.
#[test]
#[ignore = "numbers for the benchmark: run with --release --ignored --nocapture"]
fn obs_041_bench_part_build_and_merge_288_slots_3_nodes() {
    let k = key(0xbb);
    let plan = Plan::new(Range::Day, NOW);
    let times = plan.times();
    assert_eq!(plan.buckets(), 288);
    for clients_n in [30u32, 100, 1_000] {
        // Pre-build 3 distinct overlapping sketches per slot shape.
        let (na, sa) = section_b64(&k, 0..clients_n, 0);
        let (nb, sb) = section_b64(&k, clients_n / 3..clients_n + clients_n / 3, 0);
        let (nc, sc) = section_b64(&k, (clients_n * 2) / 3..clients_n + (clients_n * 2) / 3, 0);
        let mk_raw = |id: &str, n: u32, set: &str| {
            let mut p = part(id);
            p.series.answers = vec![Some(500); 288];
            p.clients = Some(PartClients {
                step_s: 300,
                first_slot_s: times[0],
                n: vec![n; 288],
                st: vec![1; 288],
                flags: vec![0; 288],
                sets: vec![set.to_owned(); 288],
                thinned: false,
                last: Some(LastClientSlot {
                    slot_s: times[286],
                    n,
                    flags: 0,
                    set: set.to_owned(),
                }),
                why: None,
            });
            p
        };

        let t_build = std::time::Instant::now();
        let pa = mk_raw("a", na, &sa).bounded(288);
        let pb = mk_raw("b", nb, &sb).bounded(288);
        let pc = mk_raw("c", nc, &sc).bounded(288);
        let build_elapsed = t_build.elapsed();
        let part_bytes = serde_json::to_vec(&pa).unwrap().len();

        let t_merge = std::time::Instant::now();
        let o = assemble(inputs_range(
            Range::Day,
            vec![("a", pa), ("b", pb), ("c", pc)],
            vec![],
        ));
        let merge_elapsed = t_merge.elapsed();
        assert!(o.signals.clients.available);
        eprintln!(
            "obs_041 bench: 288 slots x 3 nodes at {clients_n} clients/slot: build+bound 3 parts {build_elapsed:?} ({part_bytes} B/part), merge+assemble {merge_elapsed:?}, active={:?}",
            o.signals.clients.active
        );
    }
}
