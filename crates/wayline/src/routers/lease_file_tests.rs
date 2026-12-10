// REQ: FLT-006, API-010, T8.2 (ADR-267, issue 150) — dnsmasq's lease file: what each line is and
// what becomes of it. Everything made up.
//
// The golden file, `lease_file_golden.leases`, is SYNTHESIZED from the format strings of dnsmasq's
// `lease_update_file` (`src/lease.c`: `"%lu "` the expiry, `"%.2x-"` the hardware type of a client
// that is not Ethernet, `"%.2x"` pairs joined by `:`, `" %s "` the address, `"%s "` the name or `*`,
// the client id or `*`, `"%s%u %s "` an IPv6 lease with a `T` for a temporary one, `"duid "`,
// `"agent-info %s "`, `"vendorclass %s "`): it is NOT captured from a running dnsmasq. Whether a
// real dnsmasq writes exactly this stays to be seen with one (the end-to-end script runs the
// reader against a file written in place; a real-dnsmasq run is optional, ADR-267).

// "Nothing" is what several of these tests mean: they say so with `is_empty`.
#![allow(clippy::assert_is_empty)]

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use super::*;

const GOLDEN: &[u8] = include_bytes!("lease_file_golden.leases");

/// The wall clock of the golden file: after the ended lease, before every other end in it.
const NOW_UNIX: u64 = 1_765_399_000;

fn ip(a: u8, b: u8) -> Ipv4Addr {
    Ipv4Addr::new(192, 168, a, b)
}

fn read(bytes: &[u8]) -> Result<Parsed, Unreadable> {
    parse(bytes, NOW_UNIX, Instant::now())
}

fn devices(p: &Parsed) -> Vec<(String, Ipv4Addr, Option<String>)> {
    p.rows.iter().map(|r| r.device.clone()).collect()
}

fn dev(mac: &str, a: u8, b: u8, name: Option<&str>) -> (String, Ipv4Addr, Option<String>) {
    (mac.to_owned(), ip(a, b), name.map(str::to_owned))
}

fn text(lines: &[&str]) -> Vec<u8> {
    let mut s = lines.join("\n");
    s.push('\n');
    s.into_bytes()
}

/// REQ: FLT-006 (ADR-267) — the golden file: IPv4 leases become rows (MAC lower case, name or none),
/// everything else is counted.
#[test]
fn flt_006_a_dnsmasq_lease_line_becomes_a_row() {
    let now = Instant::now();
    let p = parse(GOLDEN, NOW_UNIX, now).unwrap();
    assert_eq!(
        devices(&p),
        // Sorted by MAC: the order of the file carries no meaning.
        vec![
            dev("02:00:00:00:00:06", 1, 24, Some("nas.lan")),
            dev("aa:bb:cc:00:00:01", 1, 20, Some("phone-ana")),
            dev("aa:bb:cc:00:00:02", 1, 21, None),
            dev("aa:bb:cc:00:00:03", 1, 5, Some("printer")),
            dev("aa:bb:cc:00:00:04", 1, 22, Some("tv_livingroom")),
            dev("aa:bb:cc:00:00:07", 1, 25, None),
        ]
    );
    assert_eq!(
        p.counts,
        Counts {
            leases: 6,
            expired: 1,
            unusable: 1,
            nameless: 0,
            ipv6: 2,
            other: 3,
            invalid: 0,
        }
    );
    assert!(!p.empty);
    // The end of a lease is a Unix time turned into this node's monotonic clock.
    let phone = p.rows.iter().find(|r| r.device.1 == ip(1, 20)).unwrap();
    assert_eq!(
        phone.until,
        Some(now + Duration::from_secs(1_765_400_000 - NOW_UNIX))
    );
}

/// REQ: FLT-006 (ADR-267) — rows come sorted, so a lease that moved in the file is no change.
#[test]
fn flt_006_rows_are_sorted_so_a_moved_line_is_no_change() {
    let a = text(&[
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 one *",
        "1765400000 aa:bb:cc:00:00:02 192.168.1.21 two *",
    ]);
    let b = text(&[
        "1765400000 aa:bb:cc:00:00:02 192.168.1.21 two *",
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 one *",
    ]);
    assert_eq!(devices(&read(&a).unwrap()), devices(&read(&b).unwrap()));
}

/// REQ: FLT-006 (ADR-267) — `*` is dnsmasq's "no name": the row stays (it can still bind a MAC when
/// the entry identifies), and a line with no name field at all is not a lease line.
#[test]
fn flt_006_a_star_or_empty_name_means_no_name_and_keeps_the_row() {
    let p = read(&text(&[
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 * *",
        "1765400000 aa:bb:cc:00:00:02 192.168.1.21",
        "1765400000 aa:bb:cc:00:00:03 192.168.1.22 named",
    ]))
    .unwrap();
    assert_eq!(
        devices(&p),
        vec![
            dev("aa:bb:cc:00:00:01", 1, 20, None),
            dev("aa:bb:cc:00:00:03", 1, 22, Some("named")),
        ]
    );
    assert_eq!(p.counts.invalid, 1, "a line with three fields");
    assert_eq!(p.counts.nameless, 0, "`*` is no name, not a refused one");
}

/// REQ: FLT-006 (ADR-267) — expiry `0` is a lease with no end (`dhcp-host=...,infinite`), a past or
/// present expiry is left out and counted, a future one ends at that second.
#[test]
fn flt_006_expiry_zero_is_infinite_and_a_past_expiry_is_left_out_and_counted() {
    let now = Instant::now();
    let p = parse(
        &text(&[
            "0 aa:bb:cc:00:00:01 192.168.1.20 infinite *",
            "1765399000 aa:bb:cc:00:00:02 192.168.1.21 exactly-now *",
            "1765398999 aa:bb:cc:00:00:03 192.168.1.22 past *",
            "1765399001 aa:bb:cc:00:00:04 192.168.1.23 next-second *",
        ]),
        NOW_UNIX,
        now,
    )
    .unwrap();
    assert_eq!(p.counts.expired, 2);
    assert_eq!(
        devices(&p),
        vec![
            dev("aa:bb:cc:00:00:01", 1, 20, Some("infinite")),
            dev("aa:bb:cc:00:00:04", 1, 23, Some("next-second")),
        ]
    );
    assert_eq!(p.rows[0].until, None, "no end");
    assert_eq!(p.rows[1].until, Some(now + Duration::from_secs(1)));
}

/// REQ: FLT-006 (ADR-267) — IPv6 leases, `duid`, `agent-info` and `vendorclass` lines are
/// recognized and never rows (the lease table is keyed by IPv4 address) and none counts as invalid;
/// a hardware-type prefix (`01-` for a client that is not Ethernet) is not a MAC that can identify.
#[test]
fn flt_006_ipv6_duid_and_non_ethernet_lines_are_counted_and_never_rows() {
    let p = read(&text(&[
        "1765400600 3 fd00::1234 laptop 00:01",
        "1765400700 T7 fd00::5678 * *",
        "1765400800 9 2001:db8::1 host *",
        "duid 00:01:00:01:2a:3b",
        "agent-info 192.168.1.20 01:04:00:00:00:01",
        "vendorclass 192.168.1.20 4d:53:46:54",
        "1765400000 01-00:11:22:33 192.168.1.30 weird *",
        "1765400000 ff-00:11:22:33:44:55:66 192.168.1.31 weird2 *",
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 plain *",
    ]))
    .unwrap();
    assert_eq!(
        devices(&p),
        vec![dev("aa:bb:cc:00:00:01", 1, 20, Some("plain"))]
    );
    assert_eq!(p.counts.ipv6, 3);
    assert_eq!(p.counts.other, 3);
    assert_eq!(p.counts.unusable, 2);
    assert_eq!(p.counts.invalid, 0);
    // A file of IPv6 leases only is a lease file with no IPv4 leases, not a failed read.
    let only6 = read(&text(&["1765400600 3 fd00::1234 laptop *", "duid 00:01"])).unwrap();
    assert!(only6.rows.is_empty() && !only6.empty);
}

/// REQ: FLT-006 (ADR-267) — a row no device can have is counted and left out: loopback,
/// unspecified, multicast and broadcast addresses; an all-zero or multicast MAC. Upper case hex is
/// read and kept lower case.
#[test]
fn flt_006_unusable_rows_are_counted_and_a_mac_is_kept_in_lower_case() {
    let p = read(&text(&[
        "1765400000 aa:bb:cc:00:00:01 127.0.0.1 a *",
        "1765400000 aa:bb:cc:00:00:02 0.0.0.0 b *",
        "1765400000 aa:bb:cc:00:00:03 224.0.0.5 c *",
        "1765400000 aa:bb:cc:00:00:04 255.255.255.255 d *",
        "1765400000 00:00:00:00:00:00 192.168.1.40 e *",
        "1765400000 01:00:5e:00:00:01 192.168.1.41 f *",
        "1765400000 AA:BB:CC:DD:EE:FF 192.168.1.42 upper *",
    ]))
    .unwrap();
    assert_eq!(p.counts.unusable, 6);
    assert_eq!(
        devices(&p),
        vec![dev("aa:bb:cc:dd:ee:ff", 1, 42, Some("upper"))]
    );
}

/// REQ: FLT-006 (ADR-267) — a host name is one dnsmasq writes (`[A-Za-z0-9._-]{1,253}`): anything
/// else (markup, a quote, a bidi mark, a control character, a non-ASCII letter, 254 bytes) costs the
/// row its name, never the row or the file; 253 bytes are kept.
#[test]
fn flt_006_a_bad_name_loses_its_name_and_keeps_its_row() {
    let long_ok = "n".repeat(253);
    let too_long = "n".repeat(254);
    let lines = [
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 <script> *".to_owned(),
        "1765400000 aa:bb:cc:00:00:02 192.168.1.21 \"quoted\" *".to_owned(),
        "1765400000 aa:bb:cc:00:00:03 192.168.1.22 evil\u{202e}gnp *".to_owned(),
        "1765400000 aa:bb:cc:00:00:04 192.168.1.23 bell\u{7} *".to_owned(),
        "1765400000 aa:bb:cc:00:00:05 192.168.1.24 caf\u{e9} *".to_owned(),
        format!("1765400000 aa:bb:cc:00:00:06 192.168.1.25 {too_long} *"),
        format!("1765400000 aa:bb:cc:00:00:07 192.168.1.26 {long_ok} *"),
        "1765400000 aa:bb:cc:00:00:08 192.168.1.27 my-host_1.lan *".to_owned(),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let p = read(&text(&refs)).unwrap();
    assert_eq!(p.rows.len(), 8, "every row stays");
    assert_eq!(p.counts.nameless, 6);
    let named: Vec<&str> = p
        .rows
        .iter()
        .filter_map(|r| r.device.2.as_deref())
        .collect();
    assert_eq!(named, vec![long_ok.as_str(), "my-host_1.lan"]);
}

/// REQ: FLT-006, NFR-004 (ADR-267) — a line over 2 KiB and a line that is not UTF-8 are skipped and
/// counted; a file in which not one line is a lease line of any kind (a wrong path, a log, a binary,
/// blank lines) is a failed read, not an empty set.
#[test]
fn flt_006_a_long_line_a_non_utf8_line_and_a_binary_file_are_skipped_and_a_file_with_no_lease_line_is_a_failed_read()
 {
    let long = format!(
        "1765400000 aa:bb:cc:00:00:09 192.168.1.50 {} *",
        "x".repeat(2100)
    );
    let mut bytes = text(&[
        "1765400000 aa:bb:cc:00:00:01 192.168.1.20 ok *",
        &long,
        "garbage with no meaning",
    ]);
    bytes.extend_from_slice(b"1765400000 aa:bb:cc:00:00:02 192.168.1.21 \xff\xfe *\n");
    let p = read(&bytes).unwrap();
    assert_eq!(
        devices(&p),
        vec![dev("aa:bb:cc:00:00:01", 1, 20, Some("ok"))]
    );
    assert_eq!(p.counts.invalid, 3);

    let binary: Vec<u8> = (0u16..600)
        .map(|i| u8::try_from(i % 251).unwrap())
        .chain(std::iter::once(b'\n'))
        .collect();
    assert_eq!(read(&binary).unwrap_err(), Unreadable::NotALeaseFile);
    assert_eq!(
        read(&text(&[
            "Dec 10 12:00:00 router dnsmasq[1]: started",
            "another log line"
        ]))
        .unwrap_err(),
        Unreadable::NotALeaseFile
    );
    assert_eq!(read(b"\n\n   \n").unwrap_err(), Unreadable::NotALeaseFile);
}

/// REQ: FLT-006 (ADR-267) — a last line with no newline is a cut line: the file is being written,
/// and the read is `Torn` (looked at again), never a set. An empty file is `Ok`, flagged.
#[test]
fn flt_006_a_last_line_without_a_newline_is_not_read() {
    let mut whole = GOLDEN.to_vec();
    assert!(read(&whole).is_ok());
    whole.pop();
    assert_eq!(read(&whole).unwrap_err(), Unreadable::Torn);
    let cut = b"1765400000 aa:bb:cc:00:00:01 192.168.1.20 ph";
    assert_eq!(read(cut).unwrap_err(), Unreadable::Torn);
    let empty = read(b"").unwrap();
    assert!(empty.empty && empty.rows.is_empty());
}

/// REQ: FLT-006, NFR-004 (ADR-267) — the stand-in for a fuzz target (the `wayline` crate is
/// binary-only, so `fuzz/` cannot reach the parser): the golden file cut at every byte never panics
/// and never invents a row (a cut file's rows are some of the whole file's); every byte flipped three
/// ways never panics and yields only rows that pass the same checks (a usable address and MAC, a
/// name from the whitelist).
#[test]
fn flt_006_a_file_cut_at_every_byte_and_with_every_byte_flipped_never_panics_and_never_invents_a_row()
 {
    let whole = devices(&read(GOLDEN).unwrap());
    for n in 0..=GOLDEN.len() {
        if let Ok(p) = read(&GOLDEN[..n]) {
            for d in devices(&p) {
                assert!(whole.contains(&d), "cut at {n} invented {d:?}");
            }
        }
    }
    for i in 0..GOLDEN.len() {
        for flip in [0x01u8, 0x20, 0xff] {
            let mut b = GOLDEN.to_vec();
            b[i] ^= flip;
            if let Ok(p) = read(&b) {
                for r in &p.rows {
                    let (mac, addr, name) = &r.device;
                    let bytes = pushed::strict_mac(mac).unwrap();
                    assert!(!pushed::unusable(*addr, bytes), "{r:?}");
                    assert!(name.as_deref().is_none_or(plain_name), "{r:?}");
                }
            }
        }
    }
}

/// REQ: FLT-006 (ADR-267) — 2,048 IPv4 leases are the most a file may hold: one more fails the read
/// (a silent cut would drop an arbitrary subset); a set of exactly 2,048 is read.
#[test]
fn flt_006_over_2048_rows_fail_the_read() {
    let lease = |i: u32| {
        format!(
            "1765400000 aa:bb:cc:{:02x}:{:02x}:{:02x} 10.0.{}.{} h{i} *",
            (i >> 16) & 0xff,
            (i >> 8) & 0xff,
            i & 0xff,
            i / 250,
            i % 250 + 1
        )
    };
    let file = |n: u32| -> Vec<u8> {
        let lines: Vec<String> = (0..n).map(lease).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        text(&refs)
    };
    assert_eq!(read(&file(2048)).unwrap().rows.len(), 2048);
    assert_eq!(read(&file(2049)).unwrap_err(), Unreadable::OverRows);
}

/// REQ: FLT-006 (ADR-267) — a file in which every IPv4 lease has ended is a failed read
/// (`all_ended`), not an empty set: a dnsmasq built with a broken real-time clock writes lease
/// lengths where the others write ends, so every line looks ended. One lease that has not, or no
/// IPv4 lease at all, is not that.
#[test]
fn flt_006_a_file_in_which_every_lease_has_ended_is_a_failed_read() {
    assert_eq!(
        read(&text(&[
            "43200 aa:bb:cc:00:00:01 192.168.1.20 one *",
            "86400 aa:bb:cc:00:00:02 192.168.1.21 two *",
        ]))
        .unwrap_err(),
        Unreadable::AllEnded
    );
    let one_live = read(&text(&[
        "43200 aa:bb:cc:00:00:01 192.168.1.20 one *",
        "1765400000 aa:bb:cc:00:00:02 192.168.1.21 two *",
    ]))
    .unwrap();
    assert_eq!(one_live.rows.len(), 1);
    assert_eq!(one_live.counts.expired, 1);
    assert!(read(&text(&["duid 00:01"])).unwrap().rows.is_empty());
}

/// REQ: FLT-006 (ADR-267) — Windows line endings and extra trailing fields (a hand-edited file) do
/// not matter: dnsmasq itself reads token by token.
#[test]
fn flt_006_carriage_returns_and_extra_fields_are_tolerated() {
    let p = read(b"1765400000 aa:bb:cc:00:00:01 192.168.1.20 one * extra stuff\r\n\r\n").unwrap();
    assert_eq!(
        devices(&p),
        vec![dev("aa:bb:cc:00:00:01", 1, 20, Some("one"))]
    );
}
