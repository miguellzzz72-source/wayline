//! REQ: OBS-041 (ADR-225, ADR-227) — decoding, validating, and merging distinct-clients sets
//! across overview parts.
//!
//! Each node sends either 5-minute slot sketches/counts (1 h, 6 h, 24 h) or hour counts (7 d),
//! plus its newest closed 5-minute slot (`last`). Sketches are grouped by `kid` per slot:
//! same-key sketches merge by register-wise maximum (never double-counting a device), while
//! groups under different keys or count-only nodes contribute as lower bounds (`max`,
//! `or_more = true`), never dropped and never reported as 0. Estimates are clamped to 4,096;
//! `or_more` and `saturated` come only from slot flags (`capped`, `partial`, `lossy`, `or_more`),
//! missing nodes/sets, thinned sets, mixed keys, or multi-node 7-day hours — never from
//! `estimate >= 4096`.

use std::collections::BTreeMap;

use base64::Engine as _;
use wayline_telemetry::clients::{MAX_CLIENTS, SetBody, Sketch, StoredSet, flags, parse_section};

use super::assemble::LabelledPart;
use super::parts::{MAX_CLIENT_SET_B64, PART_CLIENT_SLOTS, PartClients};
use super::{ClientsSignal, Coded, MissingNode, Plan, Range};

const MAX_CLIENTS_U32: u32 = 4_096;
const _: () = assert!(MAX_CLIENTS_U32 as usize == MAX_CLIENTS);
/// REQ: OBS-041 (ADR-227) — a `last` slot older than three 5-minute slots (15 minutes) is not
/// reported as `signals.clients.active` ("now").
const ACTIVE_MAX_AGE_S: u64 = 3 * 300;
/// REQ: OBS-041, CLU-004 — peer `last.slot_s` values more than one 5-minute slot ahead of `now_s`
/// are ignored so a peer cannot steer `active` with a future slot.
const LAST_FUTURE_SLACK_S: u64 = 300;

/// Encodes a client-set section (`ver | kind | kid | flags | body`) as standard base64.
pub fn encode_set(section: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(section)
}

/// REQ: OBS-041 — decodes and validates a base64 client-set sketch section from a peer part:
/// exact length, base64 length <= [`MAX_CLIENT_SET_B64`], valid version/kind/ranks/indexes, and
/// must hold a sketch (never `KIND_COUNT`). Never panics on any input.
pub fn decode_set(b64: &str) -> Option<StoredSet> {
    if b64.is_empty() || b64.len() > MAX_CLIENT_SET_B64 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    let stored = parse_section(&bytes)?;
    matches!(stored.body, SetBody::Sketch(_)).then_some(stored)
}

/// REQ: OBS-041, CLU-004 — counts non-empty client-set strings in a peer's [`PartClients`]
/// (bounded to [`PART_CLIENT_SLOTS`] plus `last`) that exceed [`MAX_CLIENT_SET_B64`] or fail
/// [`decode_set`], so the caller can count and log a misbehaving peer without panicking.
#[must_use]
pub fn count_invalid_sets(c: &PartClients) -> u64 {
    let mut invalid = 0u64;
    for s in c.sets.iter().take(PART_CLIENT_SLOTS) {
        if !s.is_empty() && decode_set(s).is_none() {
            invalid += 1;
        }
    }
    if let Some(last) = &c.last
        && !last.set.is_empty()
        && decode_set(&last.set).is_none()
    {
        invalid += 1;
    }
    invalid
}

/// Merged output of all parts' distinct-clients data for an overview.
pub(crate) struct ClientsMerged {
    pub(crate) series: Vec<Option<u64>>,
    pub(crate) or_more: Vec<bool>,
    pub(crate) signal: ClientsSignal,
}

#[derive(Debug, Default, Clone, Copy)]
struct SlotMerged {
    value: Option<u64>,
    or_more: bool,
    capped: bool,
    multi_lower_bound: bool,
}

/// Accumulator for merging one slot (5-minute slot, hour, or `last`) across parts.
#[derive(Default)]
struct SlotAcc {
    by_kid: BTreeMap<u16, Sketch>,
    sketches: usize,
    count_only: usize,
    count_only_max: u32,
    contributing: usize,
    or_more: bool,
    capped: bool,
    multi_lower_bound: bool,
}

impl SlotAcc {
    fn add_entry(&mut self, n: u32, st: u8, fl: u8, set_b64: Option<&str>, allow_sketch: bool) {
        let clamped_n = n.min(MAX_CLIENTS_U32);
        let fl = fl & flags::KNOWN;
        self.contributing += 1;
        if st == 2 || (fl & flags::LOWER_BOUND) != 0 {
            self.or_more = true;
        }
        if (fl & flags::CAPPED) != 0 {
            self.capped = true;
        }
        if allow_sketch && let Some(b64) = set_b64.filter(|s| !s.is_empty()) {
            if let Some(stored) = decode_set(b64) {
                let sfl = fl | stored.flags;
                if (sfl & flags::LOWER_BOUND) != 0 {
                    self.or_more = true;
                }
                if (sfl & flags::CAPPED) != 0 {
                    self.capped = true;
                }
                if let SetBody::Sketch(sk) = stored.body {
                    self.by_kid.entry(stored.kid).or_default().union(&sk);
                    self.sketches += 1;
                    return;
                }
            }
            // Peer sent a sketch string that failed validation: never panic, treat as lower bound.
            self.or_more = true;
        }
        self.count_only += 1;
        self.count_only_max = self.count_only_max.max(clamped_n);
    }

    fn finish(self, has_missing_nodes: bool) -> SlotMerged {
        if self.contributing == 0 {
            return SlotMerged::default();
        }
        let best_sketch = self
            .by_kid
            .values()
            .map(|s| s.estimate().min(MAX_CLIENTS_U32))
            .max()
            .unwrap_or(0);
        let mut or_more = self.or_more || has_missing_nodes;
        let mut multi_lower_bound = self.multi_lower_bound;
        let value = if self.contributing == 1 {
            if self.sketches == 1 {
                best_sketch
            } else {
                self.count_only_max
            }
        } else if self.count_only == 0 && self.by_kid.len() == 1 {
            // Every contributing node sent a valid sketch under the same key: exact union.
            best_sketch
        } else {
            // Multiple keys, count-only / thinned nodes, or 7-day hours: report max group as a
            // lower bound, never dropping any key group.
            or_more = true;
            multi_lower_bound = true;
            best_sketch.max(self.count_only_max)
        };
        SlotMerged {
            value: Some(u64::from(value.min(MAX_CLIENTS_U32))),
            or_more,
            capped: self.capped,
            multi_lower_bound,
        }
    }
}

/// Whether `p` recorded any answers in `[slot_s, slot_s + slot_step)` within `plan`.
fn has_answers_in_slot(p: &LabelledPart, slot_s: u64, slot_step: u64, plan: &Plan) -> bool {
    if p.part.series.answers.is_empty() {
        return false;
    }
    let step = plan.step_s.max(1);
    let mut t = slot_s;
    let end = slot_s.saturating_add(slot_step);
    while t < end {
        if let Some(b) = plan.index(t)
            && p.part
                .series
                .answers
                .get(b)
                .copied()
                .flatten()
                .is_some_and(|a| a > 0)
        {
            return true;
        }
        t = t.saturating_add(step);
    }
    false
}

/// Looks up slot `slot_s` inside `c` (matching `slot_step`).
fn slot_index(c: &PartClients, slot_s: u64, slot_step: u64) -> Option<usize> {
    if c.step_s != slot_step || slot_s < c.first_slot_s {
        return None;
    }
    let diff = slot_s - c.first_slot_s;
    if !diff.is_multiple_of(slot_step) {
        return None;
    }
    usize::try_from(diff / slot_step).ok()
}

fn merge_slot(
    parts: &[&LabelledPart],
    slot_s: u64,
    slot_step: u64,
    plan: &Plan,
    now_s: u64,
    has_missing_nodes: bool,
) -> SlotMerged {
    // Open 5-minute slot is never closed yet -> null.
    if slot_step == 300 && slot_s.saturating_add(300) > now_s {
        return SlotMerged::default();
    }
    let allow_sketch = slot_step == 300;
    let mut acc = SlotAcc::default();
    for p in parts {
        let answers = has_answers_in_slot(p, slot_s, slot_step, plan);
        let Some(c) = &p.part.clients else {
            if answers {
                acc.or_more = true;
            }
            continue;
        };
        let Some(idx) = slot_index(c, slot_s, slot_step) else {
            if answers {
                acc.or_more = true;
            }
            continue;
        };
        let st = c.st.get(idx).copied().unwrap_or(0);
        if st == 0 {
            if answers {
                acc.or_more = true;
            }
            continue;
        }
        let n = c.n.get(idx).copied().unwrap_or(0);
        let fl = c.flags.get(idx).copied().unwrap_or(0);
        let set_b64 = c.sets.get(idx).map(String::as_str);
        acc.add_entry(n, st, fl, set_b64, allow_sketch);
    }
    let mut merged = acc.finish(has_missing_nodes);
    // REQ: OBS-041 (ADR-227) — the open hour of a 7-day view is never presented as complete.
    if slot_step == 3600 && slot_s.saturating_add(3600) > now_s && merged.value.is_some() {
        merged.or_more = true;
    }
    merged
}

fn merge_last(
    parts: &[&LabelledPart],
    target_s: u64,
    plan: &Plan,
    has_missing_nodes: bool,
) -> SlotMerged {
    let mut acc = SlotAcc::default();
    for p in parts {
        // Safe direction: also treat a peer with answers in the last 5 minutes (`recent.answered`,
        // which includes the open slot and is present in `detail=summary` where `series` is empty)
        // as potentially having clients in the closing slot if it sent no `last` entry, erring
        // toward `or_more = true` rather than claiming an exact union.
        let recent_answers =
            p.part.recent.answered > 0 || has_answers_in_slot(p, target_s, 300, plan);
        let Some(c) = &p.part.clients else {
            if recent_answers {
                acc.or_more = true;
            }
            continue;
        };
        if let Some(last) = &c.last
            && last.slot_s == target_s
        {
            let st = if (last.flags & flags::LOWER_BOUND) != 0 {
                2
            } else {
                1
            };
            acc.add_entry(last.n, st, last.flags, Some(last.set.as_str()), true);
            continue;
        }
        if let Some(idx) = slot_index(c, target_s, 300) {
            let st = c.st.get(idx).copied().unwrap_or(0);
            if st != 0 {
                let n = c.n.get(idx).copied().unwrap_or(0);
                let fl = c.flags.get(idx).copied().unwrap_or(0);
                let set_b64 = c.sets.get(idx).map(String::as_str);
                acc.add_entry(n, st, fl, set_b64, true);
                continue;
            }
        }
        if recent_answers {
            acc.or_more = true;
        }
    }
    acc.finish(has_missing_nodes)
}

/// REQ: OBS-041 (ADR-225, ADR-227) — merges all parts' distinct-clients data into the overview
/// series and `ClientsSignal`.
#[allow(clippy::too_many_lines)] // privacy gate, series merge, active/peak/orMore, and note in order
pub(crate) fn assemble_clients(
    range: Range,
    plan: &Plan,
    now_s: u64,
    parts: &[&LabelledPart],
    missing: &[MissingNode],
) -> ClientsMerged {
    let n = plan.buckets();
    let window_seconds = if range == Range::Week { 3600 } else { 300 };
    let masked = parts.iter().any(|p| p.part.masked);
    let max_privacy = parts.iter().map(|p| p.part.privacy).max().unwrap_or(0);
    if max_privacy >= 2 {
        return ClientsMerged {
            series: vec![None; n],
            or_more: vec![false; n],
            signal: ClientsSignal {
                available: false,
                active: None,
                peak: None,
                saturated: false,
                masked,
                window_seconds,
                or_more: false,
                note: Some(
                    Coded::new(
                        "clients_privacy",
                        "distinct clients aren't kept at this query-log privacy level",
                    )
                    .with("privacyLevel", u64::from(max_privacy)),
                ),
            },
        };
    }

    let times = plan.times();
    let has_missing_nodes = !missing.is_empty();
    let mut cache: BTreeMap<u64, SlotMerged> = BTreeMap::new();
    let mut series = Vec::with_capacity(n);
    let mut or_more = Vec::with_capacity(n);
    for &t in &times {
        let slot_s = t - t % window_seconds;
        let m = *cache.entry(slot_s).or_insert_with(|| {
            merge_slot(
                parts,
                slot_s,
                window_seconds,
                plan,
                now_s,
                has_missing_nodes,
            )
        });
        series.push(m.value);
        or_more.push(m.value.is_some() && m.or_more);
    }

    let mut saturated = cache.values().any(|m| m.capped);
    let closed_any_or_more = cache
        .iter()
        .any(|(s, m)| s.saturating_add(window_seconds) <= now_s && m.value.is_some() && m.or_more);
    let any_multi_lower_bound = cache.values().any(|m| m.multi_lower_bound);

    // Active: newest closed 5-minute slot from `last`, ignoring slots older than three slots
    // (`target_s + 3 * 300 <= now_s`, so an old count is never shown as "now") and future slots
    // (`slot_s > now_s + 300`), falling back to the newest recent slot in the series on sub-week
    // ranges when `last` was not populated.
    let is_recent_last = |slot_s: u64| {
        slot_s <= now_s.saturating_add(LAST_FUTURE_SLACK_S)
            && slot_s.saturating_add(ACTIVE_MAX_AGE_S) > now_s
    };
    let newest_last = parts
        .iter()
        .filter_map(|p| p.part.clients.as_ref()?.last.as_ref().map(|l| l.slot_s))
        .filter(|&s| is_recent_last(s))
        .max();
    let last_merged = match newest_last {
        Some(target_s) => merge_last(parts, target_s, plan, has_missing_nodes),
        None if range != Range::Week => cache
            .iter()
            .rev()
            .find(|&(&slot_s, m)| m.value.is_some() && is_recent_last(slot_s))
            .map(|(_, m)| *m)
            .unwrap_or_default(),
        None => SlotMerged::default(),
    };
    saturated |= last_merged.capped;
    let active = last_merged.value;
    let peak = series.iter().filter_map(|v| *v).max().max(active);
    let available = active.is_some() || peak.is_some();

    // REQ: OBS-041 (ADR-227) — `signals.clients.orMore` covers both `active` and `peak`: whenever
    // any slot holding the maximum is a lower bound (e.g. two-node `detail=summary` count-only
    // slots or thinned sets), `orMore` is true so callers never read `peak` as exact.
    let peak_or_more = peak.is_some_and(|pk| {
        cache.values().any(|m| m.value == Some(pk) && m.or_more)
            || (active == Some(pk) && last_merged.or_more)
    });
    let signal_or_more = if !available {
        false
    } else if range == Range::Week {
        last_merged.or_more || peak_or_more || closed_any_or_more
    } else {
        last_merged.or_more || peak_or_more || (active.is_none() && closed_any_or_more)
    };

    let at_least = any_multi_lower_bound
        || last_merged.multi_lower_bound
        || (range == Range::Week && closed_any_or_more);
    let note = choose_clients_note(available, masked, at_least, parts, missing);

    ClientsMerged {
        series,
        or_more,
        signal: ClientsSignal {
            available,
            active,
            peak,
            saturated,
            masked,
            window_seconds,
            or_more: signal_or_more,
            note,
        },
    }
}

fn choose_clients_note(
    available: bool,
    masked: bool,
    at_least: bool,
    parts: &[&LabelledPart],
    missing: &[MissingNode],
) -> Option<Coded> {
    if !available {
        let no_key = parts
            .iter()
            .any(|p| p.part.clients.as_ref().and_then(|c| c.why.as_deref()) == Some("no_key"));
        return if no_key {
            Some(
                Coded::new(
                    "clients_not_recorded",
                    "distinct clients aren't recorded: no privacy key is available",
                )
                .with("reason", "no_key"),
            )
        } else {
            Some(Coded::new(
                "clients_not_recorded",
                "distinct clients over time aren't recorded yet",
            ))
        };
    }
    let live_parts: Vec<&&LabelledPart> = parts.iter().filter(|p| !p.id.is_empty()).collect();
    let live_total = live_parts.len() + missing.len();
    let live_with_clients = live_parts
        .iter()
        .filter(|p| {
            p.part
                .clients
                .as_ref()
                .is_some_and(|c| c.why.as_deref() != Some("no_key"))
        })
        .count();
    if live_total > live_with_clients {
        Some(
            Coded::new(
                "clients_partial",
                format!(
                    "counts cover {live_with_clients} of {live_total} nodes; slots with traffic \
                     on other nodes are lower bounds"
                ),
            )
            .with("nodes", live_with_clients as u64)
            .with("of", live_total as u64),
        )
    } else if masked {
        Some(Coded::new(
            "clients_masked",
            "counts are the addresses the resolver sees, not devices; recent traffic looks masked",
        ))
    } else if at_least {
        Some(Coded::new(
            "clients_at_least",
            "some counts are lower bounds (at least this many distinct clients)",
        ))
    } else {
        None
    }
}
