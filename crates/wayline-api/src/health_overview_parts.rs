//! REQ: OBS-040, CLU-002, CLU-004 (ADR-225) — each node's part of the overview, as it crosses
//! the cluster channel (the read `monitoring_parts`), and how a node makes its own from what it
//! already keeps.
//!
//! A part is what the node has already summed into the overview's buckets: counts per bucket, a
//! latency histogram per bucket, per-upstream counts, its last minutes, its own health reasons
//! and change markers, and what it hears from its peers. Never time buckets or raw counts: a
//! part for 7 days at every cap is well under 256 KiB (`obs_045_a_part_at_the_caps_is_small`).
//! Every list has a cap, applied again to a part that arrives ([`OverviewPart::bounded`]).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{CodedParam, MAX_BUCKETS, Plan, Range};
use crate::model::{Annotation, HealthReason, TimeBucket};

/// Latency buckets of a histogram: the 16 bounds of `wayline_query_duration_seconds` and the
/// overflow.
pub const LAT_BUCKETS: usize = 17;
/// The most upstreams a part carries (the rest are summed into `other`).
pub const PART_UPSTREAMS: usize = 32;
/// Of those, the busiest that carry their answers per bucket (the rest carry their totals only:
/// on the chart of answers by upstream they show in their row, not per bucket).
pub const PART_UPSTREAM_SERIES: usize = 8;
/// The most groups an upstream lists.
pub const PART_GROUPS: usize = 8;
/// The most peers a part reports.
pub const PART_PEERS: usize = 64;
/// The most change markers a part carries, newest first.
pub const PART_MARKERS: usize = 50;
/// The most health reasons a part carries (the most serious first), and parameters per reason.
pub const PART_REASONS: usize = 48;
pub const PART_PARAMS: usize = 4;
/// The longest sentence kept from a part, in characters (a reason's summary, a sync error, a
/// link): the length a note may have.
pub const PART_TEXT: usize = 200;
/// The longest name kept from a part, in characters (an upstream, a group, a node, a parameter).
pub const PART_NAME: usize = 64;
/// The most bytes a part takes as JSON, whatever its texts hold (a character can take 4 bytes,
/// and a control character 6 once escaped): what a node sends, and what is kept of a peer's.
pub const PART_BYTES: usize = 256 * 1024;
/// REQ: OBS-041 (ADR-227) — policy cap for base64 client sets inside one part (JSON bytes),
/// keeping the newest slots first; `PART_BYTES` remains the hard bound and sets thin first.
pub const PART_CLIENT_BYTES: usize = 48 * 1024;
/// REQ: OBS-041 — the most client-count entries a part carries (24 h of 5-minute slots = 288;
/// 7 d of hours = 168).
pub const PART_CLIENT_SLOTS: usize = 288;
/// REQ: OBS-041 — maximum base64 length of one valid encoded client set section (773 bytes ->
/// 1,032 base64 characters).
pub const MAX_CLIENT_SET_B64: usize = 1_032;
/// Minutes of SLO counts a part carries (6 hours: the longest burn window read from minutes).
pub const SLO_MINUTES: usize = 360;
/// The window the signals judge: OBS-015's last 5 minutes.
pub const RECENT_S: u64 = 300;
/// How far past now (beyond its last bucket) a peer's plan may end: the asking node's clock
/// may run ahead of this one's by a little (heartbeats measure the offset).
pub const PLAN_CLOCK_SLACK_S: u64 = 60;

/// What each node is asked for its part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartQuery {
    pub plan: Plan,
    /// The series over the range (`detail=full`); a summary needs only the last minutes.
    pub series: bool,
}

impl PartQuery {
    /// REQ: CLU-004 (ADR-225) — what a node answers for a peer: only a plan the overview makes:
    /// one of its four ranges (a minute a bucket over an hour, 5 minutes over 6 or 24 hours, an
    /// hour over 7 days; at most [`MAX_BUCKETS`] buckets), ending at most one bucket, and a
    /// minute of clock difference, after now. Anything else is refused before a row is read, so
    /// a peer can't ask for 7 days of minute rows.
    pub fn check(&self, now_s: u64) -> Result<(), String> {
        let p = &self.plan;
        if p.to_s < p.from_s {
            return Err("the range ends before it starts".into());
        }
        let span = p.to_s - p.from_s;
        if !Range::ALL
            .iter()
            .any(|r| r.step_seconds() == p.step_s && r.seconds() == span)
        {
            return Err(format!(
                "buckets of {} s over {span} s aren't a plan the overview makes",
                p.step_s
            ));
        }
        // Belt and braces: the four ranges bound the count already; this guards the division.
        if span / p.step_s > MAX_BUCKETS as u64 {
            return Err(format!("more than {MAX_BUCKETS} buckets"));
        }
        if p.to_s > now_s.saturating_add(p.step_s + PLAN_CLOCK_SLACK_S) {
            return Err("the range ends after now".into());
        }
        Ok(())
    }
}

/// REQ: OBS-040 — one node's part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverviewPart {
    pub node_id: String,
    pub version: String,
    /// The query log's privacy level on the node.
    pub privacy: u8,
    /// Client addresses look masked on the node.
    pub masked: bool,
    /// Per bucket of the plan (empty without `series`).
    pub series: PartSeries,
    /// Its upstreams by name, busiest first (at most [`PART_UPSTREAMS`]).
    pub upstreams: Vec<PartUpstream>,
    /// The last 5 minutes.
    pub recent: PartRecent,
    /// The last 6 hours of minutes for the SLO burn rates: `[start, responses, servfail,
    /// answered, slow]`.
    pub slo_minutes: Vec<[u64; 5]>,
    /// Its own OBS-015 reasons.
    pub reasons: Vec<HealthReason>,
    /// Its own change markers in the range, newest first.
    pub markers: Vec<Annotation>,
    /// Restarts after an unclean stop in the last hour, from its own markers.
    pub unclean_restarts_1h: u32,
    /// What it says about itself.
    pub me: SelfReport,
    /// What its heartbeats say about its peers.
    pub peers: Vec<PeerReport>,
    pub checks: PartChecks,
    /// REQ: OBS-041 (ADR-225, ADR-227) — this node's distinct-clients counts and (for cluster
    /// merges over ranges up to 24 h) keyed sketches per 5-minute slot, or hour counts for 7 d.
    /// Absent at privacy level 2 and above, on older builds, and on shipped parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clients: Option<PartClients>,
}

/// REQ: OBS-041 (ADR-227) — query parameters for [`crate::Backend::client_sets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientSetsQuery {
    /// `Step::Minute` for 5-minute slots (1 h, 6 h, 24 h); `Step::Hour` for hour counts (7 d).
    pub step: crate::model::Step,
    pub from_s: u64,
    pub to_s: u64,
    /// Include base64 sketches per slot (true for cluster `detail=full` up to 24 h; false for
    /// standalone, `detail=summary`, and 7 d).
    pub series_sets: bool,
    /// Include a base64 sketch in `last` (true for cluster nodes; false for standalone).
    pub last_set: bool,
}

/// REQ: OBS-041 (ADR-227) — one node's distinct-clients data in its overview part.
///
/// Parallel arrays keep the JSON compact (~3 KiB for 288 count-only slots). For ranges up to
/// 24 hours (`step_s = 300`), entry `i` is the 5-minute slot at `first_slot_s + i * 300`; for
/// 7 days (`step_s = 3600`), entry `i` is the hour count at `first_slot_s + i * 3600` (never a
/// sketch).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PartClients {
    /// Entry width in seconds: `300` (5-minute slots) or `3600` (hours).
    pub step_s: u64,
    /// Start of entry 0 (Unix seconds, aligned to `step_s`).
    pub first_slot_s: u64,
    /// Estimated distinct clients per entry (clamped to 4,096); `0` where `st[i] == 0`.
    pub n: Vec<u32>,
    /// Per-entry state: `0` = none recorded, `1` = recorded (not a lower bound), `2` = lower
    /// bound (`partial`, `capped`, `lossy`, `or_more`).
    pub st: Vec<u8>,
    /// Slot flags per entry (bitmask from `wayline_telemetry::clients::flags`; bit 1 = `CAPPED`
    /// drives `signals.clients.saturated` even when sets are count-only or thinned).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<u8>,
    /// Base64-encoded client sections (`ver | kind | kid | flags | body`, at most
    /// [`MAX_CLIENT_SET_B64`] chars each) for entries that carry a sketch, `""` otherwise. Empty
    /// for standalone nodes, `detail=summary`, and 7-day reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sets: Vec<String>,
    /// True when sketches were dropped to stay within the part budget (counts stay).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thinned: bool,
    /// The newest closed 5-minute slot this node has (for `signals.clients.active`, including on
    /// 7-day reads and `detail=summary`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<LastClientSlot>,
    /// Why this node recorded no sets (e.g. `"no_key"` when no privacy key is available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// REQ: OBS-041 (ADR-227) — the newest closed 5-minute slot on one node, for
/// `signals.clients.active`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastClientSlot {
    /// Start of the 5-minute slot (Unix seconds, multiple of 300).
    pub slot_s: u64,
    /// Estimated distinct clients (clamped to 4,096).
    pub n: u32,
    /// Slot flags (`wayline_telemetry::clients::flags`).
    pub flags: u8,
    /// Base64-encoded section for cross-node union of the newest closed slot (empty on
    /// standalone nodes or when thinned).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub set: String,
}

impl PartClients {
    /// REQ: OBS-041, CLU-004 (ADR-227) — validates alignment, truncates arrays to the plan cap,
    /// clamps every count to 4,096, masks unknown flag bits, refuses oversized base64 strings,
    /// drops sketches on 7-day hour reads, and caps remaining sketches at [`PART_CLIENT_BYTES`]
    /// keeping the newest slots. Returns `None` when `step_s` or `first_slot_s` is invalid.
    #[must_use]
    pub fn bounded(self) -> Option<Self> {
        self.bounded_at(None)
    }

    /// REQ: OBS-041, CLU-004 (ADR-227) — [`Self::bounded`] with a wall-clock bound: drops
    /// `last` when `last.slot_s` lies more than one 5-minute slot after `now_s`, preventing a
    /// peer from steering `signals.clients.active` with a future slot timestamp.
    #[must_use]
    pub fn bounded_at(mut self, now_s: Option<u64>) -> Option<Self> {
        if (self.step_s != 300 && self.step_s != 3600)
            || !self.first_slot_s.is_multiple_of(self.step_s)
        {
            return None;
        }
        let max_clients = u32::try_from(wayline_telemetry::clients::MAX_CLIENTS).unwrap_or(4_096);
        let known_flags = wayline_telemetry::clients::flags::KNOWN;
        let cap = if self.step_s == 3600 {
            168
        } else {
            PART_CLIENT_SLOTS
        };
        self.n.truncate(cap);
        self.st.truncate(cap);
        self.flags.truncate(cap);
        self.sets.truncate(cap);
        for v in &mut self.n {
            *v = (*v).min(max_clients);
        }
        for (i, st) in self.st.iter_mut().enumerate() {
            if *st > 2 {
                *st = if self.n.get(i).copied().unwrap_or(0) > 0 {
                    2
                } else {
                    0
                };
            }
        }
        for f in &mut self.flags {
            *f &= known_flags;
        }
        if self.step_s == 3600 {
            self.sets.clear();
        } else {
            for s in &mut self.sets {
                if s.len() > MAX_CLIENT_SET_B64 {
                    s.clear();
                    self.thinned = true;
                }
            }
            let mut used = 0usize;
            for s in self.sets.iter_mut().rev() {
                if s.is_empty() {
                    continue;
                }
                let cost = s.len() + 3;
                if used + cost <= PART_CLIENT_BYTES {
                    used += cost;
                } else {
                    s.clear();
                    self.thinned = true;
                }
            }
            if self.sets.iter().all(String::is_empty) {
                self.sets.clear();
            }
        }
        if let Some(last) = &mut self.last {
            let too_future = now_s.is_some_and(|now| last.slot_s > now.saturating_add(300));
            if last.slot_s % 300 != 0 || too_future {
                self.last = None;
            } else {
                last.n = last.n.min(max_clients);
                last.flags &= known_flags;
                if last.set.len() > MAX_CLIENT_SET_B64 {
                    last.set.clear();
                    self.thinned = true;
                }
            }
        }
        self.why = self.why.as_deref().map(name);
        Some(self)
    }
}

/// Counts per bucket of the plan, one entry per bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PartSeries {
    /// Answers; `None` where the node has no data for the bucket.
    pub answers: Vec<Option<u64>>,
    /// Queries (OBS-015's denominator: answers and those dropped or held back by a drill).
    pub queries: Vec<u64>,
    pub servfail: Vec<u64>,
    pub stale: Vec<u64>,
    /// SERVFAIL answers an upstream gave and that were passed on, and this resolver's own.
    pub servfail_upstream: Vec<u64>,
    pub servfail_resolver: Vec<u64>,
    /// Answers per latency bucket ([`LAT_BUCKETS`] counts; empty without answers).
    pub hist: Vec<Vec<u64>>,
}

/// One upstream on one node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PartUpstream {
    pub name: String,
    pub transport: String,
    pub groups: Vec<String>,
    /// `closed`, `half_open`, or `open` (empty when it isn't configured).
    pub breaker: String,
    /// It is configured on the node (false: it answered in the range and was removed since).
    pub configured: bool,
    /// The quietest upstreams past the cap, summed: not one upstream (its name is `other`).
    pub folded: bool,
    /// Answers it was asked for, per bucket (empty when not sent: without `series`, or past
    /// the [`PART_UPSTREAM_SERIES`] busiest).
    pub answers: Vec<u64>,
    /// Over the range: answers it was asked for, those that were SERVFAIL, and the latency of
    /// the answers it gave.
    pub total: u64,
    pub servfail: u64,
    pub hist: Vec<u64>,
}

/// The last 5 minutes on one node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PartRecent {
    /// Queries (OBS-015's denominator), answers (queries less those not answered), SERVFAIL,
    /// served stale, slower than the latency objective.
    pub queries: u64,
    pub answered: u64,
    pub servfail: u64,
    pub stale: u64,
    pub slow: u64,
    pub hist: Vec<u64>,
}

/// What a node says about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SelfReport {
    /// Its DNS listeners are bound and it isn't shutting down.
    pub ready: bool,
    /// One of its listener probes fails.
    pub probe_failing: bool,
    pub answers_last_minute: Option<u64>,
    /// Its last attempt to take the primary's configuration failed (cluster replicas).
    pub sync_error: Option<String>,
}

/// What a node's heartbeats from one peer say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerReport {
    pub node_id: String,
    /// Heard from within the last three heartbeats (15 s).
    pub up: bool,
    pub seen_ago_seconds: u64,
    pub ready: bool,
    pub probe_failing: bool,
    pub answers_last_minute: u64,
    pub sync_error: Option<String>,
}

/// What a node knows for the supporting checks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PartChecks {
    /// The listener (or web UI) certificate closest to expiry: days left (negative: expired).
    pub cert_days_left: Option<i64>,
    /// Its cluster certificate.
    pub cluster_cert_days_left: Option<i64>,
    pub disk_used_pct: Option<f64>,
    /// History store errors since start: open, write, read.
    pub rollup_errors: [u64; 3],
    /// Listener probes, and those failing.
    pub probes: u32,
    pub probes_failing: u32,
    pub filter_snapshot: Option<u64>,
    /// Alerts, where they are evaluated (the primary, or a standalone node).
    pub alerts: Option<AlertsBrief>,
    /// Query events the analytics dropped since start (a ring was full: the counters never drop).
    pub telemetry_dropped: u64,
}

/// The alerts in brief: counts only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertsBrief {
    pub firing: u32,
    pub destinations: u32,
    /// Destinations whose last delivery failed.
    pub failing: u32,
}

/// At most `n` characters of `s`: a note of 200 characters comes out whole in any script. How
/// many bytes that takes is [`OverviewPart::within`]'s to hold, not this cut's.
fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn name(s: &str) -> String {
    cut(s, PART_NAME)
}

fn sentence(s: &str) -> String {
    cut(s, PART_TEXT)
}

impl OverviewPart {
    /// REQ: CLU-004, CLU-002 (ADR-225) — the part with every list cut to its cap, every series to
    /// `buckets`, every text to its length in characters (a marker's link longer than
    /// [`super::links::MAX_LINK`] is left out, not cut), and the change markers to the fields the
    /// overview uses; then at most [`PART_BYTES`] as JSON. What this node sends, and what it
    /// keeps from a peer (never trusted to be small).
    #[must_use]
    pub fn bounded(self, buckets: usize) -> Self {
        self.bounded_inner(buckets, None)
    }

    /// REQ: CLU-004, OBS-041 (ADR-225, ADR-227) — [`Self::bounded`] with the receiver's clock
    /// `now_s` so peer `clients.last.slot_s` is bounded to at most `now_s + 300`.
    #[must_use]
    pub fn bounded_at(self, buckets: usize, now_s: u64) -> Self {
        self.bounded_inner(buckets, Some(now_s))
    }

    fn bounded_inner(mut self, buckets: usize, now_s: Option<u64>) -> Self {
        let s = &mut self.series;
        s.answers.truncate(buckets);
        s.queries.truncate(buckets);
        s.servfail.truncate(buckets);
        s.stale.truncate(buckets);
        s.servfail_upstream.truncate(buckets);
        s.servfail_resolver.truncate(buckets);
        s.hist.truncate(buckets);
        for h in &mut s.hist {
            h.truncate(LAT_BUCKETS);
        }
        self.node_id = name(&self.node_id);
        self.version = name(&self.version);
        self.upstreams
            .sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
        self.upstreams.truncate(PART_UPSTREAMS);
        for (k, u) in self.upstreams.iter_mut().enumerate() {
            u.name = name(&u.name);
            u.transport = name(&u.transport);
            u.breaker = name(&u.breaker);
            if k < PART_UPSTREAM_SERIES {
                u.answers.truncate(buckets);
            } else {
                u.answers.clear();
            }
            u.hist.truncate(LAT_BUCKETS);
            u.groups.truncate(PART_GROUPS);
            for g in &mut u.groups {
                *g = name(g);
            }
        }
        self.recent.hist.truncate(LAT_BUCKETS);
        if self.slo_minutes.len() > SLO_MINUTES {
            self.slo_minutes
                .drain(..self.slo_minutes.len() - SLO_MINUTES);
        }
        // The most serious first, so a cut never changes the level.
        self.reasons.sort_by_key(|r| u8::from(r.level != "severe"));
        self.reasons.truncate(PART_REASONS);
        for r in &mut self.reasons {
            r.level = name(&r.level);
            r.code = name(&r.code);
            r.summary = sentence(&r.summary);
            r.node = r.node.as_deref().map(name);
            r.link = r.link.as_deref().map(name);
            let kept: BTreeMap<String, CodedParam> = std::mem::take(&mut r.params)
                .into_iter()
                .take(PART_PARAMS)
                .map(|(k, v)| {
                    let v = match v {
                        CodedParam::Text(t) => CodedParam::Text(name(&t)),
                        other => other,
                    };
                    (name(&k), v)
                })
                .collect();
            r.params = kept;
        }
        self.markers.truncate(PART_MARKERS);
        self.markers = std::mem::take(&mut self.markers)
            .into_iter()
            .map(|a| Annotation {
                t: name(&a.t),
                t_unix_ms: a.t_unix_ms,
                kind: name(&a.kind),
                summary: cut(&a.summary, crate::annotations_api::MAX_TEXT),
                seq: a.seq,
                source: a.source.as_deref().map(name),
                version: a.version.as_deref().map(name),
                unclean_shutdown: a.unclean_shutdown,
                rules_delta: a.rules_delta,
                stage: a.stage.as_deref().map(name),
                upstream: a.upstream.as_deref().map(name),
                state: a.state.as_deref().map(name),
                // A link is kept whole or not at all: a cut one would open another page.
                href: a
                    .href
                    .filter(|h| h.chars().count() <= super::links::MAX_LINK),
                ..Annotation::default()
            })
            .collect();
        self.peers.truncate(PART_PEERS);
        for p in &mut self.peers {
            p.node_id = name(&p.node_id);
            p.sync_error = p.sync_error.as_deref().map(sentence);
        }
        self.me.sync_error = self.me.sync_error.as_deref().map(sentence);
        self.clients = self.clients.take().and_then(|c| c.bounded_at(now_s));
        self.within(PART_BYTES);
        self
    }

    /// REQ: OBS-041 (ADR-227) — drops half the remaining client sketches (keeping the newest
    /// slots), then the `last` sketch, while leaving counts intact. Returns `true` when at least
    /// one sketch was removed.
    fn thin_client_sets(&mut self) -> bool {
        let Some(c) = &mut self.clients else {
            return false;
        };
        let kept = c.sets.iter().filter(|s| !s.is_empty()).count();
        if kept > 0 {
            let keep = kept / 2;
            if keep == 0 {
                c.sets.clear();
            } else {
                let mut seen = 0usize;
                for s in c.sets.iter_mut().rev() {
                    if s.is_empty() {
                        continue;
                    }
                    if seen < keep {
                        seen += 1;
                    } else {
                        s.clear();
                    }
                }
            }
            c.thinned = true;
            return true;
        }
        if let Some(last) = &mut c.last
            && !last.set.is_empty()
        {
            last.set.clear();
            c.thinned = true;
            return true;
        }
        false
    }

    /// REQ: CLU-004, OBS-041 (ADR-225, ADR-227) — at most `budget` bytes as JSON (the hard byte
    /// bound; [`PART_CLIENT_BYTES`] is a 48 KiB policy cap on client sketches applied first in
    /// [`PartClients::bounded`]). When a part still exceeds `budget`, client sketches thin first
    /// (keeping the counts), before anything with a health level: then the oldest markers, the
    /// least serious reasons (the most serious stays, so the level doesn't change), the peers,
    /// the upstreams' answers per bucket, and the quietest upstreams, each by halves.
    fn within(&mut self, budget: usize) {
        let size = |p: &Self| serde_json::to_vec(p).map_or(usize::MAX, |v| v.len());
        while size(self) > budget {
            if self.thin_client_sets() {
                continue;
            }
            if !self.markers.is_empty() {
                self.markers.truncate(self.markers.len() / 2);
            } else if self.reasons.len() > 1 {
                self.reasons.truncate((self.reasons.len() / 2).max(1));
            } else if !self.peers.is_empty() {
                self.peers.truncate(self.peers.len() / 2);
            } else if self.upstreams.iter().any(|u| !u.answers.is_empty()) {
                for u in &mut self.upstreams {
                    u.answers.clear();
                }
            } else if !self.upstreams.is_empty() {
                self.upstreams.truncate(self.upstreams.len() / 2);
            } else {
                break;
            }
        }
    }
}

/// Answers in a bucket: queries less those dropped or held back by a drill.
fn answered(b: &TimeBucket) -> u64 {
    let st = |k: &str| u64::from(b.by_status.get(k).copied().unwrap_or(0));
    u64::from(b.total).saturating_sub(st("dropped") + st("drilled"))
}

/// The bucket's answers per latency bucket, every path together (the `upstream:` rows count the
/// same answers again).
fn path_hist(b: &TimeBucket) -> Option<Vec<u64>> {
    let mut h = vec![0u64; LAT_BUCKETS];
    let mut any = false;
    for (_, row) in b
        .latency_hist
        .iter()
        .filter(|(k, _)| !k.starts_with("upstream:"))
    {
        for (x, n) in h.iter_mut().zip(row) {
            *x += u64::from(*n);
            any |= *n > 0;
        }
    }
    any.then_some(h)
}

fn add_hist(into: &mut Vec<u64>, h: &[u64]) {
    if into.len() < LAT_BUCKETS {
        into.resize(LAT_BUCKETS, 0);
    }
    for (x, n) in into.iter_mut().zip(h) {
        *x += n;
    }
}

/// `su:<status>/<upstream>` → the upstream (statuses never hold a `/`).
fn su_upstream(key: &str) -> Option<&str> {
    key.strip_prefix("su:")?.split_once('/').map(|(_, u)| u)
}

/// `ur:<upstream>/SERVFAIL` → the upstream.
fn ur_servfail(key: &str) -> Option<&str> {
    key.strip_prefix("ur:")?
        .rsplit_once('/')
        .filter(|(_, rc)| *rc == "SERVFAIL")
        .map(|(u, _)| u)
}

/// What an upstream's URL scheme says about its transport (the address is never kept).
pub fn transport_of(endpoint: &str) -> &'static str {
    match endpoint.split_once("://").map(|(s, _)| s) {
        Some("udp") => "udp",
        Some("tcp") => "tcp",
        Some("tls") => "dot",
        Some("https") => "doh",
        Some("h3") => "doh3",
        Some("quic") => "doq",
        // An upstream's endpoint shows as `dnscrypt://…`; a stamp is `sdns://…`.
        Some("dnscrypt" | "sdns") => "dnscrypt",
        Some("recursive") => "recursive",
        Some("unix") => "unix",
        Some("exec") => "exec",
        _ => "other",
    }
}

/// REQ: OBS-040 — a node's own series from its time buckets: summed into the plan's buckets (each
/// node sums its own; the buckets never cross the network), with its upstreams' answers.
pub fn part_series(buckets: &[TimeBucket], plan: &Plan) -> (PartSeries, Vec<PartUpstream>) {
    let n = plan.buckets();
    let mut s = PartSeries {
        answers: vec![None; n],
        queries: vec![0; n],
        servfail: vec![0; n],
        stale: vec![0; n],
        servfail_upstream: vec![0; n],
        servfail_resolver: vec![0; n],
        hist: vec![Vec::new(); n],
    };
    let mut ups: BTreeMap<String, PartUpstream> = BTreeMap::new();
    for b in buckets {
        let Some(i) = plan.index(b.start_unix_seconds) else {
            continue;
        };
        let got = |m: &BTreeMap<String, u32>, k: &str| u64::from(m.get(k).copied().unwrap_or(0));
        s.answers[i] = Some(s.answers[i].unwrap_or(0) + answered(b));
        s.queries[i] += u64::from(b.total);
        s.servfail[i] += got(&b.by_rcode, "SERVFAIL");
        s.stale[i] += got(&b.by_status, "stale");
        s.servfail_upstream[i] += got(&b.servfail_by_status, "forwarded");
        s.servfail_resolver[i] += got(&b.servfail_by_status, "servfail");
        if let Some(h) = path_hist(b) {
            add_hist(&mut s.hist[i], &h);
        }
        for (k, v) in &b.flow {
            if let Some(name) = su_upstream(k) {
                let u = ups.entry(name.to_owned()).or_default();
                if u.answers.len() < n {
                    u.answers.resize(n, 0);
                }
                u.answers[i] += u64::from(*v);
                u.total += u64::from(*v);
            } else if let Some(name) = ur_servfail(k) {
                ups.entry(name.to_owned()).or_default().servfail += u64::from(*v);
            }
        }
        for (k, row) in &b.latency_hist {
            if let Some(name) = k.strip_prefix("upstream:") {
                let h: Vec<u64> = row.iter().map(|x| u64::from(*x)).collect();
                add_hist(&mut ups.entry(name.to_owned()).or_default().hist, &h);
            }
        }
    }
    let ups = ups
        .into_iter()
        .map(|(name, mut u)| {
            u.name = name;
            u.answers.resize(n, 0);
            u
        })
        .collect();
    (s, ups)
}

/// REQ: CLU-004 (ADR-225) — at most `cap` upstreams, busiest first: the quietest past the cap
/// summed into one row named `other` and marked `folded` (so an upstream really named `other`
/// stays itself), benched when any of them is.
pub fn cap_upstreams(mut ups: Vec<PartUpstream>, cap: usize) -> Vec<PartUpstream> {
    ups.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    if ups.len() <= cap {
        return ups;
    }
    let rest = ups.split_off(cap.saturating_sub(1));
    let mut other = PartUpstream {
        name: "other".into(),
        transport: "other".into(),
        breaker: "closed".into(),
        folded: true,
        ..PartUpstream::default()
    };
    for u in rest {
        other.configured |= u.configured;
        if u.configured && u.breaker != "closed" {
            other.breaker = "open".into();
        }
        if other.answers.len() < u.answers.len() {
            other.answers.resize(u.answers.len(), 0);
        }
        for (x, v) in other.answers.iter_mut().zip(&u.answers) {
            *x += v;
        }
        other.total += u.total;
        other.servfail += u.servfail;
        add_hist(&mut other.hist, &u.hist);
    }
    ups.push(other);
    ups
}

/// REQ: OBS-040, OBS-015 — the last 5 minutes of `minutes` (minute buckets) before `now_s`.
pub fn part_recent(minutes: &[TimeBucket], now_s: u64) -> PartRecent {
    let from = now_s.saturating_sub(RECENT_S);
    let mut r = PartRecent::default();
    for b in minutes.iter().filter(|b| b.start_unix_seconds >= from) {
        let got = |m: &BTreeMap<String, u32>, k: &str| u64::from(m.get(k).copied().unwrap_or(0));
        r.queries += u64::from(b.total);
        r.answered += answered(b);
        r.servfail += got(&b.by_rcode, "SERVFAIL");
        r.stale += got(&b.by_status, "stale");
        r.slow += u64::from(b.slow);
        if let Some(h) = path_hist(b) {
            add_hist(&mut r.hist, &h);
        }
    }
    r
}

/// REQ: OBS-016 — the counts the SLO burn rates read, per minute of `minutes`: `[start,
/// responses, servfail, answered, slow]` (as [`crate::slo::tally`] counts them).
pub fn part_slo_minutes(minutes: &[TimeBucket]) -> Vec<[u64; 5]> {
    let mut out: Vec<[u64; 5]> = minutes
        .iter()
        .map(|b| {
            let responses: u64 = b.by_rcode.values().map(|n| u64::from(*n)).sum();
            // As `slo::tally` counts the latency objective: every query but the dropped ones.
            let dropped = u64::from(b.by_status.get("dropped").copied().unwrap_or(0));
            [
                b.start_unix_seconds,
                responses,
                u64::from(b.by_rcode.get("SERVFAIL").copied().unwrap_or(0)),
                u64::from(b.total).saturating_sub(dropped),
                u64::from(b.slow),
            ]
        })
        .collect();
    if out.len() > SLO_MINUTES {
        out.drain(..out.len() - SLO_MINUTES);
    }
    out
}

/// The minute buckets [`crate::slo::burning`] reads, from every part's SLO counts summed per
/// minute.
pub fn slo_buckets<'a>(parts: impl IntoIterator<Item = &'a OverviewPart>) -> Vec<TimeBucket> {
    let mut by: BTreeMap<u64, [u64; 4]> = BTreeMap::new();
    for p in parts {
        for m in &p.slo_minutes {
            let e = by.entry(m[0]).or_default();
            for (x, v) in e.iter_mut().zip(&m[1..]) {
                *x += v;
            }
        }
    }
    let u32_of = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    by.into_iter()
        .map(|(start, [responses, servfail, answered, slow])| {
            let mut b = TimeBucket {
                start_unix_seconds: start,
                total: u32_of(answered),
                slow: u32_of(slow),
                ..TimeBucket::default()
            };
            if servfail > 0 {
                b.by_rcode.insert("SERVFAIL".into(), u32_of(servfail));
            }
            let rest = responses.saturating_sub(servfail);
            if rest > 0 {
                b.by_rcode.insert("NOERROR".into(), u32_of(rest));
            }
            b
        })
        .collect()
}
