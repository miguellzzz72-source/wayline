//! Turning an upstream response into a cache entry, and writing an entry back out on a hit.
//!
//! REQ: DNS-006 — wire-format storage with TTL offsets; TTL clamps; negative caching
//! (RFC 2308); SERVFAIL caching (RFC 9520). `spec/03` §4.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use wayline_proto::{
    EdnsOut, FlagBit, HEADER_LEN, NameBuf, Query, append_opt, ede_from_opt_rdata, header,
    patch_ttls_packed, rcode, read_name, records, set_ttls, set_ttls_packed, summarize,
};

use crate::CachePolicy;

/// A cached response, stored with ID 0, without OPT, TTLs already clamped.
///
/// REQ: NFR-002 (T10.2) — one allocation per entry: `data` holds the TTL offsets (little-endian
/// `u16`s), then the name, then the answer. Three boxes and an `Instant` cost about 100 bytes
/// more per entry (two allocations' rounding, three fat pointers, 16 bytes of `Instant`).
#[derive(Debug)]
pub(crate) struct Entry {
    data: Box<[u8]>,
    /// Number of TTL offsets (2 bytes each, at the start of `data`).
    offsets: u16,
    /// Length of the normalized qname (wire format) after the offsets; compared on every hit so
    /// a hash collision is a miss.
    name_len: u16,
    /// End of the question section (start of answers), within the answer.
    pub(crate) question_end: u16,
    /// When the entry was stored: tenths of a second since [`epoch`].
    inserted: u32,
    /// Seconds the entry is fresh for.
    pub(crate) ttl: u32,
    pub(crate) hits: u32,
    /// REQ: DNS-013, DNS-005 (ADR-242) — first Extended DNS Error info code from the upstream's
    /// OPT record (code only; extra text is never stored). Fits in existing struct padding.
    pub(crate) ede: Option<u16>,
    pub(crate) prefetch_signaled: bool,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Entry>() == 40);

/// The reference point for `Entry::inserted`. Set a month back where the clock allows, so an
/// entry restored from disk with an age (warm start) still fits after it.
fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(|| {
        let now = Instant::now();
        [30 * 86_400, 86_400, 3_600]
            .iter()
            .find_map(|&s| now.checked_sub(Duration::from_secs(s)))
            .unwrap_or(now)
    })
}

/// Tenths of a second since [`epoch`] (saturating; 13 years fit in a `u32`).
pub(crate) fn tenths(t: Instant) -> u32 {
    u32::try_from(t.saturating_duration_since(epoch()).as_millis() / 100).unwrap_or(u32::MAX)
}

/// REQ: OBS-021 — when an entry stops being fresh, in [`tenths`] (the cache's sizing clock).
pub(crate) fn expires(e: &Entry) -> u32 {
    e.inserted.saturating_add(e.ttl.saturating_mul(10))
}

impl Entry {
    /// Packs the parts into one allocation. `None` if a part is too large to describe.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        name: &[u8],
        wire: &[u8],
        offsets: &[u16],
        question_end: u16,
        inserted: u32,
        ttl: u32,
        hits: u32,
        ede: Option<u16>,
    ) -> Option<Self> {
        let mut data = Vec::with_capacity(offsets.len() * 2 + name.len() + wire.len());
        for o in offsets {
            data.extend_from_slice(&o.to_le_bytes());
        }
        data.extend_from_slice(name);
        data.extend_from_slice(wire);
        Some(Self {
            data: data.into_boxed_slice(),
            offsets: u16::try_from(offsets.len()).ok()?,
            name_len: u16::try_from(name.len()).ok()?,
            question_end,
            inserted,
            ttl,
            hits,
            ede,
            prefetch_signaled: false,
        })
    }

    /// An entry restored with its age (warm start): `None` if it would predate the epoch. `ttl`
    /// and `(min_ttl, cap)` come from [`restored_ttl`]: each record's TTL is bounded by them as
    /// [`prepare`] bounds it at insert, so clients never see more than the policy allows.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restore(
        name: &[u8],
        wire: &[u8],
        offsets: &[u16],
        question_end: u16,
        age_secs: u32,
        now: Instant,
        ttl: u32,
        hits: u32,
        (min_ttl, cap): (u32, u32),
    ) -> Option<Self> {
        let inserted = tenths(now).checked_sub(age_secs.checked_mul(10)?)?;
        let mut e = Self::new(name, wire, offsets, question_end, inserted, ttl, hits, None)?;
        let start = e.wire_start();
        for &off in offsets {
            let at = start + usize::from(off);
            if let Some(b) = e.data.get_mut(at..at + 4) {
                let t = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                b.copy_from_slice(&t.max(min_ttl).min(cap).to_be_bytes());
            }
        }
        Some(e)
    }

    fn name_start(&self) -> usize {
        usize::from(self.offsets) * 2
    }

    fn wire_start(&self) -> usize {
        self.name_start() + usize::from(self.name_len)
    }

    /// The TTL offsets, packed (little-endian `u16`s).
    pub(crate) fn packed_offsets(&self) -> &[u8] {
        &self.data[..self.name_start()]
    }

    pub(crate) fn ttl_offsets(&self) -> impl Iterator<Item = u16> + '_ {
        self.packed_offsets()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|o| u16::from_le_bytes(*o))
    }

    pub(crate) fn name(&self) -> &[u8] {
        &self.data[self.name_start()..self.wire_start()]
    }

    pub(crate) fn wire(&self) -> &[u8] {
        &self.data[self.wire_start()..]
    }

    /// REQ: DNS-006, DNS-007 — a cached SERVFAIL (RFC 9520): fresh for its few seconds, never
    /// served stale.
    pub(crate) fn is_servfail(&self) -> bool {
        self.wire()
            .get(3)
            .is_some_and(|b| u16::from(b & 0x0f) == rcode::SERVFAIL)
    }

    /// Memory cost used for the byte budget: the data, the entry itself, its slot in the map
    /// (a 32-byte key beside it, at the map's typical load), its queue slot, and the
    /// allocator's rounding. Measured with `bench/memprobe.py` (T10.2).
    pub(crate) fn weight(&self) -> usize {
        const OVERHEAD: usize = 160;
        self.data.len() + OVERHEAD
    }

    pub(crate) fn elapsed_secs(&self, now: Instant) -> u32 {
        tenths(now).saturating_sub(self.inserted) / 10
    }
}

/// Why a response was not cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Uncacheable {
    Malformed,
    /// Question section doesn't match the query (wrong name/type/class or QDCOUNT != 1).
    QuestionMismatch,
    Truncated,
    /// REFUSED, NOTIMP, FORMERR, ...
    Rcode(u16),
    /// Negative answer without an SOA (RFC 2308 §5: SHOULD NOT be cached).
    NegativeWithoutSoa,
    ZeroTtl,
    /// OPT not the last record; stripping it could break compression pointers.
    OptNotLast,
    Disabled,
}

/// Builds a cache entry for `resp`, which answered `q` (qname already normalized).
/// With `policy = None` it only validates and normalizes (for rendering an uncacheable
/// answer to the client); no TTL rules apply.
pub(crate) fn prepare(
    q: &Query<'_>,
    resp: &[u8],
    policy: Option<&CachePolicy>,
    now: Instant,
) -> Result<Entry, Uncacheable> {
    let s = summarize(resp).map_err(|_| Uncacheable::Malformed)?;
    if policy.is_some() && s.header.flags.tc() {
        return Err(Uncacheable::Truncated);
    }
    if s.header.qdcount != 1 {
        return Err(Uncacheable::QuestionMismatch);
    }
    let mut name = NameBuf::default();
    let qend = read_name(resp, HEADER_LEN, &mut name).map_err(|_| Uncacheable::Malformed)?;
    let qtype = resp
        .get(qend..qend + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]));
    let qclass = resp
        .get(qend + 2..qend + 4)
        .map(|b| u16::from_be_bytes([b[0], b[1]]));
    // The stored question must be byte-for-byte the same length as the client's so the
    // client's question can be written over it on a hit (no compression in the question).
    let question_end = qend + 4;
    if name != q.qname
        || qtype != Some(q.qtype)
        || qclass != Some(q.qclass)
        || question_end != q.question_end
    {
        return Err(Uncacheable::QuestionMismatch);
    }

    // REQ: DNS-006 — TTL policy. `None` policy = relaxed: render only, no caching rules.
    let Some(policy) = policy else {
        return finish(q, resp, &s, 0, u32::MAX, 0, question_end, now);
    };
    let negative = s.rcode == rcode::NXDOMAIN || (s.rcode == rcode::NOERROR && s.answers == 0);
    let (ttl, cap) = match s.rcode {
        rcode::SERVFAIL => (policy.servfail_ttl, policy.servfail_ttl),
        _ if negative => {
            let neg = s.negative_ttl.ok_or(Uncacheable::NegativeWithoutSoa)?;
            let t = neg.min(policy.negative_ttl_max).max(policy.min_ttl);
            (t, t)
        }
        rcode::NOERROR => {
            // max-then-min rather than clamp(): never panics even if min_ttl > max_ttl.
            let t = s
                .min_ttl
                .unwrap_or(0)
                .max(policy.min_ttl)
                .min(policy.max_ttl);
            (t, policy.max_ttl)
        }
        other => return Err(Uncacheable::Rcode(other)),
    };
    if ttl == 0 {
        return Err(Uncacheable::ZeroTtl);
    }
    finish(q, resp, &s, ttl, cap, policy.min_ttl, question_end, now)
}

/// REQ: DNS-009, DNS-006 — [`prepare`]'s TTL rules for an entry restored from a dump, which may
/// have been written under another policy (or say anything). The freshness `ttl` it was dumped
/// with goes through the bounds an inserted answer's TTL goes through: `min_ttl` and `max_ttl`;
/// `negative_ttl_max` for a negative answer (NXDOMAIN, or NOERROR without answers); `servfail_ttl`
/// for a SERVFAIL. Returns the freshness and the most a record may say, `(ttl, cap)`, as `prepare`
/// passes them to `finish`; `None` for an answer `prepare` wouldn't cache (another response code,
/// or a TTL of 0). `wire` is the stored answer (ID 0, no OPT). Start-up only: `prepare` itself is
/// unchanged, and `dns_009_restore_follows_the_insert_rules` keeps the two in step.
pub(crate) fn restored_ttl(wire: &[u8], ttl: u32, policy: &CachePolicy) -> Option<(u32, u32)> {
    let rc = u16::from(*wire.get(3)? & 0x0f);
    let answers = u16::from_be_bytes([*wire.get(6)?, *wire.get(7)?]);
    let negative = rc == rcode::NXDOMAIN || (rc == rcode::NOERROR && answers == 0);
    let (t, cap) = match rc {
        rcode::SERVFAIL => (policy.servfail_ttl, policy.servfail_ttl),
        _ if negative => {
            let t = ttl.min(policy.negative_ttl_max).max(policy.min_ttl);
            (t, t)
        }
        rcode::NOERROR => (ttl.max(policy.min_ttl).min(policy.max_ttl), policy.max_ttl),
        _ => return None,
    };
    (t != 0).then_some((t, cap))
}

/// Strips OPT, collects TTL offsets, clamps TTLs into `[min_ttl, cap]`, and builds the entry.
#[allow(clippy::too_many_arguments)]
fn finish(
    q: &Query<'_>,
    resp: &[u8],
    s: &wayline_proto::ResponseSummary,
    ttl: u32,
    cap: u32,
    min_ttl: u32,
    question_end: usize,
    now: Instant,
) -> Result<Entry, Uncacheable> {
    // Strip OPT (only if it's the last record) and collect TTL offsets. The entry ends with
    // the last record: bytes after it would sit between the records and the OPT appended for
    // an EDNS client, which then doesn't parse (NFR-004, fuzz target `cache_response`).
    let mut end = question_end;
    let mut arcount = s.header.arcount;
    let mut offsets = Vec::new();
    let mut ttls = Vec::new();
    let mut seen_opt = false;
    let mut ede = None;
    for r in records(resp).map_err(|_| Uncacheable::Malformed)? {
        let r = r.map_err(|_| Uncacheable::Malformed)?;
        if seen_opt {
            return Err(Uncacheable::OptNotLast);
        }
        if r.is_opt() {
            seen_opt = true;
            arcount = arcount.saturating_sub(1);
            // REQ: DNS-013, DNS-005 (ADR-242) — keep only the numeric EDE info code from the
            // upstream's OPT record; extra text and all other EDNS options are discarded.
            ede = ede_from_opt_rdata(r.rdata(resp));
            continue;
        }
        end = r.rdata_off + usize::from(r.rdlen);
        offsets.push(u16::try_from(r.ttl_off).map_err(|_| Uncacheable::Malformed)?);
        ttls.push(r.ttl);
    }
    let mut entry = Entry::new(
        q.qname.as_wire(),
        &resp[..end],
        &offsets,
        u16::try_from(question_end).map_err(|_| Uncacheable::Malformed)?,
        tenths(now),
        ttl,
        0,
        ede,
    )
    .ok_or(Uncacheable::Malformed)?;
    let start = entry.wire_start();
    let wire = &mut entry.data[start..];
    header::set_id(wire, 0);
    wire[10..12].copy_from_slice(&arcount.to_be_bytes());
    // Clamp each record's TTL into [min_ttl, cap] so clients never see more than we allow.
    for (&off, &t) in offsets.iter().zip(&ttls) {
        let clamped = t.max(min_ttl).min(cap);
        set_ttls(wire, &[off], clamped);
    }
    Ok(entry)
}

/// Client-specific parts of a response built from the cache.
#[derive(Clone, Copy, Debug)]
pub struct Client<'a> {
    pub id: u16,
    pub rd: bool,
    /// The client's question bytes exactly as sent (0x20 case preserved).
    pub question: &'a [u8],
    /// Whether the client may see AD=1 (it set DO or AD; RFC 6840 §5.8).
    pub ad_ok: bool,
    /// OPT to append (only for EDNS clients), possibly carrying an EDE.
    pub edns: Option<EdnsOut<'a>>,
}

impl<'a> Client<'a> {
    pub fn from_query(q: &Query<'a>, edns: Option<EdnsOut<'a>>) -> Self {
        Self {
            id: q.header.id,
            rd: q.header.flags.rd(),
            question: q.question_bytes(),
            ad_ok: q.header.flags.ad() || q.edns.is_some_and(|e| e.dnssec_ok),
            edns,
        }
    }
}

/// Writes `e` for `client` into `out`. `ttl_override` sets every TTL (serve-stale); otherwise
/// TTLs count down by the entry's age. An answer that doesn't fit `out` is written truncated
/// (TC=1, the question only). Returns `None` only if even that doesn't fit. Allocation-free.
pub(crate) fn write(
    e: &Entry,
    client: &Client<'_>,
    now: Instant,
    ttl_override: Option<u32>,
    out: &mut [u8],
) -> Option<usize> {
    let wire = e.wire();
    let qend = usize::from(e.question_end);
    if client.question.len() != qend - HEADER_LEN {
        return None;
    }
    // REQ: DNS-005 — too big for the caller's buffer (a UDP worker's): served truncated from
    // the cache, so the client retries over TCP where it fits, instead of being treated as
    // a miss and resolved upstream again on every UDP query.
    let truncated = out.len() < wire.len();
    let len = if truncated { qend } else { wire.len() };
    out.get_mut(..len)?.copy_from_slice(&wire[..len]);
    header::set_id(out, client.id);
    let mut flags = header::flags(out)
        .with(FlagBit::Rd, client.rd)
        .with(FlagBit::Aa, false)
        .with(FlagBit::Tc, truncated);
    if !client.ad_ok {
        flags = flags.with(FlagBit::Ad, false);
    }
    header::set_flags(out, flags);
    out[HEADER_LEN..qend].copy_from_slice(client.question);
    if truncated {
        out[6..HEADER_LEN].fill(0); // no records follow
    } else {
        match ttl_override {
            Some(t) => set_ttls_packed(&mut out[..len], e.packed_offsets(), t),
            None => {
                patch_ttls_packed(&mut out[..len], e.packed_offsets(), e.elapsed_secs(now), 0);
            }
        }
    }
    match &client.edns {
        Some(edns) => {
            // REQ: DNS-013, DNS-005 (ADR-242) — pass on the cached upstream EDE info code (code
            // only, empty extra text) to EDNS clients unless Wayline already set its own EDE
            // (e.g. EDE 3 Stale Answer).
            let mut edns = *edns;
            if edns.ede.is_none()
                && let Some(code) = e.ede
            {
                edns.ede = Some((code, ""));
            }
            append_opt(out, len, &edns).ok()
        }
        None => Some(len),
    }
}
