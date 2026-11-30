//! REQ: CLU-001, CLU-004 — places on the cluster port for connections without a member
//! certificate (`spec/12` §3).
//!
//! Every connection holds a place in the **TLS pool** from its accept until its TLS handshake is
//! done (a member's too: nothing is known about a connection before that). A connection whose
//! handshake showed no member certificate then moves to the **unauthenticated pool** for the rest
//! of its life; a member's gives its place back and holds none.
//!
//! When a pool has no room, a new connection is not turned away: an older one is closed at once,
//! chosen by [`choose`]:
//! 1. **per address first**: when the new connection's address group already holds its share of
//!    places, one of that group's own places ends (the one that has come least far, then the
//!    oldest);
//! 2. **then the whole pool**: when the pool is full, a place that has come least far ends, of the
//!    address group that holds the most places, the oldest of that group's.
//!
//! How far a place has come only orders the TLS pool: no whole TLS `ClientHello` yet, then a
//! handshake under way. Every place in the unauthenticated pool counts as just as far, whether
//! its connection has made a request or not: there the address group holding the most places
//! loses one first, its oldest. A newcomer, such as a joining node between the end of its
//! handshake and its request, is young and usually from an address that holds few places, so it
//! outlives heavier and older places, also while its answer is being made.
//!
//! A connection that was told to close keeps its place until its socket is really closed, so the
//! pools bound open sockets, not just live connections. Such a place is never chosen again; only
//! when as many places as the pool holds are all closing is a new connection closed instead.
//!
//! Address groups are those of the DNS listeners' per-address cap (`wayline-net`'s
//! `peer_limit.rs`): an IPv4 address, an IPv4-mapped IPv6 address as its IPv4 address, and an
//! IPv6 /64 (a host rotates through its prefix; nodes whose addresses share one /64, as pods of
//! some IPv6 networks do, share that group's places).
//!
//! The choice is a pure function of the places as data ([`choose`]); [`Admission`] keeps both
//! pools under one lock, and a [`Place`] gives its place back when dropped, by a generation id
//! that is never reused, so a place can neither be given back twice nor leak when a close and a
//! move to the next pool race.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::Notify;

/// How far a connection has come; a place with less progress is closed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Progress {
    /// No whole TLS `ClientHello` yet.
    NoHello,
    /// Its TLS handshake is under way.
    InTls,
    /// Its TLS handshake is done (every place in the unauthenticated pool): whether it has made a
    /// request or not, it ranks the same.
    TlsDone,
}

impl Progress {
    const ALL: [Self; 3] = [Self::NoHello, Self::InTls, Self::TlsDone];

    fn as_u8(self) -> u8 {
        match self {
            Self::NoHello => 0,
            Self::InTls => 1,
            Self::TlsDone => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        Self::ALL
            .into_iter()
            .find(|p| p.as_u8() == v)
            .unwrap_or(Self::TlsDone)
    }
}

/// The address group a connection counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Group {
    /// An IPv4 address (or an IPv4-mapped IPv6 address).
    V4(u32),
    /// An IPv6 /64: its first 64 bits.
    V6(u64),
}

impl Group {
    pub(crate) fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(u32::from(v4)),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::V4(u32::from(v4)),
                None => Self::V6(u64::try_from(u128::from(v6) >> 64).unwrap_or(u64::MAX)),
            },
        }
    }
}

/// A place as [`choose`] sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Seat {
    /// The place's generation id.
    pub(crate) id: u64,
    pub(crate) group: Group,
    pub(crate) progress: Progress,
    /// When its connection was accepted, as a sequence number: lower is older.
    pub(crate) born: u64,
    /// It was told to close and its socket isn't closed yet: it holds its place, and isn't
    /// chosen again.
    pub(crate) closing: bool,
}

/// What a new connection from a group gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// There is room.
    Room,
    /// There is room once the place with this id ends (its connection is closed at once).
    End(u64),
    /// The places that could make room are all closing already: the new connection is closed.
    Full,
}

/// What a pool holds, as [`choose`] needs it: how many places in all, how many of them are
/// closing, and how many one address group holds (closing ones included).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    pub(crate) places: usize,
    pub(crate) closing: usize,
    pub(crate) by_group: HashMap<Group, usize>,
}

impl Held {
    fn of(&self, group: Group) -> usize {
        self.by_group.get(&group).copied().unwrap_or(0)
    }
}

/// REQ: CLU-001, CLU-004 — what a new connection from `group` gets in a pool of `max` places, at
/// most `per_group` for one address group, that holds `seats` (counted in `held`). The per-address
/// check comes first, then the whole pool's (module docs); closing places count, and are never
/// chosen. No allocation: the pool keeps `held` as its places come and go.
pub(crate) fn choose<I>(
    seats: I,
    held: &Held,
    group: Group,
    max: usize,
    per_group: usize,
) -> Decision
where
    I: IntoIterator<Item = Seat>,
    I::IntoIter: Clone,
{
    // As many closing as the pool has places: at most twice the pool's sockets are open.
    if held.closing >= max {
        return Decision::Full;
    }
    let seats = seats.into_iter().filter(|s| !s.closing);
    // 1. Per address: that group's own place with the least progress, the oldest of those (in the
    //    unauthenticated pool every place has come as far, so: the group's oldest).
    if held.of(group) >= per_group {
        return seats
            .filter(|s| s.group == group)
            .min_by_key(|s| (s.progress, s.born))
            .map_or(Decision::Full, |s| Decision::End(s.id));
    }
    if held.places < max {
        return Decision::Room;
    }
    // 2. The whole pool: the least progress (in the unauthenticated pool all are as far); of those,
    //    the group holding the most places; in it, the oldest (between groups that hold as many,
    //    the one whose such place is oldest).
    let Some(least) = seats.clone().map(|s| s.progress).min() else {
        return Decision::Full;
    };
    seats
        .filter(|s| s.progress == least)
        .min_by_key(|s| (Reverse(held.of(s.group)), s.born))
        .map_or(Decision::Full, |s| Decision::End(s.id))
}

/// What a place's connection and the pools share: how far the connection has come, and whether
/// it was told to close.
#[derive(Debug)]
pub(crate) struct Signal {
    progress: AtomicU8,
    closing: AtomicBool,
    wake: Notify,
}

impl Signal {
    fn new(progress: Progress) -> Arc<Self> {
        Arc::new(Self {
            progress: AtomicU8::new(progress.as_u8()),
            closing: AtomicBool::new(false),
            wake: Notify::new(),
        })
    }

    /// The connection came this far (progress never goes back).
    pub(crate) fn advance(&self, p: Progress) {
        self.progress.fetch_max(p.as_u8(), Ordering::AcqRel);
    }

    pub(crate) fn progress(&self) -> Progress {
        Progress::from_u8(self.progress.load(Ordering::Acquire))
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.wake.notify_waiters();
    }

    /// Resolves once the connection is told to close (at once if it already was).
    pub(crate) async fn closed(&self) {
        loop {
            let woken = self.wake.notified();
            let mut woken = std::pin::pin!(woken);
            woken.as_mut().enable();
            if self.is_closing() {
                return;
            }
            woken.await;
        }
    }
}

/// One place in a pool.
#[derive(Debug)]
struct Entry {
    group: Group,
    born: u64,
    signal: Arc<Signal>,
}

/// One pool: at most `max` places, `per_group` for one address group.
#[derive(Debug)]
struct Pool {
    max: usize,
    per_group: usize,
    places: HashMap<u64, Entry>,
    /// Kept as places come, go and are told to close (only [`Pool::take`] tells one to).
    held: Held,
}

impl Pool {
    fn new(max: usize, per_group: usize) -> Self {
        Self {
            max,
            per_group,
            places: HashMap::new(),
            held: Held::default(),
        }
    }

    /// Takes place `id` for a connection from `group`, closing an older one when needed (the
    /// victim's signal is told at once); `false` when there's no room to make.
    fn take(&mut self, id: u64, group: Group, born: u64, signal: &Arc<Signal>) -> bool {
        let seats = self.places.iter().map(|(&id, e)| Seat {
            id,
            group: e.group,
            progress: e.signal.progress(),
            born: e.born,
            closing: e.signal.is_closing(),
        });
        match choose(seats, &self.held, group, self.max, self.per_group) {
            Decision::Full => return false,
            Decision::End(victim) => {
                if let Some(v) = self.places.get(&victim)
                    && !v.signal.is_closing()
                {
                    v.signal.close();
                    self.held.closing += 1;
                }
            }
            Decision::Room => {}
        }
        self.places.insert(
            id,
            Entry {
                group,
                born,
                signal: Arc::clone(signal),
            },
        );
        self.held.places += 1;
        *self.held.by_group.entry(group).or_insert(0) += 1;
        true
    }

    /// Gives place `id` back, if it is still there.
    fn remove(&mut self, id: u64) {
        let Some(e) = self.places.remove(&id) else {
            return;
        };
        self.held.places = self.held.places.saturating_sub(1);
        if e.signal.is_closing() {
            self.held.closing = self.held.closing.saturating_sub(1);
        }
        if let Some(n) = self.held.by_group.get_mut(&e.group) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.held.by_group.remove(&e.group);
            }
        }
    }

    /// What the pool holds, counted afresh from its places (tests check `held` against it).
    #[cfg(test)]
    fn recount(&self) -> Held {
        let mut held = Held::default();
        for e in self.places.values() {
            held.places += 1;
            held.closing += usize::from(e.signal.is_closing());
            *held.by_group.entry(e.group).or_insert(0) += 1;
        }
        held
    }
}

#[derive(Debug)]
struct Pools {
    /// The next generation id: never reused.
    next: u64,
    tls: Pool,
    unauthenticated: Pool,
}

impl Pools {
    fn pool(&mut self, which: Which) -> &mut Pool {
        match which {
            Which::Tls => &mut self.tls,
            Which::Unauthenticated => &mut self.unauthenticated,
        }
    }

    fn next_id(&mut self) -> u64 {
        self.next = self.next.wrapping_add(1);
        self.next
    }
}

/// Which pool a place is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Tls,
    Unauthenticated,
}

/// REQ: CLU-001, CLU-004 — the cluster port's two pools, under one lock.
#[derive(Debug)]
pub(crate) struct Admission {
    pools: Mutex<Pools>,
}

impl Admission {
    /// Pools of `(places, per address group)`: `tls` while handshakes run, `unauthenticated` for
    /// connections without a member certificate after theirs.
    pub(crate) fn new(tls: (usize, usize), unauthenticated: (usize, usize)) -> Arc<Self> {
        Arc::new(Self {
            pools: Mutex::new(Pools {
                next: 0,
                tls: Pool::new(tls.0, tls.1),
                unauthenticated: Pool::new(unauthenticated.0, unauthenticated.1),
            }),
        })
    }

    /// REQ: CLU-001 — a TLS place for a connection from `ip`, accepted as the `born`-th, before
    /// anything is read from it. `None`: the places that could make room are all closing; the new
    /// connection is closed.
    pub(crate) fn enter(self: &Arc<Self>, ip: IpAddr, born: u64) -> Option<Place> {
        let group = Group::of(ip);
        let signal = Signal::new(Progress::NoHello);
        let mut pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        let id = pools.next_id();
        pools.tls.take(id, group, born, &signal).then(|| Place {
            admission: Arc::clone(self),
            which: Which::Tls,
            id,
            group,
            born,
            signal,
        })
    }

    /// Places held now: `(TLS pool, unauthenticated pool)`, closing ones included.
    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        let pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        for pool in [&pools.tls, &pools.unauthenticated] {
            assert_eq!(
                pool.held,
                pool.recount(),
                "the counts kept match the places"
            );
        }
        (pools.tls.places.len(), pools.unauthenticated.places.len())
    }
}

/// A connection's place in a pool; dropping it gives the place back (do that once its socket is
/// closed). A place already gone (moved, or never taken) is left alone: ids are never reused.
#[derive(Debug)]
pub(crate) struct Place {
    admission: Arc<Admission>,
    which: Which,
    id: u64,
    group: Group,
    born: u64,
    signal: Arc<Signal>,
}

impl Place {
    /// What this place's connection shares with the pools (its progress, whether to close).
    pub(crate) fn signal(&self) -> &Arc<Signal> {
        &self.signal
    }

    /// REQ: CLU-001 — after a TLS handshake without a member certificate: takes a place in the
    /// unauthenticated pool (progress: TLS done, for the rest of its life) and gives this TLS
    /// place back, in one step under the lock. `Err(self)`, still holding its TLS place, when this
    /// connection was told to close meanwhile, or when the unauthenticated places that could make
    /// room are all closing: the connection is then closed, and its place dropped after its socket.
    pub(crate) fn promote(self) -> Result<Self, Self> {
        let signal = Signal::new(Progress::TlsDone);
        let mut pools = self
            .admission
            .pools
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.which != Which::Tls || self.signal.is_closing() {
            drop(pools);
            return Err(self);
        }
        let id = pools.next_id();
        if !pools
            .unauthenticated
            .take(id, self.group, self.born, &signal)
        {
            drop(pools);
            return Err(self);
        }
        pools.tls.remove(self.id);
        drop(pools);
        // `self` is dropped on return: its TLS place is already gone, and ids are never reused.
        Ok(Self {
            admission: Arc::clone(&self.admission),
            which: Which::Unauthenticated,
            id,
            group: self.group,
            born: self.born,
            signal,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut pools = self
            .admission
            .pools
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pools.pool(self.which).remove(self.id);
    }
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
