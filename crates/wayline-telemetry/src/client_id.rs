//! Devices recognized by client ID in the analytics (REQ: OBS-001, OBS-004; ADR-218).
//!
//! A device configured with an `id:` key (the DoT SNI label, the DoH path) reaches Wayline
//! through proxies, tunnels and networks whose addresses say nothing about it, so the per-device
//! structures, keyed by a 16-byte address, saw the proxy's address. The analytics now key every
//! query of such a device (whatever recognized it: its ID, an address, a MAC) by a synthetic
//! address made from the device's name, in `0100:0:0:1::/64`, beside the workloads' `100::/64`
//! ([`crate::workload`]). The aggregator thread substitutes it where it drains events, from the
//! event's `client_ref` (the device's configured index + 1), before the privacy level is applied,
//! for the analytics only: the query log, the live tail, and the exports keep the transport
//! address. Nothing derived from an ID is ever part of a key, and an unknown ID never gets one
//! (identification falls through to the address).
//!
//! A `client_ref` means a device only within the device list it was made with, so the table is a
//! list of spans: which key each `client_ref` had from when to when ([`Spans`]). The live drainer
//! keeps the two newest; the restart replay reads the node's saved history (`client-refs.json`).

/// The first 8 bytes of every client-ID device key: `0100:0000:0000:0001`, next to the workload
/// keys' `0100:0000:0000:0000` (RFC 6666's discard prefix) and disjoint from it.
pub const PREFIX: [u8; 8] = [0x01, 0, 0, 0, 0, 0, 0, 0x01];

/// REQ: OBS-001 (ADR-218, condition 4) — what a transport address inside a synthetic prefix (a
/// forged source, or one routed there by mistake) is counted as: `100:0:0:ffff::`, one fixed value
/// outside both key prefixes, so it can never stand for a workload or a device.
pub const FORGED: [u8; 16] = [0x01, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 0];

/// REQ: OBS-001 (ADR-218) — the analytics address of the configured device named `name`: the
/// prefix and the first 8 bytes of BLAKE3 of the name in lower case (the case folding of the
/// names' uniqueness check), so every node of a cluster gives a device the same key. No secret:
/// the key says no more than the name, which the analytics show anyway.
pub fn key(name: &str) -> [u8; 16] {
    let h = blake3::hash(name.to_ascii_lowercase().as_bytes());
    let mut k = [0u8; 16];
    k[..8].copy_from_slice(&PREFIX);
    k[8..].copy_from_slice(&h.as_bytes()[..8]);
    k
}

/// Whether `ip` (v4-mapped) is a client-ID device key.
#[inline]
pub fn is_key(ip: &[u8; 16]) -> bool {
    ip[..8] == PREFIX
}

/// The kinds of analytics address that are no device's real address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synthetic {
    /// A Kubernetes workload's key (ADR-150).
    Workload,
    /// A device recognized by client ID (ADR-218).
    Device,
    /// [`FORGED`]: a transport address that was in one of the prefixes above.
    Forged,
}

/// REQ: OBS-001, FLT-017 (ADR-218 condition 8, ADR-150) — the one check for an analytics address
/// that is no device's real address: every site that would read the query log by address, look an
/// address up (a reverse name, a MAC), classify a device, target it in a drill, or offer "Name
/// this device" asks it first. `None` for a real address.
#[inline]
pub fn synthetic(ip: &[u8; 16]) -> Option<Synthetic> {
    if crate::workload::is_key(ip) {
        Some(Synthetic::Workload)
    } else if is_key(ip) {
        Some(Synthetic::Device)
    } else if *ip == FORGED {
        Some(Synthetic::Forged)
    } else {
        None
    }
}

/// [`synthetic`] is `Some`.
#[inline]
pub fn is_synthetic(ip: &[u8; 16]) -> bool {
    synthetic(ip).is_some()
}

/// REQ: OBS-001 (ADR-218, condition 4) — a transport address as the analytics may count it: one in
/// a key prefix becomes [`FORGED`] (before any key is given), every other stays as it is. Two
/// 8-byte comparisons.
#[inline]
pub fn unforged(ip: [u8; 16]) -> [u8; 16] {
    if crate::workload::is_key(&ip) || is_key(&ip) {
        FORGED
    } else {
        ip
    }
}

/// Within this long of a change to the device list in a running process, a `client_ref` whose key
/// differs on the two sides gets none (the address): a query whose time was taken just before the
/// switch may have been identified just after it, or the other way round.
pub const GUARD_US: u64 = 1_000_000;

/// The keys `client_ref`s had over one stretch of time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// From when (microseconds since the Unix epoch).
    pub from_us: u64,
    /// When the process that used it stopped cleanly; `None` while it is in use, or when the
    /// process didn't stop cleanly (the next span's start ends it).
    pub to_us: Option<u64>,
    /// `(client_ref, key)`, sorted by `client_ref`: the devices that have an `id:` key.
    pub refs: Vec<(u32, [u8; 16])>,
}

impl Span {
    /// The key of `client_ref` in this span.
    #[inline]
    pub fn key(&self, client_ref: u32) -> Option<[u8; 16]> {
        self.refs
            .binary_search_by_key(&client_ref, |(r, _)| *r)
            .ok()
            .map(|i| self.refs[i].1)
    }
}

/// Most spans kept in the saved history.
pub const MAX_SPANS: usize = 256;
/// Most devices one span holds (a `client_ref` is a 16-bit index + 1).
pub const MAX_REFS: usize = 65_536;

/// REQ: OBS-001, OBS-004 (ADR-218) — the keys `client_ref`s had over time, oldest span first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spans {
    spans: Vec<Span>,
    /// The latest time recorded (a span's start, a clean stop); it never goes back.
    floor_us: u64,
}

impl Spans {
    /// Spans as saved: sorted by start, each one's refs sorted, deduplicated, and limited to device
    /// keys (anything else is dropped: a file is never trusted to name another kind of key).
    pub fn new(spans: Vec<Span>) -> Self {
        Self::restore(spans, 0)
    }

    /// [`Self::new`], with the latest time the history had recorded (`floor_us`, saved with it).
    pub fn restore(mut spans: Vec<Span>, floor_us: u64) -> Self {
        spans.retain(|s| s.to_us.is_none_or(|t| t >= s.from_us));
        for s in &mut spans {
            s.refs.retain(|(r, k)| *r != 0 && is_key(k));
            s.refs.sort_unstable_by_key(|(r, _)| *r);
            s.refs.dedup_by_key(|(r, _)| *r);
            s.refs.truncate(MAX_REFS);
        }
        spans.sort_by_key(|s| s.from_us);
        spans.dedup_by_key(|s| s.from_us);
        let recorded = spans
            .iter()
            .map(|s| s.to_us.unwrap_or(s.from_us).max(s.from_us))
            .max()
            .unwrap_or(0);
        let mut out = Self {
            spans,
            floor_us: floor_us.max(recorded),
        };
        out.cap(MAX_SPANS);
        out
    }

    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// The latest time recorded (a span's start, a clean stop).
    pub fn floor_us(&self) -> u64 {
        self.floor_us
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Whether any span holds a key: with none, nothing is ever keyed.
    pub fn any(&self) -> bool {
        self.spans.iter().any(|s| !s.refs.is_empty())
    }

    /// REQ: OBS-001, OBS-004 (ADR-218, ADR-040) — the key of `client_ref` at `ts_us`: the span in
    /// force then decides. A time no span covers (before the first, after a clean stop), and a time
    /// within [`GUARD_US`] of a change in a running process where the other side gives another key,
    /// get none: the address is kept rather than a device guessed. A binary search over the spans
    /// (two for the live drainer) and one over the span's devices: no allocation.
    pub fn key_at(&self, client_ref: u32, ts_us: u64) -> Option<[u8; 16]> {
        if client_ref == 0 {
            return None;
        }
        let i = self
            .spans
            .partition_point(|s| s.from_us <= ts_us)
            .checked_sub(1)?;
        let s = &self.spans[i];
        if s.to_us.is_some_and(|t| ts_us > t) {
            return None;
        }
        let k = s.key(client_ref);
        if i > 0 {
            let p = &self.spans[i - 1];
            if p.to_us.is_none()
                && ts_us < s.from_us.saturating_add(GUARD_US)
                && p.key(client_ref) != k
            {
                return None;
            }
        }
        if let Some(n) = self.spans.get(i + 1)
            && s.to_us.is_none()
            && ts_us.saturating_add(GUARD_US) > n.from_us
            && n.key(client_ref) != k
        {
            return None;
        }
        k
    }

    /// REQ: OBS-004 (ADR-218) — the device list changed at `from_us` (a start, a reload): a new span
    /// with `refs`, unless the span in force already has the same and is still open. The span
    /// before stays open-ended: queries in flight across the change still find it. A time before
    /// the last span's start is moved up to it (a clock step back never reorders the spans).
    /// Returns whether a span was added.
    pub fn push(&mut self, from_us: u64, mut refs: Vec<(u32, [u8; 16])>) -> bool {
        refs.retain(|(r, k)| *r != 0 && is_key(k));
        refs.sort_unstable_by_key(|(r, _)| *r);
        refs.dedup_by_key(|(r, _)| *r);
        if let Some(last) = self.spans.last()
            && last.to_us.is_none()
            && last.refs == refs
        {
            return false;
        }
        let from_us = self
            .spans
            .last()
            .map_or(from_us, |l| from_us.max(l.from_us.saturating_add(1)));
        self.spans.push(Span {
            from_us,
            to_us: None,
            refs,
        });
        self.floor_us = self.floor_us.max(from_us);
        self.cap(MAX_SPANS);
        true
    }

    /// REQ: OBS-004 (ADR-218, ADR-040) — [`Self::push`] for the saved history, whose times come
    /// from the wall clock across restarts. A time at or before the latest one recorded (a start
    /// whose clock is behind, such as a host without a real-time clock before NTP) can't tell the
    /// rows logged from then on from the earlier ones: from `from_us` on the history names nothing
    /// (the spans after it are dropped and the one in force is ended there), so those rows keep
    /// their addresses, until a later time past everything recorded starts a span again. What was
    /// recorded before `from_us` stays. Returns whether the history changed.
    pub fn record(&mut self, from_us: u64, refs: Vec<(u32, [u8; 16])>) -> bool {
        if self.floor_us == 0 || from_us > self.floor_us {
            return self.push(from_us, refs);
        }
        let before = self.spans.clone();
        self.spans.retain(|s| s.from_us < from_us);
        if let Some(last) = self.spans.last_mut() {
            last.to_us = Some(last.to_us.map_or(from_us, |t| t.min(from_us)));
        }
        self.spans != before
    }

    /// REQ: OBS-004 (ADR-218) — a clean stop at `to_us`: the span in force ends there. A span that
    /// has ended already (a start whose clock was behind ended it, [`Self::record`]) stays as it
    /// is: it never grows over the rows of the run that ended it.
    pub fn close(&mut self, to_us: u64) {
        if let Some(last) = self.spans.last_mut()
            && last.to_us.is_none()
        {
            last.to_us = Some(to_us.max(last.from_us));
        }
        self.floor_us = self.floor_us.max(to_us);
    }

    /// REQ: OBS-004 (ADR-218, condition 7) — keeps what can still name a row at or after
    /// `since_us` (the query log's retention): the span in force then and every later one.
    pub fn prune(&mut self, since_us: u64) {
        let mut first = self
            .spans
            .partition_point(|s| s.from_us <= since_us)
            .saturating_sub(1);
        // A span that ended (a clean stop) before the cut can't name a row after it.
        if self
            .spans
            .get(first)
            .is_some_and(|s| s.to_us.is_some_and(|t| t < since_us))
        {
            first += 1;
        }
        self.spans.drain(..first.min(self.spans.len()));
    }

    /// The newest `n` spans (the live drainer's table).
    #[must_use]
    pub fn newest(&self, n: usize) -> Self {
        Self {
            spans: self.spans[self.spans.len().saturating_sub(n)..].to_vec(),
            floor_us: self.floor_us,
        }
    }

    fn cap(&mut self, n: usize) {
        if self.spans.len() > n {
            let drop = self.spans.len() - n;
            self.spans.drain(..drop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(a: u8, b: u8, c: u8, d: u8) -> [u8; 16] {
        std::net::Ipv4Addr::new(a, b, c, d)
            .to_ipv6_mapped()
            .octets()
    }

    // REQ: FLT-006, OBS-001, FLT-017 (ADR-218) — a client-ID device's key is in its own prefix,
    // `100:0:0:1::/64`: never a workload key (`100::/64`), never a real address (IPv4-mapped or a
    // global IPv6 one), the same for every case of a name (the names' uniqueness check folds case),
    // and different for different names; the forged-source value is in neither prefix, and the
    // shared check tells all three kinds apart.
    #[test]
    fn flt_006_client_id_key_disjoint_from_workload_keys_and_addresses() {
        let k = key("Kids-Phone");
        assert!(is_key(&k));
        assert_eq!(k, key("kids-phone"), "the case of the name doesn't matter");
        assert_ne!(k, key("other-phone"));
        assert_eq!(
            std::net::Ipv6Addr::from(k).segments()[..4],
            [0x0100, 0, 0, 1],
            "100:0:0:1::/64"
        );
        let w = crate::workload::key("media/deploy/jellyfin");
        assert!(!is_key(&w) && !crate::workload::is_key(&k));
        assert_eq!(synthetic(&k), Some(Synthetic::Device));
        assert_eq!(synthetic(&w), Some(Synthetic::Workload));
        assert_eq!(synthetic(&FORGED), Some(Synthetic::Forged));
        assert!(!is_key(&FORGED) && !crate::workload::is_key(&FORGED));
        for real in [
            v4(10, 0, 0, 1),
            v4(192, 168, 1, 20),
            "2001:db8::1"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets(),
            "::1".parse::<std::net::Ipv6Addr>().unwrap().octets(),
            "100:0:0:2::1"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets(),
        ] {
            assert_eq!(synthetic(&real), None, "{real:?}");
            assert_eq!(unforged(real), real);
        }
        // A transport address in either key prefix is counted as the one forged value.
        assert_eq!(unforged(k), FORGED);
        assert_eq!(unforged(w), FORGED);
        assert_eq!(unforged(FORGED), FORGED);
        // Nothing but the name goes in: the ID is no input at all.
        let h = blake3::hash(b"kids-phone");
        assert_eq!(k[8..], h.as_bytes()[..8]);
    }

    // REQ: FLT-017, CLU-014, OBS-001 (ADR-218, condition 8) — in the aggregates, a client-ID
    // device's key is a client of its own (top clients, the last hour) but never a workload (no
    // workload counts) and never in a drill's tables (the seen table); the forged value neither.
    #[test]
    fn flt_006_client_id_key_counts_as_a_client_never_a_workload_or_drill_target() {
        use crate::agg::{HourSel, TopKind};
        use crate::event::{Name, Record};
        let mut agg = crate::Aggregates::new();
        let k = key("phone-a");
        let ts_s = 1_800_000_000;
        for ip in [k, k, FORGED] {
            let e = crate::QueryEvent {
                ts_us: ts_s * 1_000_000,
                client_ip: ip,
                client_ref: 1,
                group: 0,
                qtype: 1,
                qclass: 1,
                rcode: Some(0),
                status: crate::Status::Forwarded,
                proto: crate::Proto::Dot,
                flags: 0x8180,
                rule: None,
                upstream: 1,
                attempts: 1,
                t_total_us: 100,
                t_dnssec_us: 0,
                t_upstream_us: 90,
                resp_size: 60,
                answers: 1,
            };
            agg.record(&Record::Query(
                e,
                Name::from_wire(b"\x07example\x03com\x00"),
            ));
        }
        assert!(agg.workload_counts().is_empty(), "never a workload");
        assert!(agg.seen().clients.is_empty(), "never in a drill's tables");
        let tops = agg.top_names(TopKind::Clients, HourSel::Current, 10);
        let count = |ip: [u8; 16]| {
            tops.iter()
                .find(|t| t.key == crate::agg::client_text(ip))
                .map(|t| t.count)
        };
        assert_eq!(count(k), Some(2));
        assert_eq!(count(FORGED), Some(1));
        assert_eq!(
            crate::last_hour::rank(agg.last_hour_counts(ts_s + 1), 10).len(),
            2
        );
    }

    // REQ: OBS-004 (ADR-218, ADR-040) — a `client_ref` means the device of the span in force at the
    // time: never before the first span, never after a clean stop; close to a change within a
    // running process the two sides must agree, else the address is kept.
    #[test]
    fn obs_004_spans_name_a_ref_by_the_time() {
        let (a, b) = (key("phone-a"), key("phone-b"));
        let mut spans = Spans::default();
        assert!(spans.push(1_000_000_000, vec![(1, a), (2, b)]));
        assert!(
            !spans.push(1_500_000_000, vec![(2, b), (1, a)]),
            "same table: no span"
        );
        assert!(spans.push(2_000_000_000, vec![(1, b)]));
        assert_eq!(spans.key_at(1, 999_999_999), None, "before the first span");
        assert_eq!(spans.key_at(0, 1_200_000_000), None, "no device");
        assert_eq!(spans.key_at(1, 1_200_000_000), Some(a));
        assert_eq!(spans.key_at(2, 1_200_000_000), Some(b));
        assert_eq!(spans.key_at(1, 2_100_000_000), Some(b));
        assert_eq!(
            spans.key_at(2, 2_100_000_000),
            None,
            "phone-b moved to ref 1"
        );
        // Within a second of the change, ref 1's device differs on the two sides: the address.
        assert_eq!(spans.key_at(1, 2_000_000_000 - 10), None);
        assert_eq!(spans.key_at(1, 2_000_000_000 + 10), None);
        assert_eq!(spans.key_at(1, 2_000_000_000 - GUARD_US - 1), Some(a));
        assert_eq!(spans.key_at(1, 2_000_000_000 + GUARD_US), Some(b));
        // A clean stop ends the span: a later time is no device's.
        spans.close(3_000_000_000);
        assert_eq!(spans.key_at(1, 2_900_000_000), Some(b));
        assert_eq!(spans.key_at(1, 3_000_000_001), None);
        // The next process's start opens a new span even with the same table; no guard across it.
        assert!(spans.push(3_000_000_500, vec![(1, b)]));
        assert_eq!(spans.key_at(1, 3_000_000_600), Some(b));
        // Pruning keeps the span in force at the cut and every later one.
        let mut pruned = spans.clone();
        pruned.prune(2_500_000_000);
        assert_eq!(pruned.spans().len(), 2);
        assert_eq!(pruned.key_at(1, 2_600_000_000), Some(b));
        assert_eq!(pruned.newest(1).spans().len(), 1);
        // A saved list is cleaned up: unsorted spans, a non-device key, ref 0.
        let workload = crate::workload::key("ns/deploy/x");
        let loaded = Spans::new(vec![
            Span {
                from_us: 20,
                to_us: None,
                refs: vec![(3, a), (0, b), (2, workload)],
            },
            Span {
                from_us: 10,
                to_us: Some(15),
                refs: vec![],
            },
        ]);
        assert_eq!(loaded.spans()[0].from_us, 10);
        assert_eq!(loaded.spans()[1].refs, vec![(3, a)]);
    }

    // REQ: OBS-004 (ADR-218, ADR-040) — the saved history across restarts: a start whose clock is
    // at or behind what was recorded (a span's start, a clean stop) names nothing from then on; the
    // clean stop of that run doesn't stretch the span it ended; only a start past everything
    // recorded names rows again. A saved history keeps at most [`MAX_SPANS`] spans, the newest.
    #[test]
    fn obs_004_a_clock_behind_the_history_names_nothing() {
        let (a, b) = (key("phone-a"), key("phone-b"));
        let mut s = Spans::default();
        assert!(s.record(1_000, vec![(1, a)]));
        s.close(2_000);
        assert!(s.record(1_500, vec![(1, b)]));
        assert_eq!(s.key_at(1, 1_200), Some(a));
        assert_eq!(s.key_at(1, 1_600), None);
        s.close(1_900);
        assert_eq!(
            s.spans()[0].to_us,
            Some(1_500),
            "not stretched by that run's stop"
        );
        assert_eq!(s.key_at(1, 1_800), None);
        assert_eq!(s.floor_us(), 2_000);
        // At the latest recorded time: still behind, nothing changes.
        assert!(!s.record(2_000, vec![(1, b)]));
        assert_eq!(s.key_at(1, 2_100), None);
        assert!(s.record(2_001, vec![(1, b)]));
        assert_eq!(s.key_at(1, 2_100), Some(b));
        assert_eq!(s.key_at(1, 1_800), None);
        // The floor is saved with the spans; without it, the spans' own times give it.
        assert_eq!(Spans::restore(s.spans().to_vec(), 5_000).floor_us(), 5_000);
        assert_eq!(Spans::new(s.spans().to_vec()).floor_us(), 2_001);
        // The cap.
        let many: Vec<Span> = (0..300_u64)
            .map(|i| Span {
                from_us: i,
                to_us: None,
                refs: vec![(1, if i % 2 == 0 { a } else { b })],
            })
            .collect();
        let capped = Spans::new(many);
        assert_eq!(capped.spans().len(), MAX_SPANS);
        assert_eq!(
            capped.spans()[0].from_us,
            300 - u64::try_from(MAX_SPANS).unwrap()
        );
    }
}
