//! REQ: CLU-010, NFR-004 — the cluster frame decoder (`wayline_cluster::wire::decode_all`), which
//! reads every byte a peer sends on a cluster stream. Whatever the bytes, it never panics, hangs or
//! allocates past one frame's limit; it stops only at an error or for want of bytes (what it leaves
//! is less than one whole frame); every frame it returns encodes and decodes back to itself; and
//! the same bytes read in two pieces give the same frames, as the stream reader feeds it each chunk
//! that arrives. The cut is the last byte scaled over the whole input, so it can fall anywhere,
//! inside a frame too. (The first byte can't choose it: in any input that decodes it is 0, the top
//! byte of a length of at most 1 MiB.)
#![no_main]

use libfuzzer_sys::fuzz_target;
use wayline_cluster::wire::{MAX_FRAME, decode_all, encode};

fuzz_target!(|data: &[u8]| {
    let mut buf = data.to_vec();
    let Ok(frames) = decode_all(&mut buf) else {
        return;
    };
    // Decoding stopped for want of bytes: no whole frame is left behind.
    if let Some(len) = buf.first_chunk::<4>().map(|b| u32::from_be_bytes(*b)) {
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        assert!(
            len <= MAX_FRAME,
            "a frame over the limit was left for later"
        );
        assert!(buf.len() < 4 + len, "a whole frame was left behind");
    }
    // Every frame survives a round trip. (Encoding again may differ from the input by a few bytes,
    // packed fields for instance, so one at the limit is left out.)
    for f in &frames {
        let mut again = encode(f);
        if again.len() - 4 <= MAX_FRAME {
            assert_eq!(decode_all(&mut again), Ok(vec![f.clone()]));
            assert!(again.is_empty());
        }
    }
    // A stream read in two pieces gives the same frames as read at once. `cut` is in 0..=len.
    let cut = data.last().map_or(0, |&b| usize::from(b) * data.len() / 255);
    let mut stream = data[..cut].to_vec();
    let mut pieces = decode_all(&mut stream).expect("the start of a stream that reads");
    stream.extend_from_slice(&data[cut..]);
    pieces.extend(decode_all(&mut stream).expect("the rest of a stream that reads"));
    assert_eq!(pieces, frames, "cut at {cut}");
    assert_eq!(stream, buf, "cut at {cut}: what is left over");
});
