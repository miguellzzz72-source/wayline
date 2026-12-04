//! REQ: OBS-041 (ADR-225 decision 15) — closing 5-minute slots into client sets, on the telemetry
//! thread.
//!
//! The analytics already keep every client's queries of the last hour in 5-minute slots
//! ([`crate::last_hour::LastHour`]). When a slot has ended (and a few seconds more, for the
//! queries that were still being answered), the thread hashes that slot's clients once into a
//! [`Sketch`] and keeps the encoded set in a ring of the last 48 hours (576 slots). Nothing is
//! done per event beyond what the analytics do; the close is one burst of at most 4,096 hashes
//! every 5 minutes, and a tick that closes nothing costs two integer comparisons.
//!
//! A slot is never closed when a privacy level of 2 or above touched it: at those levels the
//! table holds one zero key, and a count of it would say "1" (REQ: OBS-041,
//! `obs_041_no_client_series_at_privacy_2`). Three layers, all on the thread, keep a slot out:
//! every record folded at level 2 and above hides its slot, every tick at level 2 and above
//! hides the slot the clock is in (a raise and a drop of the level with no query between), and
//! while the level is 2 or above nothing is closed and the ring is dropped.

use std::collections::VecDeque;

use crate::client_key::ClientKey;
use crate::clients::{Sketch, encode_section, flags};
use crate::event::Record;
use crate::last_hour::{LastHour, SLOT_S, SLOTS_U64};

/// Seconds after a slot ends before it is closed: the 2 s the workload keys' hold may delay a
/// record, one drain, and a margin for a slow answer.
pub const CLOSE_GRACE_S: u64 = 10;
/// Slots kept: 48 hours, like the minute buckets.
pub const MAX_CLOSED: usize = 576;
/// Slot starts whose drop counter is kept.
const MARKS: usize = 16;
/// Slots marked `partial` that are kept until they close.
const PARTIAL_MARKS: usize = 16;

/// One closed slot: its number (Unix seconds / 300), the estimate it was closed with, and its
/// set as a section after its tag ([`crate::clients::encode_section`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedSlot {
    pub slot: u64,
    pub n: u32,
    pub section: Box<[u8]>,
}

/// The closed slots and what decides which slots may close.
#[derive(Debug, Clone)]
pub struct ClientSlots {
    closed: VecDeque<ClosedSlot>,
    /// The first slot not closed yet. Never moves back, so a slot is never closed twice and a
    /// clock set back closes nothing until it catches up.
    next: u64,
    /// The slot this process started in: it is closed `partial`; earlier ones never are (the
    /// table holds them only from the query log's replay, and the process before this one
    /// stored its own).
    start_slot: u64,
    /// The newest slot a record or a tick at privacy level 2 and above touched.
    hidden_through: Option<u64>,
    /// The drop counter at the first tick of a slot, for [`flags::LOSSY`].
    marks: VecDeque<(u64, u64)>,
    /// The latest close found no key to hash with.
    no_key: bool,
    /// Slots that close `partial` besides the one the process started in: the one the thread
    /// resumed in after a gap of more than a slot between two ticks (events its rings dropped
    /// before the first tick there can't be told apart), and the one the clock was in when the hub
    /// followed a step of it (events stamped before the step are in other slots). Until they close.
    /// A pause shorter than a slot is not flagged, even across a slot boundary.
    partial: VecDeque<u64>,
    /// Slots [`Self::close_one`] has looked at.
    #[cfg(test)]
    examined: u64,
}

impl ClientSlots {
    /// A ring for a process that started at `started_s` (Unix seconds).
    pub fn new(started_s: u64) -> Self {
        let start_slot = started_s / SLOT_S;
        Self {
            closed: VecDeque::new(),
            next: start_slot,
            start_slot,
            hidden_through: None,
            marks: VecDeque::new(),
            no_key: false,
            partial: VecDeque::new(),
            #[cfg(test)]
            examined: 0,
        }
    }

    /// Moves the start (a test, or a process that learns its clock was set after it started).
    pub fn set_start(&mut self, started_s: u64) {
        self.start_slot = started_s / SLOT_S;
        self.next = self.start_slot;
    }

    /// REQ: OBS-041 — a record folded at privacy level 2 or above puts its slot out of reach.
    /// One integer maximum per record, and only at those levels.
    pub(crate) fn hide_record(&mut self, r: &Record) {
        if let Record::Query(e, _) = r {
            self.hide_through(e.ts_us / 1_000_000 / SLOT_S);
        }
    }

    /// Hides every slot up to `slot`.
    pub fn hide_through(&mut self, slot: u64) {
        self.hidden_through = Some(self.hidden_through.map_or(slot, |h| h.max(slot)));
    }

    /// The newest hidden slot.
    pub fn hidden_through(&self) -> Option<u64> {
        self.hidden_through
    }

    /// Forgets what was closed in memory: the level is 2 or above, and this ring keeps no history
    /// of a level the operator has since hidden. On its next minute tick while the live privacy
    /// level is 2 or above, the rollup writer deletes stored rows from `client_set` as well
    /// (counts already rolled into earlier hour and day rows stay, and reads refuse all client
    /// counts at level 2 and above).
    pub fn forget(&mut self) {
        self.closed.clear();
        self.marks.clear();
        self.partial.clear();
    }

    /// REQ: OBS-041 — the slot `slot` closes as a lower bound (`partial`): it may be missing
    /// clients for a reason the drop counter can't say.
    pub fn mark_partial(&mut self, slot: u64) {
        if !self.partial.contains(&slot) {
            self.partial.push_back(slot);
            if self.partial.len() > PARTIAL_MARKS {
                self.partial.pop_front();
            }
        }
    }

    /// The slots marked `partial` that haven't closed yet (besides the one the process started in).
    pub fn partial_slots(&self) -> impl Iterator<Item = u64> + '_ {
        self.partial.iter().copied()
    }

    /// How many slots the closing has looked at since the start (a test counts them).
    #[cfg(test)]
    pub(crate) fn examined(&self) -> u64 {
        self.examined
    }

    /// Whether the latest close found no key to hash with (no set is built then).
    pub fn no_key(&self) -> bool {
        self.no_key
    }

    /// The closed slots, oldest first.
    pub fn closed(&self) -> impl ExactSizeIterator<Item = &ClosedSlot> {
        self.closed.iter()
    }

    /// The closed slots newer than `after` (all of them for `None`), oldest first.
    pub fn since(&self, after: Option<u64>) -> Vec<ClosedSlot> {
        self.closed
            .iter()
            .filter(|c| after.is_none_or(|a| c.slot > a))
            .cloned()
            .collect()
    }

    /// One tick: takes the drop counter at the start of a new slot, and closes the slots that
    /// have ended. `key` and `dropped` are read only when they are needed (a close, a new
    /// slot), never per tick; `dropped` is the total of events the rings dropped so far.
    pub(crate) fn close(
        &mut self,
        last_hour: &LastHour,
        now_s: u64,
        key: impl FnOnce() -> Option<ClientKey>,
        mut dropped: impl FnMut() -> u64,
    ) {
        let now_slot = now_s / SLOT_S;
        let newest_tick = self.marks.back().map(|m| m.0);
        if newest_tick.is_none_or(|m| m < now_slot) {
            // A whole slot or more went by with no tick (the thread stalled, or the clock stepped
            // forward): events dropped in this slot before this first tick are in no mark.
            if newest_tick.is_some_and(|m| now_slot > m.saturating_add(1)) {
                self.mark_partial(now_slot);
            }
            let d = dropped();
            self.marks.push_back((now_slot, d));
            if self.marks.len() > MARKS {
                self.marks.pop_front();
            }
        }
        // Slots below this one have ended and waited out the grace.
        let below = now_s.saturating_sub(CLOSE_GRACE_S) / SLOT_S;
        if below <= self.next {
            return;
        }
        // Only the table's own window can hold a slot: after a long stall or a forward step of
        // the clock, never loop over the empty slots in between.
        let from = self.next.max(below.saturating_sub(SLOTS_U64));
        let key = key();
        self.no_key = key.is_none();
        let dropped_now = dropped();
        if let Some(key) = key {
            for slot in from..below {
                self.close_one(last_hour, &key, slot, dropped_now);
            }
        }
        self.next = below;
        self.partial.retain(|p| *p >= below);
    }

    fn close_one(&mut self, last_hour: &LastHour, key: &ClientKey, slot: u64, dropped_now: u64) {
        #[cfg(test)]
        {
            self.examined += 1;
        }
        if self.hidden_through.is_some_and(|h| slot <= h) {
            return;
        }
        let mut sketch = Sketch::new();
        last_hour.for_each_in_slot(slot, |client| {
            // At level 2 and above the table holds this one key: never a client.
            if *client != [0u8; 16] {
                sketch.insert_hash(key.hash(client));
            }
        });
        if sketch.is_empty() {
            return;
        }
        let mut f = 0;
        if slot == self.start_slot || self.partial.contains(&slot) {
            f |= flags::PARTIAL;
        }
        if last_hour.was_refused(slot) {
            f |= flags::CAPPED;
        }
        // Events the rings dropped since this slot's first tick (a slot whose first tick was
        // never seen can't be told: a lower bound).
        if self
            .marks
            .iter()
            .find(|m| m.0 == slot)
            .is_none_or(|m| dropped_now > m.1)
        {
            f |= flags::LOSSY;
        }
        let section = encode_section(key.kid(), f, &sketch).into_boxed_slice();
        self.closed.push_back(ClosedSlot {
            slot,
            n: sketch.estimate(),
            section,
        });
        while self.closed.len() > MAX_CLOSED {
            self.closed.pop_front();
        }
    }
}
