//! Hot-path capture (OBS-002): one wait-free SPSC byte ring per producing thread.
//!
//! A thread gets its ring on its first event (one allocation and one short lock per thread
//! for its lifetime). After that, emitting is a thread-local lookup, a stack encode, and one
//! `push_entire_slice`: a whole record or nothing, never blocking. A full ring drops the
//! event and counts it; counters and histograms in [`crate::Metrics`] never drop.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rtrb::{Consumer, Producer, RingBuffer};

use crate::agg::Aggregates;
use crate::event::{self, MAX_RECORD, QueryEvent, Record, UpstreamEvent};

/// Per-ring counters, written by the producing thread and read by scrapes.
#[derive(Debug, Default)]
pub struct RingStats {
    pub emitted: AtomicU64,
    pub dropped: AtomicU64,
}

/// A ring's consumer end, held by the drainer.
#[derive(Debug)]
struct RingEnd {
    consumer: Consumer<u8>,
}

/// Where events go: hands out per-thread rings and collects their consumer ends.
#[derive(Debug)]
pub struct Hub {
    id: u64,
    ring_bytes: usize,
    /// Rings registered since the drainer last looked.
    pending: Mutex<Vec<Consumer<u8>>>,
    /// Every ring's name and counters, for `/metrics`.
    stats: Mutex<Vec<(String, Arc<RingStats>)>>,
    /// Wall clock = `epoch_us` + (instant − `epoch_at`): one clock read per query, not two.
    /// `epoch_us` moves when the system clock steps (see [`Hub::resync_clock`]).
    epoch_at: Instant,
    epoch_us: AtomicU64,
    /// Clock steps followed so far, and the latest one (microseconds, signed).
    clock_steps: AtomicU64,
    clock_step_us: AtomicI64,
    /// What the aggregator thread has folded in so far.
    aggregates: Mutex<Aggregates>,
    /// The privacy level the analytics follow ([`Hub::set_privacy`]).
    privacy: AtomicU8,
    /// REQ: OBS-022 — queries left out of the analytics and every sink, and how many so far.
    exclusions: Mutex<Option<Arc<crate::exclude::Exclusions>>>,
    excluded: AtomicU64,
    /// REQ: FLT-017 — pod address → workload analytics key, read once per drain.
    workload_keys: Mutex<Option<Arc<crate::workload::Keys>>>,
    /// REQ: OBS-001 (ADR-218) — `client_ref` → client-ID device key (the two newest spans), read
    /// once per drain; `None` while no device has an `id:` key.
    client_ids: Mutex<Option<Arc<crate::client_id::Spans>>>,
}

static NEXT_HUB: AtomicU64 = AtomicU64::new(1);

/// A difference between the wall clock and the epoch-derived time at least this large is a
/// step the epoch follows. NTP slewing adjusts `Instant`'s clock too, so only a step
/// (`settimeofday`: the first sync on a Pi without an RTC, a resumed VM) ever gets here.
pub const CLOCK_STEP_US: u64 = 1_000_000;

/// Microseconds since the Unix epoch, now.
fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

/// This thread's producer for one hub.
struct Local {
    hub: u64,
    producer: Producer<u8>,
    stats: Arc<RingStats>,
}

thread_local! {
    /// Usually one entry; tests create several hubs per thread.
    static LOCAL: RefCell<Vec<Local>> = const { RefCell::new(Vec::new()) };
}

impl Hub {
    /// `ring_bytes` per producing thread (rounded up to the largest record).
    pub fn new(ring_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            id: NEXT_HUB.fetch_add(1, Ordering::Relaxed),
            ring_bytes: ring_bytes.max(MAX_RECORD * 4),
            pending: Mutex::new(Vec::new()),
            stats: Mutex::new(Vec::new()),
            epoch_at: Instant::now(),
            epoch_us: AtomicU64::new(wall_us()),
            clock_steps: AtomicU64::new(0),
            clock_step_us: AtomicI64::new(0),
            aggregates: Mutex::new(Aggregates::new()),
            privacy: AtomicU8::new(0),
            exclusions: Mutex::new(None),
            excluded: AtomicU64::new(0),
            workload_keys: Mutex::new(None),
            client_ids: Mutex::new(None),
        })
    }

    /// Wall-clock microseconds for an `Instant` taken during this process.
    pub fn ts_us(&self, at: Instant) -> u64 {
        self.epoch_us
            .load(Ordering::Relaxed)
            .saturating_add(self.since_epoch(at))
    }

    fn since_epoch(&self, at: Instant) -> u64 {
        let since = at.saturating_duration_since(self.epoch_at);
        u64::try_from(since.as_micros()).unwrap_or(u64::MAX)
    }

    /// REQ: OBS-001, OBS-004 — keeps event time on the wall clock. `Instant` doesn't follow
    /// a clock step, and a Pi has no RTC: it starts on the clock it shut down with and sets
    /// it from NTP only once DNS answers, so with a fixed epoch every later event, query-log
    /// row, and rollup minute would carry the old offset until a restart. The aggregator
    /// thread calls this every drain (one clock read); the query path still reads one
    /// atomic. Returns the step followed, if any.
    pub fn resync_clock(&self) -> Option<i64> {
        self.resync_to(wall_us(), Instant::now())
    }

    /// [`Self::resync_clock`] for a reading `wall_us` of the wall clock taken at `at`.
    pub fn resync_to(&self, wall_us: u64, at: Instant) -> Option<i64> {
        let expected = self.ts_us(at);
        let step = i64::try_from(wall_us)
            .unwrap_or(i64::MAX)
            .saturating_sub(i64::try_from(expected).unwrap_or(i64::MAX));
        if step.unsigned_abs() < CLOCK_STEP_US {
            return None;
        }
        self.epoch_us.store(
            wall_us.saturating_sub(self.since_epoch(at)),
            Ordering::Relaxed,
        );
        self.clock_steps.fetch_add(1, Ordering::Relaxed);
        self.clock_step_us.store(step, Ordering::Relaxed);
        Some(step)
    }

    /// REQ: OBS-009 (`spec/06` §4, review 04-04) — the query log's privacy level, which the
    /// in-memory analytics follow too: from the next drain on, they get names hashed (1+)
    /// and no client addresses (2+). The query log, tail, and sinks apply it themselves.
    pub fn set_privacy(&self, level: u8) {
        self.privacy.store(level, Ordering::Relaxed);
    }

    /// REQ: OBS-041 — the live query-log privacy level in force (`0..=3`).
    pub fn privacy(&self) -> u8 {
        self.privacy.load(Ordering::Relaxed)
    }

    /// REQ: OBS-022 (T12.1) — from the next drain on, queries these match are left out of the
    /// analytics and every sink (`None` or empty: nothing is).
    pub fn set_exclusions(&self, x: Option<crate::exclude::Exclusions>) {
        *self
            .exclusions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = x.filter(|x| !x.is_empty()).map(Arc::new);
    }

    /// REQ: FLT-017 (ADR-150) — from the next drain on, a query from one of these pod addresses
    /// counts in the analytics under its workload's key. `Some` (even empty) means workloads
    /// are kept: the analytics then hold other addresses briefly ([`Hold`]); `None` means
    /// Kubernetes is off and nothing waits.
    pub fn set_workload_keys(&self, keys: Option<crate::workload::Keys>) {
        *self
            .workload_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = keys.map(Arc::new);
    }

    /// The pod address → workload key map in force (for replays from the query log).
    pub fn workload_keys(&self) -> Option<Arc<crate::workload::Keys>> {
        self.workload_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// REQ: OBS-001 (ADR-218) — the device list changed at `at_us`: from then on a query of a device
    /// in `refs` (`client_ref` → its key: the devices with an `id:` key) counts in the analytics
    /// under that key; one from before still counts by the list it was made with (the previous
    /// span is kept). Nothing is kept while no device ever had an `id:` key, so the drainer then
    /// does nothing more per event than check the address's prefix.
    pub fn switch_client_ids(&self, at_us: u64, refs: Vec<(u32, [u8; 16])>) {
        let mut slot = self
            .client_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() && refs.is_empty() {
            return;
        }
        let mut spans = slot.as_deref().cloned().unwrap_or_default();
        if spans.push(at_us, refs) {
            let live = spans.newest(2);
            *slot = live.any().then(|| Arc::new(live));
        }
    }

    /// The client-ID spans the drainer keys by now (`None`: no device has an `id:` key).
    pub fn client_ids(&self) -> Option<Arc<crate::client_id::Spans>> {
        self.client_ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Queries left out so far ([`Self::set_exclusions`]), for `/metrics`.
    pub fn excluded_total(&self) -> u64 {
        self.excluded.load(Ordering::Relaxed)
    }

    /// The exclusions in force, read once per drain.
    fn exclusions(&self) -> Option<Arc<crate::exclude::Exclusions>> {
        self.exclusions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether `r` is left out (counting it when it is).
    fn left_out(&self, x: Option<&crate::exclude::Exclusions>, r: &Record) -> bool {
        let out = x.is_some_and(|x| x.excludes(r));
        if out {
            self.excluded.fetch_add(1, Ordering::Relaxed);
        }
        out
    }

    /// Clock steps followed so far and the latest one (microseconds), for `/metrics`.
    pub fn clock_steps(&self) -> (u64, i64) {
        (
            self.clock_steps.load(Ordering::Relaxed),
            self.clock_step_us.load(Ordering::Relaxed),
        )
    }

    /// Records a client transaction. Wait-free; drops (and counts) if this thread's ring is
    /// full. `name` is the wire-format qname.
    // REQ: OBS-001, OBS-002
    pub fn emit_query(&self, ev: &QueryEvent, name: &[u8]) {
        let mut buf = [0u8; MAX_RECORD];
        let len = event::encode_query(ev, name, &mut buf);
        self.push(&buf[..len]);
    }

    /// Records an upstream exchange.
    pub fn emit_upstream(&self, ev: &UpstreamEvent) {
        let mut buf = [0u8; MAX_RECORD];
        let len = event::encode_upstream(ev, &mut buf);
        self.push(&buf[..len]);
    }

    fn push(&self, record: &[u8]) {
        LOCAL.with(|cell| {
            // Re-entrancy is impossible here, but never panic on the query path.
            let Ok(mut locals) = cell.try_borrow_mut() else {
                return;
            };
            let i = if let Some(i) = locals.iter().position(|l| l.hub == self.id) {
                i
            } else {
                // Producers of hubs that are gone (tests) are freed on the way.
                locals.retain(|l| !l.producer.is_abandoned());
                locals.push(self.register());
                locals.len() - 1
            };
            let l = &mut locals[i];
            if l.producer.push_entire_slice(record).is_ok() {
                l.stats.emitted.fetch_add(1, Ordering::Relaxed);
            } else {
                l.stats.dropped.fetch_add(1, Ordering::Relaxed);
            }
        });
    }

    /// A new ring for the calling thread.
    fn register(&self) -> Local {
        let (producer, consumer) = RingBuffer::new(self.ring_bytes);
        let stats = Arc::new(RingStats::default());
        let name = std::thread::current().name().map_or_else(
            || format!("{:?}", std::thread::current().id()),
            str::to_owned,
        );
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(consumer);
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name, Arc::clone(&stats)));
        Local {
            hub: self.id,
            producer,
            stats,
        }
    }

    /// Per-ring (thread name, emitted, dropped), for `telemetry_dropped_total{ring}`.
    pub fn ring_stats(&self) -> Vec<(String, u64, u64)> {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(n, s)| {
                (
                    n.clone(),
                    s.emitted.load(Ordering::Relaxed),
                    s.dropped.load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    /// REQ: OBS-041 — events the rings have dropped so far, summed without allocating (unlike
    /// [`Self::ring_stats`], which copies every ring's name): the aggregator thread reads it
    /// when a 5-minute slot starts and when it closes, to tell a slot that may be missing
    /// clients.
    pub fn dropped_total(&self) -> u64 {
        self.stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .fold(0u64, |a, (_, s)| {
                a.saturating_add(s.dropped.load(Ordering::Relaxed))
            })
    }

    /// The aggregates (live windows, top-K, histograms). Hold the guard briefly: the
    /// aggregator thread needs it every drain.
    pub fn aggregates(&self) -> MutexGuard<'_, Aggregates> {
        self.aggregates
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the aggregator thread (`spec/06` §2): drains every ring each `period`, folds
    /// the events into [`Hub::aggregates`], and passes each to `sink` (the query log). Stops
    /// when the handle is dropped; the sink is dropped on the thread after a final drain.
    pub fn spawn_aggregator(
        self: &Arc<Self>,
        period: Duration,
        mut sink: Option<Box<dyn Sink>>,
    ) -> std::io::Result<Aggregator> {
        let stop = Arc::new(AtomicBool::new(false));
        let (hub, flag) = (Arc::clone(self), Arc::clone(&stop));
        let thread = std::thread::Builder::new()
            .name("wayline-telemetry".into())
            .spawn(move || {
                let mut drainer = hub.drainer();
                let mut hold = Hold::default();
                loop {
                    let done = flag.load(Ordering::Acquire);
                    let t = Instant::now();
                    let clock_stepped = hub.resync_clock().is_some();
                    {
                        let level = hub.privacy.load(Ordering::Relaxed);
                        let excluded = hub.exclusions();
                        let keys = hub.workload_keys();
                        let ids = hub.client_ids();
                        let mut agg = hub.aggregates();
                        let analytics =
                            |agg: &mut Aggregates, sink: &mut Option<Box<dyn Sink>>, k: &Record| {
                                agg.record_private(k, level);
                                if let Some(s) = sink.as_mut() {
                                    s.record_analytics(k);
                                }
                            };
                        let now = Instant::now();
                        hold.release(keys.as_ref(), now, |k| analytics(&mut agg, &mut sink, k));
                        drainer.drain(|mut r| {
                            // REQ: OBS-020 — the listener probes stay out of the analytics,
                            // the query log, and every export; so do excluded queries (OBS-022).
                            if r.is_probe() || hub.left_out(excluded.as_deref(), &r) {
                                return;
                            }
                            // REQ: FLT-017 — the sinks that log a query get it now, with the
                            // pod's address; the analytics count a pod's query under its
                            // workload's key, and may see an unknown address's query late.
                            if let Some(s) = sink.as_mut() {
                                s.record_log(&r);
                            }
                            // REQ: OBS-001 (ADR-218) — a client-ID device's query under its
                            // key, before the privacy level and the workload keys.
                            rekey(ids.as_deref(), &mut r);
                            hold.offer(keys.as_deref(), r, now, |k| {
                                analytics(&mut agg, &mut sink, k);
                            });
                        });
                        // REQ: OBS-041 — the slots that ended become client sets (two integer
                        // compares on a tick that closes none); at privacy level 2 and above
                        // none, and the slot the clock is in is hidden.
                        let now_s = hub.ts_us(Instant::now()) / 1_000_000;
                        if clock_stepped {
                            agg.client_slots_clock_step(now_s);
                        }
                        agg.close_client_slots(now_s, level, || hub.dropped_total());
                    }
                    if let Some(s) = sink.as_mut() {
                        s.tick(Instant::now());
                    }
                    if done {
                        break;
                    }
                    std::thread::sleep(period.saturating_sub(t.elapsed()));
                }
                // Whatever is still held counts as it is.
                {
                    let level = hub.privacy.load(Ordering::Relaxed);
                    let mut agg = hub.aggregates();
                    hold.flush(hub.workload_keys().as_deref(), |k| {
                        agg.record_private(k, level);
                        if let Some(s) = sink.as_mut() {
                            s.record_analytics(k);
                        }
                    });
                }
                drop(sink);
            })?;
        Ok(Aggregator {
            stop,
            thread: Some(thread),
        })
    }

    /// One drain into the aggregates. Returns the number of records.
    pub fn drain_once(&self, drainer: &mut Drainer) -> usize {
        let level = self.privacy.load(Ordering::Relaxed);
        let excluded = self.exclusions();
        let keys = self.workload_keys();
        let ids = self.client_ids();
        let mut agg = self.aggregates();
        drainer.drain(|mut r| {
            if !r.is_probe() && !self.left_out(excluded.as_deref(), &r) {
                rekey(ids.as_deref(), &mut r);
                let keyed = keyed(keys.as_deref(), &r);
                agg.record_private(keyed.as_ref().unwrap_or(&r), level);
            }
        })
    }

    /// The single consumer of this hub's rings.
    pub fn drainer(self: &Arc<Self>) -> Drainer {
        Drainer {
            hub: Arc::clone(self),
            rings: Vec::new(),
            scratch: Vec::new(),
        }
    }
}

/// REQ: OBS-001 (ADR-218, conditions 4 and 5) — `r` as the analytics count it, before the privacy
/// level is applied: a transport address inside a key prefix is the one forged value (it can never
/// stand for a workload or a device), then a query of a device that has an `id:` key, whatever
/// recognized it, is under that device's key, by the span in force at the query's time. Two
/// 8-byte comparisons per query event, plus two binary searches while some device has an ID.
#[inline]
pub fn rekey(ids: Option<&crate::client_id::Spans>, r: &mut Record) {
    if let Record::Query(e, _) = r {
        e.client_ip = crate::client_id::unforged(e.client_ip);
        if let Some(k) = ids.and_then(|s| s.key_at(e.client_ref, e.ts_us)) {
            e.client_ip = k;
        }
    }
}

/// REQ: FLT-017 (ADR-150) — `r` with a pod's address replaced by its workload's analytics key,
/// when it's a query from a known pod address. One hash lookup per query event, only while
/// some workload is known.
pub fn keyed(keys: Option<&crate::workload::Keys>, r: &Record) -> Option<Record> {
    let keys = keys?;
    match r {
        Record::Query(e, name) => keys.get(&e.client_ip).map(|k| {
            let mut e = *e;
            e.client_ip = *k;
            Record::Query(e, *name)
        }),
        Record::Upstream(_) => None,
    }
}

/// How long the analytics wait for a query from an address no workload holds yet.
/// REQ: FLT-017 (ADR-150) — a new pod (a `CronJob` run) asks DNS as soon as it starts, often
/// before the watch event that gives its address arrives; the analytics would count it as a
/// new device under its bare address. The query log is never held.
pub const WORKLOAD_HOLD: Duration = Duration::from_secs(2);
/// At most this many held records (about 300 bytes each); past it the oldest go out early.
pub const WORKLOAD_HOLD_MAX: usize = 8192;

/// REQ: FLT-017 (ADR-150) — the analytics' short wait for unknown addresses while some workload
/// is known. Records for addresses the table names never wait; every other query waits up to
/// [`WORKLOAD_HOLD`] and is keyed when it goes out. A change to the table lets everything
/// out at once, keyed by the new table, so each address's records stay in order.
#[derive(Debug, Default)]
pub struct Hold {
    held: std::collections::VecDeque<(Instant, Record)>,
    /// The table the held records were last checked against.
    keys: Option<Arc<crate::workload::Keys>>,
}

impl Hold {
    /// Lets out what has waited long enough, or everything if the table changed (or there is
    /// none any more).
    pub fn release(
        &mut self,
        keys: Option<&Arc<crate::workload::Keys>>,
        now: Instant,
        mut out: impl FnMut(&Record),
    ) {
        let same = match (keys, self.keys.as_ref()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.keys = keys.cloned();
            self.flush(keys.map(Arc::as_ref), out);
            return;
        }
        while let Some((at, _)) = self.held.front()
            && now.duration_since(*at) >= WORKLOAD_HOLD
        {
            if let Some((_, r)) = self.held.pop_front() {
                out(keyed(keys.map(Arc::as_ref), &r).as_ref().unwrap_or(&r));
            }
        }
        self.shrink();
    }

    /// One drained record: out now if it is keyed (or not a query, or no workload is known),
    /// held otherwise.
    pub fn offer(
        &mut self,
        keys: Option<&crate::workload::Keys>,
        r: Record,
        now: Instant,
        mut out: impl FnMut(&Record),
    ) {
        let Some(k) = keys else {
            out(&r);
            return;
        };
        if let Some(kr) = keyed(Some(k), &r) {
            out(&kr);
            return;
        }
        // The node itself (its probes, local programs) is never a pod: nothing to wait for. Nor is
        // a client-ID device's key or the forged value (REQ: OBS-001, ADR-218).
        let own = match &r {
            Record::Query(e, _) => {
                is_own_loopback(&e.client_ip) || crate::client_id::is_synthetic(&e.client_ip)
            }
            Record::Upstream(_) => true,
        };
        if own {
            out(&r);
            return;
        }
        if self.held.len() >= WORKLOAD_HOLD_MAX
            && let Some((_, old)) = self.held.pop_front()
        {
            out(keyed(Some(k), &old).as_ref().unwrap_or(&old));
        }
        self.held.push_back((now, r));
    }

    /// Lets everything out, keyed by `keys`.
    pub fn flush(&mut self, keys: Option<&crate::workload::Keys>, mut out: impl FnMut(&Record)) {
        for (_, r) in self.held.drain(..) {
            out(keyed(keys, &r).as_ref().unwrap_or(&r));
        }
        self.shrink();
    }

    /// Records waiting now.
    pub fn len(&self) -> usize {
        self.held.len()
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Gives back a burst's memory once it has gone out.
    fn shrink(&mut self) {
        if self.held.is_empty() && self.held.capacity() > 1024 {
            self.held = std::collections::VecDeque::new();
        }
    }
}

/// `127.0.0.1` (v4-mapped) or `::1`.
fn is_own_loopback(ip: &[u8; 16]) -> bool {
    *ip == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1]
        || *ip == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
}

/// Receives every drained record on the aggregator thread (the query log's write path).
/// Must not block for long: it runs between ring drains.
pub trait Sink: Send {
    fn record(&mut self, r: &Record);
    /// REQ: FLT-017 — the record as it happened, with a Kubernetes pod's address, as soon as
    /// it is drained. The sinks that log what happened take this (the default).
    fn record_log(&mut self, r: &Record) {
        self.record(r);
    }
    /// REQ: FLT-017 — the same record for per-device analytics (the anomaly engine): a pod's
    /// address replaced by its workload's analytics key, up to [`WORKLOAD_HOLD`] late for an
    /// address no workload holds yet. Default: nothing.
    fn record_analytics(&mut self, keyed: &Record) {
        let _ = keyed;
    }
    /// Called after every drain, for time-based work such as flushing aged blocks.
    fn tick(&mut self, _now: Instant) {}
}

/// Stops and joins the aggregator thread when dropped.
#[derive(Debug)]
pub struct Aggregator {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Aggregator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Reads every ring (owned by the aggregator thread, or a test).
#[derive(Debug)]
pub struct Drainer {
    hub: Arc<Hub>,
    rings: Vec<RingEnd>,
    scratch: Vec<u8>,
}

impl Drainer {
    /// Decodes every complete record currently in the rings, calling `f` for each. Returns
    /// the number of records.
    pub fn drain(&mut self, mut f: impl FnMut(Record)) -> usize {
        {
            let mut pending = self
                .hub
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.rings
                .extend(pending.drain(..).map(|consumer| RingEnd { consumer }));
        }
        let mut n = 0;
        for ring in &mut self.rings {
            let avail = ring.consumer.slots();
            if avail == 0 {
                continue;
            }
            let Ok(chunk) = ring.consumer.read_chunk(avail) else {
                continue;
            };
            let (a, b) = chunk.as_slices();
            self.scratch.clear();
            self.scratch.extend_from_slice(a);
            self.scratch.extend_from_slice(b);
            chunk.commit_all();
            // Producers commit whole records, so the chunk holds only complete ones.
            let mut pos = 0;
            while let Some(len) = event::record_len(&self.scratch[pos..]) {
                let Some(rec) = self.scratch.get(pos..pos + len) else {
                    break;
                };
                if let Some(r) = event::decode(rec) {
                    f(r);
                    n += 1;
                }
                pos += len;
            }
        }
        // A thread that exited leaves an empty, abandoned ring behind.
        self.rings
            .retain(|r| !(r.consumer.is_abandoned() && r.consumer.slots() == 0));
        n
    }
}
