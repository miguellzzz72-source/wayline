//! Rollups (`spec/06` §3, OBS-004, ADR-031): per-minute counts kept 7 days, per-hour 400 days,
//! per-day forever, plus each hour's top-K lists and latency percentiles, in SQLite
//! (`<data_dir>/rollups.db`). Fed once a minute from the aggregator's in-memory windows by a
//! background task, so long-range charts survive restarts and reach back past the 48-hour
//! memory window. Never on the query path.
//!
//! Hour and day rows are recomputed from the rows below them whenever minutes are written,
//! so writing the same minute twice (late events, a re-flush) is harmless.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params};
use wayline_telemetry::agg::{Bad, Counts, Flow, Lat, N_LAT};
use wayline_telemetry::clients::{self, SetBody, Sketch, StoredSet, flags, parse_section};
use wayline_telemetry::{N_PROTO, N_QTYPE, N_RCODE, N_STATUS, Path as AnswerPath, Status};

use crate::state::StateError;

type Result<T> = std::result::Result<T, StateError>;

/// Seconds kept per level (`spec/06` §3); day rows are kept forever.
pub const MINUTE_RETENTION_S: u64 = 7 * 86_400;
pub const HOUR_RETENTION_S: u64 = 400 * 86_400;

/// REQ: OBS-041 — the most bytes a slot's set of distinct clients takes in `client_set`. The
/// largest set is a dense sketch, 773 bytes (5 + 768); 780 keeps every row inline on its page:
/// SQLite keeps a `WITHOUT ROWID` row of about 1,000 bytes or more partly on an overflow page, and
/// an overflow page is a whole page.
pub const CLIENT_SET_MAX: usize = 780;

/// The width of a slot, in seconds (the analytics' 5-minute slots).
const SLOT_S: u64 = wayline_telemetry::last_hour::SLOT_S;

/// Bucket size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Minute,
    Hour,
    Day,
}

impl Level {
    const fn table(self) -> &'static str {
        match self {
            Self::Minute => "rollup_minute",
            Self::Hour => "rollup_hour",
            Self::Day => "rollup_day",
        }
    }
    pub const fn width_s(self) -> u64 {
        match self {
            Self::Minute => 60,
            Self::Hour => 3600,
            Self::Day => 86_400,
        }
    }
}

/// One stored top-K entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopRow {
    pub key: String,
    pub count: u64,
    pub error: u64,
}

/// One stored latency summary, in microseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatencyRow {
    pub key: String,
    pub count: u64,
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
}

/// REQ: OBS-041 — the sets stored for the slots of a range, and how many rows of `client_set`
/// there were that could not be read (not a blob, longer than a set can be, not a valid sketch):
/// those are left out, never fatal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClientSets {
    /// Each slot's start (Unix seconds) and its set, oldest first.
    pub sets: Vec<(u64, StoredSet)>,
    /// Rows skipped.
    pub damaged: usize,
}

/// The rollup database.
#[derive(Debug)]
pub struct Rollups {
    conn: Mutex<Connection>,
    /// REQ: OBS-041 — hour rows written without their count of distinct clients because the table
    /// of sets could not be read (see [`Rollups::take_set_read_errors`]).
    set_read_errors: AtomicU64,
    /// REQ: OBS-041 — retention runs that could not remove old sets (see
    /// [`Rollups::take_set_purge_errors`]).
    set_purge_errors: AtomicU64,
    /// REQ: OBS-041 — damaged rows of `client_set` skipped during hour rollups (see
    /// [`Rollups::take_set_damaged`]).
    set_damaged: AtomicU64,
    /// REQ: OBS-041 — reads performed through [`Rollups::client_sets`] or
    /// [`Rollups::client_counts`] on this handle.
    set_reads: AtomicU64,
}

/// Version 2 added the transport-column count (DoT and DoH, T4.5); version 1 rows had two.
const VERSION: u8 = 2;

/// `Counts` → bytes: a header with the column counts (so a build with more statuses, qtypes,
/// or transports can still read old rows), then little-endian u32s.
pub fn encode(c: &Counts) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + 4 * (3 + N_STATUS + N_QTYPE + N_RCODE + N_PROTO));
    #[allow(clippy::cast_possible_truncation)] // all < 256
    out.extend_from_slice(&[
        VERSION,
        N_STATUS as u8,
        N_QTYPE as u8,
        N_RCODE as u8,
        N_PROTO as u8,
    ]);
    let mut put = |v: u32| out.extend_from_slice(&v.to_le_bytes());
    put(c.total);
    c.status.iter().for_each(|v| put(*v));
    c.qtype.iter().for_each(|v| put(*v));
    c.rcode.iter().for_each(|v| put(*v));
    c.proto.iter().for_each(|v| put(*v));
    put(c.upstreams.iter().fold(0u32, |a, v| a.saturating_add(*v)));
    put(c.upstream_failures);
    // REQ: OBS-004 (T6.16) — groups by name, after the fixed columns: builds that predate it
    // stop reading before this section, so the version stays 2 and rows stay readable.
    if !c.named_groups.is_empty() {
        out.push(GROUPS_TAG);
        let n = u16::try_from(c.named_groups.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&n.to_le_bytes());
        for g in c.named_groups.iter().take(usize::from(n)) {
            let name = g.name.as_bytes();
            let len = u8::try_from(name.len()).unwrap_or(u8::MAX);
            out.push(len);
            out.extend_from_slice(&name[..usize::from(len)]);
            out.extend_from_slice(&g.total.to_le_bytes());
            out.extend_from_slice(&g.blocked.to_le_bytes());
        }
    }
    // REQ: OBS-016 (T11.1) — slow answers, after the groups: builds that predate it read the
    // group section and stop (or, with no groups, see an unknown tag and read none).
    if c.slow > 0 {
        out.push(SLOW_TAG);
        out.extend_from_slice(&c.slow.to_le_bytes());
    }
    // REQ: OBS-027 (ADR-127) — the bad answers broken down, after the slow count: builds that
    // predate it stop at the unknown tag.
    if let Some(b) = c.bad.as_deref() {
        out.push(BAD_TAG);
        encode_bad(b, &mut out);
    }
    // REQ: OBS-030 (ADR-130) — answers per latency bucket, after the bad answers.
    if let Some(l) = c.lat.as_deref() {
        out.push(LAT_TAG);
        encode_lat(l, &mut out);
    }
    // REQ: OBS-032 (ADR-132) — the flow joints by name, after the latency rows.
    if let Some(f) = c.flow.as_deref()
        && !f.named.is_empty()
    {
        out.push(FLOW_TAG);
        let n = u16::try_from(f.named.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&n.to_le_bytes());
        for (k, v) in f.named.iter().take(usize::from(n)) {
            let k = k.as_bytes();
            let len = u8::try_from(k.len()).unwrap_or(u8::MAX);
            out.push(len);
            out.extend_from_slice(&k[..usize::from(len)]);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out
}

/// The flow section's body and what follows it; `None` when damaged.
fn decode_flow(bytes: &[u8]) -> Option<(Flow, &[u8])> {
    let (count, mut rest) = bytes.split_first_chunk::<2>()?;
    let mut flow = Flow::default();
    for _ in 0..u16::from_le_bytes(*count) {
        let (&len, entry) = rest.split_first()?;
        let len = usize::from(len);
        if entry.len() < len + 4 {
            return None;
        }
        let key = String::from_utf8_lossy(&entry[..len]);
        let value =
            u32::from_le_bytes([entry[len], entry[len + 1], entry[len + 2], entry[len + 3]]);
        rest = &entry[len + 4..];
        wayline_telemetry::agg::add_name(&mut flow.named, &key, value);
    }
    Some((flow, rest))
}

/// Rows `path:<label>` and `upstream:<name>`, each the bucket count then that many u32s.
fn encode_lat(l: &Lat, out: &mut Vec<u8>) {
    let mut rows: Vec<(String, &[u32; N_LAT])> = AnswerPath::ALL
        .iter()
        .zip(&l.by_path)
        .filter(|(_, r)| r.iter().any(|n| *n > 0))
        .map(|(p, r)| (format!("path:{}", p.label()), r))
        .collect();
    rows.extend(
        l.named_upstream
            .iter()
            .map(|(k, r)| (format!("upstream:{k}"), r)),
    );
    #[allow(clippy::cast_possible_truncation)] // N_LAT < 256
    out.push(N_LAT as u8);
    let n = u16::try_from(rows.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&n.to_le_bytes());
    for (k, row) in rows.iter().take(usize::from(n)) {
        let k = k.as_bytes();
        let len = u8::try_from(k.len()).unwrap_or(u8::MAX);
        out.push(len);
        out.extend_from_slice(&k[..usize::from(len)]);
        for v in *row {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// The latency section's body and what follows it; `None` when damaged. More buckets than this
/// build has (a newer build's) fold into the overflow.
fn decode_lat(bytes: &[u8]) -> Option<(Lat, &[u8])> {
    let (&buckets, rest) = bytes.split_first()?;
    let (count, mut rest) = rest.split_first_chunk::<2>()?;
    let width = usize::from(buckets) * 4;
    let mut lat = Lat::default();
    for _ in 0..u16::from_le_bytes(*count) {
        let (&len, entry) = rest.split_first()?;
        let len = usize::from(len);
        if entry.len() < len + width {
            return None;
        }
        let key = String::from_utf8_lossy(&entry[..len]);
        let mut row = [0u32; N_LAT];
        for (i, w) in entry[len..len + width]
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            let at = i.min(N_LAT - 1);
            row[at] = row[at].saturating_add(u32::from_le_bytes(*w));
        }
        rest = &entry[len + width..];
        if let Some(label) = key.strip_prefix("path:") {
            if let Some(at) = AnswerPath::ALL.iter().position(|p| p.label() == label) {
                wayline_telemetry::agg::add_row(&mut lat.by_path[at], &row);
            }
        } else if let Some(name) = key.strip_prefix("upstream:") {
            wayline_telemetry::agg::add_named_row(&mut lat.named_upstream, name, &row);
        }
    }
    Some((lat, rest))
}

/// The bad-answer lists, in order: SERVFAIL by status, slow by status, slow by rcode,
/// SERVFAIL by upstream, slow by upstream.
const BAD_LISTS: u8 = 5;

/// `(key, count)` lists: statuses by label, rcodes by number, upstreams by name.
fn encode_bad(b: &Bad, out: &mut Vec<u8>) {
    let by_status = |a: &[u32; N_STATUS]| -> Vec<(String, u32)> {
        Status::ALL
            .iter()
            .filter(|s| a[**s as usize] > 0)
            .map(|s| (s.label().to_owned(), a[*s as usize]))
            .collect()
    };
    let rcodes: Vec<(String, u32)> = b
        .slow_rcode
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(i, n)| (i.to_string(), *n))
        .collect();
    let named = |v: &[(Box<str>, u32)]| -> Vec<(String, u32)> {
        v.iter().map(|(k, n)| (k.to_string(), *n)).collect()
    };
    out.push(BAD_LISTS);
    for list in [
        by_status(&b.servfail_status),
        by_status(&b.slow_status),
        rcodes,
        named(&b.named_servfail_upstream),
        named(&b.named_slow_upstream),
    ] {
        let n = u16::try_from(list.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&n.to_le_bytes());
        for (k, v) in list.iter().take(usize::from(n)) {
            let k = k.as_bytes();
            let len = u8::try_from(k.len()).unwrap_or(u8::MAX);
            out.push(len);
            out.extend_from_slice(&k[..usize::from(len)]);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// The bad-answer section's body and what follows it; `None` when damaged. Unknown status
/// labels (a newer build's) are left out; lists past the five known are skipped.
fn decode_bad(bytes: &[u8]) -> Option<(Bad, &[u8])> {
    let (&lists, mut rest) = bytes.split_first()?;
    let mut bad = Bad::default();
    for list in 0..lists {
        let (count, after) = rest.split_first_chunk::<2>()?;
        rest = after;
        for _ in 0..u16::from_le_bytes(*count) {
            let (&len, entry) = rest.split_first()?;
            let len = usize::from(len);
            if entry.len() < len + 4 {
                return None;
            }
            let key = String::from_utf8_lossy(&entry[..len]);
            let value =
                u32::from_le_bytes([entry[len], entry[len + 1], entry[len + 2], entry[len + 3]]);
            rest = &entry[len + 4..];
            let status = || {
                Status::ALL
                    .iter()
                    .find(|s| s.label() == key)
                    .map(|s| *s as usize)
            };
            match list {
                0 => {
                    if let Some(at) = status() {
                        bad.servfail_status[at] = bad.servfail_status[at].saturating_add(value);
                    }
                }
                1 => {
                    if let Some(at) = status() {
                        bad.slow_status[at] = bad.slow_status[at].saturating_add(value);
                    }
                }
                2 => {
                    if let Ok(code) = key.parse::<usize>() {
                        let at = code.min(N_RCODE - 1);
                        bad.slow_rcode[at] = bad.slow_rcode[at].saturating_add(value);
                    }
                }
                3 => {
                    wayline_telemetry::agg::add_name(
                        &mut bad.named_servfail_upstream,
                        &key,
                        value,
                    );
                }
                4 => {
                    wayline_telemetry::agg::add_name(&mut bad.named_slow_upstream, &key, value);
                }
                _ => {}
            }
        }
    }
    Some((bad, rest))
}

/// Marks the named-group section (T6.16).
const GROUPS_TAG: u8 = b'G';
/// Marks the slow-answer count (T11.1).
const SLOW_TAG: u8 = b'S';
/// Marks the bad answers broken down (T14.1).
const BAD_TAG: u8 = b'B';
/// Marks the answers per latency bucket (T14.4).
const LAT_TAG: u8 = b'L';
/// Marks the flow joints (OBS-032).
const FLOW_TAG: u8 = b'F';
/// REQ: OBS-041 (ADR-225 decision 15) — marks a count of distinct clients: after the flow joints,
/// so a build that predates it stops here and reads everything before. Only an hour or a day row
/// holds one, written by [`Rollups`] when it rolls the rows up. A minute row never does:
/// [`encode`] (which is also what is shipped to another node) writes none, and a slot's set of
/// clients is a row of its own in `client_set`. A minute row that holds one all the same reads
/// as one without: the section is skipped, not read.
const CLIENTS_TAG: u8 = b'C';

/// The tagged sections after the fixed columns (see [`encode`]): the named groups and the
/// slow-answer count. A damaged section ends the reading; what came before it is kept. The
/// clients section is found but never materialised: only its place (offsets from the start of
/// `b`) is returned.
fn decode_tail(b: &[u8]) -> (Tail, Option<std::ops::Range<usize>>) {
    let total = b.len();
    let mut b = b;
    let mut at = None;
    let mut groups = Vec::new();
    let mut slow = 0;
    let mut bad = None;
    let mut lat = None;
    let mut flow = None;
    while let Some((&tag, rest)) = b.split_first() {
        match tag {
            CLIENTS_TAG => match clients::split_section(rest) {
                Some((_, after)) => {
                    at = Some(total - b.len()..total - after.len());
                    b = after;
                }
                None => break,
            },
            GROUPS_TAG => match decode_groups(rest) {
                Some((g, r)) => {
                    groups = g;
                    b = r;
                }
                None => break,
            },
            SLOW_TAG => match rest.split_first_chunk::<4>() {
                Some((n, r)) => {
                    slow = u32::from_le_bytes(*n);
                    b = r;
                }
                None => break,
            },
            BAD_TAG => match decode_bad(rest) {
                Some((d, r)) => {
                    bad = Some(Box::new(d));
                    b = r;
                }
                None => break,
            },
            LAT_TAG => match decode_lat(rest) {
                Some((d, r)) => {
                    lat = Some(Box::new(d));
                    b = r;
                }
                None => break,
            },
            FLOW_TAG => match decode_flow(rest) {
                Some((d, r)) => {
                    flow = Some(Box::new(d));
                    b = r;
                }
                None => break,
            },
            _ => break,
        }
    }
    ((groups, slow, bad, lat, flow), at)
}

/// What follows the fixed columns: the named groups, the slow count, the bad answers, the
/// latency rows, and the flow joints.
type Tail = (
    Vec<wayline_telemetry::agg::NamedGroup>,
    u32,
    Option<Box<Bad>>,
    Option<Box<Lat>>,
    Option<Box<Flow>>,
);

/// The named-group section's body (after its tag) and what follows it; `None` when damaged.
fn decode_groups(b: &[u8]) -> Option<(Vec<wayline_telemetry::agg::NamedGroup>, &[u8])> {
    let mut out = Vec::new();
    let (n, mut rest) = b.split_first_chunk::<2>()?;
    for _ in 0..u16::from_le_bytes(*n) {
        let (&len, r) = rest.split_first()?;
        let len = usize::from(len);
        if r.len() < len + 8 {
            return None;
        }
        let name = String::from_utf8_lossy(&r[..len]);
        let total = u32::from_le_bytes([r[len], r[len + 1], r[len + 2], r[len + 3]]);
        let blocked = u32::from_le_bytes([r[len + 4], r[len + 5], r[len + 6], r[len + 7]]);
        wayline_telemetry::agg::add_named(&mut out, &name, total, blocked);
        rest = &r[len + 8..];
    }
    Some((out, rest))
}

/// Bytes → `Counts` (upstream exchanges come back as a single total in `upstreams[0]`). A count of
/// clients in the row is skipped, not read (REQ: OBS-041: reads don't pay for it).
pub fn decode(b: &[u8]) -> Option<Counts> {
    decode_at(b).map(|(c, _)| c)
}

/// [`decode`], and where the clients section lies in `b` (its tag included), if the row has one.
fn decode_at(b: &[u8]) -> Option<(Counts, Option<std::ops::Range<usize>>)> {
    let (&[version, ns, nq, nr], rest) = b.split_first_chunk::<4>()?;
    let (np, rest) = match version {
        1 => (2, rest),
        VERSION => rest.split_first().map(|(np, r)| (*np, r))?,
        _ => return None,
    };
    // Where the fixed columns end (the named groups follow, T6.16).
    let words_len =
        4 * (1 + usize::from(ns) + usize::from(nq) + usize::from(nr) + usize::from(np) + 2);
    let tail = rest.get(words_len..).unwrap_or_default();
    let tail_start = b.len() - tail.len();
    let mut words = rest
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w));
    let mut c = Counts {
        total: words.next()?,
        ..Counts::default()
    };
    for i in 0..usize::from(ns) {
        let v = words.next()?;
        if let Some(x) = c.status.get_mut(i) {
            *x = v;
        }
    }
    for i in 0..usize::from(nq) {
        let v = words.next()?;
        // Unknown extra qtype columns fold into "other" (the last one).
        let j = i.min(N_QTYPE - 1);
        c.qtype[j] = c.qtype[j].saturating_add(v);
    }
    for i in 0..usize::from(nr) {
        let v = words.next()?;
        let j = i.min(N_RCODE - 1);
        c.rcode[j] = c.rcode[j].saturating_add(v);
    }
    for i in 0..usize::from(np) {
        let v = words.next()?;
        if let Some(x) = c.proto.get_mut(i) {
            *x = v;
        }
    }
    c.upstreams = vec![words.next()?];
    c.upstream_failures = words.next()?;
    let (sections, at) = decode_tail(tail);
    (c.named_groups, c.slow, c.bad, c.lat, c.flow) = sections;
    Some((c, at.map(|a| tail_start + a.start..tail_start + a.end)))
}

/// REQ: OBS-041 — what is stored in an encoded row's clients section (an hour or day row's count
/// of distinct clients), read in full: `None` for a row without one, or whose section is damaged
/// or invalid. A minute row has none.
pub fn clients_of(row: &[u8]) -> Option<StoredSet> {
    let (_, at) = decode_at(row)?;
    parse_section(row.get(at?)?.get(1..)?)
}

/// REQ: OBS-041 — a slot's set of distinct clients as `client_set` holds it, read in full: `None`
/// unless the bytes are one valid sketch (a section with nothing after it, no longer than
/// [`CLIENT_SET_MAX`]). The reader every stored set goes through.
pub fn client_set_of(bytes: &[u8]) -> Option<StoredSet> {
    if bytes.len() > CLIENT_SET_MAX {
        return None;
    }
    parse_section(bytes).filter(|s| matches!(s.body, SetBody::Sketch(_)))
}

/// Adds `b` into `a`.
pub fn merge(a: &mut Counts, b: &Counts) {
    a.total = a.total.saturating_add(b.total);
    for (x, y) in a.status.iter_mut().zip(&b.status) {
        *x = x.saturating_add(*y);
    }
    for (x, y) in a.qtype.iter_mut().zip(&b.qtype) {
        *x = x.saturating_add(*y);
    }
    for (x, y) in a.rcode.iter_mut().zip(&b.rcode) {
        *x = x.saturating_add(*y);
    }
    for (x, y) in a.proto.iter_mut().zip(&b.proto) {
        *x = x.saturating_add(*y);
    }
    let up = b.upstreams.iter().fold(0u32, |s, v| s.saturating_add(*v));
    if a.upstreams.is_empty() {
        a.upstreams.push(0);
    }
    let total = a.upstreams.iter().fold(0u32, |s, v| s.saturating_add(*v));
    a.upstreams = vec![total.saturating_add(up)];
    a.upstream_failures = a.upstream_failures.saturating_add(b.upstream_failures);
    a.slow = a.slow.saturating_add(b.slow);
    if let Some(bb) = b.bad.as_deref() {
        a.bad.get_or_insert_with(Box::default).merge(bb);
    }
    if let Some(bl) = b.lat.as_deref() {
        a.lat.get_or_insert_with(Box::default).merge(bl);
    }
    if let Some(bf) = b.flow.as_deref() {
        a.flow.get_or_insert_with(Box::default).merge(bf);
    }
    for g in &b.named_groups {
        wayline_telemetry::agg::add_named(&mut a.named_groups, &g.name, g.total, g.blocked);
    }
}

/// One key's `(hour start, count)` where listed, and every hour with the list.
pub type KeyHours = (Vec<(u64, u64)>, Vec<u64>);

/// One node's buckets, oldest first.
pub type NodeHours = (String, Vec<(u64, Counts)>);

/// Shipped minutes of every node in `[?1, ?2)`, oldest first (by `shipped_minute_start`).
const SHIPPED_RANGE: &str =
    "SELECT node, start, data FROM shipped_minute WHERE start >= ?1 AND start < ?2 ORDER BY start";

impl Rollups {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // ADR-124 — temp_store = MEMORY: sorts and temporary tables never need a temp file.
        // Containers run with a read-only root filesystem and no /tmp, where SQLite would
        // fail them with "disk I/O error".
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             CREATE TABLE IF NOT EXISTS rollup_minute (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS rollup_hour (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS rollup_day (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS hour_top (
                 start INTEGER NOT NULL, kind TEXT NOT NULL, rank INTEGER NOT NULL,
                 key TEXT NOT NULL, count INTEGER NOT NULL, error INTEGER NOT NULL,
                 PRIMARY KEY (start, kind, rank)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS hour_latency (
                 start INTEGER NOT NULL, key TEXT NOT NULL, count INTEGER NOT NULL,
                 p50 INTEGER NOT NULL, p90 INTEGER NOT NULL, p99 INTEGER NOT NULL,
                 p999 INTEGER NOT NULL, max INTEGER NOT NULL,
                 PRIMARY KEY (start, key)) WITHOUT ROWID;
             -- REQ: CLU-007 (T9.3) — minutes other nodes (ephemeral pods) shipped here.
             CREATE TABLE IF NOT EXISTS shipped_minute (
                 node TEXT NOT NULL, start INTEGER NOT NULL, data BLOB NOT NULL,
                 PRIMARY KEY (node, start)) WITHOUT ROWID;
             -- ADR-124 — shipped_range reads a time range of every node, in time order:
             -- by this index, not a scan and sort of all 7 days.
             CREATE INDEX IF NOT EXISTS shipped_minute_start ON shipped_minute (start);
             -- REQ: OBS-041 (ADR-225) — one row per closed 5-minute slot: its set of distinct
             -- clients (a keyed sketch, at most 780 bytes, so the row stays on its page), `start`
             -- the slot's start. A table of its own: the minute rows keep the bytes they had, and
             -- a build that predates it never looks here.
             CREATE TABLE IF NOT EXISTS client_set (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            set_read_errors: AtomicU64::new(0),
            set_purge_errors: AtomicU64::new(0),
            set_damaged: AtomicU64::new(0),
            set_reads: AtomicU64::new(0),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes minute buckets (replacing any with the same start) and recomputes the hours
    /// and days they fall in, in one transaction.
    pub fn put_minutes(&self, rows: &[(u64, Counts)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT OR REPLACE INTO rollup_minute (start, data) VALUES (?1, ?2)",
            )?;
            for (start, c) in rows {
                put.execute(params![
                    i64::try_from(*start).unwrap_or(i64::MAX),
                    encode(c)
                ])?;
            }
        }
        let mut hours: Vec<u64> = rows.iter().map(|(s, _)| s - s % 3600).collect();
        hours.dedup();
        let (unreadable, damaged) = roll_up(&tx, &hours)?;
        tx.commit()?;
        self.set_read_errors
            .fetch_add(unreadable, Ordering::Relaxed);
        self.set_damaged.fetch_add(damaged, Ordering::Relaxed);
        Ok(())
    }

    /// REQ: OBS-041 (ADR-225 decision 15) — stores the set of distinct clients of the 5-minute slot
    /// starting at `slot_start_s` (`section`, as [`wayline_telemetry::clients::encode_section`]
    /// makes it) as the slot's row in `client_set`, replacing the one it has, and recomputes the
    /// count of its hour and day. It rewrites no minute row (it reads the hour's minute rows to
    /// recompute the count), so it doesn't matter which minutes the writer is flushing or how old
    /// the slot's rows are. `false`, and nothing stored, when `section` is not one valid sketch of
    /// at most [`CLIENT_SET_MAX`] bytes.
    pub fn put_client_set(&self, slot_start_s: u64, section: &[u8]) -> Result<bool> {
        Ok(self.put_client_sets(&[(slot_start_s, section)])? == 0)
    }

    /// REQ: OBS-041 — [`Self::put_client_set`] for several slots (a writer that was behind catches up
    /// with all the slots closed since), in one transaction: all of them are stored or none, and an
    /// hour or day is recomputed once however many of its slots are in the batch. Returns how many
    /// of `sets` were refused (not one valid sketch of at most [`CLIENT_SET_MAX`] bytes); those
    /// are left out and the others stored.
    pub fn put_client_sets(&self, sets: &[(u64, &[u8])]) -> Result<usize> {
        let valid: Vec<(u64, &[u8])> = sets
            .iter()
            .filter(|(_, section)| client_set_of(section).is_some())
            .map(|(start, section)| (start - start % SLOT_S, *section))
            .collect();
        let refused = sets.len() - valid.len();
        if valid.is_empty() {
            return Ok(refused);
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT OR REPLACE INTO client_set (start, data) VALUES (?1, ?2)",
            )?;
            for (slot, section) in &valid {
                put.execute(params![sql(*slot), section])?;
            }
        }
        let mut hours: Vec<u64> = valid.iter().map(|(slot, _)| slot - slot % 3600).collect();
        hours.sort_unstable();
        hours.dedup();
        let (unreadable, damaged) = roll_up(&tx, &hours)?;
        tx.commit()?;
        self.set_read_errors
            .fetch_add(unreadable, Ordering::Relaxed);
        self.set_damaged.fetch_add(damaged, Ordering::Relaxed);
        Ok(refused)
    }

    /// REQ: OBS-041 — how many times since the last call an hour's count of distinct clients was left
    /// out because the table of sets could not be read, and resets the count. The optional table
    /// never stops a flush: the minutes and the hour and day rows are written without the count, and
    /// the caller reports the failures here.
    pub fn take_set_read_errors(&self) -> u64 {
        self.set_read_errors.swap(0, Ordering::Relaxed)
    }

    /// REQ: OBS-041 — how many times since the last call the retention could not remove old sets
    /// (the table could not be written to), and resets the count. The rest of the retention is
    /// applied all the same.
    pub fn take_set_purge_errors(&self) -> u64 {
        self.set_purge_errors.swap(0, Ordering::Relaxed)
    }

    /// REQ: OBS-041 — how many damaged rows of `client_set` were skipped during hour rollups
    /// since the last call, and resets the count.
    pub fn take_set_damaged(&self) -> u64 {
        self.set_damaged.swap(0, Ordering::Relaxed)
    }

    /// REQ: OBS-041 — how many distinct-clients reads ([`Rollups::client_sets`] or
    /// [`Rollups::client_counts`]) ran on this store instance.
    pub fn set_reads(&self) -> u64 {
        self.set_reads.load(Ordering::Relaxed)
    }

    /// REQ: OBS-041 — the sets of distinct clients of the slots that start in `[from_s, to_s)`,
    /// oldest first, each by the slot's start. A row that cannot be read is left out and counted
    /// (`damaged`), never an error. This is the one read that materialises a set; [`Self::range`]
    /// never does.
    pub fn client_sets(&self, from_s: u64, to_s: u64) -> Result<ClientSets> {
        self.set_reads.fetch_add(1, Ordering::Relaxed);
        let conn = self.conn();
        let found = slot_sets(&conn, from_s, to_s)?;
        let mut out = ClientSets {
            damaged: found.unkeyed,
            ..ClientSets::default()
        };
        for (start, set) in found.rows {
            match set {
                Some(set) => out.sets.push((start, set)),
                None => out.damaged += 1,
            }
        }
        Ok(out)
    }

    /// REQ: OBS-041 — the count of distinct clients the hour or day rows of `level` that start in
    /// `[from_s, to_s)` hold, oldest first (a count, never a set: a minute row has none). An hour's
    /// count is the union of its slots' sets; a day's is its busiest hour's, never the clients of
    /// the day (a count of distinct clients doesn't add up). Rows with no count, and ones whose
    /// section is damaged, are left out.
    pub fn client_counts(
        &self,
        level: Level,
        from_s: u64,
        to_s: u64,
    ) -> Result<Vec<(u64, StoredSet)>> {
        if level == Level::Minute {
            return Ok(Vec::new());
        }
        self.set_reads.fetch_add(1, Ordering::Relaxed);
        let conn = self.conn();
        Ok(raw_rows(&conn, level, from_s, to_s)?
            .into_iter()
            .filter_map(|(start, data)| {
                let held = clients_of(&data)?;
                matches!(held.body, SetBody::Count(_)).then_some((start, held))
            })
            .collect())
    }

    /// REQ: CLU-007 (T9.3) — stores minutes `node` shipped (replacing ones with the same
    /// start). Undecodable rows are refused before anything is written.
    pub fn put_shipped(&self, node: &str, rows: &[(u64, Vec<u8>)]) -> Result<()> {
        if rows.iter().any(|(_, b)| decode(b).is_none()) {
            return Err(
                rusqlite::Error::InvalidParameterName("undecodable shipped minute".into()).into(),
            );
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut put = tx.prepare_cached(
                "INSERT OR REPLACE INTO shipped_minute (node, start, data) VALUES (?1, ?2, ?3)",
            )?;
            for (start, data) in rows {
                put.execute(params![node, sql(*start), data])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// REQ: CLU-007 (T9.3) — shipped minutes in `[from_s, to_s)` summed per minute over every
    /// node except `exclude` (nodes answering live, whose own numbers already count).
    pub fn shipped_range(
        &self,
        from_s: u64,
        to_s: u64,
        exclude: &[String],
    ) -> Result<Vec<(u64, Counts)>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached(SHIPPED_RANGE)?;
        let mut by: std::collections::BTreeMap<u64, Counts> = std::collections::BTreeMap::new();
        let rows = st.query_map(params![sql(from_s), sql(to_s)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                unsql(r.get(1)?),
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (node, start, data) = row?;
            if exclude.contains(&node) {
                continue;
            }
            if let Some(c) = decode(&data) {
                merge(by.entry(start).or_default(), &c);
            }
        }
        Ok(by.into_iter().collect())
    }

    /// Buckets of `level` with start in `[from_s, to_s)`, oldest first.
    pub fn range(&self, level: Level, from_s: u64, to_s: u64) -> Result<Vec<(u64, Counts)>> {
        let conn = self.conn();
        rows(&conn, level, from_s, to_s)
    }

    /// The newest stored minute.
    pub fn last_minute(&self) -> Result<Option<u64>> {
        let conn = self.conn();
        let v: Option<i64> = conn
            .query_row("SELECT MAX(start) FROM rollup_minute", [], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(v.and_then(|v| u64::try_from(v).ok()))
    }

    /// Saves an hour's top-K lists (`kind` → rows, heaviest first) and latency summaries,
    /// replacing what was stored for that hour.
    pub fn put_hour_extras(
        &self,
        hour_start: u64,
        tops: &[(&str, Vec<TopRow>)],
        latency: &[LatencyRow],
    ) -> Result<()> {
        let h = i64::try_from(hour_start).unwrap_or(i64::MAX);
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM hour_top WHERE start = ?1", [h])?;
        tx.execute("DELETE FROM hour_latency WHERE start = ?1", [h])?;
        {
            let mut put = tx.prepare_cached(
                "INSERT INTO hour_top (start, kind, rank, key, count, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (kind, rows) in tops {
                for (rank, r) in rows.iter().enumerate() {
                    put.execute(params![
                        h,
                        kind,
                        i64::try_from(rank).unwrap_or(0),
                        r.key,
                        sql(r.count),
                        sql(r.error)
                    ])?;
                }
            }
            let mut put = tx.prepare_cached(
                "INSERT INTO hour_latency (start, key, count, p50, p90, p99, p999, max) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for r in latency {
                put.execute(params![
                    h,
                    r.key,
                    sql(r.count),
                    sql(r.p50),
                    sql(r.p90),
                    sql(r.p99),
                    sql(r.p999),
                    sql(r.max)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// An hour's stored top-K list.
    pub fn top(&self, hour_start: u64, kind: &str, n: usize) -> Result<Vec<TopRow>> {
        let conn = self.conn();
        let mut q = conn.prepare_cached(
            "SELECT key, count, error FROM hour_top WHERE start = ?1 AND kind = ?2 ORDER BY rank LIMIT ?3",
        )?;
        let rows = q
            .query_map(
                params![sql(hour_start), kind, i64::try_from(n).unwrap_or(i64::MAX)],
                |r| {
                    Ok(TopRow {
                        key: r.get(0)?,
                        count: unsql(r.get(1)?),
                        error: unsql(r.get(2)?),
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// REQ: OBS-027 — a stored top-K list summed over the hours in `[from_s, to_s)`: per key the
    /// counts and error bounds add up (the true count stays within `[count - error, count]`),
    /// heaviest first, at most `n`; and how many hours had the list.
    pub fn top_range(
        &self,
        from_s: u64,
        to_s: u64,
        kind: &str,
        n: usize,
    ) -> Result<(Vec<TopRow>, u64)> {
        let conn = self.conn();
        let mut q = conn.prepare_cached(
            "SELECT key, SUM(count), SUM(error) FROM hour_top WHERE start >= ?1 AND start < ?2 AND kind = ?3 \
             GROUP BY key ORDER BY 2 DESC, key LIMIT ?4",
        )?;
        let rows = q
            .query_map(
                params![
                    sql(from_s),
                    sql(to_s),
                    kind,
                    i64::try_from(n).unwrap_or(i64::MAX)
                ],
                |r| {
                    Ok(TopRow {
                        key: r.get(0)?,
                        count: unsql(r.get(1)?),
                        error: unsql(r.get(2)?),
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let hours: i64 = conn
            .prepare_cached(
                "SELECT COUNT(DISTINCT start) FROM hour_top WHERE start >= ?1 AND start < ?2 AND kind = ?3",
            )?
            .query_row(params![sql(from_s), sql(to_s), kind], |r| r.get(0))?;
        Ok((rows, unsql(hours)))
    }

    /// REQ: OBS-029 — one key's count in a stored top list, per hour of `[from_s, to_s)` where
    /// it's listed; and every hour with that list at all (the key's absence there means it was
    /// below the list, not zero).
    pub fn top_key_hours(&self, from_s: u64, to_s: u64, kind: &str, key: &str) -> Result<KeyHours> {
        let conn = self.conn();
        let found = conn
            .prepare_cached(
                "SELECT start, count FROM hour_top WHERE start >= ?1 AND start < ?2 AND kind = ?3 AND key = ?4 ORDER BY start",
            )?
            .query_map(params![sql(from_s), sql(to_s), kind, key], |r| {
                Ok((unsql(r.get(0)?), unsql(r.get(1)?)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let hours = conn
            .prepare_cached(
                "SELECT DISTINCT start FROM hour_top WHERE start >= ?1 AND start < ?2 AND kind = ?3 ORDER BY start",
            )?
            .query_map(params![sql(from_s), sql(to_s), kind], |r| Ok(unsql(r.get(0)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((found, hours))
    }

    /// REQ: OBS-027 — whether an hour's top lists are stored.
    pub fn has_hour_tops(&self, hour_start: u64) -> Result<bool> {
        let conn = self.conn();
        let n: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM hour_top WHERE start = ?1")?
            .query_row([sql(hour_start)], |r| r.get(0))?;
        Ok(n > 0)
    }

    /// REQ: OBS-027 — shipped minutes in `[from_s, to_s)` per node (except `exclude`), summed
    /// per hour, oldest first.
    pub fn shipped_hours_by_node(
        &self,
        from_s: u64,
        to_s: u64,
        exclude: &[String],
    ) -> Result<Vec<NodeHours>> {
        let conn = self.conn();
        let mut st = conn.prepare_cached(SHIPPED_RANGE)?;
        let mut by: std::collections::BTreeMap<String, std::collections::BTreeMap<u64, Counts>> =
            std::collections::BTreeMap::new();
        let rows = st.query_map(params![sql(from_s), sql(to_s)], |r| {
            Ok((
                r.get::<_, String>(0)?,
                unsql(r.get(1)?),
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (node, start, data) = row?;
            if exclude.contains(&node) {
                continue;
            }
            if let Some(c) = decode(&data) {
                let hour = start - start % 3600;
                merge(by.entry(node).or_default().entry(hour).or_default(), &c);
            }
        }
        Ok(by
            .into_iter()
            .map(|(n, h)| (n, h.into_iter().collect()))
            .collect())
    }

    /// An hour's stored latency summaries.
    pub fn latency(&self, hour_start: u64) -> Result<Vec<LatencyRow>> {
        let conn = self.conn();
        let mut q = conn.prepare_cached(
            "SELECT key, count, p50, p90, p99, p999, max FROM hour_latency WHERE start = ?1 ORDER BY key",
        )?;
        let rows = q
            .query_map([sql(hour_start)], |r| {
                Ok(LatencyRow {
                    key: r.get(0)?,
                    count: unsql(r.get(1)?),
                    p50: unsql(r.get(2)?),
                    p90: unsql(r.get(3)?),
                    p99: unsql(r.get(4)?),
                    p999: unsql(r.get(5)?),
                    max: unsql(r.get(6)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Applies retention: minutes older than 7 days (and the slots' sets of clients, which are
    /// kept as long as the minutes they were counted from), hours (and their extras) older than
    /// 400 days. Days are kept forever. Returns the rows removed.
    pub fn purge(&self, now_s: u64) -> Result<u64> {
        let conn = self.conn();
        let m = sql(now_s.saturating_sub(MINUTE_RETENTION_S));
        let h = sql(now_s.saturating_sub(HOUR_RETENTION_S));
        let mut n = conn.execute("DELETE FROM rollup_minute WHERE start < ?1", [m])?;
        // REQ: OBS-041 — the sets are optional: a table that can't be written to leaves the rest of
        // the retention alone, and is counted.
        match conn.execute("DELETE FROM client_set WHERE start < ?1", [m]) {
            Ok(removed) => n += removed,
            Err(_) => {
                self.set_purge_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        n += conn.execute("DELETE FROM shipped_minute WHERE start < ?1", [m])?;
        n += conn.execute("DELETE FROM rollup_hour WHERE start < ?1", [h])?;
        n += conn.execute("DELETE FROM hour_top WHERE start < ?1", [h])?;
        n += conn.execute("DELETE FROM hour_latency WHERE start < ?1", [h])?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// REQ: OBS-041 (ADR-227) — removes every stored client set (`DELETE FROM client_set`) when
    /// the live query-log privacy level is 2 or above. When rows are actually deleted, enables
    /// `PRAGMA secure_delete = ON` around the delete so freed SQLite pages are overwritten with
    /// zeros and runs `PRAGMA wal_checkpoint(TRUNCATE)` afterwards so the WAL does not retain the
    /// old frames (restoring `secure_delete = OFF` afterwards). Counts already rolled into
    /// earlier hour and day rows are left alone (and never served at level 2 or above).
    pub fn purge_client_sets(&self) -> Result<u64> {
        let conn = self.conn();
        let had: bool = conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM client_set)")?
            .query_row([], |r| r.get(0))?;
        if !had {
            return Ok(0);
        }
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        let del = conn.execute("DELETE FROM client_set", []);
        let _ = conn.execute_batch("PRAGMA secure_delete = OFF;");
        let n = del?;
        if n > 0 {
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        }
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

fn sql(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn unsql(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn rows(conn: &Connection, level: Level, from_s: u64, to_s: u64) -> Result<Vec<(u64, Counts)>> {
    let mut q = conn.prepare_cached(&format!(
        "SELECT start, data FROM {} WHERE start >= ?1 AND start < ?2 ORDER BY start",
        level.table()
    ))?;
    let out = q
        .query_map(params![sql(from_s), sql(to_s)], |r| {
            Ok((unsql(r.get(0)?), r.get::<_, Vec<u8>>(1)?))
        })?
        .filter_map(|r| match r {
            Ok((s, b)) => decode(&b).map(|c| Ok((s, c))),
            Err(e) => Some(Err(e)),
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

/// The rows of `level` starting in `[from_s, to_s)` as stored, oldest first.
fn raw_rows(
    conn: &Connection,
    level: Level,
    from_s: u64,
    to_s: u64,
) -> Result<Vec<(u64, Vec<u8>)>> {
    let mut q = conn.prepare_cached(&format!(
        "SELECT start, data FROM {} WHERE start >= ?1 AND start < ?2 ORDER BY start",
        level.table()
    ))?;
    let out = q
        .query_map(params![sql(from_s), sql(to_s)], |r| {
            Ok((unsql(r.get(0)?), r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(out)
}

/// REQ: OBS-041 — what [`slot_sets`] found.
#[derive(Default)]
struct SlotRows {
    /// The slot's start and its set, or `None` for a row that cannot be read (its data is not a
    /// blob, or not one valid sketch of at most [`CLIENT_SET_MAX`] bytes), oldest first.
    rows: Vec<(u64, Option<StoredSet>)>,
    /// Rows whose key is not an integer: they belong to no slot.
    unkeyed: usize,
}

/// REQ: OBS-041 — the rows of `client_set` that start in `[from_s, to_s)`.
fn slot_sets(conn: &Connection, from_s: u64, to_s: u64) -> Result<SlotRows> {
    let mut q = conn.prepare_cached(
        "SELECT start, data FROM client_set WHERE start >= ?1 AND start < ?2 ORDER BY start",
    )?;
    let mut rows = q.query(params![sql(from_s), sql(to_s)])?;
    let mut out = SlotRows::default();
    while let Some(r) = rows.next()? {
        let ValueRef::Integer(start) = r.get_ref(0)? else {
            out.unkeyed += 1;
            continue;
        };
        let set = match r.get_ref(1)? {
            ValueRef::Blob(b) => client_set_of(b),
            _ => None,
        };
        out.rows.push((unsql(start), set));
    }
    Ok(out)
}

/// Writes an hour or day row: the counts, and the count of distinct clients (a clients section
/// without its tag) when there is one.
fn upsert(
    conn: &Connection,
    level: Level,
    start: u64,
    c: &Counts,
    count: Option<&[u8]>,
) -> Result<()> {
    let mut data = encode(c);
    if let Some(n) = count {
        data.push(CLIENTS_TAG);
        data.extend_from_slice(n);
    }
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO {} (start, data) VALUES (?1, ?2)",
        level.table()
    ))?
    .execute(params![sql(start), data])?;
    Ok(())
}

/// Recomputes the hour rows at `hours` (ascending) from their minutes (and the slots' sets), and
/// the day rows they fall in from their hours. An hour with no minute row is left as it is: an
/// hour is only ever rolled up from minutes. Returns `(unreadable_hours, damaged_rows)` (REQ: OBS-041).
fn roll_up(conn: &Connection, hours: &[u64]) -> Result<(u64, u64)> {
    let mut days: Vec<u64> = Vec::new();
    let mut unreadable = 0;
    let mut damaged = 0;
    for h in hours {
        let Some(hour) = hour_sum(conn, *h)? else {
            continue;
        };
        upsert(conn, Level::Hour, *h, &hour.counts, hour.clients.as_deref())?;
        unreadable += u64::from(hour.sets_unreadable);
        damaged += hour.sets_damaged;
        days.push(h - h % 86_400);
    }
    days.dedup();
    for d in days {
        let (sum, count) = day_sum(conn, d)?;
        upsert(conn, Level::Day, d, &sum, count.as_deref())?;
    }
    Ok((unreadable, damaged))
}

/// One hour as [`hour_sum`] makes it.
struct HourSum {
    counts: Counts,
    /// The count of distinct clients, as a count section without its tag, if the hour has one.
    clients: Option<Vec<u8>>,
    /// The table of sets could not be read: the hour has no count for that reason.
    sets_unreadable: bool,
    /// Damaged rows in `client_set` skipped while reading this hour.
    sets_damaged: u64,
}

/// What one 5-minute slot of an hour holds, for its count of distinct clients.
#[derive(Default)]
struct SlotSets {
    /// A minute of the slot had answers.
    answers: bool,
    /// The slot's set, if it has a valid one.
    set: Option<StoredSet>,
    /// The slot has a row in `client_set` that cannot be read (it counts as a missing set).
    damaged: bool,
}

/// An hour's counts (its minutes summed) and, REQ: OBS-041, its count of distinct clients as a
/// count section (without its tag): the union of its slots' sets (the rows of `client_set` that
/// start in the hour), per key; no count when none of its slots has a set. It is a lower bound
/// (the section says so) when a slot with answers has no set, a set says it is one, or the sets
/// were made under more than one key (the largest count of a key is kept). `None` for an hour
/// with no minute row. The sets are optional: when their table cannot be read (an I/O error, a
/// missing table) the hour is returned without a count and says so, and the minutes are written
/// all the same.
fn hour_sum(conn: &Connection, hour: u64) -> Result<Option<HourSum>> {
    let mut sum = Counts::default();
    let mut minutes = 0usize;
    let mut slots: std::collections::BTreeMap<u64, SlotSets> = std::collections::BTreeMap::new();
    for (start, data) in raw_rows(conn, Level::Minute, hour, hour + 3600)? {
        let Some(c) = decode(&data) else {
            continue;
        };
        merge(&mut sum, &c);
        minutes += 1;
        slots.entry(start - start % SLOT_S).or_default().answers |= c.total > 0;
    }
    if minutes == 0 {
        return Ok(None);
    }
    let without_count = |counts, sets_unreadable, sets_damaged| {
        Ok(Some(HourSum {
            counts,
            clients: None,
            sets_unreadable,
            sets_damaged,
        }))
    };
    let Ok(found) = slot_sets(conn, hour, hour + 3600) else {
        return without_count(sum, true, 0);
    };
    let mut damaged_rows = u64::try_from(found.unkeyed).unwrap_or(u64::MAX);
    for (start, set) in found.rows {
        let slot = slots.entry(start - start % SLOT_S).or_default();
        if let Some(set) = set {
            slot.set = Some(set);
        } else {
            slot.damaged = true;
            damaged_rows += 1;
        }
    }
    if slots.values().all(|s| s.set.is_none()) {
        return without_count(sum, false, damaged_rows);
    }
    let mut by_key: std::collections::BTreeMap<u16, Sketch> = std::collections::BTreeMap::new();
    // A row of the table that belongs to no slot is a set that cannot be counted.
    let mut bits = if found.unkeyed > 0 {
        flags::OR_MORE
    } else {
        0u8
    };
    for slot in slots.values() {
        if slot.damaged || (slot.answers && slot.set.is_none()) {
            bits |= flags::OR_MORE;
        }
        if let Some(set) = &slot.set {
            bits |= set.flags;
            if let SetBody::Sketch(sketch) = &set.body {
                by_key.entry(set.kid).or_default().union(sketch);
            }
        }
    }
    if by_key.len() > 1 {
        bits |= flags::OR_MORE;
    }
    // The key with the most clients speaks for the hour (the smallest identifier on a tie).
    let best = by_key
        .iter()
        .map(|(kid, sketch)| (sketch.estimate(), std::cmp::Reverse(*kid)))
        .max();
    let Some((n, std::cmp::Reverse(kid))) = best else {
        return without_count(sum, false, damaged_rows);
    };
    Ok(Some(HourSum {
        counts: sum,
        clients: Some(count_row(kid, bits, n)),
        sets_unreadable: false,
        sets_damaged: damaged_rows,
    }))
}

/// A day's counts (its hours summed) and its count of distinct clients: the busiest hour's
/// (never "the clients of the day": a count of distinct clients doesn't add). `None` when no hour
/// holds a count; a lower bound when an hour with answers has none or an hour says it is one.
fn day_sum(conn: &Connection, day: u64) -> Result<(Counts, Option<Vec<u8>>)> {
    let mut sum = Counts::default();
    let mut best: Option<(u32, u16)> = None;
    let mut bits = 0u8;
    for (_, data) in raw_rows(conn, Level::Hour, day, day + 86_400)? {
        let Some(c) = decode(&data) else {
            continue;
        };
        merge(&mut sum, &c);
        match clients_of(&data) {
            Some(StoredSet {
                kid,
                flags: held,
                body: SetBody::Count(n),
            }) => {
                bits |= held;
                if best.is_none_or(|(most, _)| n > most) {
                    best = Some((n, kid));
                }
            }
            _ if c.total > 0 => bits |= flags::OR_MORE,
            _ => {}
        }
    }
    Ok((sum, best.map(|(n, kid)| count_row(kid, bits, n))))
}

/// A count section (without its tag), the count clamped to what the analytics' table can hold.
fn count_row(kid: u16, f: u8, n: u32) -> Vec<u8> {
    clients::count_section(
        kid,
        f,
        n.min(u32::try_from(clients::MAX_CLIENTS).unwrap_or(4096)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(total: u32, blocked: u32) -> Counts {
        let mut c = Counts {
            total,
            ..Counts::default()
        };
        c.status[wayline_telemetry::Status::Blocked as usize] = blocked;
        c.qtype[0] = total;
        c.rcode[0] = total;
        c.proto[0] = total;
        c.upstreams = vec![0, 2, 3];
        c.upstream_failures = 1;
        c
    }

    /// Two rows with every section a row can hold: the bytes of `encode` for them are pinned.
    fn golden_rows() -> Vec<(&'static str, Counts)> {
        use wayline_telemetry::agg::{Joint, flow_key};
        let plain = counts(10, 4);
        let mut full = counts(100, 5);
        full.groups = vec![6, 4];
        full.group_blocked = vec![1, 3];
        full.name_groups(&["kids", "lab"]);
        full.slow = 2;
        let mut b = Bad::default();
        b.servfail_status[Status::Refreshed as usize] = 10;
        b.slow_status[Status::Forwarded as usize] = 2;
        b.slow_rcode[0] = 2;
        b.servfail_upstream = vec![10, 0, 3];
        full.bad = Some(Box::new(b));
        let mut l = Lat::default();
        l.by_path[AnswerPath::Cache as usize][0] = 9;
        l.by_path[AnswerPath::Upstream as usize][9] = 1;
        l.by_upstream = vec![[0; N_LAT], [0; N_LAT]];
        l.by_upstream[1][9] = 1;
        full.lat = Some(Box::new(l));
        let mut f = Flow {
            live: vec![
                (flow_key(Joint::GroupStatus, 1, Status::Cached as usize), 60),
                (flow_key(Joint::UpstreamRcode, 1, 2), 40),
            ],
            named: Vec::new(),
        };
        f.live.sort_unstable();
        full.flow = Some(Box::new(f));
        full.name_upstreams(&["", "quad9-1", "quad9-2"]);
        full.name_flow(&["default", "kids"], &["", "quad9-1"]);
        vec![("plain", plain), ("full", full)]
    }

    fn hex(b: &[u8]) -> String {
        use std::fmt::Write as _;
        b.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }

    /// The bytes `encode` wrote at 5af0277b (before any clients section existed) for
    /// [`golden_rows`]: `name hex` per line.
    fn golden() -> Vec<(&'static str, &'static str)> {
        include_str!("../testdata/rollup-5af0277b.golden")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once(' '))
            .collect()
    }

    // REQ: OBS-041, OBS-004 — rows without a set of clients are byte for byte what 5af0277b wrote,
    // and the bytes it wrote still read: the section is only ever added, after the flow joints.
    #[test]
    fn obs_041_rows_without_a_clients_section_keep_todays_bytes() {
        let want = golden();
        assert_eq!(want.len(), 2);
        for (name, c) in golden_rows() {
            let (_, bytes) = want.iter().find(|(n, _)| *n == name).unwrap();
            assert_eq!(&hex(&encode(&c)), bytes, "the {name} row");
            // The old bytes read, with no set in them.
            let old: Vec<u8> = (0..bytes.len() / 2)
                .map(|i| u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            let back = decode(&old).unwrap();
            assert_eq!(back.total, c.total);
            assert_eq!(back.named_groups, c.named_groups, "the {name} row");
            assert!(clients_of(&old).is_none());
        }
        // A database that holds sets for those minutes stores the same bytes in its minute rows.
        let r = Rollups::in_memory().unwrap();
        let rows: Vec<(u64, Counts)> = (0u64..)
            .zip(golden_rows())
            .map(|(i, (_, c))| (slot_minute(0, i), c))
            .collect();
        r.put_minutes(&rows).unwrap();
        assert!(r.put_client_set(H0, &section_of(0..500, 0)).unwrap());
        let conn = r.conn();
        for ((_, blob), (name, _)) in raw_rows(&conn, Level::Minute, H0, H0 + 3600)
            .unwrap()
            .iter()
            .zip(golden_rows())
        {
            let (_, bytes) = want.iter().find(|(n, _)| *n == name).unwrap();
            assert_eq!(&hex(blob), bytes, "the {name} row, with a set stored");
        }
    }

    // REQ: CLU-007, ADR-124 — a cluster chart's shipped minutes are read by the start index,
    // not a scan and a sort that spills to a temp file once the table is a few MB (which a
    // read-only root filesystem fails as "disk I/O error"); temporary data stays in memory.
    #[test]
    fn clu_007_shipped_range_needs_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let r = Rollups::open(&tmp.path().join("rollups.db")).unwrap();
        let conn = r.conn();
        let store: i64 = conn
            .query_row("PRAGMA temp_store", [], |x| x.get(0))
            .unwrap();
        assert_eq!(store, 2, "temp_store = MEMORY");
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SHIPPED_RANGE}"))
            .unwrap()
            .query_map(params![0, 1], |x| x.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|p| p.contains("shipped_minute_start")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|p| p.contains("TEMP B-TREE")), "{plan:?}");
    }

    #[test]
    fn obs_004_counts_round_trip() {
        let c = counts(10, 4);
        let d = decode(&encode(&c)).unwrap();
        assert_eq!(d.total, 10);
        assert_eq!(d.status, c.status);
        assert_eq!(d.upstreams, vec![5], "upstream exchanges kept as one total");
        assert_eq!(d.upstream_failures, 1);
        assert!(decode(&[9, 0, 0, 0]).is_none(), "unknown version");
        assert!(decode(&encode(&c)[..10]).is_none(), "truncated");
    }

    // DNS-002/003 (T4.5): version 1 rows (two transport columns) still decode.
    #[test]
    fn dns_002_version_1_rows_decode() {
        let mut c = counts(10, 4);
        c.proto[1] = 3;
        let v2 = encode(&c);
        // Rebuild the same row in the version-1 layout: no transport count, two columns.
        let words = |b: &[u8]| -> Vec<u32> {
            b.as_chunks::<4>()
                .0
                .iter()
                .map(|w| u32::from_le_bytes(*w))
                .collect()
        };
        let w = words(&v2[5..]);
        let proto_at = 1 + N_STATUS + N_QTYPE + N_RCODE;
        let mut v1 = vec![1, v2[1], v2[2], v2[3]];
        for (i, x) in w.iter().enumerate() {
            if i < proto_at + 2 || i >= proto_at + N_PROTO {
                v1.extend_from_slice(&x.to_le_bytes());
            }
        }
        let d = decode(&v1).unwrap();
        assert_eq!(d.total, 10);
        assert_eq!(d.proto, [10, 3, 0, 0, 0]);
        assert_eq!(d.upstreams, vec![5]);
        assert_eq!(d.upstream_failures, 1);
        assert_eq!(decode(&v2).unwrap().proto, [10, 3, 0, 0, 0]);
    }

    // REQ: OBS-004, `spec/06` §3 — minutes roll up into hours and days; rewriting a minute
    // replaces it; retention keeps days forever.
    #[test]
    fn obs_004_minutes_roll_up_and_rewrites_are_idempotent() {
        let r = Rollups::in_memory().unwrap();
        let day: u64 = 1_791_072_000; // a UTC midnight
        let h0 = day + 3600;
        r.put_minutes(&[
            (h0, counts(10, 1)),
            (h0 + 60, counts(5, 0)),
            (h0 + 3600, counts(7, 7)),
        ])
        .unwrap();
        // A late re-flush of the first minute with more events replaces it.
        r.put_minutes(&[(h0, counts(12, 2))]).unwrap();
        let hours = r.range(Level::Hour, day, day + 86_400).unwrap();
        assert_eq!(
            hours.iter().map(|(s, c)| (*s, c.total)).collect::<Vec<_>>(),
            vec![(h0, 17), (h0 + 3600, 7)]
        );
        let days = r.range(Level::Day, day, day + 86_400).unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].1.total, 24);
        assert_eq!(
            days[0].1.status[wayline_telemetry::Status::Blocked as usize],
            9
        );
        assert_eq!(days[0].1.upstreams, vec![15]);
        assert_eq!(r.last_minute().unwrap(), Some(h0 + 3600));

        r.put_hour_extras(
            h0,
            &[(
                "blocked",
                vec![TopRow {
                    key: "ads.example.com".into(),
                    count: 9,
                    error: 0,
                }],
            )],
            &[LatencyRow {
                key: "upstream/udp".into(),
                count: 3,
                p50: 900,
                p90: 2000,
                p99: 5000,
                p999: 5000,
                max: 5100,
            }],
        )
        .unwrap();
        assert_eq!(r.top(h0, "blocked", 10).unwrap()[0].key, "ads.example.com");
        assert_eq!(r.latency(h0).unwrap()[0].p90, 2000);

        // Ten days later: minutes are gone, hours and days stay.
        let removed = r.purge(h0 + 10 * 86_400).unwrap();
        assert_eq!(removed, 3);
        assert_eq!(r.range(Level::Minute, 0, u64::MAX / 2).unwrap().len(), 0);
        assert_eq!(r.range(Level::Hour, 0, u64::MAX / 2).unwrap().len(), 2);
        // 401 days later: hours and extras are gone, the day stays.
        r.purge(h0 + 401 * 86_400).unwrap();
        assert_eq!(r.range(Level::Hour, 0, u64::MAX / 2).unwrap().len(), 0);
        assert_eq!(r.top(h0, "blocked", 10).unwrap(), Vec::new());
        assert_eq!(r.range(Level::Day, 0, u64::MAX / 2).unwrap().len(), 1);
    }

    /// REQ: OBS-004 (T6.16) — groups are stored by name: they round-trip, merge by name into
    /// hours and days, and rows without them (older builds) still read; the fixed columns
    /// come first, so a build that predates the section reads the rest as before.
    #[test]
    fn obs_004_group_names_round_trip_and_roll_up() {
        let mut c = counts(10, 4);
        c.groups = vec![6, 4];
        c.group_blocked = vec![1, 3];
        c.name_groups(&["kids", "lab"]);
        assert_eq!(c.named_groups.len(), 2);
        let bytes = encode(&c);
        let d = decode(&bytes).unwrap();
        assert_eq!(d.named_groups, c.named_groups);
        assert_eq!((d.total, d.upstream_failures), (10, 1));
        // Without the section: the bytes an older build wrote, and what it reads of ours.
        let mut plain = c.clone();
        plain.named_groups.clear();
        let old = encode(&plain);
        assert_eq!(decode(&old).unwrap().named_groups, Vec::new());
        assert_eq!(
            &bytes[..old.len()],
            &old[..],
            "the fixed columns are unchanged"
        );
        // A damaged section is ignored, not an error.
        let mut bad = bytes.clone();
        bad.truncate(old.len() + 4);
        assert_eq!(decode(&bad).unwrap().named_groups, Vec::new());
        // Unknown indexes are "other"; minutes roll up by name.
        let mut other = counts(5, 0);
        other.groups = vec![0, 2, 3];
        other.name_groups(&["kids"]);
        let r = Rollups::in_memory().unwrap();
        let h0 = 1_759_700_000 - 1_759_700_000 % 3600;
        r.put_minutes(&[(h0, c), (h0 + 60, other)]).unwrap();
        let hour = &r.range(Level::Hour, h0, h0 + 3600).unwrap()[0].1;
        let by: Vec<(&str, u32, u32)> = hour
            .named_groups
            .iter()
            .map(|g| (&*g.name, g.total, g.blocked))
            .collect();
        assert_eq!(by, [("kids", 6, 1), ("lab", 4, 3), ("other", 5, 0)]);
    }

    /// The group section as a build before T11.1 reads it: only a leading `G` section.
    fn old_build_groups(row: &[u8]) -> usize {
        let fixed = encode(&Counts::default()).len();
        match row.get(fixed..) {
            Some([GROUPS_TAG, rest @ ..]) => decode_groups(rest).map_or(0, |(g, _)| g.len()),
            _ => 0,
        }
    }

    /// REQ: OBS-027 (T14.1) — the bad answers broken down round-trip after the slow count, sum
    /// into hours and days, and a reader stops cleanly at a newer section it doesn't know.
    #[test]
    fn obs_027_bad_answers_round_trip_and_roll_up() {
        let mut c = counts(100, 5);
        c.slow = 2;
        let mut b = Bad::default();
        b.servfail_status[Status::Refreshed as usize] = 10;
        b.slow_status[Status::Forwarded as usize] = 2;
        b.slow_rcode[0] = 2;
        b.servfail_upstream = vec![10, 0, 3];
        c.bad = Some(Box::new(b));
        c.name_upstreams(&["", "quad9-1", "quad9-2"]);
        let d = decode(&encode(&c)).unwrap();
        let bad = d.bad.as_deref().unwrap();
        assert_eq!(bad.servfail_status[Status::Refreshed as usize], 10);
        assert_eq!(bad.slow_status[Status::Forwarded as usize], 2);
        assert_eq!(bad.slow_rcode[0], 2);
        assert_eq!(
            bad.named_servfail_upstream,
            [("none".into(), 10), ("quad9-2".into(), 3)]
        );
        assert!(bad.servfail_upstream.is_empty(), "stored by name only");
        assert_eq!(d.slow, 2);
        // A newer section after it is skipped, what came before kept.
        let mut newer = encode(&c);
        newer.extend_from_slice(b"Zjunk");
        assert_eq!(decode(&newer).unwrap().bad, d.bad);
        let r = Rollups::in_memory().unwrap();
        let h0 = 1_791_072_000;
        r.put_minutes(&[(h0, c.clone()), (h0 + 60, c)]).unwrap();
        let hour = &r.range(Level::Hour, h0, h0 + 3600).unwrap()[0].1;
        assert_eq!(
            hour.bad.as_deref().unwrap().named_servfail_upstream,
            [("none".into(), 20), ("quad9-2".into(), 6)]
        );
        let day = &r.range(Level::Day, 0, u64::MAX / 2).unwrap()[0].1;
        assert_eq!(
            day.bad.as_deref().unwrap().servfail_status[Status::Refreshed as usize],
            20
        );
    }

    /// REQ: OBS-032 (T14.6) — the flow joints round-trip by name, after the latency rows, and
    /// sum into hours; a bucket without them reads as none.
    #[test]
    fn obs_032_flow_joints_round_trip_and_roll_up() {
        use wayline_telemetry::agg::{Joint, flow_key};
        let mut c = counts(100, 5);
        let mut f = Flow {
            live: vec![
                (flow_key(Joint::GroupStatus, 1, Status::Cached as usize), 60),
                (
                    flow_key(Joint::StatusUpstream, Status::Forwarded as usize, 1),
                    40,
                ),
                (flow_key(Joint::UpstreamRcode, 1, 2), 40),
            ],
            named: Vec::new(),
        };
        f.live.sort_unstable();
        c.flow = Some(Box::new(f));
        c.name_flow(&["default", "kids"], &["", "quad9-1"]);
        let d = decode(&encode(&c)).unwrap();
        let back = d.flow.as_deref().unwrap();
        assert!(back.live.is_empty(), "stored by name only");
        assert_eq!(
            back.named,
            [
                ("gs:kids/cached".into(), 60),
                ("su:forwarded/quad9-1".into(), 40),
                ("ur:quad9-1/2".into(), 40)
            ]
        );
        let r = Rollups::in_memory().unwrap();
        let h0 = 1_791_072_000;
        r.put_minutes(&[(h0, c.clone()), (h0 + 60, c)]).unwrap();
        let hour = &r.range(Level::Hour, h0, h0 + 3600).unwrap()[0].1;
        assert_eq!(
            hour.flow.as_deref().unwrap().named[2],
            ("ur:quad9-1/2".into(), 80)
        );
        assert!(decode(&encode(&counts(5, 0))).unwrap().flow.is_none());
    }

    /// REQ: OBS-030 (T14.4) — latency rows round-trip by path and upstream name, an hour is the
    /// element-wise sum of its minutes, and a bucket without them reads as none.
    #[test]
    fn obs_030_latency_rows_round_trip_and_sum_into_hours() {
        let mut c = counts(10, 0);
        let mut l = Lat::default();
        l.by_path[AnswerPath::Cache as usize][0] = 9;
        l.by_path[AnswerPath::Upstream as usize][9] = 1;
        l.by_upstream = vec![[0; N_LAT], [0; N_LAT]];
        l.by_upstream[1][9] = 1;
        c.lat = Some(Box::new(l));
        c.name_upstreams(&["", "quad9-1"]);
        let d = decode(&encode(&c)).unwrap();
        let back = d.lat.as_deref().unwrap();
        assert_eq!(back.by_path[AnswerPath::Cache as usize][0], 9);
        assert_eq!(back.by_path[AnswerPath::Upstream as usize][9], 1);
        assert_eq!(back.named_upstream.len(), 1);
        assert_eq!(&*back.named_upstream[0].0, "quad9-1");
        assert_eq!(back.named_upstream[0].1[9], 1);
        let r = Rollups::in_memory().unwrap();
        let h0 = 1_791_072_000;
        let rows: Vec<(u64, Counts)> = (0..60).map(|m| (h0 + m * 60, c.clone())).collect();
        r.put_minutes(&rows).unwrap();
        let hour = &r.range(Level::Hour, h0, h0 + 3600).unwrap()[0].1;
        let hl = hour.lat.as_deref().unwrap();
        assert_eq!(hl.by_path[AnswerPath::Cache as usize][0], 9 * 60);
        assert_eq!(hl.named_upstream[0].1[9], 60);
        assert!(decode(&encode(&counts(5, 0))).unwrap().lat.is_none());
    }

    /// REQ: OBS-029 — one key's hours, and the hours whose list doesn't have it.
    #[test]
    fn obs_029_one_key_over_hours() {
        let r = Rollups::in_memory().unwrap();
        let row = |k: &str, c: u64| TopRow {
            key: k.into(),
            count: c,
            error: 0,
        };
        r.put_hour_extras(
            3600,
            &[(
                "clients",
                vec![row("192.168.2.14", 900), row("10.0.0.9", 4)],
            )],
            &[],
        )
        .unwrap();
        r.put_hour_extras(7200, &[("clients", vec![row("10.0.0.9", 7)])], &[])
            .unwrap();
        let (found, hours) = r
            .top_key_hours(0, 10_800, "clients", "192.168.2.14")
            .unwrap();
        assert_eq!(found, [(3600, 900)]);
        assert_eq!(hours, [3600, 7200], "listed in 7200 too, without the key");
    }

    /// REQ: OBS-027 — stored top lists summed over a range of hours, with their error bounds.
    #[test]
    fn obs_027_top_lists_sum_over_hours() {
        let r = Rollups::in_memory().unwrap();
        let row = |k: &str, c: u64, e: u64| TopRow {
            key: k.into(),
            count: c,
            error: e,
        };
        r.put_hour_extras(
            3600,
            &[("servfail_name", vec![row("x.", 6, 0), row("y.", 1, 1)])],
            &[],
        )
        .unwrap();
        r.put_hour_extras(7200, &[("servfail_name", vec![row("x.", 4, 1)])], &[])
            .unwrap();
        let (rows, hours) = r.top_range(0, 10_800, "servfail_name", 20).unwrap();
        assert_eq!(hours, 2);
        assert_eq!(rows, [row("x.", 10, 1), row("y.", 1, 1)]);
        assert!(r.has_hour_tops(3600).unwrap());
        assert!(!r.has_hour_tops(0).unwrap());
    }

    /// REQ: OBS-016 (T11.1) — the slow-answer count round-trips after the groups (or alone),
    /// sums into hours and days, and leaves the bytes a build without it reads unchanged.
    #[test]
    fn obs_016_slow_answers_round_trip_and_roll_up() {
        let mut c = counts(10, 0);
        c.slow = 3;
        c.groups = vec![10];
        c.name_groups(&["kids"]);
        let bytes = encode(&c);
        let d = decode(&bytes).unwrap();
        assert_eq!((d.slow, d.named_groups.len()), (3, 1));
        assert_eq!(
            old_build_groups(&bytes),
            1,
            "older builds still read the groups"
        );
        let mut alone = counts(10, 0);
        alone.slow = 2;
        let bytes = encode(&alone);
        assert_eq!(decode(&bytes).unwrap().slow, 2);
        assert_eq!(
            old_build_groups(&bytes),
            0,
            "and see no groups when there are none"
        );
        // Truncated: what came before is kept.
        let mut cut = encode(&c);
        cut.pop();
        let d = decode(&cut).unwrap();
        assert_eq!((d.slow, d.named_groups.len()), (0, 1));
        // Hours and days add them up.
        let r = Rollups::in_memory().unwrap();
        let h0 = 1_759_700_000 - 1_759_700_000 % 3600;
        r.put_minutes(&[(h0, c), (h0 + 60, alone)]).unwrap();
        assert_eq!(r.range(Level::Hour, h0, h0 + 3600).unwrap()[0].1.slow, 5);
        assert_eq!(r.range(Level::Day, 0, u64::MAX / 2).unwrap()[0].1.slow, 5);
    }

    // ------------------------------------------------------------------------------------
    // REQ: OBS-041 — sets of distinct clients in the rows.

    use wayline_telemetry::client_key::ClientKey;

    /// A UTC midnight: a multiple of 300, 3600 and 86,400.
    const H0: u64 = 1_791_072_000;

    fn ck() -> ClientKey {
        ClientKey::derive(&[3u8; 32])
    }

    fn client(n: u32) -> [u8; 16] {
        let mut a = [0u8; 16];
        a[12..].copy_from_slice(&n.to_be_bytes());
        a
    }

    fn sketch_of(key: &ClientKey, ids: std::ops::Range<u32>) -> Sketch {
        let mut s = Sketch::new();
        for i in ids {
            s.insert_hash(key.hash(&client(i)));
        }
        s
    }

    /// A section for the clients `ids`, under this test's key.
    fn section_of(ids: std::ops::Range<u32>, f: u8) -> Vec<u8> {
        clients::encode_section(ck().kid(), f, &sketch_of(&ck(), ids))
    }

    /// The five-tag `decode_tail` of 5af0277b: the way a build before this one reads the
    /// sections of a row (anything else, the clients section included, ends the reading).
    fn old_decode_tail(mut b: &[u8]) -> Tail {
        let mut groups = Vec::new();
        let mut slow = 0;
        let mut bad = None;
        let mut lat = None;
        let mut flow = None;
        while let Some((&tag, rest)) = b.split_first() {
            match tag {
                GROUPS_TAG => match decode_groups(rest) {
                    Some((g, r)) => {
                        groups = g;
                        b = r;
                    }
                    None => break,
                },
                SLOW_TAG => match rest.split_first_chunk::<4>() {
                    Some((n, r)) => {
                        slow = u32::from_le_bytes(*n);
                        b = r;
                    }
                    None => break,
                },
                BAD_TAG => match decode_bad(rest) {
                    Some((d, r)) => {
                        bad = Some(Box::new(d));
                        b = r;
                    }
                    None => break,
                },
                LAT_TAG => match decode_lat(rest) {
                    Some((d, r)) => {
                        lat = Some(Box::new(d));
                        b = r;
                    }
                    None => break,
                },
                FLOW_TAG => match decode_flow(rest) {
                    Some((d, r)) => {
                        flow = Some(Box::new(d));
                        b = r;
                    }
                    None => break,
                },
                _ => break,
            }
        }
        (groups, slow, bad, lat, flow)
    }

    fn full_row() -> Counts {
        golden_rows()
            .into_iter()
            .find(|(n, _)| *n == "full")
            .unwrap()
            .1
    }

    /// What a set of the clients `ids` is estimated as.
    fn est(ids: std::ops::Range<u32>) -> u32 {
        sketch_of(&ck(), ids).estimate()
    }

    /// A section of the right size whose set is invalid (a register of rank 56).
    fn hostile_section() -> Vec<u8> {
        let mut s = vec![
            clients::SECTION_VERSION,
            clients::KIND_SPARSE,
            1,
            0,
            0,
            1,
            0,
        ];
        // Register 1, rank 56 (the largest valid rank is 55).
        s.extend_from_slice(&((1u16 << 6) | 0x38).to_le_bytes());
        s
    }

    fn sections_of(c: &Counts) -> Tail {
        (
            c.named_groups.clone(),
            c.slow,
            c.bad.clone(),
            c.lat.clone(),
            c.flow.clone(),
        )
    }

    /// A row as `encode` writes it, then `section` after a clients tag: the way an hour or day row
    /// holds its count.
    fn with_section(c: &Counts, section: &[u8]) -> Vec<u8> {
        let mut row = encode(c);
        row.push(CLIENTS_TAG);
        row.extend_from_slice(section);
        row
    }

    // REQ: OBS-041 — `encode` is what ships to other nodes, so it never writes a clients section:
    // the rows of a database that holds sets are the bytes `encode` writes, an hour or day row
    // alone holds a count, and nothing a row is read back into carries one along.
    #[test]
    fn obs_041_encode_never_writes_the_clients_section() {
        let c = full_row();
        let plain = encode(&c);
        assert!(clients_of(&plain).is_none());
        assert!(decode_at(&plain).unwrap().1.is_none(), "no section to find");
        // What reads back is Counts: encoding it again drops a section it had, and so does merging.
        let with = with_section(&c, &clients::count_section(7, 0, 40));
        assert_eq!(clients_of(&with).unwrap().estimate(), 40);
        let back = decode(&with).unwrap();
        assert_eq!(encode(&back), encode(&decode(&plain).unwrap()));
        let mut sum = Counts::default();
        merge(&mut sum, &back);
        assert!(clients_of(&encode(&sum)).is_none());
        // A database with sets: its minute rows are `encode`'s bytes, its hour and day rows carry a
        // count (one section, no sketch) and nothing else.
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 1), c.clone())]).unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..400, 0))
                .unwrap()
        );
        let conn = r.conn();
        for (_, blob) in raw_rows(&conn, Level::Minute, H0, H0 + 3600).unwrap() {
            assert_eq!(blob, plain);
        }
        for level in [Level::Hour, Level::Day] {
            let rows = raw_rows(&conn, level, H0, H0 + 86_400).unwrap();
            assert_eq!(rows.len(), 1);
            let held = clients_of(&rows[0].1).unwrap();
            assert!(matches!(held.body, SetBody::Count(_)), "{level:?}");
            assert_eq!(rows[0].1.len(), plain.len() + 1 + 9, "{level:?}");
        }
    }

    // REQ: OBS-041 — a build that predates the section reads a row that has one (an hour or day
    // row's count) exactly as it read the row without: the same groups, slow count, bad answers,
    // latency rows and flow joints; a section a newer build adds after it is skipped by this one.
    #[test]
    fn obs_041_an_older_reader_stops_at_a_count_section() {
        let c = full_row();
        let plain = encode(&c);
        let with = with_section(&c, &clients::count_section(0x1234, flags::PARTIAL, 40));
        let old_with = frozen_read(&with).unwrap();
        assert_eq!(old_with, frozen_read(&plain).unwrap());
        assert!(old_with.1.2.is_some() && old_with.1.3.is_some() && old_with.1.4.is_some());
        // And this build reads the same sections, plus the count.
        let new = decode(&with).unwrap();
        assert_eq!(sections_of(&new), old_with.1);
        assert_eq!(new.total, c.total);
        assert_eq!(clients_of(&with).unwrap().estimate(), 40);
        // A newer build's section after ours: skipped, ours still found.
        let mut newer = with.clone();
        newer.extend_from_slice(b"Zjunk");
        assert_eq!(sections_of(&decode(&newer).unwrap()), old_with.1);
        assert_eq!(clients_of(&newer).unwrap().estimate(), 40);
    }

    // REQ: OBS-041 — a damaged section ends the reading and keeps what came before it; a section
    // that is the right size but whose set is invalid is not read at all by `decode`.
    #[test]
    fn obs_041_a_damaged_section_keeps_what_came_before() {
        let c = full_row();
        let plain = encode(&c);
        let good = with_section(&c, &section_of(0..40, 0));
        let base = sections_of(&decode(&plain).unwrap());
        for cut in 1..good.len() - plain.len() {
            let row = &good[..plain.len() + cut];
            assert_eq!(
                sections_of(&decode(row).unwrap()),
                base,
                "cut {cut} bytes in"
            );
            assert!(clients_of(row).is_none());
        }
        for (name, at, byte) in [
            ("version", 1usize, 9u8),
            ("kind", 2, 7),
            ("sparse count", 6, 0xff),
        ] {
            let mut row = good.clone();
            row[plain.len() + at] = byte;
            assert_eq!(sections_of(&decode(&row).unwrap()), base, "{name}");
            assert!(clients_of(&row).is_none(), "{name}");
        }
        // A set with a rank of 56: the right size, so a reader finds where it ends, but the set
        // is invalid. `decode` never looks inside it.
        let mut row = with_section(&c, &hostile_section());
        row.extend_from_slice(b"Zjunk");
        assert_eq!(sections_of(&decode(&row).unwrap()), base);
        assert!(
            clients_of(&row).is_none(),
            "the set is refused when it is asked for"
        );
    }

    fn slot_minute(slot: u64, minute: u64) -> u64 {
        H0 + slot * 300 + minute * 60
    }

    fn est_of(s: &StoredSet) -> u32 {
        s.estimate()
    }

    // REQ: OBS-041 — a set is stored under its slot's start whatever the writer is flushing: a
    // quiet slot with rows only in its first two minutes, closed minutes later, ends with exactly
    // one set; a slot with no minute row has its own row all the same, and no minute row changes.
    #[test]
    fn obs_041_a_set_is_stored_whatever_the_age_of_its_slots_rows() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 0), counts(5, 0)),
            (slot_minute(0, 1), counts(7, 0)),
        ])
        .unwrap();
        // The writer has flushed the slots after it since: this slot is far past its window.
        r.put_minutes(&[(slot_minute(2, 3), counts(2, 0))]).unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..30, 0))
                .unwrap()
        );
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!(got.damaged, 0);
        assert_eq!(got.sets.len(), 1, "exactly one set readable");
        assert_eq!(got.sets[0].0, slot_minute(0, 0), "under the slot's start");
        assert_eq!(est_of(&got.sets[0].1), est(0..30));
        let rows = r.range(Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!(
            rows.iter().map(|(_, c)| c.total).collect::<Vec<_>>(),
            [5, 7, 2]
        );
        // Again (a retry, at another minute of the slot): replaced, not doubled.
        assert!(
            r.put_client_set(slot_minute(0, 4), &section_of(0..31, 0))
                .unwrap()
        );
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!((got.sets.len(), est_of(&got.sets[0].1)), (1, est(0..31)));
        // A slot with no minute row has nowhere else to be counted: it has a row of its own.
        assert!(
            r.put_client_set(slot_minute(1, 0), &section_of(0..30, 0))
                .unwrap()
        );
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!(
            got.sets.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            [slot_minute(0, 0), slot_minute(1, 0)]
        );
        // What isn't a set of clients is refused: a count, junk.
        let count = clients::count_section(1, 0, 9);
        assert!(!r.put_client_set(slot_minute(0, 0), &count).unwrap());
        assert!(!r.put_client_set(slot_minute(0, 0), &[1, 2, 3]).unwrap());
        assert_eq!(r.client_sets(H0, H0 + 3600).unwrap().sets.len(), 2);
        // The range is a half-open one on the slot's start.
        assert_eq!(
            r.client_sets(slot_minute(1, 0), slot_minute(2, 0))
                .unwrap()
                .sets
                .len(),
            1
        );
    }

    // REQ: OBS-041 — a slot whose only row is in its first minute, closed 310 s after it began (the
    // writer has flushed the minutes since, none of them in this slot): one set, readable, and the
    // hour counts it.
    #[test]
    fn obs_041_a_slot_with_a_row_only_in_its_first_minute_ends_with_one_set() {
        let r = Rollups::in_memory().unwrap();
        let first = slot_minute(0, 0);
        r.put_minutes(&[(first, counts(5, 0))]).unwrap();
        for minute in 0..6 {
            // The next slot's minutes, flushed one tick after another, and re-flushed.
            r.put_minutes(&[(slot_minute(1, minute), counts(3, 0))])
                .unwrap();
            r.put_minutes(&[(slot_minute(1, minute), counts(3, 0))])
                .unwrap();
        }
        assert!(r.put_client_set(first, &section_of(0..25, 0)).unwrap());
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!(got.sets.len(), 1, "exactly one set readable");
        assert_eq!((got.sets[0].0, est_of(&got.sets[0].1)), (first, est(0..25)));
        let hour = r.client_counts(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(
            est_of(&hour[0].1),
            est(0..25),
            "the one slot's set; the next has none yet"
        );
        assert_eq!(hour[0].1.flags & flags::OR_MORE, flags::OR_MORE);
    }

    // REQ: OBS-041 — the writer re-flushes the last minutes: a minute row rewritten with new counts
    // leaves the set of its slot as it is, and the hour still counts it.
    #[test]
    fn obs_041_a_re_flushed_row_keeps_its_set() {
        let r = Rollups::in_memory().unwrap();
        let at = slot_minute(0, 4);
        r.put_minutes(&[(at, counts(5, 0))]).unwrap();
        assert!(
            r.put_client_set(at, &section_of(0..50, flags::LOSSY))
                .unwrap()
        );
        // A late event: the same minute again, with more.
        r.put_minutes(&[(at, counts(9, 1))]).unwrap();
        let rows = r.range(Level::Minute, H0, H0 + 300).unwrap();
        assert_eq!(rows[0].1.total, 9, "the new counts");
        let got = r.client_sets(H0, H0 + 300).unwrap();
        assert_eq!(got.sets.len(), 1);
        assert_eq!(
            (est_of(&got.sets[0].1), got.sets[0].1.flags),
            (est(0..50), flags::LOSSY),
            "the same set"
        );
        // And its hour still counts it.
        let hour = r.client_counts(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(est_of(&hour[0].1), est(0..50));
    }

    // REQ: OBS-041 (ADR-225: "a test decodes an hour row after a flush") — an hour row holds the
    // count of the union of its slots' sets, a day row the busiest hour's, and neither holds a
    // set: after a flush of 12 slots the hour and day rows carry a count and no sketch bytes.
    #[test]
    fn obs_041_an_hour_row_decoded_after_a_flush_holds_no_set() {
        let r = Rollups::in_memory().unwrap();
        // 12 slots of one hour, each a minute row and a set; sets overlap in a sliding window
        // (slot i has clients 40 i .. 40 i + 100): the hour's union is 0..540.
        let rows: Vec<(u64, Counts)> = (0..12)
            .map(|s| (slot_minute(s, 2), counts(10, 0)))
            .collect();
        r.put_minutes(&rows).unwrap();
        for s in 0..12u32 {
            let ids = 40 * s..40 * s + 100;
            assert!(
                r.put_client_set(slot_minute(u64::from(s), 2), &section_of(ids, 0))
                    .unwrap()
            );
        }
        // Another hour of the same day: 20 clients in one slot.
        r.put_minutes(&[(H0 + 3600 + 120, counts(4, 0))]).unwrap();
        assert!(
            r.put_client_set(H0 + 3600, &section_of(1_000..1_020, 0))
                .unwrap()
        );
        let tail = |level: Level, from: u64, to: u64| r.client_counts(level, from, to).unwrap();
        let hours = tail(Level::Hour, H0, H0 + 7200);
        assert_eq!(hours.len(), 2);
        let SetBody::Count(n0) = hours[0].1.body else {
            panic!("a count")
        };
        let SetBody::Count(n1) = hours[1].1.body else {
            panic!("a count")
        };
        assert_eq!(n0, est(0..540), "the union of the 12 slots");
        assert_eq!(n1, est(1_000..1_020));
        assert_eq!(
            hours[0].1.flags, 0,
            "every slot had a set: exact as far as a sketch goes"
        );
        let days = tail(Level::Day, H0, H0 + 86_400);
        assert_eq!(days.len(), 1);
        assert_eq!(
            days[0].1.body,
            SetBody::Count(n0),
            "the busiest hour, not a sum"
        );
        assert!(
            tail(Level::Minute, H0, H0 + 86_400).is_empty(),
            "a minute row holds no count"
        );
        // The rows are small: the fixed part, the tag, and a 9-byte count section (no sketch).
        let conn = r.conn();
        for level in [Level::Hour, Level::Day] {
            for (_, blob) in raw_rows(&conn, level, H0, H0 + 86_400).unwrap() {
                let plain = encode(&decode(&blob).unwrap());
                assert_eq!(blob.len(), plain.len() + 1 + 9, "{level:?}");
            }
        }
    }

    // REQ: OBS-041 — an hour's count says when it is a lower bound: a slot with answers and no set,
    // a set that says so, a damaged set, sets made under two keys (the larger count speaks).
    #[test]
    fn obs_041_the_hour_count_says_when_it_is_a_lower_bound() {
        let hour = |r: &Rollups| -> StoredSet {
            r.client_counts(Level::Hour, H0, H0 + 3600)
                .unwrap()
                .remove(0)
                .1
        };
        // A slot with answers and no set.
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 1), counts(3, 0)),
            (slot_minute(1, 1), counts(3, 0)),
        ])
        .unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 1), &section_of(0..60, 0))
                .unwrap()
        );
        let h = hour(&r);
        assert_eq!((est_of(&h), h.flags), (est(0..60), flags::OR_MORE));
        // A set flagged lossy and capped passes its flags up.
        let marked = section_of(30..90, flags::LOSSY | flags::CAPPED);
        assert!(r.put_client_set(slot_minute(1, 1), &marked).unwrap());
        let h = hour(&r);
        assert_eq!(est_of(&h), est(0..90));
        assert_eq!(h.flags, flags::LOSSY | flags::CAPPED);
        // Two keys: not mergeable; the larger count is a lower bound.
        let other = ClientKey::derive(&[4u8; 32]);
        let s2 = clients::encode_section(other.kid(), 0, &sketch_of(&other, 0..200));
        assert_ne!(other.kid(), ck().kid());
        assert!(r.put_client_set(slot_minute(1, 1), &s2).unwrap());
        let h = hour(&r);
        assert_eq!(
            (est_of(&h), h.kid),
            (sketch_of(&other, 0..200).estimate(), other.kid())
        );
        assert_eq!(h.flags & flags::OR_MORE, flags::OR_MORE);
        // A damaged set in the row of the second slot: that slot has none, and the hour says so.
        r.conn()
            .execute(
                "UPDATE client_set SET data = ?2 WHERE start = ?1",
                params![sql(slot_minute(1, 0)), hostile_section()],
            )
            .unwrap();
        r.put_minutes(&[(slot_minute(2, 0), counts(1, 0))]).unwrap();
        let h = hour(&r);
        assert_eq!(
            (est_of(&h), h.kid),
            (est(0..60), ck().kid()),
            "the first slot's set alone"
        );
        assert_eq!(h.flags & flags::OR_MORE, flags::OR_MORE);
        // No valid set in the hour: no count at all.
        let lone = Rollups::in_memory().unwrap();
        lone.put_minutes(&[(slot_minute(0, 1), counts(3, 0))])
            .unwrap();
        assert!(
            lone.client_counts(Level::Hour, H0, H0 + 3600)
                .unwrap()
                .is_empty(),
            "no set in the hour, no count"
        );
        assert!(
            lone.client_counts(Level::Day, H0, H0 + 86_400)
                .unwrap()
                .is_empty(),
            "no count in the day"
        );
    }

    // REQ: OBS-041 — a build that predates the table, run on the same database, rewrites an hour or
    // day row from its minutes and leaves no count in it; the next write of this build puts the
    // count back, from the table that build never touched.
    #[test]
    fn obs_041_the_hour_count_comes_back_after_an_older_writer() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 1), counts(3, 0)),
            (slot_minute(1, 1), counts(4, 0)),
        ])
        .unwrap();
        for (slot, n) in [(0, 60), (1, 80)] {
            assert!(
                r.put_client_set(slot_minute(slot, 0), &section_of(0..n, 0))
                    .unwrap()
            );
        }
        let hour = r.client_counts(Level::Hour, H0, H0 + 3600).unwrap();
        let day = r.client_counts(Level::Day, H0, H0 + 86_400).unwrap();
        assert_eq!((hour.len(), day.len()), (1, 1));
        // What 5af0277b writes for the hour and the day: the sums of the minutes, no section.
        {
            let conn = r.conn();
            for table in ["rollup_hour", "rollup_day"] {
                let data: Vec<u8> = conn
                    .query_row(
                        &format!("SELECT data FROM {table} WHERE start = ?1"),
                        [sql(H0)],
                        |x| x.get(0),
                    )
                    .unwrap();
                conn.execute(
                    &format!("UPDATE {table} SET data = ?2 WHERE start = ?1"),
                    params![sql(H0), encode(&decode(&data).unwrap())],
                )
                .unwrap();
            }
        }
        assert!(
            r.client_counts(Level::Hour, H0, H0 + 3600)
                .unwrap()
                .is_empty(),
            "the older writer left no count in the hour"
        );
        assert!(
            r.client_counts(Level::Day, H0, H0 + 86_400)
                .unwrap()
                .is_empty(),
            "or in the day"
        );
        // A flush of a minute of that hour: the counts are back, as they were.
        r.put_minutes(&[(slot_minute(1, 1), counts(4, 0))]).unwrap();
        assert_eq!(r.client_counts(Level::Hour, H0, H0 + 3600).unwrap(), hour);
        assert_eq!(r.client_counts(Level::Day, H0, H0 + 86_400).unwrap(), day);
    }

    // REQ: OBS-041 — a row of `client_set` that cannot be read is skipped and counted, never
    // fatal: not a blob, a blob that is cut short, a bad version, a valid set that is too long,
    // an invalid sketch. The good rows around it still read, and the hour says it is a lower bound.
    #[test]
    fn obs_041_a_damaged_set_row_is_skipped_and_counted() {
        let r = Rollups::in_memory().unwrap();
        let rows: Vec<(u64, Counts)> = (0..6).map(|s| (slot_minute(s, 1), counts(3, 0))).collect();
        r.put_minutes(&rows).unwrap();
        for s in [0u64, 5] {
            assert!(
                r.put_client_set(slot_minute(s, 0), &section_of(0..40, 0))
                    .unwrap()
            );
        }
        let good = section_of(0..40, 0);
        let mut bad_version = good.clone();
        bad_version[0] = 9;
        let mut long = vec![
            clients::SECTION_VERSION,
            clients::KIND_SPARSE,
            7,
            0,
            0,
            0,
            4,
        ];
        for i in 0..1_024u16 {
            long.extend_from_slice(&((i << 6) | 1).to_le_bytes());
        }
        {
            use rusqlite::types::Value;
            let conn = r.conn();
            let put = |slot: u64, v: Value| {
                conn.execute(
                    "INSERT OR REPLACE INTO client_set (start, data) VALUES (?1, ?2)",
                    params![sql(slot_minute(slot, 0)), v],
                )
                .unwrap();
            };
            put(1, Value::Text("not a blob".into()));
            put(2, Value::Blob(good[..good.len() - 3].to_vec()));
            put(3, Value::Blob(bad_version));
            put(4, Value::Blob(long));
        }
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!(got.damaged, 4);
        assert_eq!(
            got.sets.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            [slot_minute(0, 0), slot_minute(5, 0)]
        );
        // The hour is recomputed (a flush), counts the two good sets, and says it is a lower bound.
        r.put_minutes(&[(slot_minute(5, 2), counts(1, 0))]).unwrap();
        let h = r.client_counts(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(est_of(&h[0].1), est(0..40));
        assert_eq!(h[0].1.flags & flags::OR_MORE, flags::OR_MORE);
        // A damaged row is replaced by the next good set put for its slot.
        assert!(
            r.put_client_set(slot_minute(1, 0), &section_of(0..41, 0))
                .unwrap()
        );
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!((got.sets.len(), got.damaged), (3, 3));
    }

    // REQ: OBS-041 — a row whose key is not an integer cannot be placed in a slot: it is counted as
    // damaged by the read and makes the hour a lower bound, like any other row that cannot be read.
    // (Only a hand-edited file holds one; a real value inside the range is the way to put one there.)
    #[test]
    fn obs_041_a_set_row_with_a_key_that_is_not_an_integer_is_counted_damaged() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 1), counts(3, 0)),
            (slot_minute(1, 1), counts(3, 0)),
        ])
        .unwrap();
        for s in [0, 1] {
            assert!(
                r.put_client_set(slot_minute(s, 0), &section_of(0..40, 0))
                    .unwrap()
            );
        }
        r.conn()
            .execute(
                "INSERT INTO client_set (start, data) VALUES (?1, ?2)",
                params![1_791_072_700.5_f64, section_of(0..40, 0)],
            )
            .unwrap();
        let got = r.client_sets(H0, H0 + 3600).unwrap();
        assert_eq!(got.sets.len(), 2, "the two rows with a slot");
        assert_eq!(got.damaged, 1, "the row with no slot is counted");
        // The hour is recomputed (a flush): it counts what it can place and says it is a lower bound.
        assert_eq!(
            r.client_counts(Level::Hour, H0, H0 + 3600).unwrap()[0]
                .1
                .flags
                & flags::OR_MORE,
            0,
            "a set for every slot: not a lower bound until the stray row is met"
        );
        r.put_minutes(&[(slot_minute(1, 2), counts(1, 0))]).unwrap();
        let h = r.client_counts(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(est_of(&h[0].1), est(0..40));
        assert_eq!(h[0].1.flags & flags::OR_MORE, flags::OR_MORE);
    }

    // REQ: OBS-041 (AGENTS rule 5: DNS and its history never depend on an optional feature) — the
    // table of sets cannot be read (it is gone, or a column is): the minute flush still writes its
    // minutes and the hour and day rows (without a count of clients), and a write of a set fails
    // and says so. The minutes are never held back by it.
    #[test]
    fn obs_041_a_set_table_that_cannot_be_read_does_not_stop_the_minutes() {
        for breaking in [
            "DROP TABLE client_set",
            "ALTER TABLE client_set RENAME COLUMN data TO other",
        ] {
            let r = Rollups::in_memory().unwrap();
            r.put_minutes(&[(slot_minute(0, 1), counts(3, 0))]).unwrap();
            assert!(
                r.put_client_set(slot_minute(0, 0), &section_of(0..40, 0))
                    .unwrap()
            );
            assert_eq!(
                r.client_counts(Level::Hour, H0, H0 + 3600).unwrap().len(),
                1
            );
            r.conn().execute_batch(breaking).unwrap();
            // The flush: a minute of the same hour and one of the next.
            r.put_minutes(&[
                (slot_minute(0, 2), counts(4, 1)),
                (H0 + 3600 + 60, counts(5, 0)),
            ])
            .unwrap_or_else(|e| panic!("{breaking}: the minutes are held back: {e}"));
            let totals = |level: Level, to: u64| -> Vec<u32> {
                r.range(level, H0, to)
                    .unwrap()
                    .iter()
                    .map(|(_, c)| c.total)
                    .collect()
            };
            assert_eq!(totals(Level::Minute, H0 + 7200), [3, 4, 5], "{breaking}");
            assert_eq!(totals(Level::Hour, H0 + 7200), [7, 5], "{breaking}");
            assert_eq!(totals(Level::Day, H0 + 86_400), [12], "{breaking}");
            // No count of clients for an hour whose sets could not be read, and none for the day.
            assert!(
                r.client_counts(Level::Hour, H0, H0 + 7200)
                    .unwrap()
                    .is_empty(),
                "{breaking}"
            );
            assert!(
                r.client_counts(Level::Day, H0, H0 + 86_400)
                    .unwrap()
                    .is_empty(),
                "{breaking}"
            );
            // A set cannot be written to it: the error is the caller's to count, and nothing else moves.
            assert!(
                r.put_client_set(slot_minute(1, 0), &section_of(0..30, 0))
                    .is_err(),
                "{breaking}"
            );
            assert_eq!(totals(Level::Minute, H0 + 7200), [3, 4, 5], "{breaking}");
        }
    }

    // REQ: OBS-041 (AGENTS rule 5) — the retention is the same: with the table of sets gone, the
    // minutes, shipped minutes, hours and the lists it also removes are removed all the same, and
    // the sets it could not remove are counted for the caller.
    #[test]
    fn obs_041_the_retention_does_not_depend_on_the_table_of_sets() {
        let r = Rollups::in_memory().unwrap();
        let old = H0 - 9 * 86_400;
        r.put_minutes(&[(old, counts(2, 0)), (H0, counts(3, 0))])
            .unwrap();
        r.put_shipped("abc123", &[(old, encode(&counts(1, 0)))])
            .unwrap();
        r.conn().execute_batch("DROP TABLE client_set").unwrap();
        let removed = r
            .purge(H0 + 60)
            .unwrap_or_else(|e| panic!("the retention stopped at the table of sets: {e}"));
        assert!(
            removed >= 2,
            "the old minute and the old shipped minute: {removed}"
        );
        let left: Vec<u32> = r
            .range(Level::Minute, 0, u64::MAX / 2)
            .unwrap()
            .iter()
            .map(|(_, c)| c.total)
            .collect();
        assert_eq!(left, [3], "only the recent minute is left");
        assert_eq!(
            r.take_set_purge_errors(),
            1,
            "the sets it could not remove are counted"
        );
        assert_eq!(r.take_set_purge_errors(), 0, "taken");
    }

    // REQ: OBS-041 — the failures of that read are counted for the caller (the writer reports them
    // as read errors), once per hour recomputed, and taking the count resets it; with the table back
    // the next write puts the counts back.
    #[test]
    fn obs_041_an_unreadable_set_table_is_counted_and_the_count_comes_back() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 1), counts(3, 0))]).unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..40, 0))
                .unwrap()
        );
        assert_eq!(r.take_set_read_errors(), 0, "nothing failed so far");
        r.conn().execute_batch("DROP TABLE client_set").unwrap();
        r.put_minutes(&[
            (slot_minute(0, 2), counts(4, 1)),
            (H0 + 3600 + 60, counts(5, 0)),
        ])
        .unwrap();
        assert_eq!(r.take_set_read_errors(), 2, "two hours were recomputed");
        assert_eq!(r.take_set_read_errors(), 0, "taken");
        // The table is back (empty): the sets of the hour are gone with it, the next write works.
        r.conn()
            .execute_batch(
                "CREATE TABLE client_set (start INTEGER PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID",
            )
            .unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..40, 0))
                .unwrap()
        );
        assert_eq!(r.take_set_read_errors(), 0);
        let h = r.client_counts(Level::Hour, H0, H0 + 7200).unwrap();
        assert_eq!(h.len(), 1, "the hour with a set has its count again");
        assert_eq!(est_of(&h[0].1), est(0..40));
    }

    // REQ: OBS-041 — a catch-up of several sets (the writer was behind) is one transaction, however
    // many slots and hours it covers: all of them or none, the hours recomputed once, the same
    // counts as the sets put one by one; what is not a set is refused and counted for the caller,
    // the others stored.
    #[test]
    fn obs_041_the_catch_up_of_several_sets_is_stored_in_one_transaction() {
        let rows: Vec<(u64, Counts)> = (0..24).map(|s| (slot_minute(s, 1), counts(2, 0))).collect();
        let sets: Vec<(u64, Vec<u8>)> = (0..24u64)
            .map(|s| {
                let first = u32::try_from(s).unwrap() * 11;
                (slot_minute(s, 0), section_of(first..first + 60, 0))
            })
            .collect();
        let batch: Vec<(u64, &[u8])> = sets.iter().map(|(s, b)| (*s, b.as_slice())).collect();
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&rows).unwrap();
        // The row of one slot cannot be written: none of the 24 is.
        r.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER no_slot_seven BEFORE INSERT ON client_set WHEN NEW.start = {} \
                 BEGIN SELECT RAISE(ABORT, 'no'); END",
                slot_minute(7, 0)
            ))
            .unwrap();
        assert!(r.put_client_sets(&batch).is_err());
        assert!(
            r.client_sets(H0, H0 + 7200).unwrap().sets.is_empty(),
            "an error leaves nothing of the batch behind"
        );
        assert!(
            r.client_counts(Level::Hour, H0, H0 + 7200)
                .unwrap()
                .is_empty(),
            "and no hour count"
        );
        r.conn()
            .execute_batch("DROP TRIGGER no_slot_seven")
            .unwrap();
        assert_eq!(r.put_client_sets(&batch).unwrap(), 0, "none refused");
        assert_eq!(r.client_sets(H0, H0 + 7200).unwrap().sets.len(), 24);
        // The same rows put one by one give the same hour and day counts.
        let one_by_one = Rollups::in_memory().unwrap();
        one_by_one.put_minutes(&rows).unwrap();
        for (s, b) in &sets {
            assert!(one_by_one.put_client_set(*s, b).unwrap());
        }
        for (level, to) in [(Level::Hour, H0 + 7200), (Level::Day, H0 + 86_400)] {
            let a = r.client_counts(level, H0, to).unwrap();
            assert_eq!(a.len(), if level == Level::Hour { 2 } else { 1 });
            assert_eq!(a, one_by_one.client_counts(level, H0, to).unwrap());
        }
        // Not sets: refused and counted, the valid ones around them stored; an empty batch is a no-op.
        let fresh = Rollups::in_memory().unwrap();
        fresh.put_minutes(&rows).unwrap();
        let count = clients::count_section(1, 0, 9);
        let junk = [1u8, 2, 3];
        let mixed: Vec<(u64, &[u8])> = vec![
            (slot_minute(0, 0), sets[0].1.as_slice()),
            (slot_minute(1, 0), count.as_slice()),
            (slot_minute(2, 0), junk.as_slice()),
            (slot_minute(3, 0), sets[3].1.as_slice()),
        ];
        assert_eq!(fresh.put_client_sets(&mixed).unwrap(), 2);
        let starts: Vec<u64> = fresh
            .client_sets(H0, H0 + 7200)
            .unwrap()
            .sets
            .iter()
            .map(|(s, _)| *s)
            .collect();
        assert_eq!(starts, [slot_minute(0, 0), slot_minute(3, 0)]);
        assert_eq!(fresh.put_client_sets(&[]).unwrap(), 0);
    }

    // REQ: OBS-041, CLU-007 — rows read back as `Counts` and sent to another node carry no set: a
    // DB that holds sets ships bytes without the section, and the receiver accepts them.
    #[test]
    fn obs_041_a_set_is_never_shipped() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 1), full_row())]).unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 1), &section_of(0..30, 0))
                .unwrap()
        );
        let held = r.client_sets(H0, H0 + 300).unwrap();
        assert_eq!(held.sets.len(), 1);
        let shipped: Vec<(u64, Vec<u8>)> = r
            .range(Level::Minute, H0, H0 + 300)
            .unwrap()
            .iter()
            .map(|(s, c)| (*s, encode(c)))
            .collect();
        assert_eq!(shipped.len(), 1);
        assert!(clients_of(&shipped[0].1).is_none());
        assert_eq!(
            shipped[0].1,
            encode(&full_row_decoded()),
            "the bytes of a row without a set"
        );
        let there = Rollups::in_memory().unwrap();
        there.put_shipped("abc123", &shipped).unwrap();
        assert!(
            there.client_sets(0, u64::MAX / 2).unwrap().sets.is_empty(),
            "the receiver holds no set"
        );
        assert_eq!(there.shipped_range(0, u64::MAX / 2, &[]).unwrap().len(), 1);
    }

    fn full_row_decoded() -> Counts {
        decode(&encode(&full_row())).unwrap()
    }

    // REQ: OBS-041 — a slot's set is a row of its own in `client_set`, keyed by the slot's start,
    // and the minute rows it was counted from are byte for byte what `encode` writes: a set put
    // before, between or after the writer's flushes adds nothing to any of them.
    #[test]
    fn obs_041_a_set_lives_in_a_table_of_its_own() {
        let r = Rollups::in_memory().unwrap();
        let rows: Vec<(u64, Counts)> = (0..5).map(|m| (slot_minute(0, m), full_row())).collect();
        r.put_minutes(&rows).unwrap();
        let set = section_of(0..300, 0);
        assert!(r.put_client_set(slot_minute(0, 0), &set).unwrap());
        assert!(
            r.put_client_set(slot_minute(0, 3), &set).unwrap(),
            "a retry"
        );
        r.put_minutes(&rows).unwrap();
        let conn = r.conn();
        let stored: Vec<(i64, Vec<u8>)> = conn
            .prepare("SELECT start, data FROM client_set ORDER BY start")
            .unwrap()
            .query_map([], |x| Ok((x.get(0)?, x.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            stored,
            vec![(sql(H0), set)],
            "one row, the slot's start, the section as given"
        );
        let minutes = raw_rows(&conn, Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!(minutes.len(), 5);
        for (start, blob) in minutes {
            assert_eq!(blob, encode(&full_row()), "the minute row at {start}");
        }
    }

    // REQ: OBS-041 — a stored set stays inline on its page: no row of `client_set` is longer than
    // 780 bytes (the largest set, a dense sketch, is 773), and what could be longer, or is not a
    // set, is refused when it is written.
    #[test]
    fn obs_041_a_stored_set_is_never_longer_than_780_bytes() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 0), counts(5, 0))]).unwrap();
        let dense = section_of(0..4_000, 0);
        assert_eq!(dense.len(), 773);
        assert!(r.put_client_set(slot_minute(0, 0), &dense).unwrap());
        // A valid sparse set with every register in it: 2,055 bytes, which no writer makes.
        let mut long = vec![
            clients::SECTION_VERSION,
            clients::KIND_SPARSE,
            7,
            0,
            0,
            0,
            4,
        ];
        for i in 0..1_024u16 {
            long.extend_from_slice(&((i << 6) | 1).to_le_bytes());
        }
        assert_eq!(long.len(), 2_055);
        assert!(parse_section(&long).is_some(), "valid, only too long");
        assert!(!r.put_client_set(slot_minute(1, 0), &long).unwrap());
        let mut trailing = section_of(0..30, 0);
        trailing.push(0);
        assert!(!r.put_client_set(slot_minute(1, 0), &trailing).unwrap());
        assert!(
            !r.put_client_set(slot_minute(1, 0), &clients::count_section(1, 0, 9))
                .unwrap()
        );
        assert!(!r.put_client_set(slot_minute(1, 0), &[1, 2, 3]).unwrap());
        let conn = r.conn();
        let (rows, longest): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), MAX(length(data)) FROM client_set",
                [],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .unwrap();
        assert_eq!((rows, longest), (1, 773), "only the dense set was stored");
    }

    // REQ: OBS-041 — retention takes a slot's set with the minutes it came from: the same cut-off
    // (7 days), counted in what `purge` returns; the hour row keeps its count.
    #[test]
    fn obs_041_the_purge_removes_the_sets_with_their_minutes() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 1), counts(3, 0)),
            (slot_minute(1, 1), counts(4, 0)),
        ])
        .unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..30, 0))
                .unwrap()
        );
        assert!(
            r.put_client_set(slot_minute(1, 0), &section_of(0..40, 0))
                .unwrap()
        );
        let sets = |r: &Rollups| -> i64 {
            r.conn()
                .query_row("SELECT COUNT(*) FROM client_set", [], |x| x.get(0))
                .unwrap()
        };
        assert_eq!(sets(&r), 2);
        assert_eq!(r.purge(H0 + 6 * 86_400).unwrap(), 0, "inside the 7 days");
        assert_eq!(sets(&r), 2);
        // Seven days and a few minutes on: the first slot is past the cut-off, the second not yet.
        assert_eq!(
            r.purge(H0 + 7 * 86_400 + 300).unwrap(),
            2,
            "the first slot's minute row and its set"
        );
        assert_eq!(sets(&r), 1, "the second slot's set stays with its minute");
        assert_eq!(r.purge(H0 + 8 * 86_400).unwrap(), 2, "its row and its set");
        assert_eq!(sets(&r), 0);
        let conn = r.conn();
        let hours = raw_rows(&conn, Level::Hour, 0, u64::MAX / 2).unwrap();
        assert_eq!(hours.len(), 1, "the hour row stays");
        assert!(
            clients_of(&hours[0].1).is_some(),
            "and holds its count of clients"
        );
    }

    /// What 5af0277b read of a stored row: the total, and the sections of the five-tag tail.
    fn frozen_read(blob: &[u8]) -> Option<(u32, Tail)> {
        let (&[version, ns, nq, nr], rest) = blob.split_first_chunk::<4>()?;
        assert_eq!(version, VERSION);
        let (np, rest) = rest.split_first()?;
        let words =
            4 * (1 + usize::from(ns) + usize::from(nq) + usize::from(nr) + usize::from(*np) + 2);
        let total = u32::from_le_bytes(*rest.first_chunk::<4>()?);
        Some((total, old_decode_tail(rest.get(words..)?)))
    }

    // REQ: OBS-041, OBS-004 — a database that holds the new table is read by the code paths of
    // 5af0277b exactly as one without it: the same rows at every level read the same, the minute
    // rows are the bytes `encode` writes, and the old retention statements, which never name the
    // table, run and leave it as it is.
    #[test]
    fn obs_041_an_older_reader_never_looks_at_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollups.db");
        let r = Rollups::open(&path).unwrap();
        let rows: Vec<(u64, Counts)> = (0..12)
            .map(|m| {
                let mut c = if m % 2 == 0 { full_row() } else { counts(9, 2) };
                c.total += u32::try_from(m).unwrap();
                (slot_minute(0, m), c)
            })
            .collect();
        r.put_minutes(&rows).unwrap();
        for slot in 0..3 {
            assert!(
                r.put_client_set(slot_minute(slot, 0), &section_of(0..60, 0))
                    .unwrap()
            );
        }
        let seen: Vec<_> = [Level::Minute, Level::Hour, Level::Day]
            .map(|l| r.range(l, 0, u64::MAX / 2).unwrap())
            .into_iter()
            .collect();
        drop(r);
        let conn = Connection::open(&path).unwrap();
        let old_rows = |table: &str| -> Vec<(i64, u32, Tail)> {
            let mut q = conn
                .prepare(&format!("SELECT start, data FROM {table} ORDER BY start"))
                .unwrap();
            let all: Vec<(i64, Vec<u8>)> = q
                .query_map([], |x| Ok((x.get(0)?, x.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            all.into_iter()
                .map(|(s, b)| {
                    let (total, tail) = frozen_read(&b).unwrap();
                    (s, total, tail)
                })
                .collect()
        };
        for (table, level, new) in [
            ("rollup_minute", Level::Minute, &seen[0]),
            ("rollup_hour", Level::Hour, &seen[1]),
            ("rollup_day", Level::Day, &seen[2]),
        ] {
            let old = old_rows(table);
            assert_eq!(old.len(), new.len(), "{level:?}");
            for ((s, total, tail), (start, c)) in old.iter().zip(new) {
                assert_eq!(unsql(*s), *start, "{level:?}");
                assert_eq!(*total, c.total, "{level:?} {start}");
                assert_eq!(*tail, sections_of(c), "{level:?} {start}");
            }
        }
        let minutes: Vec<Vec<u8>> = {
            let mut q = conn
                .prepare("SELECT data FROM rollup_minute ORDER BY start")
                .unwrap();
            q.query_map([], |x| x.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        for ((_, c), blob) in seen[0].iter().zip(&minutes) {
            assert_eq!(blob, &encode(c), "a minute row is what `encode` writes");
        }
        // The retention statements of 5af0277b, run a week and a day on: they succeed and the new
        // table, which they know nothing of, is as it was.
        let before: i64 = conn
            .query_row("SELECT COUNT(*) FROM client_set", [], |x| x.get(0))
            .unwrap();
        for stmt in [
            "DELETE FROM rollup_minute WHERE start < ?1",
            "DELETE FROM shipped_minute WHERE start < ?1",
            "DELETE FROM rollup_hour WHERE start < ?1",
            "DELETE FROM hour_top WHERE start < ?1",
            "DELETE FROM hour_latency WHERE start < ?1",
        ] {
            conn.execute(stmt, [sql(H0 + 8 * 86_400)]).unwrap();
        }
        let after: i64 = conn
            .query_row("SELECT COUNT(*) FROM client_set", [], |x| x.get(0))
            .unwrap();
        assert_eq!((before, after), (3, 3));
        drop(conn);
        // And this build still reads its sets after the older build's statements ran.
        let r = Rollups::open(&path).unwrap();
        assert!(
            r.range(Level::Minute, 0, u64::MAX / 2).unwrap().is_empty(),
            "the older statements removed the minute rows"
        );
        let conn = r.conn();
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM client_set", [], |x| x.get(0))
            .unwrap();
        assert_eq!(kept, 3);
    }

    // REQ: OBS-041 — a set stored for an hour with no minute row (the minutes are gone, or were
    // never written) makes no hour or day row: an hour is only ever rolled up from minutes.
    #[test]
    fn obs_041_a_set_for_an_hour_with_no_minutes_makes_no_hour_row() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 1), counts(3, 0))]).unwrap();
        let before = r.range(Level::Hour, 0, u64::MAX / 2).unwrap();
        // Two hours on, a slot with no minute row: its set is stored, nothing else changes.
        assert!(r.put_client_set(H0 + 7200, &section_of(0..30, 0)).unwrap());
        assert_eq!(
            r.range(Level::Hour, 0, u64::MAX / 2).unwrap().len(),
            before.len()
        );
        assert_eq!(r.range(Level::Day, 0, u64::MAX / 2).unwrap().len(), 1);
        // The hour of the first minute still has its counts and is unchanged by it.
        let hour = r.range(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(hour.len(), 1);
        assert_eq!(hour[0].1.total, 3);
        let held: i64 = r
            .conn()
            .query_row("SELECT COUNT(*) FROM client_set", [], |x| x.get(0))
            .unwrap();
        assert_eq!(held, 1);
    }

    // Not a test: makes a database for the downgrade run (a build before the section reads it).
    // `ROLLUPS_OUT=<file> ROLLUPS_NOW=<unix seconds>`: the last 3 hours before the current hour, a
    // minute row each (7 + minute % 5 queries) and a set per 5-minute slot.
    #[test]
    #[ignore = "makes a database: ROLLUPS_OUT=<file> ROLLUPS_NOW=<unix seconds>"]
    fn obs_041_write_a_database_with_sets() {
        let out = std::env::var("ROLLUPS_OUT").unwrap();
        let now: u64 = std::env::var("ROLLUPS_NOW").unwrap().parse().unwrap();
        let end = now - now % 3600;
        let r = Rollups::open(std::path::Path::new(&out)).unwrap();
        let rows: Vec<(u64, Counts)> = (end - 3 * 3600..end)
            .step_by(60)
            .map(|s| (s, counts(7 + u32::try_from((s / 60) % 5).unwrap(), 1)))
            .collect();
        r.put_minutes(&rows).unwrap();
        let mut slots = 0;
        for slot in (end - 3 * 3600..end).step_by(300) {
            let first = u32::try_from((slot / 300) % 11).unwrap() * 13;
            assert!(
                r.put_client_set(slot, &section_of(first..first + 40, 0))
                    .unwrap()
            );
            slots += 1;
        }
        eprintln!(
            "obs_041 wrote {} minute rows and {slots} sets to {out}",
            rows.len()
        );
    }

    // Not a test: says what the sets of a database are (`ROLLUPS_DB=<file>`), for the downgrade run.
    #[test]
    #[ignore = "reads a database: ROLLUPS_DB=<file>"]
    fn obs_041_print_the_sets_of_a_database() {
        let db = std::env::var("ROLLUPS_DB").unwrap();
        let r = Rollups::open(std::path::Path::new(&db)).unwrap();
        let rows = r.range(Level::Minute, 0, u64::MAX / 2).unwrap();
        let got = r.client_sets(0, u64::MAX / 2).unwrap();
        let best = got
            .sets
            .iter()
            .map(|(_, s)| s.estimate())
            .max()
            .unwrap_or(0);
        eprintln!(
            "obs_041 sets: client_set: {} minute rows, {} slots with a set ({} damaged), the largest says {best}",
            rows.len(),
            got.sets.len(),
            got.damaged
        );
        for level in [Level::Hour, Level::Day] {
            let counts = r.client_counts(level, 0, u64::MAX / 2).unwrap();
            let rows = r.range(level, 0, u64::MAX / 2).unwrap();
            let best = counts.iter().map(|(_, s)| s.estimate()).max().unwrap_or(0);
            eprintln!(
                "obs_041 sets: {level:?}: {} rows, {} with a count, the largest says {best}",
                rows.len(),
                counts.len()
            );
        }
    }

    /// A minute row of about 2,000 bytes: already past the point where SQLite keeps part of a row
    /// on an overflow page.
    fn heavy_row() -> Counts {
        let mut c = full_row();
        let mut i = 0u32;
        while encode(&c).len() < 2_000 {
            wayline_telemetry::agg::add_named(
                &mut c.named_groups,
                &format!("group-{i:03}-padding"),
                1,
                0,
            );
            i += 1;
        }
        c
    }

    // REQ: OBS-041 (ADR-225: at most 4 MiB a week for the sets and the next step together) — what
    // a week of sets adds to the database at 30, 100, 300 and 1,000 clients a slot, on a week of
    // minute rows of about 650 bytes (every section a row can hold) and again on rows of 2,000
    // bytes: the file after a checkpoint, and the pages in use (the file keeps free pages that a
    // later write fills, so a small growth can show as none in its length). The rule: the file
    // grows by at most 2.5 times the bytes of the sets plus 0.1 MiB, at every count, on both.
    // With the sets as sections of the minute rows the first case grew by 0.00, 0.08, 7.88 and
    // 7.88 MiB (a set that took a row past about 1,000 bytes cost a whole overflow page).
    #[test]
    #[ignore = "numbers for the benchmark: run with --ignored --nocapture"]
    fn obs_041_a_week_of_sets_grows_the_database_by() {
        let measure = |r: &Rollups, path: &std::path::Path| -> (u64, u64) {
            let conn = r.conn();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let pragma = |what: &str| -> u64 {
                unsql(
                    conn.query_row(&format!("PRAGMA {what}"), [], |x| x.get::<_, i64>(0))
                        .unwrap(),
                )
            };
            let used = pragma("page_size") * (pragma("page_count") - pragma("freelist_count"));
            (std::fs::metadata(path).unwrap().len(), used)
        };
        let mib = |b: u64| f64::from(u32::try_from(b).unwrap()) / 1_048_576.0;
        let before = [(30u32, 0.00f64), (100, 0.08), (300, 7.88), (1_000, 7.88)];
        for (kind, row) in [
            ("minute rows of about 650 bytes", full_row()),
            ("minute rows of 2,000 bytes", heavy_row()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("base.db");
            let (base_file, base_used) = {
                let r = Rollups::open(&base).unwrap();
                for day in 0..7u64 {
                    let rows: Vec<(u64, Counts)> = (0..1440u64)
                        .map(|m| (H0 + day * 86_400 + m * 60, row.clone()))
                        .collect();
                    r.put_minutes(&rows).unwrap();
                }
                let m = measure(&r, &base);
                eprintln!(
                    "obs_041 growth: a week of {kind} ({} bytes each) with no sets: file {:.2} MiB, pages in use {:.2} MiB",
                    encode(&row).len(),
                    mib(m.0),
                    mib(m.1)
                );
                m
            };
            for n in [30u32, 100, 300, 1_000] {
                let path = dir.path().join(format!("with-{n}.db"));
                std::fs::copy(&base, &path).unwrap();
                let r = Rollups::open(&path).unwrap();
                for slot in 0..7 * 288u64 {
                    let first = u32::try_from(slot % 50).unwrap() * 7;
                    let set = section_of(first..first + n, 0);
                    assert!(r.put_client_set(H0 + slot * 300 + 240, &set).unwrap());
                }
                let (file, used) = measure(&r, &path);
                let raw = 2016 * u64::try_from(section_of(0..n, 0).len()).unwrap();
                let grew = file.saturating_sub(base_file);
                let was = before
                    .iter()
                    .find(|(c, _)| *c == n)
                    .map_or(0.0, |(_, w)| *w);
                eprintln!(
                    "obs_041 growth: {kind}, a week of sets of {n} clients a slot: the sets are {:.2} MiB, the file grew by {:.2} MiB, the pages in use by {:.2} MiB{}",
                    mib(raw),
                    mib(grew),
                    mib(used.saturating_sub(base_used)),
                    if kind.contains("650") {
                        format!(" (as sections of the minute rows: +{was:.2} MiB)")
                    } else {
                        String::new()
                    }
                );
                assert!(
                    grew <= raw * 5 / 2 + 104_858,
                    "{kind}, {n} clients: the file grew by {grew} bytes for {raw} bytes of sets"
                );
                let longest: i64 = r
                    .conn()
                    .query_row("SELECT MAX(length(data)) FROM client_set", [], |x| x.get(0))
                    .unwrap();
                assert!(usize::try_from(longest).unwrap() <= CLIENT_SET_MAX);
            }
        }
    }

    // REQ: OBS-041 (ADR-227) — `purge_client_sets` removes every row in `client_set` and leaves
    // counts already rolled into earlier hour and day rows intact.
    #[test]
    fn obs_041_purge_client_sets_removes_all_sets_and_keeps_hour_counts() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[
            (slot_minute(0, 1), counts(5, 0)),
            (slot_minute(12, 1), counts(5, 0)),
        ])
        .unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 0), &section_of(0..30, 0))
                .unwrap()
        );
        assert!(
            r.put_client_set(slot_minute(12, 0), &section_of(0..50, 0))
                .unwrap()
        );
        assert_eq!(r.client_sets(H0, H0 + 7200).unwrap().sets.len(), 2);
        assert_eq!(
            r.client_counts(Level::Hour, H0, H0 + 7200).unwrap().len(),
            2
        );

        let removed = r.purge_client_sets().unwrap();
        assert_eq!(removed, 2, "both stored sets removed");
        assert!(
            r.client_sets(H0, H0 + 7200).unwrap().sets.is_empty(),
            "table is empty"
        );
        assert_eq!(
            r.client_counts(Level::Hour, H0, H0 + 7200).unwrap().len(),
            2,
            "earlier hour counts stay"
        );
        assert_eq!(
            r.client_counts(Level::Day, H0, H0 + 86_400).unwrap().len(),
            1,
            "earlier day count stays"
        );
        // Second call is a cheap no-op.
        assert_eq!(r.purge_client_sets().unwrap(), 0);
    }

    // REQ: OBS-041 (ADR-227) — `purge_client_sets` physically overwrites deleted `client_set`
    // pages (`PRAGMA secure_delete = ON`) and truncates the WAL (`PRAGMA wal_checkpoint(TRUNCATE)`)
    // when rows were removed, so raw sketch bytes do not remain in `rollups.db` or `rollups.db-wal`.
    #[test]
    fn obs_041_purge_client_sets_physically_overwrites_db_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("physical-purge.db");
        let wal = dir.path().join("physical-purge.db-wal");
        let r = Rollups::open(&path).unwrap();
        let dense = section_of(0..1_000, 0);
        let needle = &dense[20..84];
        let sets: Vec<(u64, &[u8])> = (0..24u64)
            .map(|s| (H0 + s * 300, dense.as_slice()))
            .collect();
        assert_eq!(r.put_client_sets(&sets).unwrap(), 0);

        let contains_needle = |p: &Path| -> bool {
            std::fs::read(p)
                .map(|b| b.windows(needle.len()).any(|w| w == needle))
                .unwrap_or(false)
        };
        assert!(
            contains_needle(&path) || contains_needle(&wal),
            "sketch bytes should exist on disk before purge"
        );

        assert_eq!(r.purge_client_sets().unwrap(), 24);
        assert!(
            !contains_needle(&path),
            "sketch bytes must be overwritten in rollups.db after purge"
        );
        assert!(
            !contains_needle(&wal),
            "sketch bytes must be gone from rollups.db-wal after purge"
        );
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "WAL must be truncated after purge");
    }

    // REQ: OBS-041 (ADR-227) — timing of `DELETE FROM client_set` on a full 7-day table
    // (2,016 slots, dense sets) and on an already-empty table.
    #[test]
    #[ignore = "numbers for the benchmark: run with --release --ignored --nocapture"]
    fn obs_041_bench_purge_2016_slots() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("purge-2016.db");
        let r = Rollups::open(&path).unwrap();
        let dense = section_of(0..1_000, 0);
        let sets: Vec<(u64, &[u8])> = (0..2_016u64)
            .map(|s| (H0 + s * 300, dense.as_slice()))
            .collect();
        assert_eq!(r.put_client_sets(&sets).unwrap(), 0);
        assert_eq!(
            r.client_sets(H0, H0 + 2_016 * 300).unwrap().sets.len(),
            2_016
        );
        let t0 = std::time::Instant::now();
        let removed = r.purge_client_sets().unwrap();
        let full_elapsed = t0.elapsed();
        assert_eq!(removed, 2_016);
        let t1 = std::time::Instant::now();
        let again = r.purge_client_sets().unwrap();
        let empty_elapsed = t1.elapsed();
        assert_eq!(again, 0);
        eprintln!(
            "obs_041 bench: purge_client_sets on 2,016 dense slots ({} B each): {full_elapsed:?} ({removed} rows); empty table: {empty_elapsed:?}",
            dense.len()
        );
    }
}
