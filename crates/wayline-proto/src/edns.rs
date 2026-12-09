//! EDNS(0) OPT pseudo-record (RFC 6891). REQ: DNS-005.

use crate::ParseError;
use crate::consts::{MIN_UDP_PAYLOAD, opt};

/// A parsed OPT record from a query, borrowing its options from the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Edns<'a> {
    /// Requestor's UDP payload size, raised to 512 if smaller (RFC 6891 §6.2.5).
    pub udp_payload: u16,
    /// Upper 8 bits of the extended RCODE.
    pub ext_rcode: u8,
    pub version: u8,
    /// DNSSEC OK bit.
    pub dnssec_ok: bool,
    /// Raw option bytes (sequence of code/length/value), already validated for framing.
    pub options: &'a [u8],
}

impl<'a> Edns<'a> {
    /// Parses the OPT fixed fields: `class` = UDP size, `ttl` = ext-rcode/version/flags.
    pub(crate) fn from_parts(class: u16, ttl: u32, rdata: &'a [u8]) -> Result<Self, ParseError> {
        validate_options(rdata)?;
        let [ext_rcode, version, flags_hi, _] = ttl.to_be_bytes();
        Ok(Self {
            udp_payload: class.max(MIN_UDP_PAYLOAD),
            ext_rcode,
            version,
            dnssec_ok: flags_hi & 0x80 != 0,
            options: rdata,
        })
    }

    /// Iterates `(code, value)` pairs.
    pub fn iter(&self) -> OptionIter<'a> {
        OptionIter { rest: self.options }
    }

    /// Value of the first option with `code`.
    pub fn option(&self, code: u16) -> Option<&'a [u8]> {
        self.iter().find(|(c, _)| *c == code).map(|(_, v)| v)
    }

    /// EDNS Client Subnet option value (RFC 7871).
    pub fn client_subnet(&self) -> Option<&'a [u8]> {
        self.option(opt::ECS)
    }

    /// REQ: FLT-006 — a single RFC 7871 query option identifying one IPv4 or IPv6 host.
    pub fn client_subnet_host(&self) -> Option<std::net::IpAddr> {
        let mut options = self.iter().filter(|(code, _)| *code == opt::ECS);
        let (_, data) = options.next()?;
        if options.next().is_some() {
            return None;
        }
        match data {
            [0, 1, 32, 0, a, b, c, d] => Some([*a, *b, *c, *d].into()),
            [0, 2, 128, 0, address @ ..] => Some(<[u8; 16]>::try_from(address).ok()?.into()),
            _ => None,
        }
    }

    /// DNS cookie option value (RFC 7873).
    pub fn cookie(&self) -> Option<&'a [u8]> {
        self.option(opt::COOKIE)
    }

    /// Client MAC from dnsmasq's `add-mac` option (6 bytes), for client identification (FLT-006).
    pub fn client_mac(&self) -> Option<[u8; 6]> {
        self.option(opt::DNSMASQ_MAC)
            .and_then(|v| <[u8; 6]>::try_from(v).ok())
    }

    /// Wayline loop-detection tag, if present (`spec/04` §7).
    pub fn loop_tag(&self) -> Option<&'a [u8]> {
        self.option(opt::WAYLINE_LOOP)
    }
}

impl<'a> IntoIterator for &Edns<'a> {
    type Item = (u16, &'a [u8]);
    type IntoIter = OptionIter<'a>;
    fn into_iter(self) -> OptionIter<'a> {
        self.iter()
    }
}

/// Iterator over EDNS options (`code`, `value`).
#[derive(Clone, Debug)]
pub struct OptionIter<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for OptionIter<'a> {
    type Item = (u16, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let (code, len, rest) = match self.rest {
            [c0, c1, l0, l1, rest @ ..] => (
                u16::from_be_bytes([*c0, *c1]),
                usize::from(u16::from_be_bytes([*l0, *l1])),
                rest,
            ),
            _ => return None,
        };
        let value = rest.get(..len)?;
        self.rest = &rest[len..];
        Some((code, value))
    }
}

fn validate_options(mut rdata: &[u8]) -> Result<(), ParseError> {
    while !rdata.is_empty() {
        let [_, _, l0, l1, rest @ ..] = rdata else {
            return Err(ParseError::BadOption);
        };
        let len = usize::from(u16::from_be_bytes([*l0, *l1]));
        rdata = rest.get(len..).ok_or(ParseError::BadOption)?;
    }
    Ok(())
}

/// First valid Extended DNS Error info code (RFC 8914) in an OPT record's RDATA, if any.
///
/// Ignores other EDNS options, stops on malformed/truncated framing, and skips any EDE option
/// shorter than the mandatory 2-byte INFO-CODE. Allocation-free.
///
/// REQ: DNS-013, DNS-005 (ADR-242).
pub fn ede_from_opt_rdata(mut rdata: &[u8]) -> Option<u16> {
    while let [c0, c1, l0, l1, rest @ ..] = rdata {
        let code = u16::from_be_bytes([*c0, *c1]);
        let len = usize::from(u16::from_be_bytes([*l0, *l1]));
        let body = rest.get(..len)?;
        if code == opt::EDE
            && let [i0, i1, ..] = body
        {
            return Some(u16::from_be_bytes([*i0, *i1]));
        }
        rdata = &rest[len..];
    }
    None
}

/// First valid Extended DNS Error info code (RFC 8914) in a DNS message's OPT record, if any.
///
/// Walks the message without allocating and inspects the OPT pseudo-record in the additional
/// section. Returns only the numeric INFO-CODE (never EXTRA-TEXT).
///
/// REQ: DNS-013, DNS-005 (ADR-242).
pub fn first_ede(msg: &[u8]) -> Option<u16> {
    for r in crate::record::records(msg).ok()? {
        let r = r.ok()?;
        if r.section == crate::record::Section::Additional && r.is_opt() {
            return ede_from_opt_rdata(r.rdata(msg));
        }
    }
    None
}

/// EDNS parameters for a response we write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdnsOut<'a> {
    /// Our advertised UDP payload size (DNS-005, default 1232).
    pub udp_payload: u16,
    pub dnssec_ok: bool,
    /// Extended DNS Error to attach: info code + UTF-8 extra text (RFC 8914). REQ: DNS-013.
    pub ede: Option<(u16, &'a str)>,
}

impl EdnsOut<'_> {
    pub const fn new(udp_payload: u16) -> Self {
        Self {
            udp_payload,
            dnssec_ok: false,
            ede: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flt_006_ecs_requires_one_complete_host_and_zero_scope() {
        let host = |wire: &[u8]| {
            Edns::from_parts(1232, 0, wire)
                .unwrap()
                .client_subnet_host()
        };
        let v4 = [0, 8, 0, 8, 0, 1, 32, 0, 192, 0, 2, 7];
        assert_eq!(host(&v4), Some([192, 0, 2, 7].into()));
        let mut v6 = vec![0, 8, 0, 20, 0, 2, 128, 0];
        let address = "2001:db8::123".parse::<std::net::Ipv6Addr>().unwrap();
        v6.extend(address.octets());
        assert_eq!(host(&v6), Some(address.into()));
        assert_eq!(host(&[v4, v4].concat()), None);
        for (index, value) in [(5, 3), (6, 24), (7, 1)] {
            let mut invalid = v4;
            invalid[index] = value;
            assert_eq!(host(&invalid), None);
        }
        // Family, prefix and scope of the IPv6 form.
        for (index, value) in [(5, 1), (6, 64), (6, 32), (7, 64)] {
            let mut invalid = v6.clone();
            invalid[index] = value;
            assert_eq!(host(&invalid), None, "{index}: {value}");
        }
        assert_eq!(host(&[0, 8, 0, 5, 0, 2, 128, 0, 1]), None);
        assert_eq!(host(&[]), None);
    }

    #[test]
    fn dns_005_option_iteration_and_validation() {
        let rdata = [
            0x00, 0x0A, 0x00, 0x02, 0xAB, 0xCD, // cookie
            0xFD, 0xE9, 0x00, 0x06, 1, 2, 3, 4, 5, 6, // dnsmasq MAC
        ];
        let e = Edns::from_parts(4096, 0x0000_8000, &rdata).unwrap();
        assert!(e.dnssec_ok);
        assert_eq!(e.udp_payload, 4096);
        assert_eq!(e.cookie(), Some(&[0xAB, 0xCD][..]));
        assert_eq!(e.client_mac(), Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(e.client_subnet(), None);
        assert_eq!(e.iter().count(), 2);
        assert_eq!(
            Edns::from_parts(512, 0, &[0, 8, 0, 9, 1]),
            Err(ParseError::BadOption)
        );
        assert_eq!(Edns::from_parts(100, 0, &[]).unwrap().udp_payload, 512);
    }

    // REQ: DNS-013, DNS-005 (ADR-242) — zero-allocation EDE parsing handles extra text, other
    // EDNS options, multiple EDE options, short EDE options, and truncated framing.
    #[test]
    fn dns_013_ede_from_opt_rdata_handles_edge_cases() {
        // Empty RDATA -> None.
        assert_eq!(ede_from_opt_rdata(&[]), None);
        // Single EDE (code only, 6 = DNSSEC Bogus).
        assert_eq!(ede_from_opt_rdata(&[0, 15, 0, 2, 0, 6]), Some(6));
        // Single EDE with extra text -> returns only the numeric code.
        assert_eq!(
            ede_from_opt_rdata(&[0, 15, 0, 7, 0, 17, b'h', b'e', b'l', b'l', b'o']),
            Some(17)
        );
        // Other EDNS options before and after EDE are ignored.
        let mixed = [
            0, 3, 0, 2, b'n', b'1', // NSID
            0, 15, 0, 4, 0, 9, b'o', b'k', // EDE 9
            0, 12, 0, 2, 0, 0, // PADDING
        ];
        assert_eq!(ede_from_opt_rdata(&mixed), Some(9));
        // Multiple EDE options -> takes the first valid one.
        let multi = [
            0, 15, 0, 2, 0, 6, // EDE 6
            0, 15, 0, 2, 0, 17, // EDE 17
        ];
        assert_eq!(ede_from_opt_rdata(&multi), Some(6));
        // Short EDE (< 2 bytes) alone -> None; followed by a valid EDE -> takes the valid one.
        assert_eq!(ede_from_opt_rdata(&[0, 15, 0, 0]), None);
        assert_eq!(ede_from_opt_rdata(&[0, 15, 0, 1, 0x06]), None);
        let short_then_valid = [
            0, 15, 0, 1, 0x06, // invalid 1-byte EDE
            0, 15, 0, 2, 0, 22, // valid EDE 22
        ];
        assert_eq!(ede_from_opt_rdata(&short_then_valid), Some(22));
        // Truncated option header or declared length past end -> None.
        assert_eq!(ede_from_opt_rdata(&[0, 15, 0]), None);
        assert_eq!(ede_from_opt_rdata(&[0, 15, 0, 5, 0, 6]), None);
        assert_eq!(
            ede_from_opt_rdata(&[0, 3, 0, 9, b'x', 0, 15, 0, 2, 0, 6]),
            None
        );
    }

    // REQ: DNS-013, DNS-005 (ADR-242) — `first_ede` extracts the code from a wire response
    // without allocating, and returns `None` when there is no OPT or no EDE.
    #[test]
    fn dns_013_first_ede_reads_response_opt() {
        let name = crate::NameBuf::from_presentation("broken.example").unwrap();
        let mut req = [0u8; 512];
        let qlen = crate::build_query(
            &mut req,
            42,
            &name,
            crate::rtype::A,
            crate::class::IN,
            true,
            Some(EdnsOut::new(1232)),
        )
        .unwrap();
        let q = crate::parse_query(&req[..qlen]).unwrap();

        let mut resp = [0u8; 512];
        let len = crate::ResponseBuilder::new(&q, &mut resp, crate::rcode::SERVFAIL)
            .unwrap()
            .finish(Some(EdnsOut {
                udp_payload: 1232,
                dnssec_ok: false,
                ede: Some((crate::ede::DNSSEC_BOGUS, "secret upstream detail")),
            }))
            .unwrap();
        assert_eq!(first_ede(&resp[..len]), Some(crate::ede::DNSSEC_BOGUS));

        // No OPT -> None.
        let len_no_opt = crate::ResponseBuilder::new(&q, &mut resp, crate::rcode::SERVFAIL)
            .unwrap()
            .finish(None)
            .unwrap();
        assert_eq!(first_ede(&resp[..len_no_opt]), None);

        // OPT without EDE -> None.
        let len_opt = crate::ResponseBuilder::new(&q, &mut resp, crate::rcode::NOERROR)
            .unwrap()
            .finish(Some(EdnsOut::new(1232)))
            .unwrap();
        assert_eq!(first_ede(&resp[..len_opt]), None);

        // Malformed/truncated message -> None.
        assert_eq!(first_ede(&[0, 1, 2]), None);
    }
}
