//! REQ: DNS-009, NFR-004 — the cache dump loader (`wayline_cache::Cache::load`), which reads the
//! dump in the data directory at start. Whatever the bytes, it never panics, hangs or
//! over-allocates. The fingerprint is taken from the input's own bytes 4..12, so every input gets
//! past the check that the dump was taken under this routing and reaches the entries. What it
//! loads is dumped again, and that dump loads: a dump the cache writes is always one it reads.
#![no_main]

use std::time::Instant;

use libfuzzer_sys::fuzz_target;
use wayline_cache::{Cache, CachePolicy};
use wayline_proto::NameBuf;

/// The hash of a wire-format name, as the server keys the cache (any seed will do here).
fn name_hash(wire: &[u8]) -> Option<u64> {
    let mut n = NameBuf::default();
    wayline_proto::read_name_uncompressed(wire, 0, &mut n).ok()?;
    Some(n.hash64(7))
}

fuzz_target!(|data: &[u8]| {
    let fingerprint = data
        .get(4..12)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u64::from_le_bytes);
    let now = Instant::now();
    let cache = Cache::new(CachePolicy::default());
    if cache.load(data, now, fingerprint, name_hash).is_err() {
        return;
    }
    let mut dump = Vec::new();
    cache
        .dump(now, fingerprint, &mut dump)
        .expect("a dump into memory");
    Cache::new(CachePolicy::default())
        .load(&dump, now, fingerprint, name_hash)
        .expect("a dump the cache wrote loads");
});
