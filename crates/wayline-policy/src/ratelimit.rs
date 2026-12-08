//! Per-client rate limiting with token buckets (REQ: DNS-014).
//!
//! Sharded maps keyed by the client's address prefix. A known client's check is a shard lock,
//! a hash lookup, and a few float operations — no allocation. New clients take a map slot, up to
//! a fixed cap per shard (ADR-250): at the cap, a few buckets are looked at in clock order and the
//! first one that is full again (idle long enough that dropping it changes nothing) makes room;
//! if none is, the new client shares one overflow bucket with the others that find no room.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::Instant;

use parking_lot::Mutex;
use wayline_config::{Cidr, RateLimitConfig};

const SHARDS: usize = 32;
/// REQ: DNS-014 (ADR-250) — max tracked buckets per shard: a hard bound, not a prune threshold.
const MAX_PER_SHARD: usize = 4096;
/// REQ: DNS-014 (ADR-250) — how many buckets a new client's arrival at a full shard looks at, at
/// most, for one that is full again: a fixed cost, never a scan.
const PROBES: usize = 8;
/// REQ: DNS-014, FLT-006 (ADR-238) — how many clients' limits a forwarder has for all it names.
// ponytail: a fixed factor; make it a key if an operator needs another.
const FORWARDER_SHARE: f64 = 10.0;

/// What a bucket counts: a client's own queries, or those a forwarder names clients in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Counted {
    Client,
    Forwarder,
}

impl Counted {
    fn share(self) -> f64 {
        match self {
            Self::Client => 1.0,
            Self::Forwarder => FORWARDER_SHARE,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

type Key = (u128, Counted);

/// One shard: the buckets, the order they are looked at in when the shard is full, and the bucket
/// of the clients it has no room for.
#[derive(Debug, Default)]
struct Part {
    map: HashMap<Key, Bucket>,
    /// Exactly the keys of `map` (they leave only through [`RateLimiter::make_room`]): the front
    /// is looked at next, and a bucket still in use goes to the back.
    order: VecDeque<Key>,
    /// One bucket for every client the shard has no room for, [`FORWARDER_SHARE`] clients' worth.
    overflow: Option<Bucket>,
}

type Shard = Mutex<Part>;

/// Token-bucket limiter: each client may burst up to `queries` and refills at
/// `queries / window` per second.
#[derive(Debug)]
pub struct RateLimiter {
    shards: Box<[Shard]>,
    capacity: f64,
    per_sec: f64,
    exempt: Vec<Cidr>,
    v4_prefix: u8,
    v6_prefix: u8,
}

impl RateLimiter {
    /// `None` when rate limiting is disabled.
    pub fn new(cfg: &RateLimitConfig) -> Option<Self> {
        if !cfg.enabled || cfg.queries == 0 || cfg.window_secs == 0 {
            return None;
        }
        Some(Self {
            shards: (0..SHARDS).map(|_| Mutex::new(Part::default())).collect(),
            capacity: f64::from(cfg.queries),
            per_sec: f64::from(cfg.queries) / f64::from(cfg.window_secs),
            exempt: cfg.exempt.clone(),
            v4_prefix: cfg.ipv4_prefix.min(32),
            v6_prefix: cfg.ipv6_prefix.min(128),
        })
    }

    /// Bucket key: the client address masked to the configured prefix. IPv4 keys carry a
    /// marker bit so they never collide with IPv6 keys.
    fn key(&self, ip: IpAddr) -> u128 {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            IpAddr::V4(_) => ip,
        };
        match ip {
            IpAddr::V4(v4) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.v4_prefix))
                    .unwrap_or(0);
                (1u128 << 127) | u128::from(u32::from(v4) & mask)
            }
            IpAddr::V6(v6) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.v6_prefix))
                    .unwrap_or(0);
                (u128::from(v6) & mask) & !(1u128 << 127)
            }
        }
    }

    /// True if the query is allowed; consumes one token.
    pub fn check(&self, ip: IpAddr, now: Instant) -> bool {
        self.exempt(ip) || self.take(ip, Counted::Client, now)
    }

    /// REQ: DNS-014, FLT-006 (ADR-238) — [`RateLimiter::check`] of a query that the trusted
    /// `forwarder` sent for `client`: the client has its own limit, and the forwarder one for all
    /// it names, [`FORWARDER_SHARE`] times as large, so that a new name for every query doesn't
    /// escape the limit (nor, as it comes first, fill the table). Exempting one leaves the other.
    pub fn check_forwarded(&self, client: IpAddr, forwarder: IpAddr, now: Instant) -> bool {
        let shared = !self.exempt(forwarder);
        if shared && !self.take(forwarder, Counted::Forwarder, now) {
            return false;
        }
        let allowed = self.check(client, now);
        if shared && !allowed {
            // A client over its own limit doesn't use up the others' share.
            self.give_back(forwarder);
        }
        allowed
    }

    fn exempt(&self, ip: IpAddr) -> bool {
        self.exempt.iter().any(|n| n.contains(ip))
    }

    fn shard(&self, key: u128) -> &Shard {
        // Fibonacci hashing of the key's halves picks the shard.
        let bytes = key.to_le_bytes();
        let half = |b: &[u8]| u64::from_le_bytes(b.try_into().unwrap_or([0; 8]));
        let h = (half(&bytes[..8]) ^ half(&bytes[8..])).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        &self.shards[usize::try_from(h >> 59).unwrap_or(0) % SHARDS]
    }

    /// One token of the bucket of `ip`, if it has one.
    fn take(&self, ip: IpAddr, counted: Counted, now: Instant) -> bool {
        let key = self.key(ip);
        let share = counted.share();
        let mut part = self.shard(key).lock();
        let part = &mut *part;
        if let Some(b) = part.map.get_mut(&(key, counted)) {
            return self.draw(b, share, now);
        }
        // REQ: DNS-014 (ADR-250) — at the cap, a bucket that is full again makes room; with none
        // (all in use) the client has no bucket of its own and draws on the shared one. A bucket in
        // use is never dropped for a new client, so no one's limit is reset by others asking.
        if part.map.len() >= MAX_PER_SHARD && !self.make_room(part, now) {
            let shared = part.overflow.get_or_insert(Bucket {
                tokens: self.capacity * FORWARDER_SHARE,
                last: now,
            });
            return self.draw(shared, FORWARDER_SHARE, now);
        }
        part.map.insert(
            (key, counted),
            Bucket {
                tokens: self.capacity * share - 1.0,
                last: now,
            },
        );
        part.order.push_back((key, counted));
        true
    }

    /// Refills `b` for the time since it was used (at most `capacity * share`) and takes a token.
    fn draw(&self, b: &mut Bucket, share: f64, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.per_sec * share).min(self.capacity * share);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            return true;
        }
        false
    }

    /// Would `b` be full by `now` (idle long enough that forgetting it changes nothing)?
    fn idle(&self, b: &Bucket, counted: Counted, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        let share = counted.share();
        b.tokens + elapsed * self.per_sec * share >= self.capacity * share
    }

    /// Frees one slot of a full shard if a bucket among the next [`PROBES`] is full again: a fixed
    /// number of lookups under the lock, however large the shard.
    fn make_room(&self, part: &mut Part, now: Instant) -> bool {
        for _ in 0..PROBES {
            let Some(key) = part.order.pop_front() else {
                return false;
            };
            match part.map.get(&key) {
                // Not reached (`order` and `map` hold the same keys); no slot is freed.
                None => {}
                Some(b) if self.idle(b, key.1, now) => {
                    part.map.remove(&key);
                    return true;
                }
                Some(_) => part.order.push_back(key),
            }
        }
        false
    }

    /// Returns the token just taken from the forwarder's bucket.
    fn give_back(&self, forwarder: IpAddr) {
        let key = self.key(forwarder);
        if let Some(b) = self
            .shard(key)
            .lock()
            .map
            .get_mut(&(key, Counted::Forwarder))
        {
            b.tokens = (b.tokens + 1.0).min(self.capacity * FORWARDER_SHARE);
        }
    }

    /// Tracked clients (for metrics).
    pub fn tracked(&self) -> usize {
        self.shards.iter().map(|s| s.lock().map.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn limiter(queries: u32, window: u32) -> RateLimiter {
        RateLimiter::new(&RateLimitConfig {
            queries,
            window_secs: window,
            ..RateLimitConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn dns_014_burst_then_refill() {
        let rl = limiter(10, 10); // 10 burst, 1/s refill
        let ip: IpAddr = "192.168.1.5".parse().unwrap();
        let t = Instant::now();
        assert!((0..10).all(|_| rl.check(ip, t)));
        assert!(!rl.check(ip, t), "11th query in the burst is limited");
        assert!(!rl.check(ip, t + Duration::from_millis(500)));
        assert!(
            rl.check(ip, t + Duration::from_millis(1600)),
            "refilled after ~1 s"
        );
        let other: IpAddr = "192.168.1.6".parse().unwrap();
        assert!(rl.check(other, t), "limits are per client");
    }

    #[test]
    fn dns_014_exempt_and_ipv6_prefix_grouping() {
        let rl = limiter(2, 60);
        let t = Instant::now();
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(
            (0..100).all(|_| rl.check(lo, t)),
            "loopback exempt by default"
        );
        // Two privacy addresses in the same /64 share a bucket.
        assert!(rl.check("2001:db8:1:1::a".parse().unwrap(), t));
        assert!(rl.check("2001:db8:1:1::b".parse().unwrap(), t));
        assert!(!rl.check("2001:db8:1:1::c".parse().unwrap(), t));
        assert!(
            rl.check("2001:db8:1:2::a".parse().unwrap(), t),
            "different /64"
        );
    }

    #[test]
    fn dns_014_forwarded_clients_have_their_own_limits() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let fwd = ip("192.168.1.1");
        let client = |n: u8| IpAddr::from([192, 168, 5, n]);
        let rl = limiter(2, 60);
        let t = Instant::now();
        // One client over its limit: the others have theirs, however often it asks.
        assert!((0..2).all(|_| rl.check_forwarded(client(1), fwd, t)));
        assert!((0..100).all(|_| !rl.check_forwarded(client(1), fwd, t)));
        // The forwarder's share is ten clients' limits: 20 queries, 2 of them used.
        assert!((2..20).all(|n| rl.check_forwarded(client(n), fwd, t)));
        assert!(!rl.check_forwarded(client(20), fwd, t), "share used up");
        // It took nothing of the client's: the full two tokens are still there (a charge, even one,
        // would leave one).
        assert!(rl.check(client(20), t) && rl.check(client(20), t));
        assert!(!rl.check(client(20), t));
        // The client's limit is one, directly or forwarded; the forwarder's own is another.
        assert!(!rl.check(client(1), t));
        assert!(rl.check(fwd, t));
        // The share refills ten times as fast: 20 a minute.
        let later = t + Duration::from_millis(3_100);
        assert!(rl.check_forwarded(client(21), fwd, later));
        assert!(!rl.check_forwarded(client(22), fwd, later));
        // And never holds more than it starts with.
        let idle = t + Duration::from_secs(3600);
        let ok = (100..200).filter(|n| rl.check_forwarded(client(*n), fwd, idle));
        assert_eq!(ok.count(), 20);
    }

    #[test]
    fn dns_014_pruning_keeps_a_forwarders_used_share() {
        let rl = limiter(2, 60);
        let t = Instant::now();
        let fwd = IpAddr::from([192, 168, 1, 1]);
        assert!((0..15).all(|n| rl.check_forwarded(IpAddr::from([192, 168, 5, n]), fwd, t)));
        // Its shard fills up: idle buckets are dropped, and this one isn't.
        let shard = rl.shard(rl.key(fwd));
        let fill = (0..)
            .map(|n: u32| IpAddr::from((0x0A00_0000 + n).to_be_bytes()))
            .filter(|ip| std::ptr::eq(rl.shard(rl.key(*ip)), shard))
            .take(MAX_PER_SHARD + 1);
        for ip in fill {
            assert!(rl.check(ip, t));
        }
        let left = (100..200).filter(|n| rl.check_forwarded(IpAddr::from([10, 9, 8, *n]), fwd, t));
        assert_eq!(left.count(), 5, "of 20");
    }

    #[test]
    fn dns_014_exempt_forwarder_and_client() {
        let rl = RateLimiter::new(&RateLimitConfig {
            queries: 1,
            window_secs: 60,
            exempt: vec![
                Cidr::parse("192.168.1.1").unwrap(),
                Cidr::parse("192.168.5.9").unwrap(),
            ],
            ..RateLimitConfig::default()
        })
        .unwrap();
        let t = Instant::now();
        let client = |n: u8| IpAddr::from([192, 168, 5, n]);
        let exempt = IpAddr::from([192, 168, 1, 1]);
        let other = IpAddr::from([192, 168, 1, 2]);
        // An exempt forwarder has no share to use up; its clients keep their limits.
        assert!((10..100).all(|n| rl.check_forwarded(client(n), exempt, t)));
        assert!(!rl.check_forwarded(client(10), exempt, t));
        // An exempt client counts only in the forwarder's share.
        assert!((0..10).all(|_| rl.check_forwarded(client(9), other, t)));
        assert!(!rl.check_forwarded(client(9), other, t));
    }

    impl RateLimiter {
        /// How many buckets the shard of `ip` holds.
        fn shard_len(&self, ip: IpAddr) -> usize {
            self.shard(self.key(ip)).lock().map.len()
        }

        /// Whether `ip` has a client bucket.
        fn has(&self, ip: IpAddr) -> bool {
            let key = self.key(ip);
            self.shard(key)
                .lock()
                .map
                .contains_key(&(key, Counted::Client))
        }
    }

    /// Distinct client addresses that all hash into the shard of `anchor`.
    fn same_shard(rl: &RateLimiter, anchor: IpAddr) -> impl Iterator<Item = IpAddr> + '_ {
        let shard = rl.shard(rl.key(anchor));
        (0u32..)
            .map(|n| IpAddr::from((0x0A00_0000 + n).to_be_bytes()))
            .filter(move |ip| std::ptr::eq(rl.shard(rl.key(*ip)), shard))
    }

    fn anchor() -> IpAddr {
        IpAddr::from([10, 0, 0, 1])
    }

    /// REQ: DNS-014 (ADR-250) — however many distinct clients ask, a shard (and so the table) stays
    /// within its cap.
    #[test]
    fn dns_014_the_table_stays_within_its_cap() {
        let rl = limiter(2, 3600);
        let t = Instant::now();
        for ip in same_shard(&rl, anchor()).take(4 * MAX_PER_SHARD) {
            rl.check(ip, t);
            assert!(rl.shard_len(ip) <= MAX_PER_SHARD);
        }
        assert_eq!(rl.shard_len(anchor()), MAX_PER_SHARD);
        assert!(rl.tracked() <= SHARDS * MAX_PER_SHARD);
    }

    /// REQ: DNS-014 (ADR-250) — a client over its limit is not forgotten because the shard is full
    /// of others: no flood of new addresses lifts its limit.
    #[test]
    fn dns_014_a_limited_client_stays_limited_in_a_full_shard() {
        let rl = limiter(2, 3600);
        let t = Instant::now();
        let limited = anchor();
        assert!(rl.check(limited, t) && rl.check(limited, t));
        assert!(!rl.check(limited, t));
        for (n, ip) in same_shard(&rl, limited)
            .skip(1)
            .take(3 * MAX_PER_SHARD)
            .enumerate()
        {
            rl.check(ip, t);
            if n % 64 == 0 {
                assert!(!rl.check(limited, t), "still limited after {n} new clients");
            }
        }
        assert!(!rl.check(limited, t + Duration::from_secs(1)));
        assert!(rl.has(limited), "and still tracked");
    }

    /// REQ: DNS-014 (ADR-250) — when a shard is full, a bucket that is full again (idle long enough
    /// that dropping it changes nothing) is the one that goes: at once when it is among the next few
    /// to be looked at, and within `MAX_PER_SHARD / PROBES` new clients wherever it sits.
    #[test]
    fn dns_014_the_longest_idle_client_is_the_one_dropped() {
        for before in [0, 3, MAX_PER_SHARD - 1] {
            let rl = limiter(2, 60); // a bucket is full again after 30 s
            let t0 = Instant::now();
            let t1 = t0 + Duration::from_secs(3600);
            let mut ips = same_shard(&rl, anchor());
            let idle = ips.next().unwrap();
            let busy: Vec<IpAddr> = ips.by_ref().take(MAX_PER_SHARD - 1).collect();
            // The busy ones were asked at t1, the idle one at t0; `before` of them came first.
            for ip in &busy[..before] {
                assert!(rl.check(*ip, t1));
            }
            assert!(rl.check(idle, t0));
            for ip in &busy[before..] {
                assert!(rl.check(*ip, t1));
            }
            assert_eq!(rl.shard_len(idle), MAX_PER_SHARD);
            let (mut asked, mut last) = (0, idle);
            while rl.has(idle) {
                asked += 1;
                assert!(asked <= 1 + before / PROBES, "the idle one stays too long");
                last = ips.next().unwrap();
                rl.check(last, t1);
                assert_eq!(rl.shard_len(idle), MAX_PER_SHARD);
            }
            assert!(rl.has(last), "the client that found the room has a bucket");
            assert!(busy.iter().all(|ip| rl.has(*ip)), "the busy ones stay");
        }
    }

    /// REQ: DNS-014 (ADR-250) — a client the full shard has no room for (every bucket in it is still
    /// in use) shares one limit with the others like it, ten clients' worth: it is not let through
    /// without limit, and the buckets in use are not touched.
    #[test]
    fn dns_014_clients_a_full_shard_has_no_room_for_share_one_limit() {
        let rl = limiter(2, 3600);
        let t = Instant::now();
        let mut ips = same_shard(&rl, anchor());
        let held: Vec<IpAddr> = ips.by_ref().take(MAX_PER_SHARD).collect();
        for ip in &held {
            assert!(rl.check(*ip, t));
        }
        let allowed = ips.by_ref().take(500).filter(|ip| rl.check(*ip, t)).count();
        assert_eq!(allowed, 20, "ten clients' worth of two queries");
        assert_eq!(rl.shard_len(anchor()), MAX_PER_SHARD);
        assert!(held.iter().all(|ip| rl.has(*ip)));
        // Once the buckets are full again, a new client has a bucket of its own.
        let later = t + Duration::from_secs(7200);
        let new = ips.next().unwrap();
        assert!(rl.check(new, later) && rl.check(new, later));
        assert!(!rl.check(new, later), "its own limit of two");
        assert!(rl.has(new));
        assert_eq!(rl.shard_len(anchor()), MAX_PER_SHARD);
    }

    /// REQ: DNS-014 — a few clients, far from the cap, count exactly as a token bucket does.
    #[test]
    fn dns_014_a_few_clients_are_counted_exactly() {
        let rl = limiter(3, 30); // 3 burst, 0.1 a second
        let t = Instant::now();
        let (a, b) = (
            IpAddr::from([192, 168, 1, 10]),
            IpAddr::from([192, 168, 1, 11]),
        );
        assert!((0..3).all(|_| rl.check(a, t)));
        assert!(!rl.check(a, t));
        assert!(rl.check(b, t + Duration::from_secs(5)));
        assert!(!rl.check(a, t + Duration::from_secs(5)), "half a token");
        assert!(rl.check(a, t + Duration::from_secs(11)), "one token again");
        assert!(!rl.check(a, t + Duration::from_secs(11)));
        let fill = t + Duration::from_secs(1000);
        assert_eq!(
            (0..10).filter(|_| rl.check(a, fill)).count(),
            3,
            "never more than 3"
        );
        assert_eq!(rl.tracked(), 2);
    }

    #[test]
    fn dns_014_disabled_returns_none() {
        let cfg = RateLimitConfig {
            enabled: false,
            ..RateLimitConfig::default()
        };
        assert!(RateLimiter::new(&cfg).is_none());
    }
}
