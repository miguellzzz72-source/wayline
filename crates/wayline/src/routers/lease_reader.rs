//! REQ: FLT-006, API-010, T8.2, CLU-004, OBS-005 (ADR-267, GitHub issue #150) — reads the lease files
//! of `[[dnsmasq_leases]]` and keeps what they say as pushed sets (`file:<name>`, ADR-248), which the
//! router task already folds into the leases view. One task, always spawned (idle while no entry is
//! configured, so a reload can add the first one), and never on the DNS path: a missing, hung,
//! unreadable or garbled file changes names only.
//!
//! - **Reading** is done by one detached `std::thread` per entry (not `spawn_blocking`: the runtime
//!   waits for blocking tasks when it is dropped, so a read stuck on a dead mount would hold the
//!   process after "stopped"), asked every look with a time limit; a read that outlives it leaves
//!   its thread behind and no second read starts for that entry until it returns. The file is
//!   statted every look and read when it changed, when a held read waits to be confirmed, at the
//!   look after one that failed, and at least every minute. The regular-file, size, owner and mode
//!   checks are made on the opened handle.
//! - **Settling.** `dnsmasq` rewrites its file in place: it truncates and writes every lease. A read
//!   that only equals or adds to the set held is applied at once (a renewal rewrites the whole file,
//!   so comparing lease times would churn); one that removes or changes a row is held until the
//!   next look returns the same devices (at the sixth good read at the latest). An empty file never
//!   clears a set held (a failed write leaves it empty for up to a minute), and a read that fails
//!   the torn, empty or parse checks is never applied.
//! - **Trust.** Host names always name devices. MAC addresses identify devices only for an entry
//!   with `identify = true`, and only while the file, as opened, is a regular file owned by root or
//!   the user this node runs as and not writable by group or others: the owner and mode are part of
//!   the stamp, so a `chmod` takes effect within a look, also when that look fails a check or holds
//!   a read for its second look. Only a read that is applied, which replaces the rows, decides a
//!   grant: a read that gives no set, a read that is held and a look that fails can take
//!   identification away from the set held (and a reload to `identify = false` is applied by any
//!   look, also one that fails with no stamp), but never give it back. A `chmod` that arrives with
//!   a failure that has no stamp (missing, unreadable, timeout) cannot be seen: the set's 15
//!   minute stale clock bounds it.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use wayline_telemetry::prom::PromWriter;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use super::Device;
use super::lease_file::{self, MAX_FILE_BYTES, Unreadable};
use super::pushed::{PushedLeases, file_key};

/// How often every entry is looked at.
pub(crate) const LOOK: Duration = Duration::from_secs(5);

/// The longest a file goes without being read in full, whatever its stamp says: coarse
/// timestamps, a rewrite of the same size, and a wall clock that was stepped (lease ends are worked
/// out again from the clock at every read).
pub(crate) const REREAD: Duration = Duration::from_secs(60);

/// The longest one look at a file may take (`spec/02` §8, rule 3).
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The most good reads a change waits to be confirmed by a second one: a file that keeps changing
/// is applied at the sixth (about 30 seconds), so a busy network is delayed, not starved.
pub(crate) const HOLD_LOOKS: u32 = 6;

/// A file whose last line has no newline for this many looks in a row is a failed read.
pub(crate) const TORN_LOOKS: u32 = 3;

/// One line above debug level per entry per this long (the first one is free).
pub(crate) const LOG_EVERY: Duration = Duration::from_secs(3600);

/// The times the task works to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    pub(crate) look: Duration,
    pub(crate) reread: Duration,
    pub(crate) read_timeout: Duration,
}

impl Timing {
    pub(crate) const PRODUCTION: Self = Self {
        look: LOOK,
        reread: REREAD,
        read_timeout: READ_TIMEOUT,
    };
}

// ---------------------------------------------------------------------------------------------
// The file, as one look sees it
// ---------------------------------------------------------------------------------------------

/// Who owns a file and what its mode says (Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

/// What tells a changed file from an unchanged one: its modification time, its length, and its
/// owner and mode (`chmod` changes no modification time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) modified: Option<SystemTime>,
    pub(crate) len: u64,
    pub(crate) owner: Option<Owner>,
}

/// A file read in full, and the stamp of the handle it was read through.
#[derive(Debug)]
pub(crate) struct Opened {
    pub(crate) bytes: Vec<u8>,
    pub(crate) stamp: Stamp,
}

/// What one look found.
#[derive(Debug)]
pub(crate) enum Look {
    /// Nothing changed since the stamp asked about, and no read was asked for.
    Same(Stamp),
    Read(Opened),
}

/// Why a look failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadError {
    NotFound,
    Permission,
    /// A directory, a device, a socket, a FIFO.
    NotRegular,
    TooBig,
    /// The file changed while it was read.
    Torn,
    /// The look took longer than its time limit.
    Timeout,
    Io,
}

impl ReadError {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Permission => "permission_denied",
            Self::NotRegular => "not_a_regular_file",
            Self::TooBig => "too_big",
            Self::Torn => "torn",
            Self::Timeout => "timeout",
            Self::Io => "io",
        }
    }
}

/// REQ: FLT-006 (ADR-267) — whether a file's MAC addresses may identify devices: it is owned by
/// root or by `euid` (the user this node runs as; unknown means no), and group and others cannot
/// write it. A file anyone else can create or change could bind any MAC to any address. Judged on
/// the stamp of the opened handle, so a symlink in a shared folder pointing at another user's file
/// does not pass.
pub(crate) fn trusted(stamp: &Stamp, euid: Option<u32>) -> bool {
    stamp
        .owner
        .is_some_and(|o| o.mode & 0o022 == 0 && (o.uid == 0 || Some(o.uid) == euid))
}

#[cfg(unix)]
fn stamp_of(md: &std::fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    Stamp {
        modified: md.modified().ok(),
        len: md.len(),
        owner: Some(Owner {
            uid: md.uid(),
            gid: md.gid(),
            mode: md.mode(),
        }),
    }
}

#[cfg(not(unix))]
fn stamp_of(md: &std::fs::Metadata) -> Stamp {
    Stamp {
        modified: md.modified().ok(),
        len: md.len(),
        owner: None,
    }
}

fn from_io(e: &std::io::Error) -> ReadError {
    match e.kind() {
        std::io::ErrorKind::NotFound => ReadError::NotFound,
        std::io::ErrorKind::PermissionDenied => ReadError::Permission,
        std::io::ErrorKind::IsADirectory => ReadError::NotRegular,
        _ => ReadError::Io,
    }
}

/// REQ: FLT-006, CLU-004 (ADR-267) — one look at a file, on the thread that belongs to its entry.
/// `metadata` follows symlinks and is only a cheap early refusal (a directory, a device, a size
/// over the cap) and the stamp to compare; everything that decides is checked again on the opened
/// handle (a FIFO swapped in between would block the `open`: the thread is the bound, and nothing
/// else waits for it). Unchanged and not `force`d: [`Look::Same`], no read. Read-only: nothing is
/// written, removed or signalled.
pub(crate) fn read_file(path: &Path, last: Option<&Stamp>, force: bool) -> Result<Look, ReadError> {
    let before = std::fs::metadata(path).map_err(|e| from_io(&e))?;
    if !before.is_file() {
        return Err(ReadError::NotRegular);
    }
    if before.len() > MAX_FILE_BYTES {
        return Err(ReadError::TooBig);
    }
    let stamp = stamp_of(&before);
    if !force && last == Some(&stamp) {
        return Ok(Look::Same(stamp));
    }
    let file = std::fs::File::open(path).map_err(|e| from_io(&e))?;
    let handle = file.metadata().map_err(|e| from_io(&e))?;
    if !handle.is_file() {
        return Err(ReadError::NotRegular);
    }
    if handle.len() > MAX_FILE_BYTES {
        return Err(ReadError::TooBig);
    }
    let opened = stamp_of(&handle);
    let mut bytes = Vec::with_capacity(usize::try_from(handle.len()).unwrap_or(0));
    (&file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| from_io(&e))?;
    if u64::try_from(bytes.len()).map_or(true, |n| n > MAX_FILE_BYTES) {
        return Err(ReadError::TooBig);
    }
    let after = file.metadata().map_err(|e| from_io(&e))?;
    if stamp_of(&after) != opened {
        return Err(ReadError::Torn);
    }
    Ok(Look::Read(Opened {
        bytes,
        stamp: opened,
    }))
}

/// The user this node runs as: the owner of `/proc/self` (the effective user, or root for a
/// process that is not dumpable, which only makes the check stricter). `None` where that cannot be
/// known: such a node honours the MACs of a file owned by root only.
pub(crate) fn current_euid() -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").ok().map(|m| m.uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// What the node says and counts about each entry
// ---------------------------------------------------------------------------------------------

/// A line for the log, decided by the entry and printed by the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Info,
    Warn,
    Debug,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Say {
    pub(crate) level: Level,
    /// Counts and reasons only: never a host name or a MAC address.
    pub(crate) text: String,
}

/// REQ: OBS-005 (ADR-267) — one limiter per entry for failure, recovery and the first set: the
/// first line is free, then at most one an hour above debug level, so a file that flaps between
/// missing and present cannot log per flap.
#[derive(Debug, Default)]
pub(crate) struct Limiter {
    last: Option<Instant>,
}

impl Limiter {
    fn ready(&self, now: Instant) -> bool {
        self.last
            .is_none_or(|t| now.saturating_duration_since(t) >= LOG_EVERY)
    }

    /// Whether a line may be said above debug level now, counting it if so.
    fn take(&mut self, now: Instant) -> bool {
        let ok = self.ready(now);
        if ok {
            self.last = Some(now);
        }
        ok
    }
}

/// What the metrics say about an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    /// The last look worked and the last good read was applied or held.
    pub(crate) up: bool,
    /// IPv4 leases the set holds that have not ended.
    pub(crate) leases: usize,
    /// Whether the set's MAC addresses may identify devices.
    pub(crate) identifies: bool,
    /// When the file was last read well.
    pub(crate) last_ok: Option<Instant>,
}

/// The entries' statuses, for `/metrics`.
#[derive(Debug, Default)]
pub(crate) struct LeaseFileStatus {
    entries: Mutex<BTreeMap<String, Status>>,
}

impl LeaseFileStatus {
    fn set(&self, name: &str, status: Status) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), status);
    }

    fn remove(&self, name: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
    }

    #[cfg(test)]
    pub(crate) fn get(&self, name: &str) -> Option<Status> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .copied()
    }

    /// REQ: OBS-005 (ADR-267) — `wayline_dhcp_file_up{source}`, `wayline_dhcp_file_leases{source,
    /// identifies}` and `wayline_dhcp_file_age_seconds{source}`; nothing while no entry is
    /// configured. At most four sources, so the cardinality is low.
    pub(crate) fn render(&self, w: &mut PromWriter, now: Instant) {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.is_empty() {
            return;
        }
        w.family(
            "wayline_dhcp_file_up",
            "gauge",
            "1 while the last look at a [[dnsmasq_leases]] lease file worked and its last read was taken, 0 while it fails.",
        );
        for (name, s) in entries.iter() {
            w.sample("wayline_dhcp_file_up", &[("source", name)], u8::from(s.up));
        }
        w.family(
            "wayline_dhcp_file_leases",
            "gauge",
            "IPv4 leases a [[dnsmasq_leases]] file's set holds; identifies says whether their MAC addresses may identify devices.",
        );
        for (name, s) in entries.iter() {
            w.sample(
                "wayline_dhcp_file_leases",
                &[
                    ("source", name),
                    ("identifies", if s.identifies { "true" } else { "false" }),
                ],
                s.leases,
            );
        }
        w.family(
            "wayline_dhcp_file_age_seconds",
            "gauge",
            "Seconds since a [[dnsmasq_leases]] file was last read well; left out before the first read.",
        );
        for (name, s) in entries.iter() {
            if let Some(t) = s.last_ok {
                w.sample(
                    "wayline_dhcp_file_age_seconds",
                    &[("source", name)],
                    now.saturating_duration_since(t).as_secs(),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// One entry: what it has seen, held and said
// ---------------------------------------------------------------------------------------------

/// A read that removes or changes a row, waiting for a second look to say the same.
#[derive(Debug)]
struct Pending {
    devices: Vec<Device>,
    /// Good reads since the first one that was held (that one counts).
    looks: u32,
}

/// What to ask the file reader this look.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) last: Option<Stamp>,
    pub(crate) force: bool,
}

/// What an entry needs to know about the moment it works at.
#[derive(Debug)]
pub(crate) struct Cx<'a> {
    /// The monotonic clock.
    pub(crate) now: Instant,
    /// The wall clock, in Unix seconds (the leases' ends are Unix times).
    pub(crate) now_unix: u64,
    /// The user the node runs as, when known.
    pub(crate) euid: Option<u32>,
    pub(crate) store: &'a Mutex<PushedLeases>,
    pub(crate) status: &'a LeaseFileStatus,
}

/// One `[[dnsmasq_leases]]` entry's state. Pure: it is given what a look found and says what to do
/// with the store, so every rule below is tested without a file, a thread or a clock.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // independent flags: one for each thing said or seen
pub(crate) struct Entry {
    name: String,
    path: String,
    key: String,
    /// `identify = true` in the configuration.
    identify: bool,
    /// The stamp of the last completed read (not a torn one).
    last: Option<Stamp>,
    last_read: Option<Instant>,
    /// Whether the file as last read passed the owner and mode check.
    stamp_trusted: bool,
    pending: Option<Pending>,
    /// Looks in a row whose last line had no newline.
    torn: u32,
    /// The reason of the last failure, until a read is taken.
    failing: Option<&'static str>,
    /// A read has been taken (applied or held) since the entry began.
    ever_ok: bool,
    /// The first set was announced.
    announced: bool,
    /// The trust problem was said, until it is gone.
    trust_said: bool,
    last_ok: Option<Instant>,
    limiter: Limiter,
}

impl Entry {
    pub(crate) fn new(name: &str, path: &str, identify: bool) -> Self {
        Self {
            name: name.to_owned(),
            path: path.to_owned(),
            key: file_key(name),
            identify,
            last: None,
            last_read: None,
            stamp_trusted: false,
            pending: None,
            torn: 0,
            failing: None,
            ever_ok: false,
            announced: false,
            trust_said: false,
            last_ok: None,
            limiter: Limiter::default(),
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// A reload that changes only `identify`: applied at the next look, with no read.
    pub(crate) fn set_identify(&mut self, identify: bool) {
        self.identify = identify;
    }

    /// The line said when the entry is set up (per entry, at start and after a reload that adds
    /// it): who reads what, and whether the MAC addresses count.
    pub(crate) fn start_line(&self, router_macs: bool) -> Say {
        let how = match (self.identify, router_macs) {
            (false, _) => "host names only",
            (true, true) => {
                "host names, and its MAC addresses identify devices while the file is owned by root or this node's user and group and others cannot write it"
            }
            (true, false) => {
                "host names only: `identify` has no effect while `[clients] router_macs` is off"
            }
        };
        Say {
            level: Level::Info,
            text: format!(
                "dnsmasq lease file: source \"{}\" reads {}; {how}",
                self.name, self.path
            ),
        }
    }

    /// What to ask the reader at `now`: the stamp to compare with, and whether to read whatever it
    /// says (nothing read yet, a held read waiting for its second look, a cut file, a look that
    /// failed, or a minute since the last read). After a failure the next look reads whatever the
    /// stamp says: a file that comes back with the stamp it had (a permission put right, a mount
    /// that returned) is taken at once and `wayline_dhcp_file_up` goes back to 1 at that look, not at
    /// the minute's re-read.
    pub(crate) fn plan(&self, now: Instant, reread: Duration) -> Plan {
        let force = self.last.is_none()
            || self.pending.is_some()
            || self.torn > 0
            || self.failing.is_some()
            || self
                .last_read
                .is_none_or(|t| now.saturating_duration_since(t) >= reread);
        Plan {
            last: self.last.clone(),
            force,
        }
    }

    fn say(&mut self, level: Level, text: String, now: Instant) -> Say {
        let level = if level != Level::Debug && !self.limiter.take(now) {
            Level::Debug
        } else {
            level
        };
        Say { level, text }
    }

    /// What one look found, and what it means for the set held. Returns the lines to log.
    pub(crate) fn apply(&mut self, result: Result<Look, ReadError>, cx: &Cx<'_>) -> Vec<Say> {
        let mut said = Vec::new();
        match result {
            Ok(Look::Same(stamp)) => {
                self.stamp_trusted = trusted(&stamp, cx.euid);
                self.sync_identify(cx, &mut said);
            }
            Ok(Look::Read(opened)) => self.took(&opened, cx, &mut said),
            // REQ: FLT-006 (ADR-267) — a look that fails with no stamp (the file is missing,
            // unreadable, not regular or too big, the look timed out, or the file changed while it
            // was read) applies nothing and sees no owner or mode, but a reload that set
            // `identify = false` is still applied now; it gives nothing back. A `chmod` that comes
            // with such a failure cannot be seen: the set's 15 minute stale clock bounds it.
            Err(ReadError::Torn) => {
                self.torn_look(cx, &mut said);
                self.sync_trust(cx, &mut said, false);
            }
            Err(e) => {
                self.failed(e.reason(), cx, &mut said);
                self.sync_trust(cx, &mut said, false);
            }
        }
        self.publish(cx);
        said
    }

    /// A look that ended on a cut line: not an event until it keeps happening.
    fn torn_look(&mut self, cx: &Cx<'_>, said: &mut Vec<Say>) {
        self.torn += 1;
        if self.torn >= TORN_LOOKS {
            self.failed("torn", cx, said);
        }
    }

    /// A look that did not give a set: the set held (and the clocks that age it) stay as they are.
    fn failed(&mut self, reason: &'static str, cx: &Cx<'_>, said: &mut Vec<Say>) {
        if reason != "torn" {
            self.torn = 0;
        }
        let new = self.failing != Some(reason);
        self.failing = Some(reason);
        if new || self.limiter.ready(cx.now) {
            let hint = match reason {
                "not_found"
                    if self.path.starts_with("/tmp/") || self.path.starts_with("/var/tmp/") =>
                {
                    " (the packaged systemd unit has its own private /tmp, so a file there is not visible to it; see the documentation)"
                }
                "not_found" => " (dnsmasq may not have started, or the path is wrong)",
                "permission_denied" => {
                    " (the node needs read access to the file and its folder as the user it runs as)"
                }
                "empty" => {
                    " (dnsmasq rewrites the file in place; a file that stays empty keeps the last set, whose leases end by their own end times)"
                }
                "all_ended" => {
                    " (every lease in the file has ended: a router whose clock is wrong, or a dnsmasq built with a broken real-time clock, which writes lease lengths)"
                }
                _ => "",
            };
            let text = format!(
                "dnsmasq lease file: source \"{}\" could not be read: {reason}{hint}; keeping the last set, which stops identifying devices after 15 minutes and is forgotten after an hour",
                self.name
            );
            said.push(self.say(Level::Warn, text, cx.now));
        }
    }

    /// REQ: FLT-006 (ADR-267) — a file that was read in full and gave no set (empty while a set is
    /// held, not a lease file, every lease ended, too many rows): a failed look as
    /// [`failed`](Self::failed) says, and the owner and mode that read found (a `chmod` arrives in
    /// the same look) take identification away from the set held all the same, so the view and the
    /// metric agree and a downgrade never waits for a good read.
    fn failed_read(&mut self, reason: &'static str, cx: &Cx<'_>, said: &mut Vec<Say>) {
        self.failed(reason, cx, said);
        self.sync_trust(cx, said, false);
    }

    /// Applies what the stored trust should be now (a reload that flipped `identify`, a `chmod`)
    /// to the set held, at once and not through the settle rule.
    fn sync_identify(&mut self, cx: &Cx<'_>, said: &mut Vec<Say>) {
        self.sync_trust(cx, said, true);
    }

    /// REQ: FLT-006 (ADR-267) — `may_grant` is false for a look that gave no set: it can take
    /// identification away from the set held but never give it (back): the rows held came from an
    /// earlier read, of a file that may not have been trustworthy, and only a read that is
    /// applied, which replaces them, decides that (a held read does not: see [`Verdict::store`]).
    fn sync_trust(&mut self, cx: &Cx<'_>, said: &mut Vec<Say>, may_grant: bool) {
        let identify = self.identify && self.stamp_trusted;
        let changed = if identify && !may_grant {
            false
        } else {
            cx.store
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_identify(&self.key, identify)
        };
        self.trust_line(cx, changed, said);
    }

    /// Says (once, then through the limiter) when `identify` was asked for and the file is not
    /// trusted, and (at debug) when it is trusted again.
    fn trust_line(&mut self, cx: &Cx<'_>, changed: bool, said: &mut Vec<Say>) {
        let untrusted = self.identify && !self.stamp_trusted && self.last.is_some();
        if untrusted && !self.trust_said {
            self.trust_said = true;
            let text = format!(
                "dnsmasq lease file: source \"{}\" asks for its MAC addresses to identify devices, but the file is not a regular file owned by root or this node's user that group and others cannot write: host names only until it is",
                self.name
            );
            said.push(self.say(Level::Warn, text, cx.now));
        } else if !untrusted && self.trust_said {
            self.trust_said = false;
            let text = format!(
                "dnsmasq lease file: source \"{}\" is trusted again",
                self.name
            );
            said.push(self.say(Level::Debug, text, cx.now));
        } else if changed {
            let text = format!(
                "dnsmasq lease file: source \"{}\": MAC identification {}",
                self.name,
                if self.identify && self.stamp_trusted {
                    "on"
                } else {
                    "off"
                }
            );
            said.push(self.say(Level::Debug, text, cx.now));
        }
    }

    /// A file read in full: parse it, and either apply it, hold it, or call it a failed read.
    fn took(&mut self, opened: &Opened, cx: &Cx<'_>, said: &mut Vec<Say>) {
        let parsed = match lease_file::parse(&opened.bytes, cx.now_unix, cx.now) {
            Ok(p) => p,
            Err(Unreadable::Torn) => {
                // Read while it was being written: look again at the next look (the stamp is not
                // noted, so the next look reads). A `chmod` that came with it is not left waiting.
                self.stamp_trusted = trusted(&opened.stamp, cx.euid);
                self.torn_look(cx, said);
                self.sync_trust(cx, said, false);
                return;
            }
            Err(u) => {
                self.finish_read(opened, cx);
                self.failed_read(u.reason(), cx, said);
                return;
            }
        };
        self.torn = 0;
        self.finish_read(opened, cx);
        let identify = self.identify && self.stamp_trusted;
        let counts = parsed.counts;
        let devices: Vec<Device> = parsed.rows.iter().map(|r| r.device.clone()).collect();
        let rows = parsed.rows;
        let stored = {
            let mut store = cx.store.lock().unwrap_or_else(PoisonError::into_inner);
            let held = store.live_devices(&self.key, cx.now);
            let verdict = if parsed.empty && held.as_ref().is_some_and(|d| !d.is_empty()) {
                // An empty file never clears a set held: `dnsmasq` truncates before it writes, and
                // a failed write leaves the file empty for up to a minute.
                Verdict::Empty
            } else {
                self.settle(held.as_deref(), devices)
            };
            verdict.store(&mut store, &self.key, rows, identify, cx.now)
        };
        match stored {
            Stored::Empty => self.failed_read("empty", cx, said),
            Stored::Refused => self.failed_read("over_rows", cx, said),
            // The trust line first: when `identify` was asked for and the file is not trusted, that
            // is the line worth the hour's free one, not the first-set announcement after it.
            Stored::Held => {
                self.trust_line(cx, false, said);
                self.good_read(cx, counts, false, said);
            }
            Stored::Applied { changed } => {
                self.trust_line(cx, false, said);
                self.good_read(cx, counts, changed, said);
            }
        }
    }

    /// REQ: FLT-006 (ADR-267) — the settle rule, for a good read whose devices are `devices` against
    /// the live devices `held` (`None`: no set held, so nothing to lose). A read that equals or only
    /// adds to what is held is applied at once (a renewal rewrites the whole file: only the devices
    /// are compared, never the lease times). One that removes or changes a row is held, and applied
    /// when the next good read returns the same devices, or at the [`HOLD_LOOKS`]th good read since
    /// the first one held at the latest: a file that keeps changing is delayed, not starved.
    fn settle(&mut self, held: Option<&[Device]>, devices: Vec<Device>) -> Verdict {
        let only_adds = held.is_none_or(|h| {
            let new: HashSet<&Device> = devices.iter().collect();
            h.iter().all(|d| new.contains(d))
        });
        if only_adds {
            self.pending = None;
            return Verdict::Apply;
        }
        match self.pending.take() {
            Some(p) if p.devices == devices || p.looks + 1 >= HOLD_LOOKS => Verdict::Apply,
            Some(p) => {
                self.pending = Some(Pending {
                    devices,
                    looks: p.looks + 1,
                });
                Verdict::Hold
            }
            None => {
                self.pending = Some(Pending { devices, looks: 1 });
                Verdict::Hold
            }
        }
    }

    /// Notes a read that completed (not a torn one): its stamp, its time and its owner check.
    fn finish_read(&mut self, opened: &Opened, cx: &Cx<'_>) {
        self.last = Some(opened.stamp.clone());
        self.last_read = Some(cx.now);
        self.stamp_trusted = trusted(&opened.stamp, cx.euid);
    }

    /// A read that was taken: the file is fine again, and the first one is announced.
    fn good_read(
        &mut self,
        cx: &Cx<'_>,
        counts: lease_file::Counts,
        changed: bool,
        said: &mut Vec<Say>,
    ) {
        self.ever_ok = true;
        self.last_ok = Some(cx.now);
        let recovered = self.failing.take().is_some();
        let detail = format!(
            "{} leases, {} ended, {} unusable, {} DHCPv6, {} without a usable name, {} lines skipped",
            counts.leases,
            counts.expired,
            counts.unusable,
            counts.ipv6,
            counts.nameless,
            counts.invalid
        );
        if !self.announced {
            self.announced = true;
            let text = format!(
                "dnsmasq lease file: source \"{}\" read: {detail}",
                self.name
            );
            said.push(self.say(Level::Info, text, cx.now));
        } else if recovered {
            let text = format!(
                "dnsmasq lease file: source \"{}\" is readable again: {detail}",
                self.name
            );
            said.push(self.say(Level::Info, text, cx.now));
        } else if changed {
            let text = format!(
                "dnsmasq lease file: source \"{}\" changed: {detail}",
                self.name
            );
            said.push(self.say(Level::Debug, text, cx.now));
        }
    }

    /// Records what the metrics say. `identifies` is what the store holds for the set (what the
    /// view uses), so the two cannot disagree.
    fn publish(&self, cx: &Cx<'_>) {
        let (leases, identifies) = {
            let store = cx.store.lock().unwrap_or_else(PoisonError::into_inner);
            (
                store.live_count(&self.key, cx.now),
                store.identifies(&self.key),
            )
        };
        cx.status.set(
            &self.name,
            Status {
                up: self.ever_ok && self.failing.is_none(),
                leases,
                identifies,
                last_ok: self.last_ok,
            },
        );
    }

    /// The entry is gone (removed, or its path changed): its set and its status go at once.
    pub(crate) fn clear(&self, cx: &Cx<'_>) {
        let _ = cx
            .store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace_file(&self.key, Vec::new(), false, cx.now);
        cx.status.remove(&self.name);
    }
}

/// What the settle rule decided for a read, before the store is touched.
enum Verdict {
    Apply,
    Hold,
    Empty,
}

/// What came of putting a verdict into the store.
enum Stored {
    Applied { changed: bool },
    Held,
    Empty,
    Refused,
}

impl Verdict {
    fn store(
        self,
        store: &mut PushedLeases,
        key: &str,
        rows: Vec<super::pushed::Row>,
        identify: bool,
        now: Instant,
    ) -> Stored {
        match self {
            Self::Empty => Stored::Empty,
            Self::Hold => {
                // REQ: FLT-006 (ADR-267) — the rows wait, and so does a grant: a held read takes
                // identification away at once (a downgrade is never delayed) but never gives it
                // back. The rows held may have been read while the file was not trusted, and only
                // a read that is applied, which replaces them, decides that.
                if !identify {
                    store.set_identify(key, false);
                }
                Stored::Held
            }
            Self::Apply => match store.replace_file(key, rows, identify, now) {
                Ok(changed) => Stored::Applied { changed },
                Err(_) => Stored::Refused,
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The task
// ---------------------------------------------------------------------------------------------

type ReadFn = dyn Fn(&Path, Option<&Stamp>, bool) -> Result<Look, ReadError> + Send + Sync;

/// What the task reaches the outside world through, so tests can stand a file system and a clock
/// in for it.
#[derive(Clone)]
pub(crate) struct Env {
    pub(crate) read: Arc<ReadFn>,
    pub(crate) euid: Option<u32>,
    pub(crate) now_unix: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Env")
            .field("euid", &self.euid)
            .finish_non_exhaustive()
    }
}

impl Env {
    pub(crate) fn production() -> Self {
        Self {
            read: Arc::new(read_file),
            euid: current_euid(),
            now_unix: Arc::new(|| {
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            }),
        }
    }
}

struct Request {
    path: PathBuf,
    last: Option<Stamp>,
    force: bool,
    reply: oneshot::Sender<Result<Look, ReadError>>,
}

/// One detached thread that does an entry's reads, one at a time. Dropping the worker closes its
/// channel and the thread ends when its read (if any) returns; nothing ever waits for it.
#[derive(Debug)]
struct Worker {
    tx: std::sync::mpsc::Sender<Request>,
    /// A look that timed out: its answer, when it comes. While it has not, no new read starts.
    waiting: Option<oneshot::Receiver<Result<Look, ReadError>>>,
}

impl Worker {
    fn start(name: &str, env: &Env) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        let read = Arc::clone(&env.read);
        std::thread::Builder::new()
            .name(format!("lease-file-{name}"))
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let result = read(&req.path, req.last.as_ref(), req.force);
                    let _ = req.reply.send(result);
                }
            })
            .ok()?;
        Some(Self { tx, waiting: None })
    }
}

struct Slot {
    entry: Entry,
    worker: Option<Worker>,
}

impl Slot {
    /// One look at the file: its answer, or `None` while an earlier read of it is still stuck.
    async fn look(
        &mut self,
        env: &Env,
        timing: Timing,
        now: Instant,
    ) -> Option<Result<Look, ReadError>> {
        if let Some(w) = &mut self.worker
            && let Some(rx) = &mut w.waiting
        {
            match rx.try_recv() {
                Ok(late) => {
                    w.waiting = None;
                    return Some(late);
                }
                Err(oneshot::error::TryRecvError::Empty) => return None,
                Err(oneshot::error::TryRecvError::Closed) => self.worker = None,
            }
        }
        if self.worker.is_none() {
            self.worker = Worker::start(self.entry.name(), env);
        }
        let Some(worker) = &mut self.worker else {
            return Some(Err(ReadError::Io));
        };
        let plan = self.entry.plan(now, timing.reread);
        let (reply, mut answer) = oneshot::channel();
        let sent = worker.tx.send(Request {
            path: PathBuf::from(self.entry.path()),
            last: plan.last,
            force: plan.force,
            reply,
        });
        if sent.is_err() {
            self.worker = None;
            return Some(Err(ReadError::Io));
        }
        match tokio::time::timeout(timing.read_timeout, &mut answer).await {
            Ok(Ok(result)) => Some(result),
            Ok(Err(_)) => {
                self.worker = None;
                Some(Err(ReadError::Io))
            }
            Err(_) => {
                worker.waiting = Some(answer);
                Some(Err(ReadError::Timeout))
            }
        }
    }
}

fn print(name: &str, say: &Say) {
    match say.level {
        Level::Info => info!(source = %name, "{}", say.text),
        Level::Warn => warn!(source = %name, "{}", say.text),
        Level::Debug => debug!(source = %name, "{}", say.text),
    }
}

/// REQ: FLT-006, API-010, T8.2, CLU-004 (ADR-267) — reads the lease files of `[[dnsmasq_leases]]`
/// until `stop`. Always spawned: with no entry it only looks at the configuration every look, so a
/// reload that adds the first one is picked up. The configuration is read at every look, so a
/// reload that adds, removes or changes an entry applies within one look; a removed entry, or one
/// whose path changed, clears its set at once.
pub(crate) async fn run(
    sources: Arc<crate::http::Sources>,
    stop: tokio::sync::watch::Receiver<bool>,
) {
    run_with(sources, stop, Timing::PRODUCTION, Env::production()).await;
}

pub(crate) async fn run_with(
    sources: Arc<crate::http::Sources>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    timing: Timing,
    env: Env,
) {
    let mut slots: BTreeMap<String, Slot> = BTreeMap::new();
    loop {
        let now = Instant::now();
        let cx = Cx {
            now,
            now_unix: (env.now_unix)(),
            euid: env.euid,
            store: &sources.pipeline.pushed_leases,
            status: &sources.pipeline.lease_files,
        };
        let config = sources.config.load_full();
        let router_macs = config.clients.router_macs;
        // An entry that is gone, or reads another path now, clears its set at once.
        slots.retain(|name, slot| {
            let keep = config
                .dnsmasq_leases
                .iter()
                .any(|e| e.name.as_str() == name && e.path.as_str() == slot.entry.path());
            if !keep {
                slot.entry.clear(&cx);
                info!(source = %name, "dnsmasq lease file: source removed or its path changed; its set is cleared");
            }
            keep
        });
        for e in &config.dnsmasq_leases {
            if let Some(slot) = slots.get_mut(e.name.as_str()) {
                slot.entry.set_identify(e.identify);
            } else {
                let entry = Entry::new(e.name.as_str(), e.path.as_str(), e.identify);
                print(entry.name(), &entry.start_line(router_macs));
                slots.insert(
                    e.name.as_str().to_owned(),
                    Slot {
                        entry,
                        worker: None,
                    },
                );
            }
        }
        drop(config);
        for slot in slots.values_mut() {
            if let Some(result) = slot.look(&env, timing, now).await {
                let cx = Cx {
                    now: Instant::now(),
                    now_unix: (env.now_unix)(),
                    ..cx
                };
                for say in slot.entry.apply(result, &cx) {
                    print(slot.entry.name(), &say);
                }
            }
        }
        tokio::select! {
            _ = stop.changed() => return,
            () = tokio::time::sleep(timing.look) => {}
        }
    }
}

#[cfg(test)]
#[path = "lease_reader_tests.rs"]
mod tests;
