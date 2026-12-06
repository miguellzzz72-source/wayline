//! NFR-004 (ADR-230): the validator's prefetch planner reads an upstream's answer to a validation's
//! own question (its record sets, owners and signatures) before the validation library sees it. The
//! first byte picks the question and the unsigned-zone proof's free slots; the rest is the answer.
//! Whatever the bytes, the planner returns, and plans at most twice a plan's keys.
#![no_main]

use libfuzzer_sys::fuzz_target;
use wayline_upstream::dnssec::prefetch_keys_gated_for_tests;

const NAMES: [&str; 4] = [
    "x.l.v.t",
    "t",
    "a.b.c.d.e.f.g.h.i.j.k.l.m.n.o.p.q.r.s.t.u.v.w.x.y.z",
    ".",
];
const TYPES: [u16; 4] = [1, 2, 43, 6];

fuzz_target!(|data: &[u8]| {
    let Some((&pick, answer)) = data.split_first() else {
        return;
    };
    let name = NAMES[usize::from(pick & 3)];
    let qtype = TYPES[usize::from((pick >> 2) & 3)];
    let free = usize::from(pick >> 4);
    let keys = prefetch_keys_gated_for_tests(answer, name, qtype, free);
    assert!(keys.len() <= 32, "{} keys", keys.len());
});
