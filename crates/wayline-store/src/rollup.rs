//! Rollups (`spec/06` §3, OBS-004, ADR-031): per-minute counts kept 7 days, per-hour 400 days,
//! per-day forever, plus each hour's top-K lists and latency percentiles, in SQLite
//! (`<data_dir>/rollups.db`). Fed once a minute from the aggregator's in-memory windows by a
//! background task, so long-range charts survive restarts and reach back past the 48-hour
//! memory window. Never on the query path.
//!
//! Hour and day rows are recomputed from the rows below them whenever minutes are written,
//! so writing the same minute twice (late events, a re-flush) is harmless.

use std::path::Path;
use std::sync::{Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};
use wayline_telemetry::agg::{Bad, Counts, Flow, Lat, N_LAT};
use wayline_telemetry::clients::{self, SetBody, Sketch, StoredSet, flags, parse_section};
use wayline_telemetry::{N_PROTO, N_QTYPE, N_RCODE, N_STATUS, Path as AnswerPath, Status};

use crate::state::StateError;

type Result<T> = std::result::Result<T, StateError>;

/// Seconds kept per level (`spec/06` §3); day rows are kept forever.
pub const MINUTE_RETENTION_S: u64 = 7 * 86_400;
pub const HOUR_RETENTION_S: u64 = 400 * 86_400;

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

/// The rollup database.
#[derive(Debug)]
pub struct Rollups {
    conn: Mutex<Connection>,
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
/// REQ: OBS-041 (ADR-225 decision 15) — marks a set of distinct clients: after the flow joints,
/// so a build that predates it stops here and reads everything before. [`encode`] never writes
/// it (a row that is shipped to another node is `encode`d); only the writer's own functions
/// ([`encode_with_clients`], [`Rollups::put_client_set`]) do, and a rewrite of a row keeps what
/// it has. A minute row holds a sketch, an hour or day row a count.
const CLIENTS_TAG: u8 = b'C';

/// Where the sections after the fixed columns lie: offsets from the start of that tail.
#[derive(Debug, Default, Clone, Copy)]
struct TailAt {
    /// The clients section: its tag's offset, and the offset after the section.
    clients: Option<(usize, usize)>,
    /// Where reading stopped: the end of the sections this build knows.
    end: usize,
}

/// The tagged sections after the fixed columns (see [`encode`]): the named groups and the
/// slow-answer count. A damaged section ends the reading; what came before it is kept. The
/// clients section is found but never materialised: only its place is returned.
fn decode_tail(b: &[u8]) -> (Tail, TailAt) {
    let total = b.len();
    let mut b = b;
    let mut at = TailAt::default();
    let mut groups = Vec::new();
    let mut slow = 0;
    let mut bad = None;
    let mut lat = None;
    let mut flow = None;
    while let Some((&tag, rest)) = b.split_first() {
        match tag {
            CLIENTS_TAG => match wayline_telemetry::clients::split_section(rest) {
                Some((_, after)) => {
                    at.clients = Some((total - b.len(), total - after.len()));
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
    at.end = total - b.len();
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

/// Bytes → `Counts` (upstream exchanges come back as a single total in `upstreams[0]`). A set of
/// clients in the row is skipped, not read (REQ: OBS-041: reads don't pay for it).
pub fn decode(b: &[u8]) -> Option<Counts> {
    decode_at(b).map(|(c, _, _)| c)
}

/// [`decode`], and where the tail of tagged sections starts in `b` and where its sections lie.
fn decode_at(b: &[u8]) -> Option<(Counts, usize, TailAt)> {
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
    Some((c, tail_start, at))
}

/// REQ: OBS-041 — a row as `encode` writes it, then the set of distinct clients `section` (a
/// section as [`wayline_telemetry::clients::encode_section`] makes it) after the flow joints.
/// Only the writer's own rows get it; a row for another node is `encode`d.
pub fn encode_with_clients(c: &Counts, section: Option<&[u8]>) -> Vec<u8> {
    let mut out = encode(c);
    if let Some(s) = section {
        out.push(CLIENTS_TAG);
        out.extend_from_slice(s);
    }
    out
}

/// REQ: OBS-041 — `row` with its clients section (tag included) replaced by `section`, or taken
/// out for `None`; the row's other sections, and any a newer build wrote after it, as they were.
/// A row that can't be read is returned as it is.
fn splice_clients(row: &[u8], section: Option<&[u8]>) -> Vec<u8> {
    let Some((_, start, at)) = decode_at(row) else {
        return row.to_vec();
    };
    let (from, to) = at.clients.unwrap_or((at.end, at.end));
    let (from, to) = ((start + from).min(row.len()), (start + to).min(row.len()));
    let mut out = row.get(..from).unwrap_or_default().to_vec();
    if let Some(s) = section {
        out.push(CLIENTS_TAG);
        out.extend_from_slice(s);
    }
    out.extend_from_slice(row.get(to..).unwrap_or_default());
    out
}

/// REQ: OBS-041 — the clients section of an encoded row, tag included.
fn clients_bytes(row: &[u8]) -> Option<&[u8]> {
    let (_, start, at) = decode_at(row)?;
    let (s, e) = at.clients?;
    row.get(start + s..start + e)
}

/// REQ: OBS-041 — the set of distinct clients stored in an encoded row, read in full: `None` for
/// a row without one, or whose section is damaged or invalid.
pub fn clients_of(row: &[u8]) -> Option<StoredSet> {
    parse_section(clients_bytes(row)?.get(1..)?)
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
             CREATE INDEX IF NOT EXISTS shipped_minute_start ON shipped_minute (start);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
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
                // REQ: OBS-041 — a minute that is written again keeps the set of clients it
                // holds: the writer re-flushes the last few minutes, and a slot's set is
                // attached after its minutes were written.
                let kept = stored_clients(&tx, *start)?;
                let data = encode_with_clients(c, kept.as_deref());
                put.execute(params![i64::try_from(*start).unwrap_or(i64::MAX), data])?;
            }
        }
        let mut hours: Vec<u64> = rows.iter().map(|(s, _)| s - s % 3600).collect();
        hours.dedup();
        roll_up(&tx, &hours)?;
        tx.commit()?;
        Ok(())
    }

    /// REQ: OBS-041 (ADR-225 decision 15) — attaches the set of distinct clients of the 5-minute
    /// slot starting at `slot_start_s` (`section`, as [`wayline_telemetry::clients::encode_section`]
    /// makes it) to the last minute row stored in that slot, whenever it is written and whichever
    /// minutes the writer is flushing: it reads the row from the database, so a quiet slot whose
    /// last row is older than the flush window still gets it. Replaces a set the slot has, and
    /// recomputes the hour and day counts. `false` when the slot has no stored minute (there was
    /// nothing to count) or the section isn't a set.
    pub fn put_client_set(&self, slot_start_s: u64, section: &[u8]) -> Result<bool> {
        if !clients::split_section(section)
            .is_some_and(|(s, rest)| rest.is_empty() && s.kind != clients::KIND_COUNT)
        {
            return Ok(false);
        }
        let slot = slot_start_s - slot_start_s % 300;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let last: Option<(i64, Vec<u8>)> = tx
            .prepare_cached(
                "SELECT start, data FROM rollup_minute WHERE start >= ?1 AND start < ?2 \
                 ORDER BY start DESC LIMIT 1",
            )?
            .query_row(params![sql(slot), sql(slot + 300)], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((start, data)) = last else {
            return Ok(false);
        };
        if decode(&data).is_none() {
            return Ok(false);
        }
        tx.prepare_cached("UPDATE rollup_minute SET data = ?2 WHERE start = ?1")?
            .execute(params![start, splice_clients(&data, Some(section))])?;
        let start = unsql(start);
        roll_up(&tx, &[start - start % 3600])?;
        tx.commit()?;
        Ok(true)
    }

    /// REQ: OBS-041 — the sets of distinct clients stored with the rows of `level` that start in
    /// `[from_s, to_s)`, oldest first: a sketch for a minute row (a 5-minute slot's set is on
    /// one row of it, or the same set on several), a count for an hour or day row. Rows without a
    /// set, and ones whose section is damaged, are left out. This is the one read that
    /// materialises a set; [`Self::range`] never does.
    pub fn client_sets(
        &self,
        level: Level,
        from_s: u64,
        to_s: u64,
    ) -> Result<Vec<(u64, StoredSet)>> {
        let conn = self.conn();
        Ok(raw_rows(&conn, level, from_s, to_s)?
            .into_iter()
            .filter_map(|(start, data)| Some((start, clients_of(&data)?)))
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

    /// Applies retention: minutes older than 7 days, hours (and their extras) older than
    /// 400 days. Days are kept forever. Returns the rows removed.
    pub fn purge(&self, now_s: u64) -> Result<u64> {
        let conn = self.conn();
        let m = sql(now_s.saturating_sub(MINUTE_RETENTION_S));
        let h = sql(now_s.saturating_sub(HOUR_RETENTION_S));
        let mut n = conn.execute("DELETE FROM rollup_minute WHERE start < ?1", [m])?;
        n += conn.execute("DELETE FROM shipped_minute WHERE start < ?1", [m])?;
        n += conn.execute("DELETE FROM rollup_hour WHERE start < ?1", [h])?;
        n += conn.execute("DELETE FROM hour_top WHERE start < ?1", [h])?;
        n += conn.execute("DELETE FROM hour_latency WHERE start < ?1", [h])?;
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

/// REQ: OBS-041 — the clients section (without its tag) of the minute row at `start`, if it has
/// one: what a rewrite of that row keeps.
fn stored_clients(conn: &Connection, start: u64) -> Result<Option<Vec<u8>>> {
    let old: Option<Vec<u8>> = conn
        .prepare_cached("SELECT data FROM rollup_minute WHERE start = ?1")?
        .query_row([sql(start)], |r| r.get(0))
        .optional()?;
    Ok(old.and_then(|d| Some(clients_bytes(&d)?.get(1..)?.to_vec())))
}

/// Writes an hour or day row: the counts, and the count of distinct clients when there is one.
fn upsert(
    conn: &Connection,
    level: Level,
    start: u64,
    c: &Counts,
    clients: Option<&[u8]>,
) -> Result<()> {
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO {} (start, data) VALUES (?1, ?2)",
        level.table()
    ))?
    .execute(params![sql(start), encode_with_clients(c, clients)])?;
    Ok(())
}

/// Recomputes the hour rows at `hours` (ascending) from their minutes, and the day rows they fall
/// in from their hours.
fn roll_up(conn: &Connection, hours: &[u64]) -> Result<()> {
    for h in hours {
        let (sum, clients) = hour_sum(conn, *h)?;
        upsert(conn, Level::Hour, *h, &sum, clients.as_deref())?;
    }
    let mut days: Vec<u64> = hours.iter().map(|h| h - h % 86_400).collect();
    days.dedup();
    for d in days {
        let (sum, clients) = day_sum(conn, d)?;
        upsert(conn, Level::Day, d, &sum, clients.as_deref())?;
    }
    Ok(())
}

/// What one 5-minute slot of an hour holds, for its count of distinct clients.
#[derive(Default)]
struct SlotSets {
    /// A minute of the slot had answers.
    answers: bool,
    /// The sets stored with its rows (a row with a damaged one counts as a missing set).
    sets: Vec<StoredSet>,
    damaged: bool,
}

/// An hour's counts (its minutes summed) and, REQ: OBS-041, its count of distinct clients as a
/// count section (without its tag): the union of its slots' sets, per key; `None` when no minute
/// of the hour holds a set. It is a lower bound (the section says so) when a slot with answers
/// has no set, a set says it is one, or the sets were made under more than one key (the largest
/// count of a key is kept).
fn hour_sum(conn: &Connection, hour: u64) -> Result<(Counts, Option<Vec<u8>>)> {
    let mut sum = Counts::default();
    let mut slots: std::collections::BTreeMap<u64, SlotSets> = std::collections::BTreeMap::new();
    for (start, data) in raw_rows(conn, Level::Minute, hour, hour + 3600)? {
        let Some((c, tail_start, at)) = decode_at(&data) else {
            continue;
        };
        merge(&mut sum, &c);
        let slot = slots.entry(start - start % 300).or_default();
        slot.answers |= c.total > 0;
        if let Some((from, to)) = at.clients {
            match data
                .get(tail_start + from + 1..tail_start + to)
                .and_then(parse_section)
            {
                Some(set) if matches!(set.body, SetBody::Sketch(_)) => slot.sets.push(set),
                _ => slot.damaged = true,
            }
        }
    }
    if slots.values().all(|s| s.sets.is_empty()) {
        return Ok((sum, None));
    }
    let mut by_key: std::collections::BTreeMap<u16, Sketch> = std::collections::BTreeMap::new();
    let mut bits = 0u8;
    for slot in slots.values() {
        if slot.damaged || (slot.answers && slot.sets.is_empty()) {
            bits |= flags::OR_MORE;
        }
        for set in &slot.sets {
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
        return Ok((sum, None));
    };
    Ok((sum, Some(count_row(kid, bits, n))))
}

/// A day's counts (its hours summed) and its count of distinct clients: the busiest hour's
/// (never "the clients of the day": a count of distinct clients doesn't add). `None` when no hour
/// holds a count; a lower bound when an hour with answers has none or an hour says it is one.
fn day_sum(conn: &Connection, day: u64) -> Result<(Counts, Option<Vec<u8>>)> {
    let mut sum = Counts::default();
    let mut best: Option<(u32, u16)> = None;
    let mut bits = 0u8;
    for (_, data) in raw_rows(conn, Level::Hour, day, day + 86_400)? {
        let Some((c, _, _)) = decode_at(&data) else {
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
            assert_eq!(
                &hex(&encode_with_clients(&c, None)),
                bytes,
                "the {name} row, no set"
            );
            // The old bytes read, with no set in them.
            let old: Vec<u8> = (0..bytes.len() / 2)
                .map(|i| u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            let back = decode(&old).unwrap();
            assert_eq!(back.total, c.total);
            assert_eq!(back.named_groups, c.named_groups, "the {name} row");
            assert!(clients_of(&old).is_none());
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

    // REQ: OBS-041 — `encode` is what ships to other nodes, so it never writes a set: only the
    // writer's own function does, after the flow joints, and nothing in a rewritten or merged row
    // carries one along.
    #[test]
    fn obs_041_encode_never_writes_the_clients_section() {
        let c = full_row();
        let plain = encode(&c);
        assert!(clients_of(&plain).is_none());
        let with = encode_with_clients(&c, Some(&section_of(0..40, 0)));
        assert_eq!(
            &with[..plain.len()],
            &plain[..],
            "C comes after what 5af0277b wrote"
        );
        assert_eq!(with[plain.len()], CLIENTS_TAG);
        assert_eq!(clients_of(&with).unwrap().estimate(), est(0..40));
        // What reads back is Counts: encoding it again drops the set, and so does merging.
        let back = decode(&with).unwrap();
        assert_eq!(encode(&back), encode(&decode(&plain).unwrap()));
        let mut sum = Counts::default();
        merge(&mut sum, &back);
        assert!(clients_of(&encode(&sum)).is_none());
    }

    // REQ: OBS-041 — a build that predates the section reads a row that has one exactly as it
    // read the row without: the same groups, slow count, bad answers, latency rows and flow
    // joints; a section a newer build adds after it is skipped by this one.
    #[test]
    fn obs_041_an_older_reader_stops_at_the_new_section() {
        let c = full_row();
        let plain = encode(&c);
        let with = encode_with_clients(&c, Some(&section_of(0..40, flags::PARTIAL)));
        let (_, tail_start, _) = decode_at(&with).unwrap();
        let old_with = old_decode_tail(&with[tail_start..]);
        assert_eq!(old_with, old_decode_tail(&plain[tail_start..]));
        assert!(old_with.2.is_some() && old_with.3.is_some() && old_with.4.is_some());
        // And this build reads the same sections, plus the set.
        let new = decode(&with).unwrap();
        assert_eq!(sections_of(&new), old_with);
        assert_eq!(new.total, c.total);
        // A newer build's section after ours: skipped, ours still found.
        let mut newer = with.clone();
        newer.extend_from_slice(b"Zjunk");
        assert_eq!(sections_of(&decode(&newer).unwrap()), old_with);
        assert_eq!(clients_of(&newer).unwrap().estimate(), est(0..40));
        // A row rewritten by splice keeps that newer section.
        let spliced = splice_clients(&newer, Some(&section_of(0..90, 0)));
        assert!(spliced.ends_with(b"Zjunk"));
        assert_eq!(clients_of(&spliced).unwrap().estimate(), est(0..90));
        assert_eq!(
            splice_clients(&newer, None),
            [&plain[..], &b"Zjunk"[..]].concat()
        );
    }

    // REQ: OBS-041 — a damaged section ends the reading and keeps what came before it; a section
    // that is the right size but whose set is invalid is not read at all by `decode`.
    #[test]
    fn obs_041_a_damaged_section_keeps_what_came_before() {
        let c = full_row();
        let plain = encode(&c);
        let good = encode_with_clients(&c, Some(&section_of(0..40, 0)));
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
        let mut row = plain.clone();
        row.push(CLIENTS_TAG);
        row.extend_from_slice(&hostile_section());
        row.extend_from_slice(b"Zjunk");
        assert_eq!(sections_of(&decode(&row).unwrap()), base);
        assert!(
            clients_of(&row).is_none(),
            "the set is refused when it is asked for"
        );
        assert_eq!(
            splice_clients(&row, None),
            [&plain[..], &b"Zjunk"[..]].concat()
        );
    }

    fn slot_minute(slot: u64, minute: u64) -> u64 {
        H0 + slot * 300 + minute * 60
    }

    fn est_of(s: &StoredSet) -> u32 {
        s.estimate()
    }

    // REQ: OBS-041 — a set reaches its slot's last stored minute row whatever the writer is
    // flushing: a quiet slot with rows only in its first two minutes, closed minutes later, ends
    // with exactly one set, on its last row; a slot with no row has nowhere to put one.
    #[test]
    fn obs_041_a_set_is_attached_to_the_last_row_of_its_slot_even_when_it_is_old() {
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
        let sets = r.client_sets(Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!(sets.len(), 1, "exactly one set readable");
        assert_eq!(sets[0].0, slot_minute(0, 1), "on the slot's last row");
        assert_eq!(est_of(&sets[0].1), est(0..30));
        let rows = r.range(Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!(
            rows.iter().map(|(_, c)| c.total).collect::<Vec<_>>(),
            [5, 7, 2]
        );
        // Again (a retry): replaced, not doubled. Nothing in a slot without a row.
        assert!(
            r.put_client_set(slot_minute(0, 4), &section_of(0..31, 0))
                .unwrap()
        );
        let sets = r.client_sets(Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!((sets.len(), est_of(&sets[0].1)), (1, est(0..31)));
        assert!(
            !r.put_client_set(slot_minute(1, 0), &section_of(0..30, 0))
                .unwrap()
        );
        // What isn't a set of clients is refused: a count, junk.
        let count = clients::count_section(1, 0, 9);
        assert!(!r.put_client_set(slot_minute(0, 0), &count).unwrap());
        assert!(!r.put_client_set(slot_minute(0, 0), &[1, 2, 3]).unwrap());
        assert_eq!(
            r.client_sets(Level::Minute, H0, H0 + 3600).unwrap().len(),
            1
        );
    }

    // REQ: OBS-041 — a slot whose only row is in its first minute, closed 310 s after it began (the
    // writer has flushed the minutes since, none of them in this slot): one set, readable, on that
    // row, and the hour counts it.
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
        let sets = r.client_sets(Level::Minute, H0, H0 + 3600).unwrap();
        assert_eq!(sets.len(), 1, "exactly one set readable");
        assert_eq!((sets[0].0, est_of(&sets[0].1)), (first, est(0..25)));
        let hour = r.client_sets(Level::Hour, H0, H0 + 3600).unwrap();
        assert_eq!(
            est_of(&hour[0].1),
            est(0..25),
            "the one slot's set; the next has none yet"
        );
        assert_eq!(hour[0].1.flags & flags::OR_MORE, flags::OR_MORE);
    }

    // REQ: OBS-041 — the writer re-flushes the last minutes: a row rewritten with new counts keeps
    // the set it has.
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
        let sets = r.client_sets(Level::Minute, H0, H0 + 300).unwrap();
        assert_eq!(sets.len(), 1);
        assert_eq!(
            (est_of(&sets[0].1), sets[0].1.flags),
            (est(0..50), flags::LOSSY),
            "the same set"
        );
        // And its hour still counts it.
        let hour = r.client_sets(Level::Hour, H0, H0 + 3600).unwrap();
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
        let tail = |level: Level, from: u64, to: u64| r.client_sets(level, from, to).unwrap();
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
            r.client_sets(Level::Hour, H0, H0 + 3600)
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
        let conn = r.conn();
        let blob: Vec<u8> = conn
            .query_row(
                "SELECT data FROM rollup_minute WHERE start = ?1",
                [sql(slot_minute(1, 1))],
                |x| x.get(0),
            )
            .unwrap();
        let damaged = encode_with_clients(&decode(&blob).unwrap(), Some(&hostile_section()));
        conn.execute(
            "UPDATE rollup_minute SET data = ?2 WHERE start = ?1",
            params![sql(slot_minute(1, 1)), damaged],
        )
        .unwrap();
        drop(conn);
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
            lone.client_sets(Level::Hour, H0, H0 + 3600)
                .unwrap()
                .is_empty(),
            "no set in the hour, no count"
        );
        assert!(
            lone.client_sets(Level::Day, H0, H0 + 86_400)
                .unwrap()
                .is_empty(),
            "no count in the day"
        );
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
        let held = r.client_sets(Level::Minute, H0, H0 + 300).unwrap();
        assert_eq!(held.len(), 1);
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
            there
                .client_sets(Level::Minute, 0, u64::MAX / 2)
                .unwrap()
                .is_empty(),
            "the receiver holds no set"
        );
        assert_eq!(there.shipped_range(0, u64::MAX / 2, &[]).unwrap().len(), 1);
    }

    fn full_row_decoded() -> Counts {
        decode(&encode(&full_row())).unwrap()
    }

    // REQ: OBS-041 — retention takes a set with its row: minute rows go after 7 days, and with
    // them the sketches; the hour rows keep their counts.
    #[test]
    fn obs_041_the_purge_removes_the_section_with_its_row() {
        let r = Rollups::in_memory().unwrap();
        r.put_minutes(&[(slot_minute(0, 1), counts(3, 0))]).unwrap();
        assert!(
            r.put_client_set(slot_minute(0, 1), &section_of(0..30, 0))
                .unwrap()
        );
        r.purge(H0 + 6 * 86_400).unwrap();
        assert_eq!(r.client_sets(Level::Minute, H0, H0 + 300).unwrap().len(), 1);
        r.purge(H0 + 8 * 86_400).unwrap();
        assert!(
            r.client_sets(Level::Minute, 0, u64::MAX / 2)
                .unwrap()
                .is_empty(),
            "the sketches went with their rows"
        );
        assert_eq!(
            r.client_sets(Level::Hour, 0, u64::MAX / 2).unwrap().len(),
            1
        );
        assert_eq!(r.client_sets(Level::Day, 0, u64::MAX / 2).unwrap().len(), 1);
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
        for level in [Level::Minute, Level::Hour, Level::Day] {
            let sets = r.client_sets(level, 0, u64::MAX / 2).unwrap();
            let rows = r.range(level, 0, u64::MAX / 2).unwrap();
            let best = sets.iter().map(|(_, s)| s.estimate()).max().unwrap_or(0);
            eprintln!(
                "obs_041 sets: {level:?}: {} rows, {} with a set, the largest says {best}",
                rows.len(),
                sets.len()
            );
        }
    }

    // REQ: OBS-041 — NUMBERS for the footprint, not a gate: how much a week of sets adds to the
    // database at 30, 100 and 1,000 clients a slot, on a week of full minute rows (every section a
    // row can hold): the file after a checkpoint, and the pages in use (the file keeps free pages
    // that a later write fills, so a small growth can show as none in its length).
    #[test]
    #[ignore = "numbers for the benchmark: run with --ignored --nocapture"]
    fn obs_041_a_week_of_sets_grows_the_database_by() {
        let size = |r: &Rollups, path: &std::path::Path| -> (u64, u64) {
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
        let week = |n: Option<u32>| -> (u64, u64) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rollups.db");
            let r = Rollups::open(&path).unwrap();
            let row = full_row();
            for day in 0..7u64 {
                let rows: Vec<(u64, Counts)> = (0..1440u64)
                    .map(|m| (H0 + day * 86_400 + m * 60, row.clone()))
                    .collect();
                r.put_minutes(&rows).unwrap();
            }
            if let Some(n) = n {
                for slot in 0..7 * 288u64 {
                    let first = u32::try_from(slot % 50).unwrap() * 7;
                    let set = section_of(first..first + n, 0);
                    assert!(r.put_client_set(H0 + slot * 300 + 240, &set).unwrap());
                }
            }
            size(&r, &path)
        };
        let mib = |b: u64| f64::from(u32::try_from(b).unwrap()) / 1_048_576.0;
        let (base_file, base_used) = week(None);
        eprintln!(
            "obs_041 growth: a week of full minute rows with no sets: file {:.2} MiB, pages in use {:.2} MiB",
            mib(base_file),
            mib(base_used)
        );
        for n in [30u32, 100, 300, 1_000] {
            let (file, used) = week(Some(n));
            let raw = 2016 * u64::try_from(section_of(0..n, 0).len() + 1).unwrap();
            eprintln!(
                "obs_041 growth: a week of sets of {n} clients a slot: the sections are {:.2} MiB, the file grew by {:.2} MiB, the pages in use by {:.2} MiB",
                mib(raw),
                mib(file.saturating_sub(base_file)),
                mib(used.saturating_sub(base_used))
            );
        }
    }
}
