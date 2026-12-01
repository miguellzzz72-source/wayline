//! REQ: OBS-041, NFR-004 — the readers of a set of distinct clients must never panic, hang, or
//! allocate more than one sketch, on any input: a slot's stored set (a row of `client_set`), a
//! section as a peer holds it, and the sections at the end of a stored rollup row (an hour or day
//! row's count).
//!
//! The first byte picks a mode:
//! - 0: the bytes are a section (`ver | kind | kid | flags | body`). Whatever reads is counted,
//!   merged with itself and written again, and must read back as the same set; the stored-set
//!   reader accepts only what is short enough and a sketch.
//! - 1: the bytes follow a valid row's fixed columns, as the sections of a stored row do.
//! - 2: the bytes are a whole stored row.
#![no_main]

use libfuzzer_sys::fuzz_target;
use wayline_store::rollup::{CLIENT_SET_MAX, client_set_of, clients_of, decode, encode};
use wayline_telemetry::agg::Counts;
use wayline_telemetry::clients::{SetBody, encode_section, parse_section, split_section};

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else { return };
    match mode % 3 {
        0 => {
            let _ = split_section(rest);
            if let Some(stored) = client_set_of(rest) {
                assert!(rest.len() <= CLIENT_SET_MAX, "a stored set is short");
                assert!(matches!(stored.body, SetBody::Sketch(_)), "a stored set is a sketch");
                assert_eq!(parse_section(rest), Some(stored), "the same set either way");
            }
            if let Some(set) = parse_section(rest) {
                let n = set.estimate();
                if let SetBody::Sketch(s) = &set.body {
                    let mut both = (**s).clone();
                    both.union(s);
                    assert_eq!(both.estimate(), n, "a set merged with itself is itself");
                    let again = encode_section(set.kid, set.flags, s);
                    assert_eq!(parse_section(&again), Some(set), "a set reads back as written");
                }
            }
        }
        1 => {
            let mut row = encode(&Counts::default());
            row.extend_from_slice(rest);
            let _ = decode(&row);
            let _ = clients_of(&row);
        }
        _ => {
            let _ = decode(rest);
            let _ = clients_of(rest);
        }
    }
});
