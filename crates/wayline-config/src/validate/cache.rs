use super::Report;
use crate::schema::Config;

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    let c = &cfg.cache;
    if c.min_ttl > c.max_ttl {
        r.err("cache.min_ttl", "must not exceed cache.max_ttl");
    }
    if c.prefetch && !(1..=99).contains(&c.prefetch_threshold_pct) {
        r.err("cache.prefetch_threshold_pct", "must be between 1 and 99");
    }
    if c.max_bytes.bytes() < 1024 * 1024 {
        r.err("cache.max_bytes", "must be at least 1MiB");
    }

    let rl = &cfg.ratelimit;
    if rl.enabled && (rl.queries == 0 || rl.window_secs == 0) {
        r.err(
            "ratelimit",
            "queries and window_secs must be at least 1 when enabled",
        );
    }
    if rl.ipv4_prefix == 0 || rl.ipv4_prefix > 32 {
        r.err("ratelimit.ipv4_prefix", "must be between 1 and 32");
    }
    if rl.ipv6_prefix == 0 || rl.ipv6_prefix > 128 {
        r.err("ratelimit.ipv6_prefix", "must be between 1 and 128");
    }
    if !(512..=4096).contains(&cfg.dns.edns_payload) {
        r.err(
            "dns.edns_payload",
            "must be between 512 and 4096 (the UDP workers' send buffer is 4096 bytes)",
        );
    }
    if cfg.access.allowed_networks.is_empty() {
        r.err(
            "access.allowed_networks",
            "empty: nobody could query (use [\"0.0.0.0/0\", \"::/0\"] to allow everyone)",
        );
    }
    if cfg.access.allowed_networks.iter().any(|n| n.prefix == 0) {
        r.warn("access.allowed_networks: allows every address; Wayline is an open resolver if reachable from the internet");
    }

    let t = &cfg.telemetry;
    if !t.ring_slots.is_power_of_two() || t.ring_slots < 1024 {
        r.err(
            "telemetry.ring_slots",
            "must be a power of two and at least 1024",
        );
    }
    if t.qlog.privacy_level > 3 {
        r.err("telemetry.qlog.privacy_level", "must be 0, 1, 2, or 3");
    }
    if t.qlog.retention_days == 0 {
        r.err("telemetry.qlog.retention_days", "must be at least 1");
    }
    if t.ship.interval_secs < 10 {
        r.err("telemetry.ship.interval_secs", "must be at least 10");
    }
    if t.ship.buffer_bytes.bytes() < 1 << 20 {
        r.err("telemetry.ship.buffer_bytes", "must be at least 1 MiB");
    }
    if t.qlog.flush_interval_secs == 0 {
        r.err("telemetry.qlog.flush_interval_secs", "must be at least 1");
    }
}
