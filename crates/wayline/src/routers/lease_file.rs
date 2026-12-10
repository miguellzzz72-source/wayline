//! REQ: FLT-006, API-010, T8.2 (ADR-267, GitHub issue #150) — the lease file of a `dnsmasq` on this
//! host: what each line is, and what becomes of it. A pure function of the bytes read and the
//! clocks; nothing here touches a file, the store or the DNS path.
//!
//! The format is the one `dnsmasq` writes (its `lease_update_file`), one lease per line, fields
//! separated by white space:
//! - IPv4: `expiry mac address name|* clientid|*`. `expiry` is a Unix time (`0`: a lease with no
//!   end, `dhcp-host=...,infinite`); `mac` is `%.2x` pairs joined by `:`, with a `NN-` prefix of the
//!   hardware type for a client that is not Ethernet or has no hardware address; `name` is the
//!   host name the client gave, as `dnsmasq` accepts one (letters, digits, `-`, `_`), or `*`.
//! - IPv6 (written after the IPv4 lines): `expiry [T]iaid address name|* clientid|*`.
//! - `duid <hex>`, `agent-info <address> <hex>`, `vendorclass <address> <hex>` at the end.
//!
//! A build of `dnsmasq` with `HAVE_BROKEN_RTC` (the `OpenWrt` package `dnsmasq_full_broken_rtc`, not the default)
//! writes the length of each lease where the others write its end, so every finite lease looks ended
//! (`0` alone means no end): a file in which every IPv4 lease has ended is a failed read, not an
//! empty set ([`Unreadable::AllEnded`]).

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Instant;

use super::pushed::{self, MAX_ENTRIES, Row};

/// The largest lease file read (the push's body cap).
pub(crate) const MAX_FILE_BYTES: u64 = 1 << 20;

/// The longest line read: a 255-byte client id is about 765 characters, a host name 253.
pub(crate) const MAX_LINE_BYTES: usize = 2048;

/// What a read came to, as counts (logged and never carrying a name or a MAC).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    /// IPv4 leases kept.
    pub(crate) leases: usize,
    /// IPv4 leases that had already ended.
    pub(crate) expired: usize,
    /// IPv4 leases no device can have: an address of loopback, unspecified, multicast or
    /// broadcast, a MAC that is all zero or multicast, or a MAC that is not six pairs (a client
    /// that is not Ethernet).
    pub(crate) unusable: usize,
    /// Leases kept whose host name was not one `dnsmasq` writes (so they keep no name).
    pub(crate) nameless: usize,
    /// `DHCPv6` leases: recognized, not used (the lease table is keyed by IPv4 address).
    pub(crate) ipv6: usize,
    /// `duid`, `agent-info` and `vendorclass` lines: recognized, not used.
    pub(crate) other: usize,
    /// Lines that are none of these (too long, not UTF-8, too few fields, not a lease).
    pub(crate) invalid: usize,
}

/// Why a read is not a set (the last set stays).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreadable {
    /// The last line has no newline: the file is being written (a cut line). Looked at again.
    Torn,
    /// Not empty, and not one line is a lease line of any kind (a wrong path, a log, a binary).
    NotALeaseFile,
    /// More than [`MAX_ENTRIES`] IPv4 leases.
    OverRows,
    /// At least one IPv4 lease, and every one of them has ended (a broken real-time clock build,
    /// or a router whose clock is wrong).
    AllEnded,
}

impl Unreadable {
    /// The word logs and the failure table use.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Torn => "torn",
            Self::NotALeaseFile => "not_a_lease_file",
            Self::OverRows => "over_rows",
            Self::AllEnded => "all_ended",
        }
    }
}

/// A file as the reader takes it.
#[derive(Debug)]
pub(crate) struct Parsed {
    /// The IPv4 leases, sorted by (MAC, address, name): the order of the file carries no meaning,
    /// and a renewal that moves a line must not look like a change.
    pub(crate) rows: Vec<Row>,
    pub(crate) counts: Counts,
    /// The file has no bytes at all.
    pub(crate) empty: bool,
}

/// What one line is.
enum Line {
    Row { row: Row, nameless: bool },
    Expired,
    Unusable,
    Ipv6,
    Other,
    Invalid,
}

/// REQ: FLT-006 (ADR-267) — a host name as `dnsmasq` writes one: 1 to 253 of letters, digits, `.`,
/// `_` and `-`. Anything else (markup, quotes, bidi marks, control characters, spaces) is not
/// shown: the row stays, without a name.
fn plain_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

fn classify(text: &str, now_unix: u64, now: Instant) -> Line {
    let mut f = text.split_ascii_whitespace();
    let Some(first) = f.next() else {
        return Line::Invalid;
    };
    if matches!(first, "duid" | "agent-info" | "vendorclass") {
        return Line::Other;
    }
    let Ok(expiry) = first.parse::<u64>() else {
        return Line::Invalid;
    };
    let (Some(second), Some(address), Some(name)) = (f.next(), f.next(), f.next()) else {
        return Line::Invalid;
    };
    if address.contains(':') {
        return if address.parse::<Ipv6Addr>().is_ok() {
            Line::Ipv6
        } else {
            Line::Invalid
        };
    }
    let Ok(ip) = address.parse::<Ipv4Addr>() else {
        return Line::Invalid;
    };
    if pushed::ended(expiry, now_unix) {
        return Line::Expired;
    }
    let Some(mac) = pushed::strict_mac(second) else {
        return Line::Unusable;
    };
    if pushed::unusable(ip, mac) {
        return Line::Unusable;
    }
    let host = (name != "*").then_some(name);
    let kept = host.filter(|h| plain_name(h));
    Line::Row {
        nameless: host.is_some() && kept.is_none(),
        row: Row {
            device: (pushed::canonical_mac(mac), ip, kept.map(str::to_owned)),
            until: pushed::end_of(expiry, now_unix, now),
        },
    }
}

/// REQ: FLT-006, API-010, T8.2 (ADR-267) — reads the bytes of a lease file. `now_unix` is the wall
/// clock (the lease ends are Unix times), `now` the monotonic one the rows keep their end on.
///
/// An empty file is `Ok` with `empty` set (the reader decides what an empty file means). A file
/// whose last line has no newline is [`Unreadable::Torn`]. Lines it cannot use are counted and
/// skipped; a line over [`MAX_LINE_BYTES`] or not UTF-8 is `invalid`, and one odd host name costs
/// that row its name, never the file.
pub(crate) fn parse(bytes: &[u8], now_unix: u64, now: Instant) -> Result<Parsed, Unreadable> {
    let mut out = Parsed {
        rows: Vec::new(),
        counts: Counts::default(),
        empty: bytes.is_empty(),
    };
    if bytes.is_empty() {
        return Ok(out);
    }
    if bytes.last() != Some(&b'\n') {
        return Err(Unreadable::Torn);
    }
    // The IPv4 lines seen, whatever became of them.
    let mut ipv4 = 0usize;
    for raw in bytes.split(|b| *b == b'\n') {
        if raw.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(raw) else {
            out.counts.invalid += 1;
            continue;
        };
        if raw.len() > MAX_LINE_BYTES {
            out.counts.invalid += 1;
            continue;
        }
        match classify(text, now_unix, now) {
            Line::Row { row, nameless } => {
                ipv4 += 1;
                if out.rows.len() >= MAX_ENTRIES {
                    return Err(Unreadable::OverRows);
                }
                out.counts.nameless += usize::from(nameless);
                out.rows.push(row);
            }
            Line::Expired => {
                ipv4 += 1;
                out.counts.expired += 1;
            }
            Line::Unusable => {
                ipv4 += 1;
                out.counts.unusable += 1;
            }
            Line::Ipv6 => out.counts.ipv6 += 1,
            Line::Other => out.counts.other += 1,
            Line::Invalid => out.counts.invalid += 1,
        }
    }
    out.counts.leases = out.rows.len();
    if ipv4 + out.counts.ipv6 + out.counts.other == 0 {
        return Err(Unreadable::NotALeaseFile);
    }
    if ipv4 > 0 && out.counts.expired == ipv4 {
        return Err(Unreadable::AllEnded);
    }
    out.rows.sort_by(|a, b| a.device.cmp(&b.device));
    Ok(out)
}

#[cfg(test)]
#[path = "lease_file_tests.rs"]
mod tests;
