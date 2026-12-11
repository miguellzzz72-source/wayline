//! REQ: DNS-011, NFR-005 (ADR-247) — the signature algorithms the DNSSEC validator accepts, run
//! against the example keys and signatures printed in their RFCs, through the call the validator
//! itself makes (`DNSKEY::verify_rrsig`, which hickory-net's `verify_rrset_with_dnskey` calls).
//! The signing and hashing library under hickory changed from `ring` to `aws-lc-rs`; the offline
//! signed-zone tests only use Ed25519, so these are what pins the others.
//!
//! The examples are copied from the RFCs as they are printed: the Base64 keys and signatures,
//! the key tags, the DS digests, the TTLs and the validity times (converted to seconds since
//! 1970). Where an RFC prints no example for a case, there is no test for it: nothing here is
//! made up. RFC 4034 Appendix B has only the key tag calculation (which each example here also
//! checks) and RFC 5702 has no RSA/SHA-256 example with a key the verifier accepts, so those
//! have no signature example.

#![allow(clippy::unwrap_used, clippy::too_many_lines)]

use hickory_net::proto::dnssec::rdata::{DNSKEY, RRSIG, SigInput};
use hickory_net::proto::dnssec::{Algorithm, DigestType, PublicKeyBuf, Verifier as _};
use hickory_net::proto::rr::rdata::{A, MX};
use hickory_net::proto::rr::{DNSClass, Name, RData, Record, SerialNumber};
use hickory_net::proto::serialize::binary::BinEncodable as _;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Base64 (standard alphabet, padding optional, white space ignored) as the RFCs print it.
fn b64(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
    {
        let v = ALPHABET.iter().position(|a| *a == c).unwrap();
        acc = (acc << 6) | u32::try_from(v).unwrap();
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from(acc >> bits).unwrap());
            acc &= (1 << bits) - 1;
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        write!(s, "{b:02x}").unwrap();
        s
    })
}

fn name(s: &str) -> Name {
    Name::from_ascii(s).unwrap()
}

/// One example from an RFC: a zone's key, a signed record set, and the signature over it.
struct Vector {
    /// Where the example is printed.
    source: &'static str,
    algorithm: Algorithm,
    /// The DNSKEY's flags (256 for a zone-signing key, 257 for a key-signing key).
    flags: u16,
    /// The DNSKEY's public key, in Base64 as printed.
    key: &'static str,
    key_tag: u16,
    /// The DS record's digest type and digest (hex, as printed), where the RFC prints one.
    ds: Option<(DigestType, &'static str)>,
    /// The zone: the DNSKEY's owner and the signer's name.
    zone: &'static str,
    /// The signed record set's owner, its TTL, and its record data.
    owner: &'static str,
    ttl: u32,
    data: fn() -> RData,
    /// Other record data for the same owner, to show a changed answer is refused.
    other: fn() -> RData,
    /// The RRSIG's label count, inception and expiration (seconds since 1970).
    labels: u8,
    inception: u32,
    expiration: u32,
    /// The RRSIG's signature, in Base64 as printed.
    signature: &'static str,
}

/// A name in wire format, as RFC 4034 section 6.2 canonicalises it (all lower case).
fn wire(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for label in name.trim_end_matches('.').split('.') {
        out.push(u8::try_from(label.len()).unwrap());
        out.extend_from_slice(label.to_ascii_lowercase().as_bytes());
    }
    out.push(0);
    out
}

impl Vector {
    fn dnskey(&self) -> DNSKEY {
        DNSKEY::with_flags(self.flags, PublicKeyBuf::new(b64(self.key), self.algorithm))
    }

    /// What the signature covers (RFC 4034 section 3.1.8.1), built by hand from the example's
    /// own fields: the RRSIG's fields up to the signature, then the one record of the set.
    fn signed_data(&self, data: &RData) -> Vec<u8> {
        let rdata = data.to_bytes().unwrap();
        let rtype = u16::from(data.record_type()).to_be_bytes();
        let mut tbs = Vec::new();
        tbs.extend_from_slice(&rtype);
        tbs.push(u8::from(self.algorithm));
        tbs.push(self.labels);
        tbs.extend_from_slice(&self.ttl.to_be_bytes());
        tbs.extend_from_slice(&self.expiration.to_be_bytes());
        tbs.extend_from_slice(&self.inception.to_be_bytes());
        tbs.extend_from_slice(&self.key_tag.to_be_bytes());
        tbs.extend_from_slice(&wire(self.zone));
        tbs.extend_from_slice(&wire(self.owner));
        tbs.extend_from_slice(&rtype);
        tbs.extend_from_slice(&1u16.to_be_bytes());
        tbs.extend_from_slice(&self.ttl.to_be_bytes());
        tbs.extend_from_slice(&u16::try_from(rdata.len()).unwrap().to_be_bytes());
        tbs.extend_from_slice(&rdata);
        tbs
    }

    /// Whether the validator's own call, `DNSKEY::verify_rrsig`, accepts `signature` over the
    /// record set holding `data`.
    fn validator_accepts(&self, key: &DNSKEY, signature: &[u8], data: RData) -> bool {
        let covered = data.record_type();
        let record = Record::from_rdata(name(self.owner), self.ttl, data);
        let rrsig = RRSIG::from_sig(
            SigInput {
                type_covered: covered,
                algorithm: self.algorithm,
                num_labels: self.labels,
                original_ttl: self.ttl,
                sig_expiration: SerialNumber::new(self.expiration),
                sig_inception: SerialNumber::new(self.inception),
                key_tag: self.key_tag,
                signer_name: name(self.zone),
            },
            signature.to_vec(),
        );
        key.verify_rrsig(
            &name(self.owner),
            DNSClass::IN,
            &rrsig,
            std::iter::once(&record),
        )
        .is_ok()
    }

    /// Whether `key` accepts `signature` over the record set holding `data`: checked over the
    /// signed data built by hand (the key's own `verify`, which is the signature library's check),
    /// and, when the example's RRSIG is one the validator takes at all, through the validator's
    /// call as well, which must agree.
    fn accepts(&self, key: &DNSKEY, signature: &[u8], data: &RData) -> bool {
        let by_hand = key.verify(&self.signed_data(data), signature).is_ok();
        if self.labels <= name(self.owner).num_labels() {
            assert_eq!(
                by_hand,
                self.validator_accepts(key, signature, data.clone()),
                "{}: the validator's call and the signed data built by hand agree",
                self.source
            );
        }
        by_hand
    }

    /// The example verifies as printed, and nothing close to it does.
    fn check(&self) {
        let key = self.dnskey();
        let source = self.source;
        assert_eq!(
            key.calculate_key_tag().unwrap(),
            self.key_tag,
            "{source}: the key tag"
        );
        if let Some((digest_type, digest)) = self.ds {
            let got = key.to_digest(&name(self.zone), digest_type).unwrap();
            assert_eq!(
                hex(got.as_ref()),
                digest.split_whitespace().collect::<String>(),
                "{source}: the DS digest"
            );
        }
        let data = (self.data)();
        let signature = b64(self.signature);
        assert!(
            self.accepts(&key, &signature, &data),
            "{source}: the printed signature verifies"
        );
        if self.labels > name(self.owner).num_labels() {
            assert!(
                !self.validator_accepts(&key, &signature, data.clone()),
                "{source}: the validator refuses an RRSIG with more labels than its owner name"
            );
        }
        // One bit flipped in each byte of the signature in turn (a different bit each time).
        for i in 0..signature.len() {
            let mut bad = signature.clone();
            bad[i] ^= 1 << (i % 8);
            assert!(
                !self.accepts(&key, &bad, &data),
                "{source}: a flipped bit in signature byte {i} is refused"
            );
        }
        // Too short, too long.
        assert!(
            !self.accepts(&key, &signature[1..], &data),
            "{source}: a signature one byte short is refused"
        );
        let mut long = signature.clone();
        long.push(0);
        assert!(
            !self.accepts(&key, &long, &data),
            "{source}: a signature one byte long is refused"
        );
        // The signature over other data is not a signature over this.
        assert!(
            !self.accepts(&key, &signature, &(self.other)()),
            "{source}: the signature does not cover other record data"
        );
    }
}

fn mx() -> RData {
    RData::MX(MX::new(10, name("mail.example.com.")))
}

fn other_mx() -> RData {
    RData::MX(MX::new(11, name("mail.example.com.")))
}

fn a_1() -> RData {
    RData::A(A::new(192, 0, 2, 1))
}

fn a_91() -> RData {
    RData::A(A::new(192, 0, 2, 91))
}

fn other_a() -> RData {
    RData::A(A::new(192, 0, 2, 2))
}

// RFC 8080 §6.1, the first Ed25519 example. The RRSIG is printed as `RRSIG MX 3 3600 (1440021600
// 1438207200 3613 example.com. ...`, a number short of the algorithm and label count that the
// record has. The printed signature is a valid Ed25519 signature over the signed data with the
// algorithm 15 and a label count of 3, but `example.com.` has two labels, and an RRSIG whose
// label count is more than its owner name's is not one a validator takes (RFC 4035 §5.3.1). So
// for the two examples of this RFC the signature is checked over the signed data built by hand,
// and not through the validator's call (`Vector::accepts`).
const RFC8080_ED25519_1: Vector = Vector {
    source: "RFC 8080 section 6.1, first Ed25519 example",
    algorithm: Algorithm::ED25519,
    flags: 257,
    key: "l02Woi0iS8Aa25FQkUd9RMzZHJpBoRQwAQEX1SxZJA4=",
    key_tag: 3613,
    ds: Some((
        DigestType::SHA256,
        "3aa5ab37efce57f737fc1627013fee07bdf241bd10f3b1964ab55c78e79
         a304b",
    )),
    zone: "example.com.",
    owner: "example.com.",
    ttl: 3600,
    data: mx,
    other: other_mx,
    labels: 3,
    expiration: 1_440_021_600,
    inception: 1_438_207_200,
    signature: "Edk+IB9KNNWg0HAjm7FazXyrd5m3Rk8zNZbvNpAcM+eysqcUOMIjWoevFkj
                H5GaMWeG96GUVZu6ECKOQmemHDg==",
};

// RFC 8080 §6.1, the second Ed25519 example.
const RFC8080_ED25519_2: Vector = Vector {
    source: "RFC 8080 section 6.1, second Ed25519 example",
    algorithm: Algorithm::ED25519,
    flags: 257,
    key: "zPnZ/QwEe7S8C5SPz2OfS5RR40ATk2/rYnE9xHIEijs=",
    key_tag: 35217,
    ds: Some((
        DigestType::SHA256,
        "401781b934e392de492ec77ae2e15d70f6575a1c0bc59c5275c04ebe80c
         6614c",
    )),
    zone: "example.com.",
    owner: "example.com.",
    ttl: 3600,
    data: mx,
    other: other_mx,
    labels: 3,
    expiration: 1_440_021_600,
    inception: 1_438_207_200,
    signature: "5LL2obmzdqjWI+Xto5eP5adXt/T5tMhasWvwcyW4L3SzfcRawOle9bodhC+
                oip9ayUGjY9T/rL4rN3bOuESGDA==",
};

// RFC 6605 §6.1, ECDSA P-256 with SHA-256. Valid 2010-08-12 10:04:39 to 2010-09-09 10:04:39 UTC.
const RFC6605_P256: Vector = Vector {
    source: "RFC 6605 section 6.1, ECDSA P-256",
    algorithm: Algorithm::ECDSAP256SHA256,
    flags: 257,
    key: "GojIhhXUN/u4v54ZQqGSnyhWJwaubCvTmeexv7bR6edb
          krSqQpF64cYbcB7wNcP+e+MAnLr+Wi9xMWyQLc8NAA==",
    key_tag: 55648,
    ds: Some((
        DigestType::SHA256,
        "b4c8c1fe2e7477127b27115656ad6256f424625bf5c1
         e2770ce6d6e37df61d17",
    )),
    zone: "example.net.",
    owner: "www.example.net.",
    ttl: 3600,
    data: a_1,
    other: other_a,
    labels: 3,
    expiration: 1_284_026_679,
    inception: 1_281_607_479,
    signature: "qx6wLYqmh+l9oCKTN6qIc+bw6ya+KJ8oMz0YP107epXA
                yGmt+3SNruPFKG7tZoLBLlUzGGus7ZwmwWep666VCw==",
};

// RFC 6605 §6.2, ECDSA P-384 with SHA-384, and its DS record with digest type 4 (SHA-384).
// Valid 2010-08-12 10:20:25 to 2010-09-09 10:20:25 UTC.
const RFC6605_P384: Vector = Vector {
    source: "RFC 6605 section 6.2, ECDSA P-384",
    algorithm: Algorithm::ECDSAP384SHA384,
    flags: 257,
    key: "xKYaNhWdGOfJ+nPrL8/arkwf2EY3MDJ+SErKivBVSum1
          w/egsXvSADtNJhyem5RCOpgQ6K8X1DRSEkrbYQ+OB+v8
          /uX45NBwY8rp65F6Glur8I/mlVNgF6W/qTI37m40",
    key_tag: 10771,
    ds: Some((
        DigestType::SHA384,
        "72d7b62976ce06438e9c0bf319013cf801f09ecc84b8
         d7e9495f27e305c6a9b0563a9b5f4d288405c3008a94
         6df983d6",
    )),
    zone: "example.net.",
    owner: "www.example.net.",
    ttl: 3600,
    data: a_1,
    other: other_a,
    labels: 3,
    expiration: 1_284_027_625,
    inception: 1_281_608_425,
    signature: "/L5hDKIvGDyI1fcARX3z65qrmPsVz73QD1Mr5CEqOiLP
                95hxQouuroGCeZOvzFaxsT8Glr74hbavRKayJNuydCuz
                WTSSPdz7wnqXL5bdcJzusdnI0RSMROxxwGipWcJm",
};

// RFC 5702 §6.2, RSA/SHA-512 with a 1024-bit key. Inception 2000-01-01, expiration 2030-01-01.
const RFC5702_RSASHA512: Vector = Vector {
    source: "RFC 5702 section 6.2, RSA/SHA-512",
    algorithm: Algorithm::RSASHA512,
    flags: 256,
    key: "AwEAAdHoNTOW+et86KuJOWRD
          p1pndvwb6Y83nSVXXyLA3DLroROUkN6X0O6pnWnjJQujX/AyhqFD
          xj13tOnD9u/1kTg7cV6rklMrZDtJCQ5PCl/D7QNPsgVsMu1J2Q8g
          pMpztNFLpPBz1bWXjDtaR7ZQBlZ3PFY12ZTSncorffcGmhOL",
    key_tag: 3740,
    ds: None,
    zone: "example.net.",
    owner: "www.example.net.",
    ttl: 3600,
    data: a_91,
    other: other_a,
    labels: 3,
    expiration: 1_893_456_000,
    inception: 946_684_800,
    signature: "tsb4wnjRUDnB1BUi+t
                6TMTXThjVnG+eCkWqjvvjhzQL1d0YRoOe0CbxrVDYd0xDtsuJRa
                eUw1ep94PzEWzr0iGYgZBWm/zpq+9fOuagYJRfDqfReKBzMweOL
                DiNa8iP5g9vMhpuv6OPlvpXwm9Sa9ZXIbNl1MBGk0fthPgxdDLw
                =",
};

// RFC 5702 §6.1, RSA/SHA-256. The example's key is 512 bits, which is below the 1024 bits the
// verifier accepts, so the printed signature is refused (see the test using it).
const RFC5702_RSASHA256_512: Vector = Vector {
    source: "RFC 5702 section 6.1, RSA/SHA-256 with a 512-bit key",
    algorithm: Algorithm::RSASHA256,
    flags: 256,
    key: "AwEAAcFcGsaxxdgiuuGmCkVI
          my4h99CqT7jwY3pexPGcnUFtR2Fh36BponcwtkZ4cAgtvd4Qs8P
          kxUdp6p/DlUmObdk=",
    key_tag: 9033,
    ds: None,
    zone: "example.net.",
    owner: "www.example.net.",
    ttl: 3600,
    data: a_91,
    other: other_a,
    labels: 3,
    expiration: 1_893_456_000,
    inception: 946_684_800,
    signature: "kRCOH6u7l0QGy9qpC9
                l1sLncJcOKFLJ7GhiUOibu4teYp5VE9RncriShZNz85mwlMgNEa
                cFYK/lPtPiVYP4bwg==",
};

#[test]
fn dns_011_ed25519_rfc8080_first_example_verifies() {
    RFC8080_ED25519_1.check();
}

#[test]
fn dns_011_ed25519_rfc8080_second_example_verifies() {
    RFC8080_ED25519_2.check();
}

#[test]
fn dns_011_ecdsa_p256_rfc6605_example_verifies() {
    RFC6605_P256.check();
}

#[test]
fn dns_011_ecdsa_p384_rfc6605_example_verifies() {
    RFC6605_P384.check();
}

#[test]
fn dns_011_rsa_sha512_rfc5702_example_verifies() {
    RFC5702_RSASHA512.check();
}

/// The one example RFC 5702 prints for RSA/SHA-256 has a 512-bit modulus. The verifier takes
/// RSA keys of 1024 to 8192 bits only, so a signature from this key is refused, not accepted: a
/// zone signed with such a key is bogus, not secure.
#[test]
fn dns_011_rsa_sha256_rfc5702_example_with_a_512_bit_key_is_refused() {
    let v = &RFC5702_RSASHA256_512;
    let key = v.dnskey();
    // The key itself is the one the RFC prints: its tag is 9033.
    assert_eq!(key.calculate_key_tag().unwrap(), v.key_tag);
    assert!(
        !v.accepts(&key, &b64(v.signature), &(v.data)()),
        "a signature made with a 512-bit RSA key is refused"
    );
}

/// A public key a zone could publish, the signature to try with it, and what is wrong with it.
struct WeakCase {
    what: String,
    algorithm: Algorithm,
    key: Vec<u8>,
    signature: Vec<u8>,
}

/// An RSA public key in the DNSKEY format of RFC 3110: the exponent's length, the exponent, then
/// the modulus.
fn rsa_key(exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
    let mut key = vec![u8::try_from(exponent.len()).unwrap()];
    key.extend_from_slice(exponent);
    key.extend_from_slice(modulus);
    key
}

/// An elliptic-curve public key in the DNSKEY format of RFC 6605: `x | y`, each `len` bytes,
/// here the small numbers `x` and `y`.
fn ec_key(len: usize, x: u8, y: u8) -> Vec<u8> {
    let mut key = vec![0u8; 2 * len];
    key[len - 1] = x;
    key[2 * len - 1] = y;
    key
}

fn weak_rsa_cases(cases: &mut Vec<WeakCase>) {
    let e65537 = [1u8, 0, 1];
    // A 1024-bit modulus with its top bit and its last bit set: the right shape, though not the
    // product of two primes.
    let n1024 = [0xc3u8; 128];
    let mut even = [0xc3u8; 128];
    even[127] = 0xc2;
    let mut leading_zero = vec![0u8];
    leading_zero.extend_from_slice(&n1024);
    let n8200 = [0xc3u8; 1025];
    let mut zero_length_exponent = vec![0u8, 0, 0];
    zero_length_exponent.extend_from_slice(&n1024);
    // The real key of RFC 5702 section 6.1, which is 512 bits.
    let rfc_512_key = b64(RFC5702_RSASHA256_512.key);
    for (label, algorithm) in [
        ("RSA/SHA-256", Algorithm::RSASHA256),
        ("RSA/SHA-512", Algorithm::RSASHA512),
    ] {
        let mut add = |what: &str, key: Vec<u8>, signature: Vec<u8>| {
            cases.push(WeakCase {
                what: format!("{label}: {what}"),
                algorithm,
                key,
                signature,
            });
        };
        add("a 512-bit modulus", rfc_512_key.clone(), vec![0x42; 64]);
        add(
            "a 512-bit modulus and the signature RFC 5702 prints for it",
            rfc_512_key.clone(),
            b64(RFC5702_RSASHA256_512.signature),
        );
        add("an even modulus", rsa_key(&e65537, &even), vec![0x42; 128]);
        add(
            "an exponent of 34 bits",
            rsa_key(&[2, 0, 0, 0, 1], &n1024),
            vec![0x42; 128],
        );
        add("an exponent of 1", rsa_key(&[1], &n1024), vec![0x42; 128]);
        add("an even exponent", rsa_key(&[2], &n1024), vec![0x42; 128]);
        add(
            "a modulus with a leading zero",
            rsa_key(&e65537, &leading_zero),
            vec![0x42; 128],
        );
        add(
            "a modulus of 8200 bits",
            rsa_key(&e65537, &n8200),
            vec![0x42; 1025],
        );
        add("an empty modulus", rsa_key(&e65537, &[]), vec![0x42; 128]);
        add(
            "an exponent of zero length",
            zero_length_exponent.clone(),
            vec![0x42; 128],
        );
        add(
            "an exponent longer than the key",
            vec![0xff, 1, 2],
            vec![0x42; 128],
        );
        add("no key at all", Vec::new(), vec![0x42; 128]);
        add(
            "a signature of 127 bytes",
            rsa_key(&e65537, &n1024),
            vec![0x42; 127],
        );
        add("an empty signature", rsa_key(&e65537, &n1024), Vec::new());
    }
}

fn weak_ec_cases(cases: &mut Vec<WeakCase>) {
    for (label, algorithm, len) in [
        ("ECDSA P-256", Algorithm::ECDSAP256SHA256, 32usize),
        ("ECDSA P-384", Algorithm::ECDSAP384SHA384, 48),
    ] {
        let mut add = |what: &str, key: Vec<u8>, signature: Vec<u8>| {
            cases.push(WeakCase {
                what: format!("{label}: {what}"),
                algorithm,
                key,
                signature,
            });
        };
        let sig = || vec![0x11u8; 2 * len];
        let mut prefixed = vec![4u8];
        prefixed.extend_from_slice(&ec_key(len, 1, 1));
        let mut long = ec_key(len, 1, 1);
        long.push(0);
        add("a point off the curve", ec_key(len, 1, 1), sig());
        add("the point (0, 0)", ec_key(len, 0, 0), sig());
        add("coordinates of 0xff...ff", vec![0xff; 2 * len], sig());
        add(
            "a key one byte short",
            ec_key(len, 1, 1)[1..].to_vec(),
            sig(),
        );
        add("a key one byte long", long, sig());
        add(
            "a key with the 0x04 prefix of an uncompressed point",
            prefixed,
            sig(),
        );
        add("no key at all", Vec::new(), sig());
        add(
            "a signature one byte short",
            ec_key(len, 1, 1),
            vec![0x11; 2 * len - 1],
        );
        add("a signature of zeros", ec_key(len, 1, 1), vec![0; 2 * len]);
        add("no signature", ec_key(len, 1, 1), Vec::new());
    }
}

fn weak_ed25519_cases(cases: &mut Vec<WeakCase>) {
    // y at the prime 2^255 - 19 and above it is not a canonical encoding of a point.
    let mut prime = vec![0xffu8; 32];
    prime[0] = 0xed;
    prime[31] = 0x7f;
    let mut add = |what: &str, key: Vec<u8>, signature: Vec<u8>| {
        cases.push(WeakCase {
            what: format!("Ed25519: {what}"),
            algorithm: Algorithm::ED25519,
            key,
            signature,
        });
    };
    add("y equal to the prime", prime, vec![0x11; 64]);
    add("y of 2^256 - 1", vec![0xff; 32], vec![0x11; 64]);
    add("a key of 31 bytes", vec![0x42; 31], vec![0x11; 64]);
    add("a key of 33 bytes", vec![0x42; 33], vec![0x11; 64]);
    add("no key at all", Vec::new(), vec![0x11; 64]);
    add("a signature of 63 bytes", vec![0x42; 32], vec![0x11; 63]);
    add("a signature of zeros", vec![0x42; 32], vec![0; 64]);
    add("no signature", vec![0x42; 32], Vec::new());
}

/// A key that cannot verify anything must make a signature bogus: refused, never a panic and
/// never accepted. Each case is a key a zone could publish with a signature of a plausible shape.
#[test]
fn dns_011_weak_public_keys_are_bogus_not_panics() {
    let mut cases = Vec::new();
    weak_rsa_cases(&mut cases);
    weak_ec_cases(&mut cases);
    weak_ed25519_cases(&mut cases);
    assert!(cases.len() >= 50, "{} cases", cases.len());
    let accepted: Vec<&str> = cases
        .iter()
        .filter(|c| {
            DNSKEY::with_flags(256, PublicKeyBuf::new(c.key.clone(), c.algorithm))
                .verify(b"the message", &c.signature)
                .is_ok()
        })
        .map(|c| c.what.as_str())
        .collect();
    assert!(accepted.is_empty(), "accepted: {accepted:#?}");
}
