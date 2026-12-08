//! What DHCP servers on other hosts pushed (REQ: T8.2, API-010, FLT-006; ADR-248, issue 150):
//! each source's last set of leases, when it came, and when each lease ends. Held in memory only:
//! a restart forgets every set until the next push.
//!
//! The router task folds the sets into the leases view beside the routers' parts
//! ([`super::rebuild`]); this module only keeps them and says what changed. Nothing here is on the
//! DNS path.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Device, STALE_AFTER_S};

/// How long a set lives without a new push: after that it names nothing.
pub(crate) const PUSH_TTL: Duration = Duration::from_secs(3600);

/// Most sources that hold a set at once.
pub(crate) const MAX_SOURCES: usize = wayline_config::MAX_PUSH_SOURCES;

/// Most leases held across all sources (and in one push). A lease is about 130 bytes in the
/// cluster exchange (`devices.names`), at most about 400 with the longest host name, so the
/// pushed sets stay a fraction of the exchange's 1 MiB frame and rank below every router's rows
/// when it is full (`devices::encode_own`).
pub(crate) const MAX_ENTRIES: usize = 2048;

/// One pushed lease: the device, and when its lease ends on this node's monotonic clock (`None`:
/// the pusher gave no end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) device: Device,
    pub(crate) until: Option<Instant>,
}

impl Row {
    fn ended(&self, now: Instant) -> bool {
        self.until.is_some_and(|u| u <= now)
    }
}

/// One source's set. The rows are shared, so reading the sets never copies them.
#[derive(Debug)]
struct Set {
    at: Instant,
    rows: Arc<Vec<Row>>,
    /// How many rows had ended at the last [`PushedLeases::tick`].
    ended: usize,
    /// Older than [`STALE_AFTER_S`] at the last tick: it names, but identifies nothing.
    stale: bool,
}

/// Why a push is refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// A new source while [`MAX_SOURCES`] hold a set.
    Sources,
    /// More than [`MAX_ENTRIES`] leases in all, `elsewhere` of them held by other sources.
    Entries { elsewhere: usize },
}

/// A set as the router task reads it: its source, rows, and whether it is stale.
pub(crate) type Snapshot = (String, Arc<Vec<Row>>, bool);

/// The sets pushed so far, by source.
#[derive(Debug, Default)]
pub(crate) struct PushedLeases {
    sets: std::collections::HashMap<String, Set>,
    /// Bumped by every change (a push that changed a set, a set or a lease that ran out, a set
    /// that went stale), so the task knows to rebuild.
    pub(crate) generation: u64,
    /// The addresses whose row in the leases view is a pushed one (set by the task after each
    /// rebuild): the cluster exchange keeps real routers' rows ahead of these.
    won: Arc<HashSet<Ipv4Addr>>,
}

impl PushedLeases {
    /// Replaces a source's set at `at` (an empty one removes it); whether anything changed.
    /// Refused, with nothing changed, when it would be a ninth source or take the entries over
    /// [`MAX_ENTRIES`]: the source's own old set does not count against its new one.
    pub(crate) fn replace(
        &mut self,
        source: &str,
        rows: Vec<Row>,
        at: Instant,
    ) -> Result<bool, Refused> {
        self.tick(at);
        if rows.is_empty() {
            let had = self.sets.remove(source).is_some();
            if had {
                self.generation += 1;
            }
            return Ok(had);
        }
        if !self.sets.contains_key(source) && self.sets.len() >= MAX_SOURCES {
            return Err(Refused::Sources);
        }
        let elsewhere: usize = self
            .sets
            .iter()
            .filter(|(k, _)| k.as_str() != source)
            .map(|(_, s)| s.rows.len() - s.ended)
            .sum();
        if elsewhere + rows.len() > MAX_ENTRIES {
            return Err(Refused::Entries { elsewhere });
        }
        // The same devices again, and nothing ended or stale to put right: only the clock moves.
        let same = self.sets.get(source).is_some_and(|s| {
            !s.stale
                && s.ended == 0
                && s.rows
                    .iter()
                    .map(|r| &r.device)
                    .eq(rows.iter().map(|r| &r.device))
        });
        self.sets.insert(
            source.to_owned(),
            Set {
                at,
                rows: Arc::new(rows),
                ended: 0,
                stale: false,
            },
        );
        if !same {
            self.generation += 1;
        }
        Ok(!same)
    }

    /// Brings the sets up to `now`: forgets a set not refreshed within [`PUSH_TTL`], marks one
    /// older than [`STALE_AFTER_S`] stale, and counts the leases that have ended. Cheap (a
    /// comparison per lease, no allocation); every change bumps the generation.
    pub(crate) fn tick(&mut self, now: Instant) {
        let before = self.sets.len();
        self.sets
            .retain(|_, s| now.saturating_duration_since(s.at) <= PUSH_TTL);
        let mut changed = self.sets.len() != before;
        for s in self.sets.values_mut() {
            let stale = now.saturating_duration_since(s.at) > Duration::from_secs(STALE_AFTER_S);
            let ended = s.rows.iter().filter(|r| r.ended(now)).count();
            if stale != s.stale || ended != s.ended {
                s.stale = stale;
                s.ended = ended;
                changed = true;
            }
        }
        if changed {
            self.generation += 1;
        }
    }

    /// The sets as of the last [`tick`](Self::tick), by source name: rows shared, not copied.
    pub(crate) fn snapshot(&self) -> Vec<Snapshot> {
        let mut v: Vec<Snapshot> = self
            .sets
            .iter()
            .map(|(k, s)| (k.clone(), Arc::clone(&s.rows), s.stale))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// Records the addresses whose row in the view is a pushed one.
    pub(crate) fn set_won(&mut self, won: HashSet<Ipv4Addr>) {
        if *self.won != won {
            self.won = Arc::new(won);
        }
    }

    /// The addresses whose row in the view is a pushed one (cheap to take).
    pub(crate) fn won(&self) -> Arc<HashSet<Ipv4Addr>> {
        Arc::clone(&self.won)
    }

    /// The devices a source holds (tests).
    #[cfg(test)]
    pub(crate) fn get(&self, source: &str) -> Option<Vec<Device>> {
        self.sets
            .get(source)
            .map(|s| s.rows.iter().map(|r| r.device.clone()).collect())
    }

    /// Leases held across all sources that have not ended (tests).
    #[cfg(test)]
    pub(crate) fn entries(&self) -> usize {
        self.sets.values().map(|s| s.rows.len() - s.ended).sum()
    }
}

/// What a push's leases came to: the rows to hold, and what was left out.
#[derive(Debug)]
pub(crate) struct Checked {
    pub(crate) rows: Vec<Row>,
    /// Leases that had already ended.
    pub(crate) skipped_expired: usize,
    /// Rows no device can have: an address of loopback, unspecified, multicast or broadcast, or a
    /// MAC that is all zero or multicast.
    pub(crate) skipped_unusable: usize,
}

/// REQ: API-010, FLT-006 (ADR-248) — a MAC as six pairs of hex digits with one kind of separator
/// (`:` or `-`), after trimming: the bytes, from which the canonical form is written. Stricter than
/// [`crate::identify::oui::parse_mac`], which also reads `+a`, one-digit and long groups.
fn strict_mac(s: &str) -> Option<[u8; 6]> {
    let b = s.trim().as_bytes();
    if b.len() != 17 || !matches!(b[2], b':' | b'-') {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, o) in out.iter_mut().enumerate() {
        let at = i * 3;
        if i > 0 && b[at - 1] != b[2] {
            return None;
        }
        let pair = std::str::from_utf8(b.get(at..at + 2)?).ok()?;
        if !pair.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        *o = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

/// Characters that are not control characters but reorder or hide text: bidi overrides and
/// isolates, zero-width and joiner marks, the byte order mark, the soft hyphen.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}')
}

/// REQ: API-010, FLT-006 (ADR-248) — checks the leases of a push and turns them into rows. A value
/// that is not what its field says (an address that is not IPv4, a MAC that is not six pairs of
/// hex digits, a host name that is too long or not plain text) is a 400 naming the lease; an ended
/// lease, or a row no device can have, is left out and counted. `now_unix` is the wall clock (for
/// `expiresUnixSeconds`), `now` the monotonic one the end is kept on.
pub(crate) fn check(
    leases: &[wayline_api::model::DhcpLeaseIn],
    now_unix: u64,
    now: Instant,
) -> Result<Checked, wayline_api::problem::Problem> {
    use wayline_api::problem::Problem;
    if leases.len() > MAX_ENTRIES {
        return Err(Problem::invalid(format!(
            "`leases`: at most {MAX_ENTRIES} in one push"
        )));
    }
    let mut out = Checked {
        rows: Vec::with_capacity(leases.len()),
        skipped_expired: 0,
        skipped_unusable: 0,
    };
    for (i, l) in leases.iter().enumerate() {
        let ip: Ipv4Addr =
            l.ip.parse()
                .map_err(|_| Problem::invalid(format!("`leases[{i}].ip`: not an IPv4 address")))?;
        let mac = strict_mac(&l.mac).ok_or_else(|| {
            Problem::invalid(format!(
                "`leases[{i}].mac`: not a MAC address (six pairs of hex digits, `aa:bb:cc:dd:ee:ff`)"
            ))
        })?;
        let name = l
            .hostname
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty() && *h != "*");
        if let Some(h) = name
            && (h.len() > 253 || h.chars().any(|c| c.is_control() || invisible(c)))
        {
            return Err(Problem::invalid(format!(
                "`leases[{i}].hostname`: too long, or has control or invisible characters"
            )));
        }
        if l.expires_unix_seconds != 0 && l.expires_unix_seconds <= now_unix {
            out.skipped_expired += 1;
            continue;
        }
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || mac == [0; 6]
            || mac[0] & 1 == 1
        {
            out.skipped_unusable += 1;
            continue;
        }
        let until = (l.expires_unix_seconds != 0)
            .then(|| now.checked_add(Duration::from_secs(l.expires_unix_seconds - now_unix)))
            .flatten();
        let canonical = format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
        out.rows.push(Row {
            device: (canonical, ip, name.map(str::to_owned)),
            until,
        });
    }
    Ok(out)
}
