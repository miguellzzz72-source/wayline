//! Off-hot-path wire resource record decoding for Cache lookup and Explain API responses.
//!
//! REQ: DNS-006, FLT-013 (ADR-246, GitHub issue #152) — decodes Answer-section RRs from cached
//! or local DNS wire responses into human-readable [`AnswerRecord`] entries without allocating
//! on the DNS query path or changing cache entry layout.

use std::fmt::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};

use wayline_api::model::AnswerRecord;
use wayline_proto::{NameBuf, Section, read_name, records, rtype};

/// Upper bound on decoded records returned per response so unusually large answers stay tidy.
const MAX_DECODED_RECORDS: usize = 64;

/// Maximum raw hex bytes shown for unrecognized or opaque record types (such as RRSIG/DNSKEY).
const MAX_OPAQUE_HEX_BYTES: usize = 32;

/// Decodes Answer-section resource records from a DNS wire message `wire`, subtracting
/// `age_secs` from each record's TTL so cached answers display remaining freshness.
pub(crate) fn decode_answers(wire: &[u8], age_secs: u32) -> Vec<AnswerRecord> {
    let Ok(iter) = records(wire) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut owner = NameBuf::default();
    for item in iter {
        let Ok(rec) = item else {
            break;
        };
        if rec.section != Section::Answer || rec.is_opt() {
            continue;
        }
        if out.len() >= MAX_DECODED_RECORDS {
            break;
        }
        let name = if read_name(wire, rec.name_off, &mut owner).is_ok() {
            owner.display().to_string()
        } else {
            String::from(".")
        };
        let value = format_rdata(wire, rec.rtype, rec.rdata_off, rec.rdlen);
        out.push(AnswerRecord {
            name,
            rtype: rtype_label(rec.rtype),
            ttl: rec.ttl.saturating_sub(age_secs),
            value,
        });
    }
    out
}

fn rtype_label(rt: u16) -> String {
    match rt {
        rtype::DNAME => String::from("DNAME"),
        rtype::DS => String::from("DS"),
        rtype::RRSIG => String::from("RRSIG"),
        rtype::NSEC => String::from("NSEC"),
        rtype::DNSKEY => String::from("DNSKEY"),
        rtype::NSEC3 => String::from("NSEC3"),
        rtype::CAA => String::from("CAA"),
        _ => crate::api_backend::qtype_name(rt),
    }
}

fn format_rdata(wire: &[u8], rt: u16, off: usize, rdlen: u16) -> String {
    let end = off.saturating_add(usize::from(rdlen));
    let Some(rdata) = wire.get(off..end) else {
        return format!("\\# {rdlen}");
    };
    match rt {
        rtype::A if rdata.len() == 4 => {
            Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]).to_string()
        }
        rtype::AAAA if rdata.len() == 16 => {
            let mut b = [0u8; 16];
            b.copy_from_slice(rdata);
            Ipv6Addr::from(b).to_string()
        }
        rtype::CNAME | rtype::NS | rtype::PTR | rtype::DNAME => {
            read_display_name(wire, off).unwrap_or_else(|| format_opaque(rdata))
        }
        rtype::MX if rdata.len() >= 3 => {
            let pref = u16::from_be_bytes([rdata[0], rdata[1]]);
            match read_display_name(wire, off + 2) {
                Some(exch) => format!("{pref} {exch}"),
                None => format_opaque(rdata),
            }
        }
        rtype::TXT => format_txt(rdata),
        rtype::SRV if rdata.len() >= 7 => {
            let prio = u16::from_be_bytes([rdata[0], rdata[1]]);
            let weight = u16::from_be_bytes([rdata[2], rdata[3]]);
            let port = u16::from_be_bytes([rdata[4], rdata[5]]);
            match read_display_name(wire, off + 6) {
                Some(target) => format!("{prio} {weight} {port} {target}"),
                None => format_opaque(rdata),
            }
        }
        rtype::SOA => format_soa(wire, off, end).unwrap_or_else(|| format_opaque(rdata)),
        rtype::CAA => format_caa(rdata).unwrap_or_else(|| format_opaque(rdata)),
        rtype::SVCB | rtype::HTTPS => {
            format_svcb(wire, off, end).unwrap_or_else(|| format_opaque(rdata))
        }
        _ => format_opaque(rdata),
    }
}

fn read_display_name(wire: &[u8], off: usize) -> Option<String> {
    let mut name = NameBuf::default();
    read_name(wire, off, &mut name).ok()?;
    let s = name.display().to_string();
    Some(if s.is_empty() { String::from(".") } else { s })
}

fn format_txt(rdata: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < rdata.len() {
        let len = usize::from(rdata[i]);
        i += 1;
        let Some(chunk) = rdata.get(i..i + len) else {
            return format_opaque(rdata);
        };
        i += len;
        let mut s = String::with_capacity(len + 2);
        s.push('"');
        for &b in chunk {
            match b {
                b'\\' | b'"' => {
                    s.push('\\');
                    s.push(char::from(b));
                }
                0x20..=0x7e => s.push(char::from(b)),
                _ => {
                    let _ = write!(s, "\\{b:03}");
                }
            }
        }
        s.push('"');
        parts.push(s);
    }
    if parts.is_empty() {
        String::from("\"\"")
    } else {
        parts.join(" ")
    }
}

fn format_soa(wire: &[u8], off: usize, end: usize) -> Option<String> {
    let mut mname = NameBuf::default();
    let p = read_name(wire, off, &mut mname).ok()?;
    let mut rname = NameBuf::default();
    let p = read_name(wire, p, &mut rname).ok()?;
    if p + 20 > end {
        return None;
    }
    let tail = wire.get(p..p + 20)?;
    let u = |k: usize| u32::from_be_bytes([tail[k], tail[k + 1], tail[k + 2], tail[k + 3]]);
    Some(format!(
        "{} {} {} {} {} {} {}",
        mname.display(),
        rname.display(),
        u(0),
        u(4),
        u(8),
        u(12),
        u(16),
    ))
}

fn format_caa(rdata: &[u8]) -> Option<String> {
    let flags = *rdata.first()?;
    let tag_len = usize::from(*rdata.get(1)?);
    let tag = std::str::from_utf8(rdata.get(2..2 + tag_len)?).ok()?;
    let val = String::from_utf8_lossy(rdata.get(2 + tag_len..)?);
    Some(format!("{flags} {tag} \"{val}\""))
}

fn format_svcb(wire: &[u8], off: usize, end: usize) -> Option<String> {
    if off + 3 > end {
        return None;
    }
    let prio = u16::from_be_bytes([*wire.get(off)?, *wire.get(off + 1)?]);
    let mut target = NameBuf::default();
    let mut p = read_name(wire, off + 2, &mut target).ok()?;
    let t = target.display().to_string();
    let mut out = format!("{prio} {}", if t.is_empty() { "." } else { &t });
    while p + 4 <= end {
        let key = u16::from_be_bytes([*wire.get(p)?, *wire.get(p + 1)?]);
        let vlen = usize::from(u16::from_be_bytes([*wire.get(p + 2)?, *wire.get(p + 3)?]));
        p += 4;
        let val = wire.get(p..p + vlen)?;
        p += vlen;
        match key {
            // alpn (key 1): sequence of length-prefixed strings
            1 => {
                let mut alpns = Vec::new();
                let mut i = 0;
                while i < val.len() {
                    let l = usize::from(val[i]);
                    i += 1;
                    if let Some(s) = val.get(i..i + l).and_then(|b| std::str::from_utf8(b).ok()) {
                        alpns.push(s);
                    }
                    i += l;
                }
                if !alpns.is_empty() {
                    let _ = write!(out, " alpn=\"{}\"", alpns.join(","));
                }
            }
            // port (key 3)
            3 if val.len() == 2 => {
                let _ = write!(out, " port={}", u16::from_be_bytes([val[0], val[1]]));
            }
            // ipv4hint (key 4)
            4 if val.len().is_multiple_of(4) && !val.is_empty() => {
                let ips: Vec<String> = val
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| Ipv4Addr::from(*c).to_string())
                    .collect();
                let _ = write!(out, " ipv4hint={}", ips.join(","));
            }
            // ipv6hint (key 6)
            6 if val.len().is_multiple_of(16) && !val.is_empty() => {
                let ips: Vec<String> = val
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .map(|c| Ipv6Addr::from(*c).to_string())
                    .collect();
                let _ = write!(out, " ipv6hint={}", ips.join(","));
            }
            _ => {}
        }
    }
    Some(out)
}

fn format_opaque(rdata: &[u8]) -> String {
    let shown = rdata.len().min(MAX_OPAQUE_HEX_BYTES);
    let mut s = format!("\\# {} ", rdata.len());
    for &b in &rdata[..shown] {
        let _ = write!(s, "{b:02x}");
    }
    if rdata.len() > shown {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayline_proto::{ResponseBuilder, build_query, parse_query, rcode};

    #[test]
    fn dns_006_decode_answers_formats_common_record_types() {
        let qname = NameBuf::from_presentation("www.example.com").unwrap();
        let mut qbuf = [0u8; 128];
        let qlen = build_query(&mut qbuf, 1, &qname, rtype::A, 1, false, None).unwrap();
        let q = parse_query(&qbuf[..qlen]).unwrap();

        let target = NameBuf::from_presentation("cdn.example.net").unwrap();
        let mut rbuf = [0u8; 1024];
        let mut b = ResponseBuilder::new(&q, &mut rbuf, rcode::NOERROR).unwrap();
        b.answer_rdata(None, rtype::CNAME, 300, target.as_wire())
            .unwrap();
        b.answer_rdata(Some(&target), rtype::A, 120, &[93, 184, 216, 34])
            .unwrap();
        let mut v6 = [0u8; 16];
        v6[0] = 0x20;
        v6[1] = 0x01;
        v6[15] = 1;
        b.answer_rdata(Some(&target), rtype::AAAA, 120, &v6)
            .unwrap();
        let mut mx = vec![0, 10];
        mx.extend_from_slice(target.as_wire());
        b.answer_rdata(None, rtype::MX, 600, &mx).unwrap();
        b.answer_rdata(None, rtype::TXT, 60, b"\x05hello\x05world")
            .unwrap();
        let rlen = b.finish(None).unwrap();

        let recs = decode_answers(&rbuf[..rlen], 20);
        assert_eq!(recs.len(), 5);
        assert_eq!(
            recs[0],
            AnswerRecord {
                name: "www.example.com".into(),
                rtype: "CNAME".into(),
                ttl: 280,
                value: "cdn.example.net".into(),
            }
        );
        assert_eq!(
            recs[1],
            AnswerRecord {
                name: "cdn.example.net".into(),
                rtype: "A".into(),
                ttl: 100,
                value: "93.184.216.34".into(),
            }
        );
        assert_eq!(recs[2].rtype, "AAAA");
        assert_eq!(recs[2].value, "2001::1");
        assert_eq!(recs[3].rtype, "MX");
        assert_eq!(recs[3].value, "10 cdn.example.net");
        assert_eq!(recs[4].rtype, "TXT");
        assert_eq!(recs[4].value, "\"hello\" \"world\"");
        assert_eq!(recs[4].ttl, 40);
    }

    #[test]
    fn dns_006_decode_answers_handles_svcb_and_truncates_opaque() {
        let qname = NameBuf::from_presentation("example.com").unwrap();
        let mut qbuf = [0u8; 128];
        let qlen = build_query(&mut qbuf, 1, &qname, rtype::HTTPS, 1, false, None).unwrap();
        let q = parse_query(&qbuf[..qlen]).unwrap();

        // HTTPS priority 1, target ".", alpn="h2,h3", ipv4hint=1.1.1.1
        let mut https_rdata = vec![0, 1, 0];
        // key=1 (alpn), len=6, \x02h2\x02h3
        https_rdata.extend_from_slice(&[0, 1, 0, 6, 2, b'h', b'2', 2, b'h', b'3']);
        // key=4 (ipv4hint), len=4, 1.1.1.1
        https_rdata.extend_from_slice(&[0, 4, 0, 4, 1, 1, 1, 1]);

        let mut rbuf = [0u8; 512];
        let mut b = ResponseBuilder::new(&q, &mut rbuf, rcode::NOERROR).unwrap();
        b.answer_rdata(None, rtype::HTTPS, 300, &https_rdata)
            .unwrap();
        b.answer_rdata(None, rtype::RRSIG, 300, &[0xab; 48])
            .unwrap();
        let rlen = b.finish(None).unwrap();

        let recs = decode_answers(&rbuf[..rlen], 0);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].rtype, "HTTPS");
        assert_eq!(recs[0].value, "1 . alpn=\"h2,h3\" ipv4hint=1.1.1.1");
        assert_eq!(recs[1].rtype, "RRSIG");
        assert!(recs[1].value.starts_with("\\# 48 "));
        assert!(recs[1].value.ends_with('…'));
    }
}
