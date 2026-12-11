//! Per-client rate limiting with token buckets (REQ: DNS-014).
//!
//! Sharded maps keyed by the client's address prefix. A known client's check is a shard lock,
//! a hash lookup, and a few float operations — no allocation. New clients allocate a map slot;
//! idle buckets (full again) are pruned when a shard grows past its cap.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::Instant;

use parking_lot::Mutex;
use wayline_config::{Cidr, RateLimitConfig};

const SHARDS: usize = 32;
/// Max tracked clients per shard before idle buckets are pruned.
const MAX_PER_SHARD: usize = 4096;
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

type Shard = Mutex<HashMap<(u128, Counted), Bucket>>;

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
            shards: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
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
        let full = self.capacity * counted.share();
        let mut map = self.shard(key).lock();
        if let Some(b) = map.get_mut(&(key, counted)) {
            let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
            b.tokens = (b.tokens + elapsed * self.per_sec * counted.share()).min(full);
            b.last = now;
            if b.tokens >= 1.0 {
                b.tokens -= 1.0;
                return true;
            }
            return false;
        }
        if map.len() >= MAX_PER_SHARD {
            let (cap, rate) = (self.capacity, self.per_sec);
            // Drop clients whose bucket would be full by now (idle long enough).
            map.retain(|(_, c), b| {
                let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
                b.tokens + elapsed * rate * c.share() < cap * c.share()
            });
        }
        map.insert(
            (key, counted),
            Bucket {
                tokens: full - 1.0,
                last: now,
            },
        );
        true
    }

    /// Returns the token just taken from the forwarder's bucket.
    fn give_back(&self, forwarder: IpAddr) {
        let key = self.key(forwarder);
        if let Some(b) = self.shard(key).lock().get_mut(&(key, Counted::Forwarder)) {
            b.tokens = (b.tokens + 1.0).min(self.capacity * FORWARDER_SHARE);
        }
    }

    /// Tracked clients (for metrics).
    pub fn tracked(&self) -> usize {
        self.shards.iter().map(|s| s.lock().len()).sum()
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

    #[test]
    fn dns_014_disabled_returns_none() {
        let cfg = RateLimitConfig {
            enabled: false,
            ..RateLimitConfig::default()
        };
        assert!(RateLimiter::new(&cfg).is_none());
    }
}
