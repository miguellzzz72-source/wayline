//! REQ: DNS-011, NFR-001, NFR-004 (ADR-217) — the DNSSEC validator's question cache: an upstream
//! group's answers to the validator's own NS, DS, DNSKEY and SOA questions, kept so that a
//! validation, or the next one, doesn't ask the same question again while the answer holds.
//!
//! - What is kept is the answer as the group gave it. The validation library checks it again each
//!   time it is served, so a bogus answer stays bogus; only when it was fetched changes.
//! - An answer is kept only while every record in it holds: the smallest TTL of its records (for a
//!   denial, also the SOA's negative TTL, RFC 2308), the smallest original TTL its signatures sign,
//!   the earliest expiration of its signatures, and [`KEEP_AT_MOST`]. One with a signature that has
//!   expired or isn't valid yet isn't kept. TTLs are served lowered by the time the answer has been
//!   kept.
//! - Questions asked while the same question is out wait for its answer within their own budget,
//!   and take it whether it is kept or not; a failure isn't shared (the waiter asks itself, with its
//!   whole budget).
//! - Bounded by entries and bytes, and no answer over [`MAX_ANSWER`] bytes is kept. When full, the
//!   expired answers go first, then the half that expires soonest (as ADR-203's memory of zones).
//! - Which questions may be asked of it, and which entries a validation used, `dnssec.rs` decides:
//!   never the validation's own question, and a validation that ends bogus, indeterminate or
//!   without an answer drops what it used ([`QuestionCache::forget`]).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use wayline_proto::{NameBuf, rcode, records, rtype, summarize};
use tokio::sync::watch;

use crate::dnssec::Stats;

/// The longest an answer is kept, whatever its TTLs say: as long as a zone proven unsigned is
/// trusted (ADR-098's 15 minutes).
pub(crate) const KEEP_AT_MOST: Duration = Duration::from_mins(15);
/// The largest answer kept, in bytes: a zone can't fill the cache with a few large key sets.
pub(crate) const MAX_ANSWER: usize = 4096;
/// A group's cache: at most this many entries...
pub(crate) const GROUP_ENTRIES: usize = 2048;
/// ...and this many bytes (the answers, and [`ENTRY_OVERHEAD`] for each entry).
pub(crate) const GROUP_BYTES: usize = 4 << 20;
/// A bogus answer's second validation (ADR-201) has a cache of its own per group and member left
/// out, with this share of a group's bounds (ADR-201's share of the validation cache).
pub(crate) const RETRY_SHARE: usize = 8;
/// What an entry costs besides its answer: its key and its slot in the map, and the map's own
/// bookkeeping, about.
pub(crate) const ENTRY_OVERHEAD: usize = std::mem::size_of::<(Key, Slot)>() + 16;

/// REQ: DNS-011 (ADR-217) — what an answer is kept under: the question's name (lowercase, as every
/// [`NameBuf`]), type and class. The rest of the question is the same for every question a group
/// handle asks (DO and CD set, no client subnet), and the trust anchors, the negative trust anchors,
/// the group and the member left out are fixed for a cache (one per validator, group and member left
/// out; a reload builds a new validator).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    name: NameBuf,
    qtype: u16,
    qclass: u16,
}

impl Key {
    pub(crate) fn new(name: NameBuf, qtype: u16, qclass: u16) -> Self {
        Self {
            name,
            qtype,
            qclass,
        }
    }

    /// REQ: DNS-011 (ADR-230) — the question's name, type and class.
    pub(crate) fn name(&self) -> &NameBuf {
        &self.name
    }

    pub(crate) fn qtype(&self) -> u16 {
        self.qtype
    }

    pub(crate) fn qclass(&self) -> u16 {
        self.qclass
    }
}

/// REQ: DNS-011 (ADR-217) — whether a validator question of type `qtype` and class `qclass` may be
/// answered from the cache: NS, DS, DNSKEY and SOA, class IN.
pub(crate) fn keeps(qtype: u16, qclass: u16) -> bool {
    qclass == 1 && matches!(qtype, rtype::NS | rtype::DS | rtype::DNSKEY | rtype::SOA)
}

/// A kept answer.
#[derive(Debug, Clone)]
pub(crate) struct Kept {
    bytes: Arc<[u8]>,
    /// The member that gave it, and after how many attempts.
    pub(crate) upstream_id: u16,
    pub(crate) attempts: u8,
    /// When it was kept, and until when it holds.
    stored: Instant,
    until: Instant,
    /// Which entry this is: a validation drops the entries it used by their ids, so it never drops
    /// a newer answer kept under the same key meanwhile.
    pub(crate) id: u64,
}

impl Kept {
    /// `answer`, passed on to the questions waiting for it without being kept: no entry (id 0).
    pub(crate) fn passing(answer: &Fetched<'_>) -> Self {
        Self {
            bytes: Arc::from(answer.bytes),
            upstream_id: answer.by.0,
            attempts: answer.by.1,
            stored: answer.now,
            until: answer.now,
            id: 0,
        }
    }

    /// Whether it is an entry of the cache (one a validation that ends in doubt drops), rather
    /// than an answer passed on to a waiting question without being kept.
    pub(crate) fn is_entry(&self) -> bool {
        self.id != 0
    }

    /// The answer as it is served at `now`: its TTLs lowered by the whole seconds it has been kept.
    pub(crate) fn bytes_at(&self, now: Instant) -> Vec<u8> {
        let mut out = self.bytes.to_vec();
        let age =
            u32::try_from(now.saturating_duration_since(self.stored).as_secs()).unwrap_or(u32::MAX);
        if age > 0 {
            lower_ttls(&mut out, age);
        }
        out
    }
}

/// Lowers every TTL in `msg` (the OPT record's field isn't one) by `by` seconds, to 0 at least.
fn lower_ttls(msg: &mut [u8], by: u32) {
    let Ok(it) = records(msg) else {
        return;
    };
    let offsets: Vec<usize> = it
        .flatten()
        .filter(|r| !r.is_opt())
        .map(|r| r.ttl_off)
        .collect();
    for off in offsets {
        if let Some(field) = msg.get_mut(off..off + 4) {
            let mut ttl = [0u8; 4];
            ttl.copy_from_slice(field);
            field.copy_from_slice(&u32::from_be_bytes(ttl).saturating_sub(by).to_be_bytes());
        }
    }
}

/// REQ: DNS-011, NFR-004 (ADR-217) — what the cache makes of an answer the group gave a validator
/// question, read once: whether it is an answer to the question (NOERROR or NXDOMAIN, not
/// truncated) rather than a failure, which a waiting question may take whether it is kept or not;
/// and how long it may be kept ([`keep_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Assessed {
    pub(crate) answered: bool,
    pub(crate) keep: Option<Duration>,
}

/// [`Assessed`] for `msg` at `now` (Unix seconds): one summary and one walk of its records.
pub(crate) fn assess(msg: &[u8], now: u32) -> Assessed {
    let Ok(s) = summarize(msg) else {
        return Assessed {
            answered: false,
            keep: None,
        };
    };
    let answered =
        (s.rcode == rcode::NOERROR || s.rcode == rcode::NXDOMAIN) && !s.header.flags.tc();
    let keep = if answered {
        keep_summarized(msg, &s, now)
    } else {
        None
    };
    Assessed { answered, keep }
}

/// REQ: DNS-011 (ADR-217) — how long `msg`, an upstream group's answer, may be kept at `now` (Unix
/// seconds, the low 32 bits as RRSIG times are, RFC 4034 §3.1.5): `None` when it isn't kept. Kept
/// are NOERROR and NXDOMAIN answers that aren't truncated, hold at least one answer or authority
/// record and at most [`MAX_ANSWER`] bytes; for the smallest TTL of their records (for a denial,
/// also min(SOA TTL, SOA MINIMUM)) and the smallest original TTL their signatures sign (RFC 4035
/// §5.3.3: the TTLs themselves aren't signed), until the earliest expiration of their signatures,
/// and at most [`KEEP_AT_MOST`]. A TTL with its top bit set counts as 0 (RFC 2181 §8). An answer
/// with a signature that has expired, or isn't valid yet, isn't kept; nor is one with nothing left
/// to keep it for (0 s).
pub(crate) fn keep_for(msg: &[u8], now: u32) -> Option<Duration> {
    assess(msg, now).keep
}

/// [`keep_for`] for an answer already summarized as `s` (an answer to the question): the rest of
/// the checks and one walk of its records.
fn keep_summarized(msg: &[u8], s: &wayline_proto::ResponseSummary, now: u32) -> Option<Duration> {
    if msg.len() > MAX_ANSWER || (s.header.ancount == 0 && s.header.nscount == 0) {
        return None;
    }
    let ttl = |t: u32| if t & 0x8000_0000 == 0 { t } else { 0 };
    let mut secs = ttl(s.min_ttl?);
    if let Some(negative) = s.negative_ttl {
        secs = secs.min(ttl(negative));
    }
    // `a` is before `b` in serial-number order (RFC 1982), as `bogus_reason` reads them.
    let before = |a: u32, b: u32| a != b && b.wrapping_sub(a) < 0x8000_0000;
    for r in records(msg).ok()? {
        let r = r.ok()?;
        if r.is_opt() {
            continue;
        }
        secs = secs.min(ttl(r.ttl));
        if r.rtype == rtype::RRSIG {
            let d = r.rdata(msg);
            if d.len() < 16 {
                return None;
            }
            let original = u32::from_be_bytes([d[4], d[5], d[6], d[7]]);
            let expiration = u32::from_be_bytes([d[8], d[9], d[10], d[11]]);
            let inception = u32::from_be_bytes([d[12], d[13], d[14], d[15]]);
            if !before(now, expiration) || before(now, inception) {
                return None;
            }
            secs = secs.min(ttl(original)).min(expiration.wrapping_sub(now));
        }
    }
    let keep = Duration::from_secs(u64::from(secs)).min(KEEP_AT_MOST);
    (!keep.is_zero()).then_some(keep)
}

/// An entry: a kept answer, or a question being asked now (its outcome, once it has one).
#[derive(Debug)]
pub(crate) enum Slot {
    Ready(Kept),
    Asking {
        id: u64,
        outcome: watch::Receiver<Option<Kept>>,
    },
}

impl Slot {
    /// What it costs against the byte bound.
    fn cost(&self) -> usize {
        match self {
            Self::Ready(k) => k.bytes.len() + ENTRY_OVERHEAD,
            Self::Asking { .. } => ENTRY_OVERHEAD,
        }
    }
}

/// What [`QuestionCache::lookup`] found.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // a value returned once per lookup and taken apart at once
pub(crate) enum Lookup {
    /// A kept answer.
    Hit(Kept),
    /// The question is being asked by another validation: wait for its outcome ([`shared`]); and
    /// the id of the leader that asks it ([`Leader::id`]).
    Wait(watch::Receiver<Option<Kept>>, u64),
    /// Nothing: ask, and tell the waiting ones the outcome through the [`Leader`].
    Lead(Leader),
    /// Nothing, and no room to note the question: ask without sharing it.
    Ask,
}

/// REQ: DNS-011, NFR-001 (ADR-217) — one validator's cache for one upstream group (or for one group
/// and member left out).
#[derive(Debug)]
pub(crate) struct QuestionCache {
    inner: Mutex<Inner>,
    max_entries: usize,
    max_bytes: usize,
    /// Where the kept answers are counted (`wayline_dnssec_question_cache_entries` and `_bytes`).
    stats: Arc<Stats>,
}

#[derive(Debug, Default)]
struct Inner {
    map: HashMap<Key, Slot>,
    /// What the entries cost: their answers, and [`ENTRY_OVERHEAD`] each.
    cost: usize,
    /// The kept answers, and their bytes.
    kept: usize,
    kept_bytes: usize,
    next_id: u64,
}

impl Inner {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn insert(&mut self, key: &Key, slot: Slot, stats: &Stats) {
        self.cost += slot.cost();
        if let Slot::Ready(k) = &slot {
            self.kept += 1;
            self.kept_bytes += k.bytes.len();
            stats.question_cache_entries.fetch_add(1, Ordering::Relaxed);
            stats
                .question_cache_bytes
                .fetch_add(k.bytes.len() as u64, Ordering::Relaxed);
        }
        if let Some(old) = self.map.insert(*key, slot) {
            self.forgot(&old, stats);
        }
    }

    fn remove(&mut self, key: &Key, stats: &Stats) {
        if let Some(old) = self.map.remove(key) {
            self.forgot(&old, stats);
        }
    }

    /// `slot` left the map.
    fn forgot(&mut self, slot: &Slot, stats: &Stats) {
        self.cost = self.cost.saturating_sub(slot.cost());
        if let Slot::Ready(k) = slot {
            self.kept = self.kept.saturating_sub(1);
            self.kept_bytes = self.kept_bytes.saturating_sub(k.bytes.len());
            stats.question_cache_entries.fetch_sub(1, Ordering::Relaxed);
            stats
                .question_cache_bytes
                .fetch_sub(k.bytes.len() as u64, Ordering::Relaxed);
        }
    }

    /// Removes the kept answers `drop` picks.
    fn drop_kept(&mut self, stats: &Stats, drop: impl Fn(&Kept) -> bool) {
        let gone: Vec<Key> = self
            .map
            .iter()
            .filter(|(_, s)| matches!(s, Slot::Ready(k) if drop(k)))
            .map(|(k, _)| *k)
            .collect();
        for key in &gone {
            self.remove(key, stats);
        }
    }

    /// Whether an entry costing `cost` fits within the bounds, making room at `now` when it
    /// doesn't: the expired answers first, then the half of the kept answers that expires soonest.
    /// A question being asked is never removed.
    fn room_for(
        &mut self,
        cost: usize,
        bounds: (usize, usize),
        now: Instant,
        stats: &Stats,
    ) -> bool {
        let (entries, bytes) = bounds;
        let fits = |i: &Self| i.map.len() < entries && i.cost + cost <= bytes;
        if cost > bytes || entries == 0 {
            return false;
        }
        if fits(self) {
            return true;
        }
        self.drop_kept(stats, |k| k.until <= now);
        if fits(self) {
            return true;
        }
        let mut until: Vec<Instant> = self
            .map
            .values()
            .filter_map(|s| match s {
                Slot::Ready(k) => Some(k.until),
                Slot::Asking { .. } => None,
            })
            .collect();
        if until.is_empty() {
            return false;
        }
        // REQ: NFR-001 (ADR-217, ADR-203's pattern) — O(n), only when full: the soonest-expiring
        // half goes (with any that expire at the same instant as the last of that half).
        let half = until.len().div_ceil(2);
        let (_, last, _) = until.select_nth_unstable(half - 1);
        let last = *last;
        self.drop_kept(stats, |k| k.until <= last);
        fits(self)
    }
}

impl QuestionCache {
    /// A cache of at most `max_entries` entries and `max_bytes` bytes; its kept answers are counted
    /// in `stats`.
    pub(crate) fn new(max_entries: usize, max_bytes: usize, stats: Arc<Stats>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            max_entries,
            max_bytes,
            stats,
        }
    }

    /// What the cache has for `key` at `now`: a kept answer, a question being asked, or nothing
    /// (then the caller leads: it asks, and its [`Leader`] reports the outcome).
    pub(crate) fn lookup(self: &Arc<Self>, key: &Key, now: Instant) -> Lookup {
        let mut g = self.inner.lock();
        match g.map.get(key) {
            Some(Slot::Ready(k)) if k.until > now => return Lookup::Hit(k.clone()),
            Some(Slot::Asking { outcome, id }) => return Lookup::Wait(outcome.clone(), *id),
            Some(Slot::Ready(_)) => g.remove(key, &self.stats),
            None => {}
        }
        if !g.room_for(ENTRY_OVERHEAD, self.bounds(), now, &self.stats) {
            return Lookup::Ask;
        }
        let id = g.id();
        let (tx, rx) = watch::channel(None);
        g.insert(key, Slot::Asking { id, outcome: rx }, &self.stats);
        Lookup::Lead(Leader {
            cache: Arc::clone(self),
            key: *key,
            id,
            tx,
            done: false,
        })
    }

    /// Keeps `answer`, the group's answer for `key`, when it may be kept ([`keep_for`]) and there is
    /// room, unless another entry holds the key: the entry kept.
    pub(crate) fn store(&self, key: &Key, answer: &Fetched<'_>) -> Option<Kept> {
        let keep = keep_for(answer.bytes, answer.unix)?;
        let mut g = self.inner.lock();
        self.store_locked(&mut g, key, answer, keep)
    }

    fn store_locked(
        &self,
        g: &mut Inner,
        key: &Key,
        answer: &Fetched<'_>,
        keep: Duration,
    ) -> Option<Kept> {
        let cost = answer.bytes.len() + ENTRY_OVERHEAD;
        if g.map.contains_key(key) || !g.room_for(cost, self.bounds(), answer.now, &self.stats) {
            return None;
        }
        let kept = Kept {
            bytes: Arc::from(answer.bytes),
            upstream_id: answer.by.0,
            attempts: answer.by.1,
            stored: answer.now,
            until: answer.now + keep,
            id: g.id(),
        };
        g.insert(key, Slot::Ready(kept.clone()), &self.stats);
        Some(kept)
    }

    /// REQ: DNS-011 (ADR-217) — drops the kept answers `used` names (by key and entry id): those a
    /// validation that ended bogus, indeterminate or without an answer used. A newer answer kept
    /// under the same key meanwhile, and a question being asked, stay.
    pub(crate) fn forget(&self, used: &[(Key, u64)]) {
        if used.is_empty() {
            return;
        }
        let mut g = self.inner.lock();
        for (key, id) in used {
            if matches!(g.map.get(key), Some(Slot::Ready(k)) if k.id == *id) {
                g.remove(key, &self.stats);
            }
        }
    }

    /// REQ: DNS-011 (ADR-217, ADR-184) — how much longer the answer kept for `key` holds at `now`;
    /// `None` when none is kept.
    pub(crate) fn remaining(&self, key: &Key, now: Instant) -> Option<Duration> {
        match self.inner.lock().map.get(key) {
            Some(Slot::Ready(k)) => Some(k.until.saturating_duration_since(now)),
            _ => None,
        }
    }

    /// The kept answers, and their bytes (tests, metrics).
    pub(crate) fn size(&self) -> (usize, usize) {
        let g = self.inner.lock();
        (g.kept, g.kept_bytes)
    }

    /// Test support: the kept answers as they will be `by` from now, kept and holding that much
    /// earlier (a test's clock: they are served with their TTLs lowered by that age, and expire
    /// that much sooner). One that can't be moved that far back goes.
    pub(crate) fn age(&self, by: Duration) {
        let mut g = self.inner.lock();
        let mut gone = Vec::new();
        for (key, slot) in &mut g.map {
            if let Slot::Ready(k) = slot {
                match (k.stored.checked_sub(by), k.until.checked_sub(by)) {
                    (Some(stored), Some(until)) => (k.stored, k.until) = (stored, until),
                    _ => gone.push(*key),
                }
            }
        }
        for key in &gone {
            g.remove(key, &self.stats);
        }
    }

    fn bounds(&self) -> (usize, usize) {
        (self.max_entries, self.max_bytes)
    }

    /// `key`'s question, which `id` was asking, ended with `answer` (`None`: it failed), which may be
    /// kept for `keep` ([`assess`]): kept then. Its entry leaves the map either way, unless another
    /// took the key.
    fn settle(
        &self,
        key: &Key,
        id: u64,
        answer: Option<&Fetched<'_>>,
        keep: Option<Duration>,
    ) -> Option<Kept> {
        let mut g = self.inner.lock();
        if matches!(g.map.get(key), Some(Slot::Asking { id: i, .. }) if *i == id) {
            g.remove(key, &self.stats);
        }
        self.store_locked(&mut g, key, answer?, keep?)
    }
}

/// An answer the group gave a validator question: its bytes, the member that gave it and after how
/// many attempts, when it arrived, and the Unix time then (seconds, for its signatures' validity).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fetched<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) by: (u16, u8),
    pub(crate) now: Instant,
    pub(crate) unix: u32,
}

impl Drop for QuestionCache {
    /// Its kept answers leave the counts with it (a reload's validator replaces its caches).
    fn drop(&mut self) {
        let g = self.inner.get_mut();
        self.stats
            .question_cache_entries
            .fetch_sub(g.kept as u64, Ordering::Relaxed);
        self.stats
            .question_cache_bytes
            .fetch_sub(g.kept_bytes as u64, Ordering::Relaxed);
    }
}

/// REQ: DNS-011 (ADR-217) — the validation that asks a question others may wait for: it reports
/// the outcome ([`Self::finish`]); dropped without one (its question failed, or its validation
/// stopped waiting), the question's entry goes and the waiting validations ask themselves.
#[derive(Debug)]
pub(crate) struct Leader {
    cache: Arc<QuestionCache>,
    key: Key,
    id: u64,
    tx: watch::Sender<Option<Kept>>,
    done: bool,
}

impl Leader {
    /// REQ: DNS-011, NFR-004 (ADR-230) — which asking this is: the id [`Lookup::Wait`] gives the
    /// questions waiting for it.
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The group's `answer`: kept when it may be, and given to the validations waiting for it. The
    /// entry kept.
    pub(crate) fn finish(mut self, answer: &Fetched<'_>) -> Option<Kept> {
        self.done = true;
        // REQ: NFR-004 (ADR-217) — the answer is read once, for both decisions below.
        let assessed = assess(answer.bytes, answer.unix);
        let kept = self
            .cache
            .settle(&self.key, self.id, Some(answer), assessed.keep);
        // REQ: NFR-004 (ADR-217) — the questions waiting for this one take its answer, kept or
        // not (one too large to keep, say, or with a TTL of 0): only a failure isn't shared, and
        // they ask themselves. Its entry is gone by now, so the receivers left are theirs.
        let passed = match &kept {
            Some(k) => Some(k.clone()),
            None if self.tx.receiver_count() > 0 && assessed.answered => {
                Some(Kept::passing(answer))
            }
            None => None,
        };
        if let Some(k) = passed {
            self.tx.send_replace(Some(k));
        }
        kept
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.cache.settle(&self.key, self.id, None, None);
        }
    }
}

/// REQ: DNS-011, NFR-004 (ADR-217) — what another validation's question for the same key gives,
/// within `wait`: its answer, kept or passed on ([`Kept::is_entry`]); `None` when it failed or took
/// longer.
pub(crate) async fn shared(
    mut outcome: watch::Receiver<Option<Kept>>,
    wait: Duration,
) -> Option<Kept> {
    match tokio::time::timeout(wait, outcome.wait_for(Option::is_some)).await {
        Ok(Ok(kept)) => kept.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// "Now" in the RRSIG times of these tests (Unix seconds).
    const NOW: u32 = 1_791_300_000;

    /// A record of these tests: its type, TTL and RDATA (owned by the question's name).
    type Rr = (u16, u32, Vec<u8>);

    /// A response to `example.com` `qtype`, RCODE `rc`, with the records of its answer, authority
    /// and additional sections.
    fn msg(rc: u8, qtype: u16, sections: [&[Rr]; 3]) -> Vec<u8> {
        let mut m = vec![0, 1, 0x81, 0x80 | rc, 0, 1];
        for s in sections {
            m.extend(u16::try_from(s.len()).unwrap().to_be_bytes());
        }
        m.extend([
            7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 3, b'c', b'o', b'm', 0,
        ]);
        m.extend(qtype.to_be_bytes());
        m.extend([0, 1]);
        for (rtype, ttl, rd) in sections.iter().flat_map(|s| s.iter()) {
            if *rtype == rtype::OPT {
                // The root as its owner, and the payload size in its class field.
                m.extend([0, 0, 41, 0x04, 0xD0]);
            } else {
                m.extend([0xC0, 12]);
                m.extend(rtype.to_be_bytes());
                m.extend([0, 1]);
            }
            m.extend(ttl.to_be_bytes());
            m.extend(u16::try_from(rd.len()).unwrap().to_be_bytes());
            m.extend(rd);
        }
        m
    }

    /// An NS record with TTL `ttl` (its server: the question's name).
    fn ns(ttl: u32) -> Rr {
        (rtype::NS, ttl, vec![0xC0, 12])
    }

    /// An SOA record with TTL `ttl` and MINIMUM `minimum`.
    fn soa(ttl: u32, minimum: u32) -> Rr {
        let mut rd = vec![0, 0];
        for v in [1u32, 1800, 900, 604_800, minimum] {
            rd.extend(v.to_be_bytes());
        }
        (rtype::SOA, ttl, rd)
    }

    /// A signature over NS records, with TTL `ttl`, valid from `inception` to `expiration`, that
    /// signs an original TTL of an hour.
    fn rrsig(ttl: u32, expiration: u32, inception: u32) -> Rr {
        rrsig_signing(3600, ttl, expiration, inception)
    }

    /// [`rrsig`], signing an original TTL of `original`.
    fn rrsig_signing(original: u32, ttl: u32, expiration: u32, inception: u32) -> Rr {
        let mut rd = vec![0, 2, 8, 2];
        rd.extend(original.to_be_bytes());
        rd.extend(expiration.to_be_bytes());
        rd.extend(inception.to_be_bytes());
        rd.extend([0x12, 0x34, 0xC0, 12]);
        rd.extend([0xAA; 8]);
        (rtype::RRSIG, ttl, rd)
    }

    /// An NS answer whose records hold for `ttl`.
    fn ns_answer(ttl: u32) -> Vec<u8> {
        msg(0, rtype::NS, [&[ns(ttl)], &[], &[]])
    }

    fn key(name: &str, qtype: u16) -> Key {
        Key::new(NameBuf::from_presentation(name).unwrap(), qtype, 1)
    }

    fn cache(entries: usize, bytes: usize) -> (Arc<QuestionCache>, Arc<Stats>) {
        let stats = Arc::new(Stats::default());
        (
            Arc::new(QuestionCache::new(entries, bytes, Arc::clone(&stats))),
            stats,
        )
    }

    /// The TTLs of `m`'s records but the OPT record, in order.
    fn ttls(m: &[u8]) -> Vec<u32> {
        records(m)
            .unwrap()
            .flatten()
            .filter(|r| !r.is_opt())
            .map(|r| r.ttl)
            .collect()
    }

    /// `bytes` as the group's answer at `now`, from member 1 after one attempt.
    fn at(bytes: &[u8], now: Instant) -> Fetched<'_> {
        Fetched {
            bytes,
            by: (1, 1),
            now,
            unix: NOW,
        }
    }

    /// Whether `c` has a kept answer for `name` `qtype` at `now`.
    fn hit(c: &Arc<QuestionCache>, name: &str, qtype: u16, now: Instant) -> bool {
        matches!(c.lookup(&key(name, qtype), now), Lookup::Hit(_))
    }

    /// REQ: DNS-011 (ADR-217) — an answer is kept for the smallest TTL of its records (the
    /// additional section's too, not the OPT record's field); a denial, also for its SOA's negative
    /// TTL; 15 minutes at most; not at all with nothing left (0 s). A lookup at that moment finds
    /// nothing, and a kept answer is served with its TTLs lowered by its age.
    #[test]
    fn dns_011_offline_question_cache_keeps_an_answer_no_longer_than_its_ttl() {
        let s = |secs| Some(Duration::from_secs(secs));
        assert_eq!(keep_for(&ns_answer(60), NOW), s(60));
        let opt = (rtype::OPT, 0, Vec::new());
        assert_eq!(
            keep_for(&msg(0, rtype::NS, [&[ns(600)], &[], &[ns(45), opt]]), NOW),
            s(45),
            "the additional section counts; the OPT record's field doesn't"
        );
        let denial = msg(0, rtype::DS, [&[], &[soa(300, 30)], &[]]);
        assert_eq!(keep_for(&denial, NOW), s(30), "min(SOA TTL, MINIMUM)");
        let nxdomain = msg(3, rtype::NS, [&[], &[soa(20, 300)], &[]]);
        assert_eq!(keep_for(&nxdomain, NOW), s(20));
        assert_eq!(
            keep_for(&ns_answer(86_400), NOW),
            Some(KEEP_AT_MOST),
            "15 minutes at most"
        );
        assert_eq!(keep_for(&ns_answer(0), NOW), None, "nothing left to keep");

        let (c, _) = cache(16, 1 << 20);
        let t0 = Instant::now();
        let answer = ns_answer(60);
        let kept = c
            .store(&key("example.com", rtype::NS), &at(&answer, t0))
            .unwrap();
        assert_eq!(ttls(&kept.bytes_at(t0 + Duration::from_secs(25))), [35]);
        assert!(hit(
            &c,
            "example.com",
            rtype::NS,
            t0 + Duration::from_millis(59_999)
        ));
        assert!(
            !hit(&c, "example.com", rtype::NS, t0 + Duration::from_secs(60)),
            "gone once its TTL has run out"
        );
        assert_eq!(c.size(), (0, 0), "an expired answer met by a lookup leaves");
    }

    /// REQ: DNS-011 (ADR-217) — an answer is kept no longer than its earliest signature is valid,
    /// whatever its TTLs; one with a signature that has expired, or isn't valid yet, isn't kept.
    /// Times compare as serial numbers (RFC 1982), across the 32-bit wrap too.
    #[test]
    fn dns_011_offline_question_cache_stops_at_the_signature_expiry() {
        let signed = |sigs: &[Rr]| {
            let mut answer = vec![ns(3600)];
            answer.extend_from_slice(sigs);
            msg(0, rtype::NS, [&answer, &[], &[]])
        };
        let s = |secs| Some(Duration::from_secs(secs));
        assert_eq!(
            keep_for(&signed(&[rrsig(3600, NOW + 100, NOW - 1000)]), NOW),
            s(100)
        );
        assert_eq!(
            keep_for(
                &signed(&[
                    rrsig(3600, NOW + 500, NOW - 1000),
                    rrsig(3600, NOW + 90, NOW - 1000)
                ]),
                NOW
            ),
            s(90),
            "the earliest expiration of all of them"
        );
        let in_authority = msg(
            0,
            rtype::DS,
            [
                &[],
                &[soa(3600, 3600), rrsig(3600, NOW + 70, NOW - 10)],
                &[],
            ],
        );
        assert_eq!(keep_for(&in_authority, NOW), s(70), "in any section");
        for (expiration, inception) in [
            (NOW - 1, NOW - 1000),
            (NOW, NOW - 1000),
            (NOW + 900, NOW + 10),
        ] {
            assert_eq!(
                keep_for(&signed(&[rrsig(3600, expiration, inception)]), NOW),
                None,
                "expired, expiring now, or not yet valid: {expiration} {inception}"
            );
        }
        assert_eq!(
            keep_for(&signed(&[rrsig(3600, 5, u32::MAX - 100)]), u32::MAX - 10),
            s(16),
            "an expiration just past the wrap is still ahead"
        );
    }

    /// REQ: DNS-011 (ADR-217) — the TTLs of an answer aren't signed, its signatures' original TTL
    /// is (RFC 4035 §5.3.3): an answer is kept no longer than the smallest original TTL its
    /// signatures sign, whatever TTLs its records carry; and a TTL with its top bit set counts as 0
    /// (RFC 2181 §8), so such an answer isn't kept.
    #[test]
    fn dns_011_offline_question_cache_keeps_no_longer_than_the_signed_original_ttl() {
        let s = |secs| Some(Duration::from_secs(secs));
        let signed = |records: &[Rr]| msg(0, rtype::NS, [records, &[], &[]]);
        assert_eq!(
            keep_for(
                &signed(&[ns(3600), rrsig_signing(60, 3600, NOW + 1000, NOW - 1000)]),
                NOW
            ),
            s(60),
            "the signed original TTL, below the records' TTLs"
        );
        assert_eq!(
            keep_for(
                &signed(&[ns(30), rrsig_signing(60, 3600, NOW + 1000, NOW - 1000)]),
                NOW
            ),
            s(30),
            "a record's TTL below it still counts"
        );
        for (what, m) in [
            ("a record's TTL", signed(&[ns(0x8000_0000)])),
            (
                "a signature's original TTL",
                signed(&[
                    ns(600),
                    rrsig_signing(0x8000_0001, 600, NOW + 1000, NOW - 1000),
                ]),
            ),
        ] {
            assert_eq!(keep_for(&m, NOW), None, "{what} with its top bit set: 0");
        }
    }

    /// REQ: DNS-011 (ADR-217) — only whole answers with records are kept: not a SERVFAIL, a
    /// truncated answer, or one without answer or authority records.
    #[test]
    fn dns_011_offline_question_cache_keeps_only_whole_answers_with_records() {
        let mut truncated = ns_answer(60);
        truncated[2] |= 0x02;
        for (what, m) in [
            ("SERVFAIL", msg(2, rtype::NS, [&[ns(60)], &[], &[]])),
            ("REFUSED", msg(5, rtype::NS, [&[ns(60)], &[], &[]])),
            ("truncated", truncated),
            ("no records", msg(0, rtype::NS, [&[], &[], &[]])),
            ("not a message", vec![0, 1, 2]),
        ] {
            assert_eq!(keep_for(&m, NOW), None, "{what}");
        }
    }

    /// REQ: DNS-011, NFR-004 (ADR-217) — one read of an answer decides both whether it is kept and
    /// whether waiting questions may take it: an answer that is kept is an answer; one with a TTL of
    /// 0, or over 4 KiB, is an answer that isn't kept; a SERVFAIL, a truncated answer and bytes that
    /// aren't a message are neither.
    #[test]
    fn dns_011_offline_question_cache_reads_an_answer_once_for_both_decisions() {
        let a = |answered, keep: Option<u64>| Assessed {
            answered,
            keep: keep.map(Duration::from_secs),
        };
        let big = msg(
            0,
            rtype::DNSKEY,
            [&[(rtype::DNSKEY, 3600, vec![7; 5 * 1024])], &[], &[]],
        );
        let mut truncated = ns_answer(60);
        truncated[2] |= 0x02;
        for (what, m, want) in [
            ("kept", ns_answer(60), a(true, Some(60))),
            ("a TTL of 0", ns_answer(0), a(true, None)),
            ("over 4 KiB", big, a(true, None)),
            (
                "SERVFAIL",
                msg(2, rtype::NS, [&[ns(60)], &[], &[]]),
                a(false, None),
            ),
            ("truncated", truncated, a(false, None)),
            ("not a message", vec![0, 1, 2], a(false, None)),
        ] {
            assert_eq!(assess(&m, NOW), want, "{what}");
        }
    }

    /// REQ: DNS-011, NFR-001 (ADR-217) — the cache keeps answers of 4 KiB at most, within its bounds
    /// of entries and bytes: when full, expired answers make room first, then the half that expires
    /// soonest; the counts in `Stats` follow, and leave with the cache.
    #[test]
    fn dns_011_offline_question_cache_is_bounded() {
        let t0 = Instant::now();
        let big = msg(
            0,
            rtype::DNSKEY,
            [&[(rtype::DNSKEY, 3600, vec![7; 10 * 1024])], &[], &[]],
        );
        assert_eq!(keep_for(&big, NOW), None, "a 10 KiB answer isn't kept");
        let (c, _) = cache(16, 1 << 20);
        assert!(
            c.store(&key("big.example", rtype::DNSKEY), &at(&big, t0))
                .is_none()
        );

        // Entries: four at most. Kept with TTLs 10, 20, ..., the fifth makes room by dropping the
        // two that expire soonest.
        let (c, _) = cache(4, 1 << 20);
        let names = ["a", "b", "c", "d", "e", "f", "g"].map(|l| format!("{l}.example"));
        for (i, name) in names[..5].iter().enumerate() {
            let answer = ns_answer(10 * (u32::try_from(i).unwrap() + 1));
            assert!(
                c.store(&key(name, rtype::NS), &at(&answer, t0)).is_some(),
                "{name}"
            );
        }
        let kept: Vec<bool> = names[..5]
            .iter()
            .map(|n| hit(&c, n, rtype::NS, t0))
            .collect();
        assert_eq!(
            kept,
            [false, false, true, true, true],
            "the soonest-expiring half went"
        );
        // Full again (c, d, e, f): at 35 s an expired answer (c, 30 s) makes room before any that
        // still holds; d (40 s), the soonest of those, stays.
        let answer = ns_answer(60);
        assert!(
            c.store(&key(&names[5], rtype::NS), &at(&answer, t0))
                .is_some()
        );
        let later = t0 + Duration::from_secs(35);
        assert!(
            c.store(&key(&names[6], rtype::NS), &at(&answer, later))
                .is_some()
        );
        let held: Vec<bool> = names[3..]
            .iter()
            .map(|n| hit(&c, n, rtype::NS, later))
            .collect();
        assert_eq!(held, [true; 4], "only the expired answer went");
        assert_eq!(c.size().0, 4);

        // Bytes: three answers and their entries.
        let room = 3 * (answer.len() + ENTRY_OVERHEAD);
        let (c, stats) = cache(1000, room);
        for i in 0..10 {
            let _ = c.store(&key(&format!("n{i}.example"), rtype::NS), &at(&answer, t0));
        }
        let (entries, bytes) = c.size();
        assert!(entries <= 3 && entries > 0, "{entries}");
        assert!(bytes + entries * ENTRY_OVERHEAD <= room, "{bytes}");
        assert_eq!(
            (
                stats.question_cache_entries.load(Ordering::Relaxed),
                stats.question_cache_bytes.load(Ordering::Relaxed)
            ),
            (entries as u64, bytes as u64),
            "the counts follow the cache"
        );
        drop(c);
        assert_eq!(
            (
                stats.question_cache_entries.load(Ordering::Relaxed),
                stats.question_cache_bytes.load(Ordering::Relaxed)
            ),
            (0, 0),
            "and leave with it"
        );
        let (none, _) = cache(0, 1 << 20);
        assert!(
            matches!(none.lookup(&key("a.example", rtype::NS), t0), Lookup::Ask),
            "no room at all: asked without sharing"
        );
    }

    /// REQ: DNS-011, NFR-004 (ADR-217) — a question asked while the same one is out waits for its
    /// outcome: the answer kept, given to it; an answer that isn't kept (a TTL of 0), given to it too,
    /// without an entry; a question that fails (its leader dropped without one) or a failure (a
    /// SERVFAIL) gives nothing, and the waiter asks itself; a wait ends with its own time.
    #[tokio::test]
    async fn dns_011_offline_question_cache_shares_a_question_in_flight() {
        let (c, _) = cache(16, 1 << 20);
        let k = key("example.com", rtype::NS);
        let t0 = Instant::now();
        let Lookup::Lead(leader) = c.lookup(&k, t0) else {
            panic!("the first asks");
        };
        let Lookup::Wait(outcome, _) = c.lookup(&k, t0) else {
            panic!("the second waits");
        };
        let waiter = tokio::spawn(shared(outcome, Duration::from_secs(5)));
        let answer = ns_answer(60);
        let from_two = Fetched {
            by: (2, 1),
            ..at(&answer, t0)
        };
        let kept = leader.finish(&from_two).unwrap();
        let got = waiter.await.unwrap().unwrap();
        assert_eq!(
            (got.id, got.upstream_id),
            (kept.id, 2),
            "the leader's answer"
        );
        assert!(hit(&c, "example.com", rtype::NS, t0), "and it is kept");

        let zero = ns_answer(0);
        let servfail = msg(2, rtype::NS, [&[ns(60)], &[], &[]]);
        for (name, outcome) in [
            ("fails.example", "fails"),
            ("zero.example", "isn't kept"),
            ("servfail.example", "a SERVFAIL"),
        ] {
            let k = key(name, rtype::NS);
            let Lookup::Lead(leader) = c.lookup(&k, t0) else {
                panic!("{outcome}: the first asks");
            };
            let Lookup::Wait(rx, _) = c.lookup(&k, t0) else {
                panic!("{outcome}: the second waits");
            };
            let waiter = tokio::spawn(shared(rx, Duration::from_secs(5)));
            match outcome {
                "fails" => drop(leader),
                "isn't kept" => assert!(leader.finish(&at(&zero, t0)).is_none()),
                _ => assert!(leader.finish(&at(&servfail, t0)).is_none()),
            }
            let got = waiter.await.unwrap();
            if outcome == "isn't kept" {
                assert!(
                    got.is_some_and(|k| !k.is_entry() && k.bytes_at(t0) == zero),
                    "{outcome}: the answer is given to the waiting question, without an entry"
                );
            } else {
                assert!(got.is_none(), "{outcome}: nothing shared");
            }
            assert!(
                matches!(c.lookup(&k, t0), Lookup::Lead(_)),
                "{outcome}: nothing kept, the next one asks"
            );
        }

        let k = key("slow.example", rtype::NS);
        let Lookup::Lead(_leader) = c.lookup(&k, t0) else {
            panic!("the first asks");
        };
        let Lookup::Wait(rx, _) = c.lookup(&k, t0) else {
            panic!("the second waits");
        };
        let started = Instant::now();
        assert!(shared(rx, Duration::from_millis(50)).await.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "within its own wait"
        );
    }

    /// REQ: DNS-011 (ADR-217) — a validation drops the entries it used, by key and entry: another
    /// entry, and an id that isn't the entry's, drop nothing.
    #[test]
    fn dns_011_offline_question_cache_forgets_only_the_entries_it_was_given() {
        let (c, _) = cache(16, 1 << 20);
        let t0 = Instant::now();
        let (a, b) = (key("a.example", rtype::DS), key("b.example", rtype::DS));
        let answer = ns_answer(60);
        let first = c.store(&a, &at(&answer, t0)).unwrap();
        let other = c.store(&b, &at(&answer, t0)).unwrap();
        c.forget(&[(a, first.id)]);
        assert!(!hit(&c, "a.example", rtype::DS, t0), "dropped");
        assert!(hit(&c, "b.example", rtype::DS, t0), "the other stays");
        c.forget(&[(b, other.id + 1000)]);
        assert!(
            hit(&c, "b.example", rtype::DS, t0),
            "another entry's id drops nothing"
        );
    }
}
