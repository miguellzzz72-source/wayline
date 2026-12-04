//! REQ: OBS-041 (ADR-225 decision 15) — the set of distinct clients of one 5-minute slot.
//!
//! A set is a `HyperLogLog` sketch (p = 10: 1,024 registers of 6 bits) of the slot's clients,
//! each hashed under a key derived from the cluster's privacy key ([`ClientKey`]). It is built
//! once per slot on the telemetry thread, from the analytics' own per-client table
//! ([`crate::last_hour::LastHour`], the keys as they are after the privacy transform): never per
//! event, never on the query path, and never at privacy level 2 and above (see
//! [`crate::client_slots`]).
//!
//! Two sets of the same key merge by taking the larger register of each pair, so a device that
//! asked two nodes is not counted twice. The count is an estimate: its standard error is about
//! 2.5 % past a few dozen clients, and it is exact up to about ten.
//!
//! A set is stored in the node's own rollups as a *section* (see [`encode_section`]):
//! `ver | kind | kid | flags | body`. Between cluster members, sets travel only in the
//! `monitoring_parts` reply so nodes that share the privacy key can merge them without double
//! counting (never in existing cluster reads, never over the HTTP API). The key identifier lets a
//! reader group sets by key and never merge sets made under different keys. This module never
//! trusts a section: every length, count, index and rank is checked, and the estimator's loops are
//! bounded.

use std::fmt;

/// Register index bits.
pub const PRECISION: u32 = 10;
/// Registers in a sketch.
pub const REGISTERS: usize = 1 << PRECISION;
/// The largest rank a register holds: 64 - p + 1.
pub const MAX_RANK: u8 = 55;
/// The values a register holds: 0 (empty) to [`MAX_RANK`].
const RANKS: usize = 56;
const _: () = assert!(RANKS == MAX_RANK as usize + 1);
/// A dense body: 1,024 registers of 6 bits.
pub const DENSE_BYTES: usize = REGISTERS * 6 / 8;
/// The most non-zero registers a sparse body is written with: past it the dense form is not
/// longer (`2 + 2 * 383` is the dense body's 768 bytes).
pub const SPARSE_MAX: usize = 382;
/// Clients counted at once: the analytics' table size, and what a count is clamped to.
pub const MAX_CLIENTS: usize = crate::last_hour::MAX_CLIENTS;

/// The section's version.
pub const SECTION_VERSION: u8 = 1;
/// A sparse body: `count u16 | count x (index << 6 | rank) u16`, indexes ascending.
pub const KIND_SPARSE: u8 = 0;
/// A dense body: 1,024 registers of 6 bits, least significant bits first.
pub const KIND_DENSE: u8 = 1;
/// A count only (hour and day rows): `n u32`.
pub const KIND_COUNT: u8 = 2;

/// What a set says beside its clients. Bits this build doesn't know are dropped on reading.
pub mod flags {
    /// The set may be missing clients: this process started in the slot, or the telemetry thread
    /// resumed in it after a pause of more than a slot between two of its ticks, or the clock was
    /// stepped while it was open. A pause shorter than a slot is not flagged.
    pub const PARTIAL: u8 = 1;
    /// The analytics' table refused a new client during the slot (it was full).
    pub const CAPPED: u8 = 2;
    /// Query events were dropped while the slot was open.
    pub const LOSSY: u8 = 4;
    /// The count is a lower bound for a reason the row's own flags don't say (an hour or day
    /// count over slots that lacked a set, or sets made under other keys).
    pub const OR_MORE: u8 = 8;
    /// Every bit this build knows.
    pub const KNOWN: u8 = PARTIAL | CAPPED | LOSSY | OR_MORE;
    /// Any reason to read the count as "at least".
    pub const LOWER_BOUND: u8 = KNOWN;
}

/// 1 / (2 ln 2), the estimator's constant.
const ALPHA_INF: f64 = 0.721_347_520_444_481_7;
/// Iteration caps of the estimator's two series (they converge in about 60 steps).
const SERIES_STEPS: usize = 128;

/// A sketch of the clients of one slot.
#[derive(Clone, PartialEq, Eq)]
pub struct Sketch {
    regs: [u8; REGISTERS],
}

impl Default for Sketch {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Sketch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sketch")
            .field("registers_set", &self.nonzero())
            .finish()
    }
}

impl Sketch {
    pub fn new() -> Self {
        Self {
            regs: [0; REGISTERS],
        }
    }

    /// Adds a client by its 64-bit hash ([`ClientKey::hash`]): the top bits pick the register,
    /// the rest give the rank (leading zeros plus one; a sentinel bit keeps it within
    /// [`MAX_RANK`]).
    pub fn insert_hash(&mut self, x: u64) {
        let idx = usize::try_from(x >> (64 - PRECISION)).unwrap_or(0);
        let rest = (x << PRECISION) | (1 << (PRECISION - 1));
        let rank = u8::try_from(rest.leading_zeros() + 1).unwrap_or(MAX_RANK);
        if let Some(r) = self.regs.get_mut(idx)
            && *r < rank
        {
            *r = rank;
        }
    }

    /// Merges `other` in: the larger register of each pair. The result is the sketch of the
    /// union of both sets of clients.
    pub fn union(&mut self, other: &Self) {
        for (a, b) in self.regs.iter_mut().zip(&other.regs) {
            *a = (*a).max(*b);
        }
    }

    /// Registers that hold a rank.
    pub fn nonzero(&self) -> usize {
        self.regs.iter().filter(|r| **r > 0).count()
    }

    pub fn is_empty(&self) -> bool {
        self.regs.iter().all(|r| *r == 0)
    }

    /// The estimated number of distinct clients (Ertl's improved estimator, 2017: no tables and
    /// no correction ranges). Both series it sums stop within [`SERIES_STEPS`] steps whatever
    /// the registers hold.
    pub fn estimate(&self) -> u32 {
        if self.is_empty() {
            return 0;
        }
        // Registers by rank: index 0 is empty registers, the last the largest rank.
        let mut by_rank = [0u32; RANKS];
        for &r in &self.regs {
            if let Some(n) = by_rank.get_mut(usize::from(r)) {
                *n += 1;
            }
        }
        let [empty, mid @ .., top] = by_rank;
        let m = f64::from(u32::try_from(REGISTERS).unwrap_or(1024));
        let mut z = m * tau(1.0 - f64::from(top) / m);
        for n in mid.iter().rev() {
            z = f64::midpoint(z, f64::from(*n));
        }
        z += m * sigma(f64::from(empty) / m);
        let e = ALPHA_INF * m * m / z;
        saturating_u32(e)
    }

    /// The body of this sketch and its kind: sparse while that is the shorter, else dense.
    pub fn encode_body(&self) -> (u8, Vec<u8>) {
        let nz = self.nonzero();
        if nz <= SPARSE_MAX {
            let mut out = Vec::with_capacity(2 + 2 * nz);
            out.extend_from_slice(&u16::try_from(nz).unwrap_or(0).to_le_bytes());
            for (i, &r) in self.regs.iter().enumerate() {
                if r > 0 {
                    let v = (u16::try_from(i).unwrap_or(0) << 6) | u16::from(r);
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
            (KIND_SPARSE, out)
        } else {
            let mut out = Vec::with_capacity(DENSE_BYTES);
            let (mut acc, mut bits) = (0u32, 0u32);
            for &r in &self.regs {
                acc |= u32::from(r) << bits;
                bits += 6;
                while bits >= 8 {
                    out.push(u8::try_from(acc & 0xff).unwrap_or(0));
                    acc >>= 8;
                    bits -= 8;
                }
            }
            (KIND_DENSE, out)
        }
    }

    /// A sketch from a body of `kind`, or `None` unless every byte is valid: the exact length,
    /// at most 1,024 sparse entries with indexes strictly ascending, every rank in `1..=55`
    /// (sparse) or `0..=55` (dense).
    pub fn decode_body(kind: u8, body: &[u8]) -> Option<Self> {
        let mut s = Self::new();
        match kind {
            KIND_SPARSE => {
                let (count, rest) = body.split_first_chunk::<2>()?;
                let count = usize::from(u16::from_le_bytes(*count));
                if count > REGISTERS || rest.len() != 2 * count {
                    return None;
                }
                let mut prev: Option<usize> = None;
                for w in rest.as_chunks::<2>().0 {
                    let v = u16::from_le_bytes(*w);
                    let idx = usize::from(v >> 6);
                    let rank = u8::try_from(v & 63).unwrap_or(0);
                    if rank == 0 || rank > MAX_RANK || prev.is_some_and(|p| idx <= p) {
                        return None;
                    }
                    *s.regs.get_mut(idx)? = rank;
                    prev = Some(idx);
                }
            }
            KIND_DENSE => {
                if body.len() != DENSE_BYTES {
                    return None;
                }
                let (mut acc, mut bits) = (0u32, 0u32);
                let mut regs = s.regs.iter_mut();
                for &b in body {
                    acc |= u32::from(b) << bits;
                    bits += 8;
                    while bits >= 6 {
                        let r = u8::try_from(acc & 63).unwrap_or(u8::MAX);
                        if r > MAX_RANK {
                            return None;
                        }
                        *regs.next()? = r;
                        acc >>= 6;
                        bits -= 6;
                    }
                }
            }
            _ => return None,
        }
        Some(s)
    }
}

/// Ertl's sigma: the series the empty registers contribute. Infinite when every register is
/// empty (the caller handles that case).
fn sigma(x: f64) -> f64 {
    if x >= 1.0 {
        return f64::INFINITY;
    }
    let (mut x, mut y, mut z) = (x, 1.0, x);
    for _ in 0..SERIES_STEPS {
        x *= x;
        let before = z;
        z += x * y;
        y += y;
        if z.to_bits() == before.to_bits() {
            break;
        }
    }
    z
}

/// Ertl's tau: the series the registers at the largest rank contribute.
fn tau(x: f64) -> f64 {
    if x <= 0.0 || x >= 1.0 {
        return 0.0;
    }
    let (mut x, mut y, mut z) = (x, 1.0, 1.0 - x);
    for _ in 0..SERIES_STEPS {
        x = x.sqrt();
        let before = z;
        y *= 0.5;
        z -= (1.0 - x) * (1.0 - x) * y;
        if z.to_bits() == before.to_bits() {
            break;
        }
    }
    z / 3.0
}

/// `e` as a `u32`, rounded; 0 for NaN and anything not above zero, and `u32::MAX` for anything
/// past it (the estimate of registers that all hold the largest rank is infinite).
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // clamped to 0..=u32::MAX
fn saturating_u32(e: f64) -> u32 {
    if e.is_nan() || e <= 0.0 {
        0
    } else {
        e.round().min(f64::from(u32::MAX)) as u32
    }
}

/// A section after its tag: `ver | kind | kid u16 | flags | body`.
pub fn encode_section(kid: u16, flags: u8, s: &Sketch) -> Vec<u8> {
    let (form, body) = s.encode_body();
    section(form, kid, flags, &body)
}

/// A count-only section (an hour or day row's).
pub fn count_section(kid: u16, flags: u8, n: u32) -> Vec<u8> {
    section(KIND_COUNT, kid, flags, &n.to_le_bytes())
}

fn section(form: u8, key_id: u16, bits: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.extend_from_slice(&[SECTION_VERSION, form]);
    out.extend_from_slice(&key_id.to_le_bytes());
    out.push(bits & flags::KNOWN);
    out.extend_from_slice(body);
    out
}

/// A section's parts, borrowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Section<'a> {
    pub kid: u16,
    pub flags: u8,
    pub kind: u8,
    pub body: &'a [u8],
}

/// The section at the start of `b` (after its tag) and what follows it; `None` when the version
/// or kind is unknown, a length doesn't fit, or a sparse count is past 1,024. The body itself
/// is not read: this is how a reader finds where a section ends.
pub fn split_section(b: &[u8]) -> Option<(Section<'_>, &[u8])> {
    let (&[ver, kind, k0, k1, fl], rest) = b.split_first_chunk::<5>()?;
    if ver != SECTION_VERSION {
        return None;
    }
    let len = match kind {
        KIND_SPARSE => {
            let count = usize::from(u16::from_le_bytes(*rest.first_chunk::<2>()?));
            if count > REGISTERS {
                return None;
            }
            2 + 2 * count
        }
        KIND_DENSE => DENSE_BYTES,
        KIND_COUNT => 4,
        _ => return None,
    };
    let (body, after) = rest.split_at_checked(len)?;
    Some((
        Section {
            kid: u16::from_le_bytes([k0, k1]),
            flags: fl & flags::KNOWN,
            kind,
            body,
        },
        after,
    ))
}

/// What a stored or received section holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetBody {
    /// A slot's set of clients.
    Sketch(Box<Sketch>),
    /// A count, as an hour or day row holds it: an hour's is the union of its slots' sets, a day's
    /// is its busiest hour's, never the clients of the day (distinct clients don't add up).
    Count(u32),
}

/// A section read in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSet {
    pub kid: u16,
    pub flags: u8,
    pub body: SetBody,
}

impl StoredSet {
    /// The number of clients the set says, unclamped.
    pub fn estimate(&self) -> u32 {
        match &self.body {
            SetBody::Sketch(s) => s.estimate(),
            SetBody::Count(n) => *n,
        }
    }
}

/// A whole section (exactly one, nothing after it), validated.
pub fn parse_section(b: &[u8]) -> Option<StoredSet> {
    let (sec, rest) = split_section(b)?;
    if !rest.is_empty() {
        return None;
    }
    let body = if sec.kind == KIND_COUNT {
        SetBody::Count(u32::from_le_bytes(*sec.body.first_chunk::<4>()?))
    } else {
        SetBody::Sketch(Box::new(Sketch::decode_body(sec.kind, sec.body)?))
    };
    Some(StoredSet {
        kid: sec.kid,
        flags: sec.flags,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn splitmix(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn sketch_of(n: usize, seed: u64) -> Sketch {
        let mut state = seed;
        let mut s = Sketch::new();
        for _ in 0..n {
            s.insert_hash(splitmix(&mut state));
        }
        s
    }

    /// A hash that sets register `idx` to rank 1.
    fn rank_one(idx: usize) -> u64 {
        (u64::try_from(idx).unwrap() << 54) | (1 << 53)
    }

    /// A sketch with exactly `nz` registers set (rank 1).
    fn with_registers(nz: usize) -> Sketch {
        let mut s = Sketch::new();
        for i in 0..nz {
            s.insert_hash(rank_one(i));
        }
        s
    }

    // REQ: OBS-041 — the estimate: exact to within one up to ten clients, and about 2.5 % off
    // beyond (bias under 1 %, 95th percentile of the error under 7 %), at the sizes the page
    // meets: a flat, a home, a school, the table's cap.
    #[test]
    fn obs_041_accuracy_at_1_10_100_1000_and_4096_clients() {
        for (n, trials) in [
            (1usize, 300u64),
            (10, 300),
            (100, 300),
            (1_000, 300),
            (4_096, 300),
        ] {
            let truth = f64::from(u32::try_from(n).unwrap());
            let mut errors = Vec::new();
            for t in 0..trials {
                let est =
                    sketch_of(n, 0x0B5_0041 + t * 7919 + u64::try_from(n).unwrap()).estimate();
                if n <= 10 {
                    assert!(
                        usize::try_from(est).unwrap().abs_diff(n) <= 1,
                        "{n} clients estimated as {est}"
                    );
                }
                errors.push((f64::from(est) - truth) / truth);
            }
            let mean = errors.iter().sum::<f64>() / f64::from(u32::try_from(errors.len()).unwrap());
            let mut abs: Vec<f64> = errors.iter().map(|e| e.abs()).collect();
            abs.sort_by(f64::total_cmp);
            let p95 = abs[abs.len() * 95 / 100];
            eprintln!(
                "obs_041: {n} clients: mean error {:.2} %, 95th {:.2} %",
                mean * 100.0,
                p95 * 100.0
            );
            if n > 10 {
                assert!(mean.abs() < 0.01, "{n}: bias {mean}");
                assert!(p95 < 0.07, "{n}: 95th percentile {p95}");
            }
        }
        assert_eq!(Sketch::new().estimate(), 0);
    }

    // REQ: OBS-041 — a union counts a device once: two overlapping sets give about the size
    // of their union, the same set twice gives itself, and the merge is commutative,
    // associative and idempotent.
    #[test]
    fn obs_041_a_union_does_not_count_a_device_twice() {
        let mut state = 7u64;
        let hashes: Vec<u64> = (0..800).map(|_| splitmix(&mut state)).collect();
        let build = |range: std::ops::Range<usize>| {
            let mut s = Sketch::new();
            hashes[range].iter().for_each(|h| s.insert_hash(*h));
            s
        };
        let (a, b, c) = (build(0..500), build(300..800), build(100..400));
        let mut ab = a.clone();
        ab.union(&b);
        let truth = 800.0;
        let est = f64::from(ab.estimate());
        assert!(
            (est - truth).abs() / truth < 0.07,
            "union of 500 and 500 overlapping by 200: {est}"
        );
        assert!(ab.estimate() > a.estimate() && ab.estimate() > b.estimate());
        let mut twice = a.clone();
        twice.union(&a);
        assert_eq!(twice, a, "idempotent");
        let mut ba = b.clone();
        ba.union(&a);
        assert_eq!(ba, ab, "commutative");
        let mut left = ab.clone();
        left.union(&c);
        let mut bc = b.clone();
        bc.union(&c);
        let mut right = a.clone();
        right.union(&bc);
        assert_eq!(left, right, "associative");
        // The union of two sets made from the same clients in another order is the same set.
        let mut rev = Sketch::new();
        hashes[..500].iter().rev().for_each(|h| rev.insert_hash(*h));
        assert_eq!(rev, a);
    }

    // REQ: OBS-041 — at most 1 KiB a slot, tag included: sparse up to 382 registers, dense
    // (774 bytes) beyond, and the two forms read back to the same registers.
    #[test]
    fn obs_041_sparse_and_dense_round_trip_and_switch_at_382() {
        for nz in [0usize, 1, 2, 100, 381, 382, 383, 384, 700, 1_024] {
            let s = with_registers(nz);
            let (kind, body) = s.encode_body();
            assert_eq!(
                kind,
                if nz <= 382 { KIND_SPARSE } else { KIND_DENSE },
                "{nz} registers"
            );
            assert_eq!(
                Sketch::decode_body(kind, &body),
                Some(s.clone()),
                "{nz} registers"
            );
            let section = encode_section(0xBEEF, flags::CAPPED, &s);
            // The tag, then the section: never past a kibibyte, and never longer than dense.
            assert!(section.len() < 774, "{nz}: {} bytes", 1 + section.len());
            assert_eq!(1 + section.len(), if nz <= 382 { 8 + 2 * nz } else { 774 });
            let set = parse_section(&section).unwrap();
            assert_eq!((set.kid, set.flags), (0xBEEF, flags::CAPPED));
            assert_eq!(set.body, SetBody::Sketch(Box::new(s)));
        }
        // High ranks round-trip through both forms.
        let mut s = Sketch::new();
        s.insert_hash(0); // register 0, rank 55
        assert_eq!(s.regs[0], MAX_RANK);
        for nz in [3usize, 700] {
            let mut t = with_registers(nz);
            t.union(&s);
            let (kind, body) = t.encode_body();
            assert_eq!(Sketch::decode_body(kind, &body), Some(t));
        }
        let c = count_section(7, flags::OR_MORE, 1234);
        assert_eq!(
            parse_section(&c),
            Some(StoredSet {
                kid: 7,
                flags: flags::OR_MORE,
                body: SetBody::Count(1234)
            })
        );
    }

    // REQ: OBS-041 — a set from outside is checked to the byte: nothing a peer or a damaged
    // row sends is accepted unless every length, count, index and rank is in range.
    #[test]
    fn obs_041_a_hostile_sketch_is_refused() {
        let ok = encode_section(1, 0, &with_registers(5));
        assert!(parse_section(&ok).is_some());
        let sparse = |entries: &[u16]| {
            let mut b = vec![SECTION_VERSION, KIND_SPARSE, 1, 0, 0];
            b.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
            for e in entries {
                b.extend_from_slice(&e.to_le_bytes());
            }
            b
        };
        // An entry: the register's index, then its rank in the low 6 bits.
        let entry = |idx: u16, rank: u16| (idx << 6) | rank;
        assert!(parse_section(&sparse(&[entry(1, 1), entry(2, 55)])).is_some());
        assert!(parse_section(&sparse(&[entry(1, 56)])).is_none(), "rank 56");
        assert!(parse_section(&sparse(&[entry(1, 0)])).is_none(), "rank 0");
        assert!(
            parse_section(&sparse(&[entry(2, 1), entry(1, 1)])).is_none(),
            "descending"
        );
        assert!(
            parse_section(&sparse(&[entry(2, 1), entry(2, 3)])).is_none(),
            "repeated index"
        );
        // A count past the registers, and a count that doesn't match the bytes.
        let mut big = vec![SECTION_VERSION, KIND_SPARSE, 1, 0, 0];
        big.extend_from_slice(&1025u16.to_le_bytes());
        big.resize(big.len() + 2 * 1025, 1);
        assert!(parse_section(&big).is_none(), "count 1025");
        assert!(split_section(&big).is_none(), "a reader can't even skip it");
        let mut short = sparse(&[entry(1, 1), entry(2, 1)]);
        short.pop();
        assert!(parse_section(&short).is_none(), "short");
        let mut long = sparse(&[entry(1, 1)]);
        long.push(0);
        assert!(parse_section(&long).is_none(), "trailing byte");
        // Dense: the length, and every 6-bit value at most 55.
        let dense = encode_section(1, 0, &with_registers(500));
        assert_eq!(dense[1], KIND_DENSE);
        assert!(parse_section(&dense).is_some());
        assert!(
            parse_section(&dense[..dense.len() - 1]).is_none(),
            "short dense"
        );
        let mut bad = dense.clone();
        bad[5] = 0xff; // the first four registers: 63, ...
        assert!(parse_section(&bad).is_none(), "a register of 63");
        let mut bad = dense.clone();
        bad.push(0);
        assert!(parse_section(&bad).is_none(), "dense with a trailing byte");
        // Version, kind and counts.
        let mut v = ok.clone();
        v[0] = 2;
        assert!(parse_section(&v).is_none(), "version 2");
        let mut k = ok.clone();
        k[1] = 3;
        assert!(parse_section(&k).is_none(), "kind 3");
        assert!(
            parse_section(&[SECTION_VERSION, KIND_COUNT, 1, 0, 0, 1, 2, 3]).is_none(),
            "short count"
        );
        assert!(parse_section(&[]).is_none());
        // Flag bits this build doesn't know are dropped, not refused.
        let mut f = ok;
        f[4] = 0xf0 | flags::LOSSY;
        assert_eq!(parse_section(&f).unwrap().flags, flags::LOSSY);
    }

    // REQ: OBS-041, NFR-004 — no bytes make the reader panic, loop, or allocate more than a
    // sketch: a million random and mutated inputs, valid headers included.
    #[test]
    fn obs_041_a_section_read_never_panics_on_any_bytes() {
        let mut state = 0x5EED_0041u64;
        let valid = [
            encode_section(9, 0, &with_registers(40)),
            encode_section(9, 0, &with_registers(900)),
            count_section(9, 0, 17),
        ];
        let mut accepted = 0u32;
        for i in 0..1_000_000u32 {
            let r = splitmix(&mut state);
            let bytes: Vec<u8> = match i % 4 {
                0 => {
                    // Random length and content.
                    let len = usize::try_from(r % 1_100).unwrap();
                    (0..len)
                        .map(|_| u8::try_from(splitmix(&mut state) & 0xff).unwrap())
                        .collect()
                }
                1 => {
                    // A valid header with random content.
                    let kind = u8::try_from(r % 4).unwrap();
                    let len = usize::try_from((r >> 8) % 800).unwrap();
                    let mut b = vec![SECTION_VERSION, kind, 1, 0, 0];
                    b.extend((0..len).map(|_| u8::try_from(splitmix(&mut state) & 0xff).unwrap()));
                    b
                }
                _ => {
                    // A valid section with a few bytes flipped, cut or added.
                    let mut b = valid[usize::try_from((r >> 4) % 3).unwrap()].clone();
                    for _ in 0..=(r >> 20) % 4 {
                        let at = usize::try_from(splitmix(&mut state)).unwrap() % b.len();
                        b[at] ^= u8::try_from(splitmix(&mut state) & 0xff).unwrap() | 1;
                    }
                    match (r >> 30) % 4 {
                        0 => b.truncate(usize::try_from((r >> 40) % 800).unwrap()),
                        1 => b.push(0),
                        _ => {}
                    }
                    b
                }
            };
            let _ = split_section(&bytes);
            if let Some(set) = parse_section(&bytes) {
                accepted += 1;
                // Anything accepted can be counted, merged and written again.
                let n = set.estimate();
                if let SetBody::Sketch(s) = &set.body {
                    let mut u = (**s).clone();
                    u.union(s);
                    assert_eq!(u.estimate(), n);
                    let again = encode_section(set.kid, set.flags, s);
                    assert_eq!(parse_section(&again), Some(set));
                }
            }
        }
        assert!(
            accepted > 1_000,
            "the property reached the accepted paths: {accepted}"
        );
    }

    // REQ: NFR-004, OBS-041 — the `client_sketch` fuzz target's seeds (`fuzz/seeds/client_sketch/`)
    // are real: a sparse and a dense section, and the tail of a stored row, each with the mode byte
    // the target reads first. A missing or stale seed fails with the bytes to write there
    // (`UPDATE_FUZZ_SEEDS=1` writes them).
    #[test]
    fn nfr_004_the_client_sketch_seeds_are_real_sets() {
        use std::fmt::Write as _;
        let sparse = encode_section(0x1234, flags::PARTIAL, &sketch_of(40, 1));
        let dense = encode_section(0x1234, 0, &sketch_of(900, 2));
        assert_eq!((sparse[1], dense[1]), (KIND_SPARSE, KIND_DENSE));
        let seeds = [
            ("sparse", [&[0u8][..], &sparse].concat()),
            ("dense", [&[0u8][..], &dense].concat()),
            ("row-tail", [&[1u8, b'C'][..], &sparse].concat()),
        ];
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/client_sketch");
        for (name, want) in seeds {
            let path = dir.join(name);
            if std::env::var_os("UPDATE_FUZZ_SEEDS").is_some() {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(&path, &want).unwrap();
            }
            let seed = std::fs::read(&path).unwrap_or_default();
            let hex = want.iter().fold(String::new(), |mut s, b| {
                let _ = write!(s, "{b:02x}");
                s
            });
            assert!(
                seed == want,
                "{} is missing or stale: write these bytes there (hex): {hex}",
                path.display()
            );
            // What the target reads: a whole section after the mode byte, or one after a tag.
            let section = if name == "row-tail" {
                &seed[2..]
            } else {
                &seed[1..]
            };
            assert!(parse_section(section).is_some(), "{name}");
        }
    }

    // REQ: OBS-041 — the estimator's series are bounded and finite at the edges: one register,
    // all registers at the largest rank, all at rank 1, alternating.
    #[test]
    fn obs_041_the_estimator_is_finite_at_the_edges() {
        let mut all_top = Sketch::new();
        all_top.regs = [MAX_RANK; REGISTERS];
        assert_eq!(
            all_top.estimate(),
            u32::MAX,
            "registers all at the top: very many, not zero"
        );
        let mut all_one = Sketch::new();
        all_one.regs = [1; REGISTERS];
        let n = all_one.estimate();
        assert!((1_000..3_000).contains(&n), "{n}");
        let mut alt = Sketch::new();
        for (i, r) in alt.regs.iter_mut().enumerate() {
            *r = if i % 2 == 0 { MAX_RANK } else { 0 };
        }
        assert!(alt.estimate() > 0);
        let mut one = Sketch::new();
        one.regs[1023] = 3;
        assert_eq!(one.estimate(), 1);
        for nz in [1usize, 100, 1_023, 1_024] {
            let _ = with_registers(nz).estimate();
        }
        assert_eq!(saturating_u32(f64::NAN), 0);
        assert_eq!(saturating_u32(f64::INFINITY), u32::MAX);
        assert_eq!(saturating_u32(-3.0), 0);
        assert_eq!(saturating_u32(1e30), u32::MAX);
    }
}
