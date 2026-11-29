//! Cache persistence (REQ: DNS-009; T6.2): an optional dump on shutdown and load on start, so
//! a restart doesn't begin with a cold cache.
//!
//! Format (little-endian): `TTC1`, a 64-bit fingerprint, the dump time (Unix seconds, so
//! downtime ages every entry), then per entry: qtype u16, qclass
//! u16, flags u8, view u16, age u32 (seconds), ttl u32, hits u32, `question_end` u16, name
//! (u16 length + bytes), wire (u32 length + bytes), and TTL offsets (u16 count + u16 each).
//!
//! - **Fingerprint:** a "view" is a position in the routing configuration, so the dump
//!   carries a fingerprint of it. A dump taken under different upstreams or routes is
//!   ignored rather than serving one group's answer to another.
//! - **Re-keyed on load:** keys hash the name with a per-process seed, so they're recomputed.
//! - **What's kept:** an entry is loaded only while it can still be served (fresh, or within
//!   the serve-stale window).
//! - **The policy applies on load:** a restored entry's TTL, and each record's, go through the
//!   bounds an inserted answer's go through (`max_ttl` and the others, as configured now).

use std::io::{self, Write};
use std::time::Instant;

use crate::entry::{self, Entry};
use crate::{Cache, CacheKey};

const MAGIC: &[u8; 4] = b"TTC1";

impl Cache {
    /// Writes every entry to `out`; returns how many.
    pub fn dump(&self, now: Instant, fingerprint: u64, out: &mut impl Write) -> io::Result<usize> {
        out.write_all(MAGIC)?;
        out.write_all(&fingerprint.to_le_bytes())?;
        out.write_all(&unix_now().to_le_bytes())?;
        let mut n = 0;
        let mut err = None;
        for s in &self.shards {
            s.0.lock().fifo.retain(|k, e| {
                // REQ: DNS-015 (T9.9) — subnet-scoped answers aren't kept: the dump format has
                // no subnet, and reloaded they'd answer every client.
                if k.ecs != 0 {
                    return true;
                }
                if err.is_none()
                    && let Err(x) = write_entry(out, k, e, now)
                {
                    err = Some(x);
                }
                n += 1;
                true
            });
        }
        match err {
            Some(e) => Err(e),
            None => Ok(n),
        }
    }

    /// Loads a dump written by [`Cache::dump`] under the same `fingerprint`. `name_hash` is
    /// this process's hash of a wire-format name. Entries that can no longer be served are
    /// skipped. Returns how many were loaded.
    pub fn load(
        &self,
        data: &[u8],
        now: Instant,
        fingerprint: u64,
        name_hash: impl Fn(&[u8]) -> Option<u64>,
    ) -> Result<usize, String> {
        let mut r = Reader(data);
        if r.take(4)? != MAGIC {
            return Err("not a cache dump".into());
        }
        if r.u64()? != fingerprint {
            return Err("taken under different upstreams or routes; not loading it".into());
        }
        // Time spent down ages every entry.
        let down = u32::try_from(unix_now().saturating_sub(r.u64()?)).unwrap_or(u32::MAX);
        let stale = if self.policy.serve_stale {
            self.policy.stale_max_age
        } else {
            0
        };
        let mut loaded = 0;
        while !r.0.is_empty() {
            let (qtype, qclass, flags, view) = (r.u16()?, r.u16()?, r.u8()?, r.u16()?);
            let (age, ttl, hits, question_end) = (r.u32()?, r.u32()?, r.u32()?, r.u16()?);
            let age = age.saturating_add(down);
            let name = r.bytes16()?;
            let wire = r.bytes32()?;
            let count = usize::from(r.u16()?);
            let mut offsets = Vec::with_capacity(count);
            for _ in 0..count {
                offsets.push(r.u16()?);
            }
            // T10.7 — a question ends after the 12-byte header, a name, and type and class.
            if usize::from(question_end) > wire.len() || question_end < 17 {
                continue;
            }
            // REQ: DNS-009, DNS-006 — the TTL rules an inserted answer gets, under this policy:
            // the dump may come from another `[cache]` setting (a `max_ttl` lowered before the
            // restart), and the file can say anything (a TTL of `u32::MAX` would stay fresh for
            // 136 years). Start-up only: nothing on the query path changes.
            let Some((ttl, cap)) = entry::restored_ttl(wire, ttl, &self.policy) else {
                continue;
            };
            if age >= ttl.saturating_add(stale) {
                continue;
            }
            // A TTL lies in a record, after the question: an offset in the header or the question
            // would have the bounding below (and every hit) write over them.
            if offsets
                .iter()
                .any(|&o| o < question_end || usize::from(o) + 4 > wire.len())
            {
                return Err("corrupt dump (TTL offset outside the answer)".into());
            }
            let Some(h) = name_hash(name) else { continue };
            let key = CacheKey::from_parts(h, qtype, qclass, flags, view);
            // Older than the cache's time reference (or too large to store): skip it.
            let bounds = (self.policy.min_ttl, cap);
            let Some(e) = Entry::restore(
                name,
                wire,
                &offsets,
                question_end,
                age,
                now,
                ttl,
                hits,
                bounds,
            ) else {
                continue;
            };
            let w = e.weight();
            self.shard(&key).lock().fifo.insert(key, e, w);
            loaded += 1;
        }
        Ok(loaded)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn write_entry(out: &mut impl Write, k: &CacheKey, e: &Entry, now: Instant) -> io::Result<()> {
    let too_big = || io::Error::other("entry too large");
    out.write_all(&k.qtype.to_le_bytes())?;
    out.write_all(&k.qclass.to_le_bytes())?;
    out.write_all(&[k.flags])?;
    out.write_all(&k.view.to_le_bytes())?;
    out.write_all(&e.elapsed_secs(now).to_le_bytes())?;
    out.write_all(&e.ttl.to_le_bytes())?;
    out.write_all(&e.hits.to_le_bytes())?;
    out.write_all(&e.question_end.to_le_bytes())?;
    out.write_all(
        &u16::try_from(e.name().len())
            .map_err(|_| too_big())?
            .to_le_bytes(),
    )?;
    out.write_all(e.name())?;
    out.write_all(
        &u32::try_from(e.wire().len())
            .map_err(|_| too_big())?
            .to_le_bytes(),
    )?;
    out.write_all(e.wire())?;
    out.write_all(
        &u16::try_from(e.ttl_offsets().count())
            .map_err(|_| too_big())?
            .to_le_bytes(),
    )?;
    for o in e.ttl_offsets() {
        out.write_all(&o.to_le_bytes())?;
    }
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let b = self.0.get(..n).ok_or("truncated cache dump")?;
        self.0 = &self.0[n..];
        Ok(b)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().map_err(|_| "dump")?,
        ))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| "dump")?,
        ))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| "dump")?,
        ))
    }
    fn bytes16(&mut self) -> Result<&'a [u8], String> {
        let n = usize::from(self.u16()?);
        self.take(n)
    }
    fn bytes32(&mut self) -> Result<&'a [u8], String> {
        let n = usize::try_from(self.u32()?).map_err(|_| "dump")?;
        self.take(n)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use wayline_proto::{NameBuf, parse_query};

    use crate::{Cache, CacheKey, CachePolicy, Client};

    fn query(name: &str) -> Vec<u8> {
        let n = NameBuf::from_presentation(name).unwrap();
        let mut b = vec![0u8; 512];
        let len = wayline_proto::build_query(&mut b, 7, &n, 1, 1, true, None).unwrap();
        b.truncate(len);
        b
    }

    /// A NOERROR answer with one A record, TTL `ttl`.
    fn answer(req: &[u8], ttl: u32) -> Vec<u8> {
        let mut r = req.to_vec();
        r[2] |= 0x80; // QR
        r[7] = 1; // ANCOUNT
        r.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1]);
        r.extend_from_slice(&ttl.to_be_bytes());
        r.extend_from_slice(&[0, 4, 192, 0, 2, 1]);
        r
    }

    // REQ: DNS-009 — a dump reloads into a fresh cache (re-keyed with a new seed); entries
    // that can't be served any more, and dumps from other routing, are left out.
    #[test]
    fn dns_009_dump_and_reload_survive_a_restart() {
        let now = Instant::now();
        let before = Cache::new(CachePolicy {
            serve_stale: false,
            ..CachePolicy::default()
        });
        let (seed_a, seed_b) = (11u64, 99u64);
        for (name, ttl) in [("keep.example", 3600), ("gone.example", 1)] {
            let req = query(name);
            let q = parse_query(&req).unwrap();
            let key = CacheKey::new(&q, q.qname.hash64(seed_a), 0);
            before.insert(&key, &q, &answer(&req, ttl), now).unwrap();
        }
        let mut dump = Vec::new();
        assert_eq!(
            before
                .dump(now + Duration::from_secs(5), 42, &mut dump)
                .unwrap(),
            2
        );

        let after = Cache::new(CachePolicy {
            serve_stale: false,
            ..CachePolicy::default()
        });
        let hash = |wire: &[u8]| {
            let mut n = NameBuf::default();
            wayline_proto::read_name_uncompressed(wire, 0, &mut n).ok()?;
            Some(n.hash64(seed_b))
        };
        assert!(
            after.load(&dump, now, 7, hash).is_err(),
            "another routing's dump"
        );
        assert_eq!(
            after.load(&dump, now, 42, hash).unwrap(),
            1,
            "the expired one is skipped"
        );
        let req = query("keep.example");
        let q = parse_query(&req).unwrap();
        let key = CacheKey::new(&q, q.qname.hash64(seed_b), 0);
        let mut out = vec![0u8; 512];
        let client = Client::from_query(&q, None);
        assert!(
            matches!(
                after.get(&key, &q.qname, &client, now, &mut out),
                crate::Lookup::Hit { .. }
            ),
            "served after reload"
        );
        assert!(after.load(b"nope", now, 42, hash).is_err());
    }

    /// REQ: NFR-004, DNS-009 — the `cache_dump` fuzz target's seed
    /// (`fuzz/seeds/cache_dump/one-entry`) is a real dump: what `Cache::dump` writes for one fresh
    /// answer, with its dump time set past any clock, so no time since it was written ages the
    /// entry and the fuzzer reaches the entry's restore. Loaded under the fingerprint in its own
    /// bytes 4..12, as the target loads every input, it gives that answer back. A missing or stale
    /// seed fails with the bytes to write there.
    #[test]
    fn nfr_004_the_cache_dump_seed_is_a_real_dump() {
        use std::fmt::Write as _;
        let now = Instant::now();
        let policy = || CachePolicy {
            serve_stale: false,
            ..CachePolicy::default()
        };
        let before = Cache::new(policy());
        let req = query("seed.example");
        let q = parse_query(&req).unwrap();
        let key = CacheKey::new(&q, q.qname.hash64(11), 0);
        before.insert(&key, &q, &answer(&req, 3600), now).unwrap();
        let mut want = Vec::new();
        assert_eq!(
            before.dump(now, 0x0123_4567_89ab_cdef, &mut want).unwrap(),
            1
        );
        want[12..20].copy_from_slice(&u64::MAX.to_le_bytes());

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/seeds/cache_dump/one-entry");
        let seed = std::fs::read(&path).unwrap_or_default();
        let hex = want.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        });
        assert!(
            seed == want,
            "{} is missing or stale: write these bytes there (hex): {hex}",
            path.display()
        );

        let fingerprint = u64::from_le_bytes(seed[4..12].try_into().unwrap());
        let hash = |wire: &[u8]| {
            let mut n = NameBuf::default();
            wayline_proto::read_name_uncompressed(wire, 0, &mut n).ok()?;
            Some(n.hash64(99))
        };
        let after = Cache::new(policy());
        assert_eq!(after.load(&seed, now, fingerprint, hash).unwrap(), 1);
        let key = CacheKey::new(&q, q.qname.hash64(99), 0);
        let mut out = vec![0u8; 512];
        let client = Client::from_query(&q, None);
        assert!(
            matches!(
                after.get(&key, &q.qname, &client, now, &mut out),
                crate::Lookup::Hit { .. }
            ),
            "the seed's answer is served after loading it"
        );
    }

    /// This process's hash of a wire-format name, with `seed`.
    fn hash(seed: u64) -> impl Fn(&[u8]) -> Option<u64> {
        move |wire: &[u8]| {
            let mut n = NameBuf::default();
            wayline_proto::read_name_uncompressed(wire, 0, &mut n).ok()?;
            Some(n.hash64(seed))
        }
    }

    /// A dump's time set past any clock, so no time down ages its entries: the TTLs below are
    /// then exact, whenever the second ticks.
    fn no_downtime(dump: &mut [u8]) {
        dump[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
    }

    /// One entry of a hand-built dump, in `Cache::dump`'s format (the module's docs): an answer to
    /// `name` with one A record that says `record_ttl` and response code `rcode`, `age` seconds
    /// old, fresh for `ttl`, with one TTL offset, `offset` (the A record's TTL when `None`).
    fn hand_built_entry(
        name: &str,
        rcode: u8,
        age: u32,
        ttl: u32,
        record_ttl: u32,
        offset: Option<u16>,
    ) -> Vec<u8> {
        let req = query(name);
        let q = parse_query(&req).unwrap();
        let k = CacheKey::new(&q, 0, 0);
        let mut wire = answer(&req, record_ttl);
        wire[..2].fill(0); // stored with ID 0
        wire[3] = (wire[3] & 0xf0) | rcode;
        let at_record = u16::try_from(q.question_end + 6).unwrap();
        let mut d = Vec::new();
        d.extend_from_slice(&k.qtype.to_le_bytes());
        d.extend_from_slice(&k.qclass.to_le_bytes());
        d.push(k.flags);
        d.extend_from_slice(&k.view.to_le_bytes());
        d.extend_from_slice(&age.to_le_bytes());
        d.extend_from_slice(&ttl.to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes()); // hits
        d.extend_from_slice(&u16::try_from(q.question_end).unwrap().to_le_bytes());
        let qname = q.qname.as_wire();
        d.extend_from_slice(&u16::try_from(qname.len()).unwrap().to_le_bytes());
        d.extend_from_slice(qname);
        d.extend_from_slice(&u32::try_from(wire.len()).unwrap().to_le_bytes());
        d.extend_from_slice(&wire);
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&offset.unwrap_or(at_record).to_le_bytes());
        d
    }

    /// A hand-built dump of `entries` (from [`hand_built_entry`]), with no downtime.
    fn hand_built(fingerprint: u64, entries: &[Vec<u8>]) -> Vec<u8> {
        let mut d = super::MAGIC.to_vec();
        d.extend_from_slice(&fingerprint.to_le_bytes());
        d.extend_from_slice(&0u64.to_le_bytes());
        no_downtime(&mut d);
        for e in entries {
            d.extend_from_slice(e);
        }
        d
    }

    /// A dump of one fresh NOERROR answer to `name`: the entry is fresh for `ttl`, and the record
    /// itself says `record_ttl`.
    fn hand_built_dump(fingerprint: u64, name: &str, ttl: u32, record_ttl: u32) -> Vec<u8> {
        hand_built(
            fingerprint,
            &[hand_built_entry(name, 0, 0, ttl, record_ttl, None)],
        )
    }

    /// What `cache` answers for `name` at `now` (keys hashed with `seed`): the TTL a client sees
    /// on a fresh answer, `None` when it isn't fresh.
    fn served(cache: &Cache, name: &str, seed: u64, now: Instant) -> Option<u32> {
        let req = query(name);
        let q = parse_query(&req).unwrap();
        let key = CacheKey::new(&q, q.qname.hash64(seed), 0);
        let mut out = vec![0u8; 512];
        match cache.get(&key, &q.qname, &Client::from_query(&q, None), now, &mut out) {
            crate::Lookup::Hit { len, .. } => {
                let at = q.question_end + 6;
                assert!(len >= at + 4);
                Some(u32::from_be_bytes(out[at..at + 4].try_into().unwrap()))
            }
            _ => None,
        }
    }

    fn no_stale() -> CachePolicy {
        CachePolicy {
            serve_stale: false,
            ..CachePolicy::default()
        }
    }

    /// REQ: DNS-009, DNS-006 — a restored entry gets the TTL rules an inserted one gets: a dump
    /// whose entry and record both say `u32::MAX` loads, is answered with a TTL within
    /// `max_ttl`, and expires by `max_ttl` (instead of staying fresh for 136 years).
    #[test]
    fn dns_009_restore_clamps_ttl_to_the_policy() {
        let now = Instant::now();
        let max = no_stale().max_ttl;
        let cache = Cache::new(no_stale());
        let dump = hand_built_dump(42, "forever.example", u32::MAX, u32::MAX);
        assert_eq!(cache.load(&dump, now, 42, hash(5)).unwrap(), 1);
        let ttl = served(&cache, "forever.example", 5, now).expect("fresh after loading");
        assert!(ttl <= max, "a client sees TTL {ttl}, over max_ttl {max}");
        let late = now + Duration::from_secs(u64::from(max) + 1);
        assert_eq!(
            served(&cache, "forever.example", 5, late),
            None,
            "still fresh after max_ttl"
        );
    }

    /// REQ: DNS-009, DNS-006 — a `max_ttl` lowered before a restart applies to the entries the
    /// restart brings back: to how long they stay fresh, and to the TTL clients see.
    #[test]
    fn dns_009_a_lowered_max_ttl_applies_to_restored_entries() {
        let now = Instant::now();
        let before = Cache::new(no_stale());
        let req = query("long.example");
        let q = parse_query(&req).unwrap();
        let key = CacheKey::new(&q, q.qname.hash64(11), 0);
        before.insert(&key, &q, &answer(&req, 7200), now).unwrap();
        let mut dump = Vec::new();
        assert_eq!(before.dump(now, 42, &mut dump).unwrap(), 1);
        no_downtime(&mut dump);

        let after = Cache::new(CachePolicy {
            max_ttl: 600,
            ..no_stale()
        });
        assert_eq!(after.load(&dump, now, 42, hash(99)).unwrap(), 1);
        assert_eq!(served(&after, "long.example", 99, now), Some(600));
        assert_eq!(
            served(&after, "long.example", 99, now + Duration::from_secs(601)),
            None,
            "fresh past the lowered max_ttl"
        );
    }

    /// REQ: DNS-009 — within the policy nothing changes: a restored answer keeps its TTL and
    /// stays fresh exactly as long as it would have without the restart.
    #[test]
    fn dns_009_restore_keeps_a_ttl_within_the_policy_unchanged() {
        let now = Instant::now();
        let before = Cache::new(no_stale());
        let req = query("keep.example");
        let q = parse_query(&req).unwrap();
        let key = CacheKey::new(&q, q.qname.hash64(11), 0);
        before.insert(&key, &q, &answer(&req, 3600), now).unwrap();
        let mut dump = Vec::new();
        assert_eq!(before.dump(now, 42, &mut dump).unwrap(), 1);
        no_downtime(&mut dump);

        let after = Cache::new(no_stale());
        assert_eq!(after.load(&dump, now, 42, hash(99)).unwrap(), 1);
        assert_eq!(served(&after, "keep.example", 99, now), Some(3600));
        let almost = now + Duration::from_secs(3599);
        assert_eq!(served(&after, "keep.example", 99, almost), Some(1));
        let past = now + Duration::from_secs(3601);
        assert_eq!(served(&after, "keep.example", 99, past), None);
    }

    /// What `cache` writes for `q` at `at` (keys hashed with seed 99), `None` when not fresh.
    fn answered(cache: &Cache, q: &wayline_proto::Query<'_>, at: Instant) -> Option<Vec<u8>> {
        let key = CacheKey::new(q, q.qname.hash64(99), 0);
        let mut out = vec![0u8; 512];
        match cache.get(&key, &q.qname, &Client::from_query(q, None), at, &mut out) {
            crate::Lookup::Hit { len, .. } => Some(out[..len].to_vec()),
            _ => None,
        }
    }

    /// REQ: DNS-009, DNS-006 — what a restart brings back under a policy is what inserting the
    /// same upstream answer under that policy gives, for each kind `prepare` caches: an answer
    /// above `max_ttl`, one below `min_ttl`, NXDOMAIN and NODATA (`negative_ttl_max`), and SERVFAIL
    /// (`servfail_ttl`). The dump is taken under the default policy, the restart's policy is
    /// stricter in every bound. Clients get the same bytes, and the answers stop being fresh at
    /// the same second.
    #[test]
    fn dns_009_restore_follows_the_insert_rules() {
        use std::net::Ipv4Addr;
        use wayline_proto::{ResponseBuilder, rcode};
        let strict = CachePolicy {
            min_ttl: 30,
            max_ttl: 600,
            negative_ttl_max: 60,
            servfail_ttl: 2,
            ..no_stale()
        };
        let cases: [(&str, u16, Option<u32>, Option<u32>); 5] = [
            ("above.example", rcode::NOERROR, Some(7200), None),
            ("below.example", rcode::NOERROR, Some(10), None),
            ("gone.example", rcode::NXDOMAIN, None, Some(900)),
            ("nodata.example", rcode::NOERROR, None, Some(900)),
            ("broken.example", rcode::SERVFAIL, None, None),
        ];
        let now = Instant::now();
        for (name, rc, a_ttl, soa_ttl) in cases {
            let req = query(name);
            let q = parse_query(&req).unwrap();
            let mut buf = [0u8; 512];
            let mut b = ResponseBuilder::new(&q, &mut buf, rc).unwrap();
            if let Some(t) = a_ttl {
                b.answer_a(t, Ipv4Addr::new(192, 0, 2, 1)).unwrap();
            }
            if let Some(t) = soa_ttl {
                b.authority_soa(t).unwrap();
            }
            let len = b.finish(None).unwrap();
            let resp = buf[..len].to_vec();

            let before = Cache::new(no_stale());
            let key = CacheKey::new(&q, q.qname.hash64(11), 0);
            before.insert(&key, &q, &resp, now).unwrap();
            let mut dump = Vec::new();
            assert_eq!(before.dump(now, 42, &mut dump).unwrap(), 1, "{name}");
            no_downtime(&mut dump);
            let restored = Cache::new(strict.clone());
            assert_eq!(
                restored.load(&dump, now, 42, hash(99)).unwrap(),
                1,
                "{name}"
            );
            let inserted = Cache::new(strict.clone());
            let key = CacheKey::new(&q, q.qname.hash64(99), 0);
            inserted.insert(&key, &q, &resp, now).unwrap();

            for s in [0, 1, 2, 3, 29, 30, 31, 59, 60, 61, 599, 600, 601] {
                let at = now + Duration::from_secs(s);
                assert_eq!(
                    answered(&restored, &q, at),
                    answered(&inserted, &q, at),
                    "{name} at {s} s"
                );
            }
        }
    }

    /// REQ: DNS-009 — a TTL offset must point past the question, where the records are. One
    /// inside the header (it could rewrite the response code) or inside the question makes the
    /// dump corrupt, as one past the answer does: the load fails, and nothing it restored answers
    /// with a changed response code.
    #[test]
    fn dns_009_a_ttl_offset_inside_the_header_is_rejected() {
        let now = Instant::now();
        // 1: the 4 bytes rewritten hold the flags and the response code; 6: ANCOUNT and NSCOUNT;
        // 13: inside the question's name.
        for off in [1u16, 6, 13] {
            let cache = Cache::new(no_stale());
            let entry = hand_built_entry("odd.example", 0, 0, 3600, 3600, Some(off));
            let loaded = cache.load(&hand_built(42, &[entry]), now, 42, hash(99));
            assert!(loaded.is_err(), "offset {off}: loaded {loaded:?}");
            let req = query("odd.example");
            let q = parse_query(&req).unwrap();
            if let Some(out) = answered(&cache, &q, now) {
                assert_eq!(out[3] & 0x0f, 0, "offset {off}: the response code changed");
            }
        }
    }

    /// REQ: DNS-009, DNS-006 — every record of a restored answer is bounded, not only the first:
    /// three A records saying 7200 (above `max_ttl`), 10 (below `min_ttl`) and 300 come back as
    /// 600, 30 and 300, which is what inserting the answer under that policy gives.
    #[test]
    fn dns_009_restore_bounds_every_record() {
        use std::net::Ipv4Addr;
        use wayline_proto::{ResponseBuilder, rcode, records, ttl_at};
        let strict = || CachePolicy {
            min_ttl: 30,
            max_ttl: 600,
            ..no_stale()
        };
        let now = Instant::now();
        let req = query("three.example");
        let q = parse_query(&req).unwrap();
        let mut buf = [0u8; 512];
        let mut b = ResponseBuilder::new(&q, &mut buf, rcode::NOERROR).unwrap();
        for (last, ttl) in [(1, 7200), (2, 10), (3, 300)] {
            b.answer_a(ttl, Ipv4Addr::new(192, 0, 2, last)).unwrap();
        }
        let len = b.finish(None).unwrap();
        let resp = buf[..len].to_vec();

        let before = Cache::new(no_stale());
        let key = CacheKey::new(&q, q.qname.hash64(11), 0);
        before.insert(&key, &q, &resp, now).unwrap();
        let mut dump = Vec::new();
        assert_eq!(before.dump(now, 42, &mut dump).unwrap(), 1);
        no_downtime(&mut dump);
        let restored = Cache::new(strict());
        assert_eq!(restored.load(&dump, now, 42, hash(99)).unwrap(), 1);
        let out = answered(&restored, &q, now).expect("fresh after loading");
        let ttls: Vec<u32> = records(&out)
            .unwrap()
            .map(Result::unwrap)
            .filter(|r| !r.is_opt())
            .map(|r| ttl_at(&out, r.ttl_off).unwrap())
            .collect();
        assert_eq!(ttls, [600, 30, 300]);

        let inserted = Cache::new(strict());
        let key = CacheKey::new(&q, q.qname.hash64(99), 0);
        inserted.insert(&key, &q, &resp, now).unwrap();
        assert_eq!(Some(out), answered(&inserted, &q, now));
    }

    /// REQ: DNS-009, DNS-006 — what `prepare` wouldn't cache isn't restored: an entry with
    /// another response code (REFUSED), and one whose TTL is 0 under the policy (kept by the
    /// stale window otherwise), are skipped and not counted, and the entry after them loads.
    #[test]
    fn dns_009_restore_skips_what_prepare_would_not_cache() {
        let now = Instant::now();
        let cache = Cache::new(CachePolicy {
            serve_stale: true,
            stale_max_age: 3600,
            ..CachePolicy::default()
        });
        let dump = hand_built(
            42,
            &[
                hand_built_entry("refused.example", 5, 0, 3600, 3600, None),
                hand_built_entry("zero.example", 0, 0, 0, 0, None),
                hand_built_entry("after.example", 0, 0, 3600, 3600, None),
            ],
        );
        assert_eq!(cache.load(&dump, now, 42, hash(5)).unwrap(), 1);
        assert_eq!(served(&cache, "refused.example", 5, now), None);
        assert_eq!(served(&cache, "after.example", 5, now), Some(3600));
    }

    /// REQ: DNS-009, DNS-006 — whether an entry can still be served is judged on its bounded
    /// TTL: 1,000 s old and dumped fresh for 7,200 s, it isn't loaded once `max_ttl` is 600
    /// (serve-stale off).
    #[test]
    fn dns_009_an_entry_past_the_lowered_max_ttl_is_not_loaded() {
        let now = Instant::now();
        let cache = Cache::new(CachePolicy {
            max_ttl: 600,
            ..no_stale()
        });
        let entry = hand_built_entry("old.example", 0, 1000, 7200, 7200, None);
        assert_eq!(
            cache
                .load(&hand_built(42, &[entry]), now, 42, hash(5))
                .unwrap(),
            0
        );
    }
}
