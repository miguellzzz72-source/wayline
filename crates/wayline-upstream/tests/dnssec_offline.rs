//! REQ: DNS-011 — DNSSEC validation offline, against a signed test root (T9.24): the root's
//! key is the trust anchor (an anchors file), and a fake upstream serves the zone's records with
//! their signatures, NSEC denials, and one forged signature. Covers the validator's secure,
//! NODATA, NXDOMAIN, bogus, and wrong-anchor paths, and RFC 8198 answering from cached NSEC
//! ranges without another upstream query. The root also delegates `u.` without a DS: an
//! unsigned zone with a CNAME chain (T10.9). And it delegates `t.`, a top-level domain signed
//! with NSEC3 Opt-Out like `.com` and `.org` (ADR-184), with unsigned and signed delegations
//! below it.

#![allow(
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::many_single_char_names
)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use hickory_net::proto::dnssec::crypto::Ed25519SigningKey;
use hickory_net::proto::dnssec::rdata::{DNSKEY, DNSSECRData, DS, NSEC, NSEC3, RRSIG};
use hickory_net::proto::dnssec::{
    DigestType, DnssecSigner, Nsec3HashAlgorithm, PublicKey as _, SigningKey,
};
use hickory_net::proto::op::{Message, OpCode, ResponseCode};
use hickory_net::proto::rr::rdata::{A, CNAME, NS, NULL, SOA};
use hickory_net::proto::rr::{DNSClass, Name, RData, Record, RecordSet, RecordType};
use wayline_proto::{NameBuf, rtype};
use wayline_upstream::dnssec::{
    PrefetchResult, PrefetchType, QuestionKind, Stats, Validator, Verdict,
};
use wayline_upstream::{
    Endpoint, Group, Question, Strategy, TlsOptions, Upstream, UpstreamOptions,
};
use tokio::net::UdpSocket;

/// REQ: DNS-011, NFR-001, NFR-004 (ADR-230) — the prefetch's tests and the timing bench's own
/// tests (they use this file's helpers).
#[path = "dnssec_offline/prefetch.rs"]
mod prefetch;

fn n(s: &str) -> Name {
    Name::from_ascii(s).unwrap()
}

/// The signed test root: record sets with their signatures, by (owner, type).
struct Zone {
    sets: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// T10.9 — the unsigned zone `u.`, delegated from the root without a DS.
    plain: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// The DNSKEY's RDATA, for the anchors file.
    key: Vec<u8>,
    /// ADR-098 — spoof `b.a.`: answer its A and SOA unsigned (an attacker's forgery for a
    /// name inside the signed root, with a made-up SOA so that it looks like a zone apex).
    forge: AtomicBool,
    /// NFR-004 — milliseconds every answer is held back (a slow upstream).
    lag_ms: AtomicU64,
    /// NFR-004 (ADR-188) — milliseconds the answers to CNAME questions, which only link-by-link
    /// validation asks, are held back, without holding up the other questions.
    link_lag_ms: AtomicU64,
    /// DNS-011 — the denials of [`UNRELATED_DENIALS`] carry only another zone's unsigned SOA, in
    /// place of their own zone's SOA and NSEC records.
    unrelated_soa: AtomicBool,
    /// ADR-184 — the NSEC3 Opt-Out top-level domain `t.` and the zones below it.
    tld: Tld,
}

/// `dns_011_offline_denial_beside_an_unrelated_unsigned_soa_is_bogus`: questions for names in the
/// signed zones (the root, `s.t.`), each with the unsigned zone (`u.`, `v.t.`) whose SOA alone
/// its denial carries with `unrelated_soa`, and whether that is an NXDOMAIN (else a NODATA).
const UNRELATED_DENIALS: [(&str, RecordType, &str, bool); 4] = [
    ("a.", RecordType::AAAA, "u.", false),
    ("zz-nope.", RecordType::A, "u.", true),
    ("www.s.t.", RecordType::AAAA, "v.t.", false),
    ("nope.s.t.", RecordType::A, "v.t.", true),
];

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let v = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(char::from(
                    T[usize::try_from((v >> (18 - 6 * i)) & 63).unwrap()],
                ));
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn zone() -> Zone {
    zone_with(3600)
}

/// The test root, with `t.`'s denials made of records with TTL `proof_ttl`.
fn zone_with(proof_ttl: u32) -> Zone {
    let tld = tld(proof_ttl);
    let pkcs8 = Ed25519SigningKey::generate_pkcs8().unwrap();
    let key = Ed25519SigningKey::from_pkcs8(&pkcs8).unwrap();
    let public = key.to_public_key().unwrap();
    let dnskey = DNSKEY::new(true, true, false, public.clone());
    let signer = DnssecSigner::new(
        dnskey.clone(),
        Box::new(key),
        n("."),
        Duration::from_hours(24),
    );
    let inception = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let ttl = 3600;
    let soa = SOA::new(
        n("a.root-servers.test."),
        n("nstld.test."),
        1,
        1800,
        900,
        604_800,
        600,
    );
    let rrsets: Vec<(Name, Vec<RData>)> = vec![
        (n("."), vec![RData::SOA(soa)]),
        (n("."), vec![RData::NS(NS(n("ns.a.")))]),
        (n("."), vec![RData::DNSSEC(DNSSECRData::DNSKEY(dnskey))]),
        (
            n("."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("a."),
                [
                    RecordType::NS,
                    RecordType::SOA,
                    RecordType::RRSIG,
                    RecordType::NSEC,
                    RecordType::DNSKEY,
                ],
            )))],
        ),
        (n("a."), vec![RData::A(A::new(192, 0, 2, 1))]),
        (
            n("a."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("b.a."),
                [RecordType::A, RecordType::RRSIG, RecordType::NSEC],
            )))],
        ),
        // An ordinary name inside the root (not a zone cut): its NSEC has no NS.
        (n("b.a."), vec![RData::A(A::new(192, 0, 2, 7))]),
        (
            n("b.a."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("bad."),
                [RecordType::A, RecordType::RRSIG, RecordType::NSEC],
            )))],
        ),
        (n("bad."), vec![RData::A(A::new(192, 0, 2, 66))]),
        (
            n("bad."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("t."),
                [RecordType::A, RecordType::RRSIG, RecordType::NSEC],
            )))],
        ),
        // ADR-184 — `t.` is a signed delegation: its DS, and the NSEC that lists it.
        (
            n("t."),
            vec![RData::DNSSEC(DNSSECRData::DS(tld.ds.clone()))],
        ),
        (
            n("t."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("u."),
                [
                    RecordType::NS,
                    RecordType::DS,
                    RecordType::RRSIG,
                    RecordType::NSEC,
                ],
            )))],
        ),
        // T10.9 — `u.` is delegated without a DS: the NSEC proves NS and no DS.
        (
            n("u."),
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                n("."),
                [RecordType::NS, RecordType::RRSIG, RecordType::NSEC],
            )))],
        ),
    ];
    let mut sets = BTreeMap::new();
    for (name, datas) in rrsets {
        let rtype = datas[0].record_type();
        let mut rs = RecordSet::new(name.clone(), rtype, 0);
        let records: Vec<Record> = datas
            .into_iter()
            .map(|d| Record::from_rdata(name.clone(), ttl, d))
            .collect();
        for r in &records {
            rs.insert(r.clone(), 0);
        }
        let mut sig = RRSIG::from_rrset(&rs, DNSClass::IN, inception, &signer).unwrap();
        if name == n("bad.") && rtype == RecordType::A {
            // A forged signature: the record set is bogus.
            let input = sig.input().clone();
            let mut bytes = sig.sig().to_vec();
            bytes[0] ^= 0xff;
            sig = RRSIG::from_sig(input, bytes);
        }
        let mut all = records;
        all.push(Record::from_rdata(
            name.clone(),
            ttl,
            RData::DNSSEC(DNSSECRData::RRSIG(sig)),
        ));
        sets.insert((name, rtype), all);
    }
    let mut key_rdata = vec![1u8, 1, 3, 15]; // flags 257, protocol 3, algorithm 15 (Ed25519)
    key_rdata.extend_from_slice(public.public_bytes());
    // The unsigned zone: `www.u.` is a CNAME to `cdn.u.`, which has an address.
    let u_soa = SOA::new(n("ns.u."), n("admin.u."), 1, 1800, 900, 604_800, 300);
    let plain_sets: Vec<(Name, RData)> = vec![
        (n("u."), RData::SOA(u_soa)),
        (n("u."), RData::NS(NS(n("ns.u.")))),
        (n("www.u."), RData::CNAME(CNAME(n("cdn.u.")))),
        (n("cdn.u."), RData::A(A::new(192, 0, 2, 80))),
    ];
    let mut plain = BTreeMap::new();
    for (name, d) in plain_sets {
        let t = d.record_type();
        plain.insert((name.clone(), t), vec![Record::from_rdata(name, ttl, d)]);
    }
    Zone {
        sets,
        plain,
        key: key_rdata,
        forge: AtomicBool::new(false),
        lag_ms: AtomicU64::new(0),
        link_lag_ms: AtomicU64::new(0),
        unrelated_soa: AtomicBool::new(false),
        tld,
    }
}

/// ADR-184 — the top-level domain `t.`, signed under its own key (its DS is in the root) with
/// NSEC3 Opt-Out as `.com` and `.org` are: SHA-1, no salt, no extra iterations, and the Opt-Out
/// flag on every NSEC3.
/// - `s.t.` is a signed delegation: a DS, an NSEC3 at its hash, and its own key and NSEC chain.
/// - `u.t.` and `v.t.` are delegations without a DS and without an NSEC3 of their own: they lie
///   inside Opt-Out spans (`v.t.`'s is the apex record's own span).
/// - `x.t.` is an ordinary name, so that the span covering `u.t.` isn't the apex's record.
/// - `s.t.` delegates `steer.s.t.` without a DS, and `dns.s.t.` is a CNAME to it (issue #115).
///
/// `u.t.`'s server answers like a parked domain's: every name has an SOA and NS of its own (the
/// validation library judged its answers bogus up to hickory-net 0.26.3). `old.u.t.`'s address
/// still has a signature of `u.t.`'s, whose key is gone: the library judges that one bogus.
/// `v.t.` is an ordinary unsigned zone.
struct Tld {
    /// `t.`'s record sets with their signatures, by (owner, type), its NSEC3 chain included.
    sets: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// The NSEC3 chain: each record's hash and owner, in hash order.
    chain: Vec<(Vec<u8>, Name)>,
    /// `s.t.`'s zone, signed with its own key.
    child: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// The records of `u.t.` and `v.t.` (unsigned).
    plain: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// The DS for `t.`, in the root.
    ds: DS,
    /// `dns_011_offline_signed_delegation_stays_validated`: `s.t. DS` is answered without the
    /// DS.
    no_ds: AtomicBool,
    /// The same test: `www.s.t.` is answered from other names' records.
    replay: AtomicBool,
    /// The same test: as `replay`, with a DS answer whose insecure record is another zone's.
    other_soa: AtomicBool,
    /// `dns_011_offline_links_that_do_not_hold_stay_bogus`: what `s.t.`'s answers are changed to
    /// ([`tamper`]).
    tamper: AtomicUsize,
    /// A signature of `*.w.s.t.`'s address by another key of `s.t.`, one that isn't in its key set
    /// ([`tampering::SECOND_SIGNATURE`]).
    second_signature: Record,
    /// `z3.s.t.`'s zone ([`hashed_zone`]): signed with NSEC3 under its own key, its NSEC3 chain
    /// included.
    hashed: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// That chain: each record's hash and owner, in hash order.
    hashed_chain: Vec<(Vec<u8>, Name)>,
    /// Issue #115 (`dns.nextdns.io`) — `s.t.`'s records for its unsigned child `steer.s.t.`, with
    /// their signatures: `dns.s.t.`'s CNAME to it, and the NSEC owned by the delegation (`NS RRSIG
    /// NSEC`, a delegation without a DS) whose next name is `steer\000.s.t.`, the name right after
    /// it. They stand outside the zone's NSEC chain, as an online signer's records covering just
    /// one name do: no test asks for a name that the chain's records around them cover.
    steer_cut: BTreeMap<(Name, RecordType), Vec<Record>>,
    /// `steer.s.t.`'s zone, unsigned: its SOA and address, at its apex.
    steer: BTreeMap<(Name, RecordType), Vec<Record>>,
}

/// Ways to tamper with `s.t.`'s answers.
mod tampering {
    /// Nothing is changed.
    pub(super) const NONE: usize = 0;
    /// `www.s.t. A` is denied with another name's records.
    pub(super) const HIDE_TARGET: usize = 1;
    /// `www.s.t.` is an unsigned CNAME to `own.w.s.t.`, with that name's genuine denial.
    pub(super) const INJECT_CNAME: usize = 2;
    /// `own.w.s.t. A` is answered with the wildcard's address.
    pub(super) const REPLAY_WILDCARD: usize = 3;
    /// A wildcard's answers come without NSEC records.
    pub(super) const NO_WILDCARD_PROOF: usize = 4;
    /// A wildcard's answers come with another name's NSEC.
    pub(super) const OTHER_WILDCARD_PROOF: usize = 5;
    /// A wildcard's address is another one, under the genuine signature and NSEC.
    pub(super) const FORGE_WILDCARD: usize = 6;
    /// `ent.w.s.t. A` (an empty non-terminal) is answered with the wildcard's address and the
    /// NSEC that covers the name.
    pub(super) const REPLAY_WILDCARD_AT_ENT: usize = 7;
    /// `www.s.t. AAAA` (NODATA) comes with another name's signed address in the answer section.
    pub(super) const EXTRA_RECORD: usize = 8;
    /// `alias.s.t. NSEC` is answered as if the CNAME were followed: the CNAME, and the target's
    /// NSEC in the authority section.
    pub(super) const CNAME_FOR_NSEC: usize = 9;
    /// `a.own.w.s.t. A` is answered from `*.w.s.t.`, with the NSEC that covers the name (the one of
    /// `own.w.s.t.`, the name between them).
    pub(super) const REPLAY_WILDCARD_BELOW_NAME: usize = 10;
    /// As `REPLAY_WILDCARD_BELOW_NAME`, with an unsigned NSEC3 record owned directly below `s.t.`
    /// beside the NSEC.
    pub(super) const BESIDE_UNSIGNED_NSEC3: usize = 11;
    /// A wildcard's answers come with only an unsigned NSEC3 record of the unsigned zone `u.`, and
    /// `own.w.s.t. A` is answered with the wildcard's address.
    pub(super) const UNSIGNED_ZONE_NSEC3_PROOF: usize = 12;
    /// A wildcard's answers come with only `t.`'s signed NSEC3 record covering the name, and
    /// `own.w.s.t. A` is answered with the wildcard's address.
    pub(super) const OTHER_ZONE_NSEC3_PROOF: usize = 13;
    /// `*.w.s.t.`'s address comes with a second signature, by another key of `s.t.` that isn't in
    /// its key set (as during a key rollover).
    pub(super) const SECOND_SIGNATURE: usize = 14;
    /// `a.b.c.s.t. A` is answered with the wildcard's CNAME, its signature and NSEC only: the chain
    /// stops there, without the target's records.
    pub(super) const CHAIN_CUT_SHORT: usize = 15;
    /// `alias.s.t. A` is answered with its CNAME and the CNAME's signature only: nothing of the
    /// target, and nothing in the authority section.
    pub(super) const CNAME_ALONE: usize = 16;
    /// `twice.s.t. A` is answered with its CNAME and `www.s.t.`'s address, without the second
    /// link, `alias.s.t.`'s CNAME, between them.
    pub(super) const SECOND_LINK_LEFT_OUT: usize = 17;
    /// `twice.s.t. A` is answered with both CNAMEs of its chain, without `www.s.t.`'s address.
    pub(super) const LAST_RECORD_LEFT_OUT: usize = 18;
    /// A name below `k3.z3.s.t.` is answered with the wildcard CNAME and the NSEC3 record covering
    /// its next closer name only: nothing of the target.
    pub(super) const WILDCARD_CNAME_ALONE: usize = 19;
    /// An A question for a name `*.z3.s.t.` serves, or for `nope.t.`, is answered with NOERROR, the
    /// zone's SOA and its signature in the answer section, and the NSEC3 record covering the name
    /// (its next closer name): no record of the name.
    pub(super) const SOA_IN_ANSWER: usize = 20;
    /// `out.s.t. AAAA` is answered with its CNAME and the unsigned SOA of `v.t.`, the target's zone.
    pub(super) const CNAME_AND_UNSIGNED_SOA: usize = 21;
    /// `h.z3.s.t. A`, asked or after the wildcard CNAME `*.k3.z3.s.t.`, is answered with the address
    /// of `*.z3.s.t.` made for that name, in place of its own.
    pub(super) const OTHER_WILDCARD_FOR_TARGET: usize = 22;
    /// `x.h.z3.s.t. A` is answered with `h.z3.s.t.`'s address and signature first, then the address
    /// of `*.z3.s.t.` made for the name, beside the NSEC3 record covering the name.
    pub(super) const EXISTING_NAME_FIRST: usize = 23;
    /// `x.k3.z3.s.t. A` is answered with the target's address before the wildcard CNAME.
    pub(super) const TARGET_FIRST: usize = 24;
}

/// `name`'s NSEC3 hash with `t.`'s parameters.
fn h3(name: &Name) -> Vec<u8> {
    Nsec3HashAlgorithm::SHA1
        .hash(&[], name, 0)
        .unwrap()
        .as_ref()
        .to_vec()
}

/// Base32 with the extended hex alphabet, lowercase, unpadded (RFC 4648 §7): NSEC3 owners.
fn b32hex(data: &[u8]) -> String {
    const T: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    let mut out = String::new();
    for chunk in data.chunks(5) {
        let mut block = [0u8; 8];
        block[3..3 + chunk.len()].copy_from_slice(chunk);
        let v = u64::from_be_bytes(block);
        for i in 0..(chunk.len() * 8).div_ceil(5) {
            out.push(char::from(
                T[usize::try_from((v >> (35 - 5 * i)) & 31).unwrap()],
            ));
        }
    }
    out
}

/// The owner of `name`'s NSEC3 in `t.`.
fn h3_owner(name: &Name) -> Name {
    n(&format!("{}.t.", b32hex(&h3(name))))
}

/// The owner of `name`'s NSEC3 in `zone`, with `t.`'s parameters.
fn hashed_owner(name: &Name, zone: &str) -> Name {
    n(&format!("{}.{zone}", b32hex(&h3(name))))
}

/// An NSEC3 record without a signature, owned directly below `zone` at `name`'s hash.
fn unsigned_nsec3(name: &Name, zone: &str) -> Record {
    let nsec3 = NSEC3::try_new(
        Nsec3HashAlgorithm::SHA1,
        false,
        0,
        Vec::new(),
        vec![0xff; 20],
        [RecordType::A, RecordType::RRSIG],
    )
    .unwrap();
    Record::from_rdata(
        hashed_owner(name, zone),
        300,
        RData::DNSSEC(DNSSECRData::NSEC3(nsec3)),
    )
}

fn soa_of(zone: &str) -> SOA {
    SOA::new(
        n(&format!("ns.{zone}")),
        n(&format!("admin.{zone}")),
        1,
        1800,
        900,
        604_800,
        300,
    )
}

/// A new key for `zone`: its signer and its DNSKEY.
fn zone_signer(zone: &Name) -> (DnssecSigner, DNSKEY) {
    let pkcs8 = Ed25519SigningKey::generate_pkcs8().unwrap();
    let key = Ed25519SigningKey::from_pkcs8(&pkcs8).unwrap();
    let dnskey = DNSKEY::new(true, true, false, key.to_public_key().unwrap());
    let signer = DnssecSigner::new(
        dnskey.clone(),
        Box::new(key),
        zone.clone(),
        Duration::from_hours(24),
    );
    (signer, dnskey)
}

/// Record sets with their signatures, by (owner, type), each record with the given TTL.
fn signed(
    rrsets: Vec<(Name, Vec<RData>)>,
    signer: &DnssecSigner,
    ttl: u32,
) -> BTreeMap<(Name, RecordType), Vec<Record>> {
    let inception = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    let mut sets = BTreeMap::new();
    for (name, datas) in rrsets {
        let rtype = datas[0].record_type();
        let mut rs = RecordSet::new(name.clone(), rtype, 0);
        let mut all: Vec<Record> = datas
            .into_iter()
            .map(|d| Record::from_rdata(name.clone(), ttl, d))
            .collect();
        for r in &all {
            rs.insert(r.clone(), 0);
        }
        let sig = RRSIG::from_rrset(&rs, DNSClass::IN, inception, signer).unwrap();
        all.push(Record::from_rdata(
            name.clone(),
            ttl,
            RData::DNSSEC(DNSSECRData::RRSIG(sig)),
        ));
        sets.insert((name, rtype), all);
    }
    sets
}

/// A DNAME to `target`, as hickory reads one from the wire (it has no type of its own for it).
fn dname(target: &str) -> RData {
    let mut wire = Vec::new();
    for label in target.split('.').filter(|l| !l.is_empty()) {
        wire.push(u8::try_from(label.len()).unwrap());
        wire.extend_from_slice(label.as_bytes());
    }
    wire.push(0);
    RData::Unknown {
        code: RecordType::DNAME,
        rdata: NULL::with(wire),
    }
}

/// The CNAMEs in `s.t.`'s signed zone.
const ALIASES: [(&str, &str); 13] = [
    ("alias.s.t.", "www.s.t."),
    ("twice.s.t.", "alias.s.t."),
    ("gone.s.t.", "nope.s.t."),
    ("wild.s.t.", "any.w.s.t."),
    ("via.s.t.", "any.c.s.t."),
    ("forged.s.t.", "www.s.t."),
    ("loop1.s.t.", "loop2.s.t."),
    ("loop2.s.t.", "loop1.s.t."),
    // Into `t.`, signed with NSEC3, and into `v.t.`, unsigned.
    ("up.s.t.", "x.t."),
    ("out.s.t.", "x.l.v.t."),
    // Through `v.t.` and back.
    ("round.s.t.", "back.v.t."),
    // Into `u.t.`, at a name whose answer the validation library judges bogus.
    ("stale.s.t.", "old.u.t."),
    // Into `z3.s.t.`, signed with NSEC3, at a name its wildcard `*.z3.s.t.` serves.
    ("wz.s.t.", "q.z3.s.t."),
];

/// [`hashed_zone`]: the zone's record sets with their signatures (the NSEC3 chain included), that
/// chain (each record's hash and owner, in hash order), and the DS for it.
struct HashedZone {
    sets: BTreeMap<(Name, RecordType), Vec<Record>>,
    chain: Vec<(Vec<u8>, Name)>,
    ds: DS,
}

/// The zone `z3.s.t.`, delegated from `s.t.` with a DS: signed with NSEC3 under its own key (`t.`'s
/// parameters, without Opt-Out), with a wildcard address right below its apex. `h.z3.s.t.` has an
/// address, and `*.k3.z3.s.t.`, below the empty non-terminal `k3.z3.s.t.`, is a wildcard CNAME to
/// it; `*.k4.z3.s.t.`, below `k4.z3.s.t.`, is one to `q.z3.s.t.`, which `*.z3.s.t.` serves.
fn hashed_zone() -> HashedZone {
    let apex = n("z3.s.t.");
    let (signer, dnskey) = zone_signer(&apex);
    let ds = DS::from_key(dnskey.public_key(), &apex, DigestType::SHA256).unwrap();
    let mut chain = [
        (
            apex.clone(),
            vec![
                RecordType::NS,
                RecordType::SOA,
                RecordType::RRSIG,
                RecordType::DNSKEY,
                RecordType::NSEC3PARAM,
            ],
        ),
        (n("*.z3.s.t."), vec![RecordType::A, RecordType::RRSIG]),
        (n("h.z3.s.t."), vec![RecordType::A, RecordType::RRSIG]),
        (n("k3.z3.s.t."), vec![]),
        (
            n("*.k3.z3.s.t."),
            vec![RecordType::CNAME, RecordType::RRSIG],
        ),
        (n("k4.z3.s.t."), vec![]),
        (
            n("*.k4.z3.s.t."),
            vec![RecordType::CNAME, RecordType::RRSIG],
        ),
    ];
    chain.sort_by_key(|(name, _)| h3(name));
    let mut rrsets: Vec<(Name, Vec<RData>)> = vec![
        (apex.clone(), vec![RData::SOA(soa_of("z3.s.t."))]),
        (apex.clone(), vec![RData::NS(NS(n("ns.z3.s.t.")))]),
        (
            apex.clone(),
            vec![RData::DNSSEC(DNSSECRData::DNSKEY(dnskey))],
        ),
        (n("*.z3.s.t."), vec![RData::A(A::new(192, 0, 2, 34))]),
        (n("h.z3.s.t."), vec![RData::A(A::new(192, 0, 2, 35))]),
        (n("*.k3.z3.s.t."), vec![RData::CNAME(CNAME(n("h.z3.s.t.")))]),
        (n("*.k4.z3.s.t."), vec![RData::CNAME(CNAME(n("q.z3.s.t.")))]),
    ];
    for (i, (name, types)) in chain.iter().enumerate() {
        let next = h3(&chain[(i + 1) % chain.len()].0);
        let nsec3 = NSEC3::try_new(
            Nsec3HashAlgorithm::SHA1,
            false,
            0,
            Vec::new(),
            next,
            types.iter().copied(),
        )
        .unwrap();
        rrsets.push((
            hashed_owner(name, "z3.s.t."),
            vec![RData::DNSSEC(DNSSECRData::NSEC3(nsec3))],
        ));
    }
    HashedZone {
        sets: signed(rrsets, &signer, 3600),
        chain: chain
            .iter()
            .map(|(name, _)| (h3(name), hashed_owner(name, "z3.s.t.")))
            .collect(),
        ds,
    }
}

/// `t.`, its SOA and NSEC3 records (what its denials are made of) with TTL `proof_ttl`, the
/// rest with an hour.
fn tld(proof_ttl: u32) -> Tld {
    let t = n("t.");
    let (signer, dnskey) = zone_signer(&t);
    let (child_signer, child_key) = zone_signer(&n("s.t."));
    let ds = DS::from_key(dnskey.public_key(), &t, DigestType::SHA256).unwrap();
    let child_ds = DS::from_key(child_key.public_key(), &n("s.t."), DigestType::SHA256).unwrap();
    // The names with an NSEC3 of their own, and the types each lists; in hash order, each
    // record's next hash is the following one's (the last wraps around to the first).
    let mut chain = [
        (
            t.clone(),
            vec![
                RecordType::NS,
                RecordType::SOA,
                RecordType::RRSIG,
                RecordType::DNSKEY,
                RecordType::NSEC3PARAM,
            ],
        ),
        (
            n("s.t."),
            vec![RecordType::NS, RecordType::DS, RecordType::RRSIG],
        ),
        (n("x.t."), vec![RecordType::A, RecordType::RRSIG]),
    ];
    chain.sort_by_key(|(name, _)| h3(name));
    let mut denials: Vec<(Name, Vec<RData>)> = vec![(t.clone(), vec![RData::SOA(soa_of("t."))])];
    let rrsets: Vec<(Name, Vec<RData>)> = vec![
        (t.clone(), vec![RData::NS(NS(n("ns.t.")))]),
        (t.clone(), vec![RData::DNSSEC(DNSSECRData::DNSKEY(dnskey))]),
        (n("x.t."), vec![RData::A(A::new(192, 0, 2, 20))]),
        (n("s.t."), vec![RData::DNSSEC(DNSSECRData::DS(child_ds))]),
    ];
    for (i, (name, types)) in chain.iter().enumerate() {
        let next = h3(&chain[(i + 1) % chain.len()].0);
        let nsec3 = NSEC3::try_new(
            Nsec3HashAlgorithm::SHA1,
            true,
            0,
            Vec::new(),
            next,
            types.iter().copied(),
        )
        .unwrap();
        denials.push((
            h3_owner(name),
            vec![RData::DNSSEC(DNSSECRData::NSEC3(nsec3))],
        ));
    }
    let mut sets = signed(rrsets, &signer, 3600);
    sets.extend(signed(denials, &signer, proof_ttl));
    let HashedZone {
        sets: hashed,
        chain: hashed_chain,
        ds: hashed_ds,
    } = hashed_zone();
    let mut child_sets = vec![
        (n("s.t."), vec![RData::SOA(soa_of("s.t."))]),
        (n("s.t."), vec![RData::NS(NS(n("ns.s.t.")))]),
        (
            n("s.t."),
            vec![RData::DNSSEC(DNSSECRData::DNSKEY(child_key))],
        ),
        (n("www.s.t."), vec![RData::A(A::new(192, 0, 2, 30))]),
        // Wildcards right below the apex's children: an address, and a CNAME.
        (n("*.w.s.t."), vec![RData::A(A::new(192, 0, 2, 31))]),
        (n("*.c.s.t."), vec![RData::CNAME(CNAME(n("www.s.t.")))]),
        (n("*.o.s.t."), vec![RData::CNAME(CNAME(n("out.s.t.")))]),
        // A wildcard CNAME to a name that doesn't exist, below one that does.
        (n("*.k.s.t."), vec![RData::CNAME(CNAME(n("a.own.w.s.t.")))]),
        // A name below `w.s.t.` that exists, and one below that makes an empty non-terminal.
        (n("own.w.s.t."), vec![RData::A(A::new(192, 0, 2, 32))]),
        (n("x.ent.w.s.t."), vec![RData::A(A::new(192, 0, 2, 33))]),
        // A signed delegation to `z3.s.t.`, a zone signed with NSEC3. It sorts after every other
        // name, so of their NSEC records only the last one's (`www.s.t.`'s) changes.
        (n("z3.s.t."), vec![RData::NS(NS(n("ns.z3.s.t.")))]),
        (
            n("z3.s.t."),
            vec![RData::DNSSEC(DNSSECRData::DS(hashed_ds))],
        ),
        // RFC 6672 — names below `dn.s.t.` are names below `s.t.` (`www.dn.s.t.` is `www.s.t.`).
        (n("dn.s.t."), vec![dname("s.t.")]),
    ];
    for (alias, target) in ALIASES {
        child_sets.push((n(alias), vec![RData::CNAME(CNAME(n(target)))]));
    }
    // The NSEC chain: every name in canonical order, the last one pointing to the apex.
    let mut types: BTreeMap<Name, Vec<RecordType>> = BTreeMap::new();
    for (name, datas) in &child_sets {
        types
            .entry(name.clone())
            .or_default()
            .push(datas[0].record_type());
    }
    let names: Vec<Name> = types.keys().cloned().collect();
    for (i, (name, mut listed)) in types.into_iter().enumerate() {
        listed.extend([RecordType::RRSIG, RecordType::NSEC]);
        let next = names[(i + 1) % names.len()].clone();
        child_sets.push((
            name,
            vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(next, listed)))],
        ));
    }
    let mut child = signed(child_sets, &child_signer, 3600);
    // Issue #115 — the unsigned child `steer.s.t.`, and a signed CNAME into it.
    let steer = n("steer.s.t.");
    let after_steer = Name::from_labels([&b"steer\0"[..], &b"s"[..], &b"t"[..]]).unwrap();
    let steer_cut = signed(
        vec![
            (n("dns.s.t."), vec![RData::CNAME(CNAME(steer.clone()))]),
            (
                steer.clone(),
                vec![RData::DNSSEC(DNSSECRData::NSEC(NSEC::new(
                    after_steer,
                    [RecordType::NS, RecordType::RRSIG, RecordType::NSEC],
                )))],
            ),
        ],
        &child_signer,
        3600,
    );
    let mut steer_zone = BTreeMap::new();
    for d in [
        RData::SOA(soa_of("steer.s.t.")),
        RData::A(A::new(192, 0, 2, 60)),
    ] {
        steer_zone.insert(
            (steer.clone(), d.record_type()),
            vec![Record::from_rdata(steer.clone(), 3600, d)],
        );
    }
    // `forged.s.t.`'s signature doesn't verify.
    for r in child
        .get_mut(&(n("forged.s.t."), RecordType::CNAME))
        .unwrap()
    {
        if let RData::DNSSEC(DNSSECRData::RRSIG(sig)) = &r.data {
            let mut bytes = sig.sig().to_vec();
            bytes[0] ^= 0xff;
            r.data = RData::DNSSEC(DNSSECRData::RRSIG(RRSIG::from_sig(
                sig.input().clone(),
                bytes,
            )));
        }
    }
    // A second signature of `*.w.s.t.`'s address, by another key of `s.t.` (not in its key set).
    let (other_signer, _) = zone_signer(&n("s.t."));
    let second_signature = signed(
        vec![(n("*.w.s.t."), vec![RData::A(A::new(192, 0, 2, 31))])],
        &other_signer,
        3600,
    )
    .into_values()
    .flatten()
    .find(|r| r.record_type() == RecordType::RRSIG)
    .unwrap();
    let mut plain = BTreeMap::new();
    for (name, d) in [
        (n("v.t."), RData::SOA(soa_of("v.t."))),
        (n("v.t."), RData::NS(NS(n("ns.v.t.")))),
        (n("x.l.v.t."), RData::A(A::new(192, 0, 2, 40))),
        (n("back.v.t."), RData::CNAME(CNAME(n("www.s.t.")))),
        // Three CNAMEs inside `v.t.` to an address: four unsigned owners one label below the apex
        // (`cname-three-in-unsigned`).
        (n("chain.v.t."), RData::CNAME(CNAME(n("hop1.v.t.")))),
        (n("hop1.v.t."), RData::CNAME(CNAME(n("hop2.v.t.")))),
        (n("hop2.v.t."), RData::CNAME(CNAME(n("edge.v.t.")))),
        (n("edge.v.t."), RData::A(A::new(192, 0, 2, 42))),
        (n("www.u.t."), RData::A(A::new(192, 0, 2, 50))),
        (n("mtalk.u.t."), RData::CNAME(CNAME(n("x.l.v.t.")))),
    ] {
        let rtype = d.record_type();
        plain.insert(
            (name.clone(), rtype),
            vec![Record::from_rdata(name, 3600, d)],
        );
    }
    plain.extend(signed(
        vec![(n("old.u.t."), vec![RData::A(A::new(192, 0, 2, 51))])],
        &zone_signer(&n("u.t.")).0,
        3600,
    ));
    Tld {
        sets,
        chain: chain
            .iter()
            .map(|(name, _)| (h3(name), h3_owner(name)))
            .collect(),
        child,
        plain,
        ds,
        no_ds: AtomicBool::new(false),
        replay: AtomicBool::new(false),
        other_soa: AtomicBool::new(false),
        tamper: AtomicUsize::new(tampering::NONE),
        second_signature,
        hashed,
        hashed_chain,
        steer_cut,
        steer: steer_zone,
    }
}

impl Tld {
    /// The NSEC3 (with its signature) matching `name`, if it has one.
    fn matching(&self, name: &Name) -> Option<Vec<Record>> {
        self.sets.get(&(h3_owner(name), RecordType::NSEC3)).cloned()
    }

    /// The NSEC3 whose span covers `name`'s hash (the greatest hash below it, or the last).
    fn covering(&self, name: &Name) -> Vec<Record> {
        let h = h3(name);
        let (_, owner) = self
            .chain
            .iter()
            .rev()
            .find(|(hash, _)| *hash < h)
            .unwrap_or_else(|| self.chain.last().unwrap());
        self.sets[&(owner.clone(), RecordType::NSEC3)].clone()
    }

    fn soa(&self) -> Vec<Record> {
        self.sets[&(n("t."), RecordType::SOA)].clone()
    }

    /// The NSEC3 of `z3.s.t.` whose span covers `name`'s hash.
    fn hashed_covering(&self, name: &Name) -> Vec<Record> {
        let h = h3(name);
        let (_, owner) = self
            .hashed_chain
            .iter()
            .rev()
            .find(|(hash, _)| *hash < h)
            .unwrap_or_else(|| self.hashed_chain.last().unwrap());
        self.hashed[&(owner.clone(), RecordType::NSEC3)].clone()
    }
}

/// Adds `records` to the authority section unless that record set is there already.
fn add_once(m: &mut Message, records: Vec<Record>) {
    let fresh = records.first().is_some_and(|r| {
        !m.authorities
            .iter()
            .any(|a| a.name == r.name && a.record_type() == r.record_type())
    });
    if fresh {
        m.add_authorities(records);
    }
}

/// ADR-184 — an answer from `t.` or a zone below it (a delegation's DS question goes to `t.`).
fn tld_answer(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) {
    let below = |zone: &str| {
        let zone = n(zone);
        zone.zone_of(qn) && !(*qn == zone && qt == RecordType::DS)
    };
    if below("z3.s.t.") {
        hashed_answer(z, m, qn, qt);
    } else if below("s.t.") {
        child_answer(z, m, qn, qt);
    } else if below("u.t.") {
        parked_answer(z, m, qn, qt);
    } else if below("v.t.") {
        if !chase(&z.plain, m, qn, qt) {
            if unsigned_nxdomain(qn) {
                m.metadata.response_code = ResponseCode::NXDomain;
            }
            m.add_authorities(z.plain[&(n("v.t."), RecordType::SOA)].clone());
        }
    } else if *qn == n("s.t.") && qt == RecordType::DS && z.no_ds.load(Ordering::Relaxed) {
        // The DS left out: the apex's NSEC3 (the closest encloser) and another name's span.
        m.add_authorities(z.soa());
        m.add_authorities(z.matching(&n("t.")).unwrap());
        add_once(m, z.covering(&n("u.t.")));
    } else if let Some(rs) = z.sets.get(&(qn.clone(), qt)) {
        m.add_answers(rs.clone());
    } else if z.tamper.load(Ordering::Relaxed) == tampering::SOA_IN_ANSWER
        && *qn == n("nope.t.")
        && qt == RecordType::A
    {
        m.add_answers(z.soa());
        add_once(m, z.covering(qn));
    } else {
        tld_denial(z, m, qn);
    }
}

/// A negative answer from `t.` (RFC 5155 §7.2): its SOA, and the NSEC3 matching the name
/// (NODATA), or else the closest encloser's, the one covering the next closer name and, for
/// NXDOMAIN (any name but the delegations without an NSEC3), the one covering the wildcard.
fn tld_denial(z: &Tld, m: &mut Message, qn: &Name) {
    m.add_authorities(z.soa());
    if let Some(rs) = z.matching(qn) {
        m.add_authorities(rs);
        return;
    }
    let (mut encloser, mut next_closer) = (qn.base_name(), qn.clone());
    while z.matching(&encloser).is_none() {
        next_closer = encloser.clone();
        encloser = encloser.base_name();
    }
    m.add_authorities(z.matching(&encloser).unwrap());
    add_once(m, z.covering(&next_closer));
    if ![n("u.t."), n("v.t.")].contains(&next_closer) {
        m.metadata.response_code = ResponseCode::NXDomain;
        add_once(m, z.covering(&n(&format!("*.{encloser}"))));
    }
}

/// `s.t.`'s signed zone. With `replay`, `www.s.t.`'s address, SOA and DS come from elsewhere:
/// an unsigned address, an SOA of its own, and, for the DS, the records of `t.`'s chain that
/// match `s.t.` and cover `www.s.t.` (with `other_soa`, another zone's SOA instead).
fn child_answer(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) {
    let other_soa = z.other_soa.load(Ordering::Relaxed);
    if other_soa && *qn == n("www.s.t.") && qt == RecordType::DS {
        m.add_authorities(vec![Record::from_rdata(
            n("u.t."),
            300,
            RData::SOA(soa_of("parked.test.")),
        )]);
        return;
    }
    if (other_soa || z.replay.load(Ordering::Relaxed)) && *qn == n("www.s.t.") {
        match qt {
            RecordType::A => {
                m.add_answers(vec![Record::from_rdata(
                    qn.clone(),
                    300,
                    RData::A(A::new(192, 0, 2, 66)),
                )]);
                return;
            }
            RecordType::SOA => {
                m.add_answers(vec![Record::from_rdata(
                    qn.clone(),
                    300,
                    RData::SOA(soa_of("www.s.t.")),
                )]);
                return;
            }
            RecordType::DS => {
                m.add_authorities(z.soa());
                m.add_authorities(z.matching(&n("s.t.")).unwrap());
                add_once(m, z.covering(qn));
                return;
            }
            _ => {}
        }
    }
    let tamper = z.tamper.load(Ordering::Relaxed);
    if tamper == tampering::INJECT_CNAME && *qn == n("www.s.t.") && qt == RecordType::AAAA {
        let cname = RData::CNAME(CNAME(n("own.w.s.t.")));
        m.add_answers(vec![Record::from_rdata(qn.clone(), 300, cname)]);
        m.add_authorities(z.child[&(n("s.t."), RecordType::SOA)].clone());
        m.add_authorities(z.child[&(n("own.w.s.t."), RecordType::NSEC)].clone());
        return;
    }
    if tamper == tampering::CNAME_FOR_NSEC && *qn == n("alias.s.t.") && qt == RecordType::NSEC {
        m.add_answers(z.child[&(qn.clone(), RecordType::CNAME)].clone());
        m.add_authorities(z.child[&(n("www.s.t."), RecordType::NSEC)].clone());
        return;
    }
    // As a recursive resolver: CNAMEs are followed, out of the zone too (into `z3.s.t.`, below its
    // apex, included).
    let z3 = n("z3.s.t.");
    let mut name = qn.clone();
    for _ in 0..4 {
        if !n("s.t.").zone_of(&name) || (name != z3 && z3.zone_of(&name)) {
            let Some(rs) = z.plain.get(&(name.clone(), RecordType::CNAME)) else {
                tld_answer(z, m, &name, qt);
                return;
            };
            m.add_answers(rs.clone());
            let RData::CNAME(CNAME(target)) = &rs[0].data else {
                return;
            };
            name = target.clone();
            continue;
        }
        let twice_a = *qn == n("twice.s.t.") && qt == RecordType::A;
        if tamper == tampering::SECOND_LINK_LEFT_OUT && twice_a && name == n("alias.s.t.") {
            name = n("www.s.t.");
            continue;
        }
        if n("steer.s.t.").zone_of(&name)
            || z.steer_cut.contains_key(&(name.clone(), RecordType::CNAME))
        {
            let Some(target) = steer_link(z, m, &name, qt) else {
                return;
            };
            name = target;
            continue;
        }
        let next = child_link(z, m, &name, qt, tamper);
        match next {
            Some(_)
                if tamper == tampering::CHAIN_CUT_SHORT
                    && *qn == n("a.b.c.s.t.")
                    && qt == RecordType::A =>
            {
                return;
            }
            Some(_)
                if tamper == tampering::CNAME_ALONE
                    && *qn == n("alias.s.t.")
                    && qt == RecordType::A =>
            {
                return;
            }
            Some(target)
                if tamper == tampering::LAST_RECORD_LEFT_OUT
                    && twice_a
                    && target == n("www.s.t.") =>
            {
                return;
            }
            Some(_)
                if tamper == tampering::CNAME_AND_UNSIGNED_SOA
                    && *qn == n("out.s.t.")
                    && qt == RecordType::AAAA =>
            {
                m.add_authorities(z.plain[&(n("v.t."), RecordType::SOA)].clone());
                return;
            }
            Some(target) => name = target,
            None => return,
        }
    }
}

/// Issue #115 — `dns.s.t.`, or a name at or below `steer.s.t.`: what `s.t.` and its unsigned child
/// answer (`steer.s.t. DS` is the parent's question); the CNAME's target when that is to be
/// followed.
fn steer_link(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) -> Option<Name> {
    let steer = n("steer.s.t.");
    if *qn == steer && qt == RecordType::DS {
        // The parent's denial: its SOA, and the NSEC owned by the delegation.
        m.add_authorities(z.child[&(n("s.t."), RecordType::SOA)].clone());
        m.add_authorities(z.steer_cut[&(steer, RecordType::NSEC)].clone());
        return None;
    }
    if steer.zone_of(qn) {
        steer_answer(z, m, qn, qt);
        return None;
    }
    m.add_answers(z.steer_cut[&(qn.clone(), RecordType::CNAME)].clone());
    (qt != RecordType::CNAME).then_some(steer)
}

/// Issue #115 — `steer.s.t.`'s server, like `steering.nextdns.io`'s: its SOA and address at its
/// apex, unsigned; any other question gets an empty NOERROR answer, as that server answers an NS
/// question (the validation library looks for zone cuts with NS questions).
fn steer_answer(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) {
    if let Some(rs) = z.steer.get(&(qn.clone(), qt)) {
        m.add_answers(rs.clone());
    }
}

/// One name of `s.t.`'s zone: what answers the question, with the proofs; the target when that
/// is a CNAME to follow.
fn child_link(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType, tamper: usize) -> Option<Name> {
    // RFC 6672 §3.2 — below a DNAME's owner: the DNAME with its signature, then the CNAME made from
    // it (with the DNAME's TTL, and no signature of its own), whose target is followed unless the
    // question is for the CNAME.
    if let Some(target) = dname_synthesis(z, m, qn) {
        return (qt != RecordType::CNAME).then_some(target);
    }
    let apex = n("s.t.");
    let nsec = |m: &mut Message, owner: &Name| {
        add_once(m, z.child[&(owner.clone(), RecordType::NSEC)].clone());
    };
    // The greatest owner before `name`: its NSEC covers it.
    let covering = |name: &Name| -> Name {
        z.child
            .keys()
            .filter(|(o, t)| *t == RecordType::NSEC && o < name)
            .map(|(o, _)| o.clone())
            .max()
            .unwrap_or_else(|| apex.clone())
    };
    let hidden = tamper == tampering::HIDE_TARGET && *qn == n("www.s.t.") && qt == RecordType::A;
    let replayed = matches!(
        tamper,
        tampering::REPLAY_WILDCARD
            | tampering::UNSIGNED_ZONE_NSEC3_PROOF
            | tampering::OTHER_ZONE_NSEC3_PROOF
    ) && *qn == n("own.w.s.t.")
        && qt == RecordType::A;
    let exists = z.child.contains_key(&(qn.clone(), RecordType::NSEC));
    if exists && !hidden && !replayed {
        for t in [qt, RecordType::CNAME] {
            if let Some(rs) = z.child.get(&(qn.clone(), t)) {
                m.add_answers(rs.clone());
                return match (&rs[0].data, t == qt) {
                    (RData::CNAME(CNAME(target)), false) => Some(target.clone()),
                    _ => None,
                };
            }
        }
        add_once(m, z.child[&(apex.clone(), RecordType::SOA)].clone());
        nsec(m, qn);
        if tamper == tampering::EXTRA_RECORD && *qn == n("www.s.t.") && qt == RecordType::AAAA {
            m.add_answers(z.child[&(n("own.w.s.t."), RecordType::A)].clone());
        }
        return None;
    }
    // The wildcard at the closest encloser, the nearest name above that exists (RFC 4592 §3.3.1),
    // unless the name exists as an empty non-terminal.
    let mut encloser = qn.base_name();
    while encloser != apex && !z.child.keys().any(|(o, _)| encloser.zone_of(o)) {
        encloser = encloser.base_name();
    }
    let below_name = matches!(
        tamper,
        tampering::REPLAY_WILDCARD_BELOW_NAME | tampering::BESIDE_UNSIGNED_NSEC3
    ) && *qn == n("a.own.w.s.t.")
        && qt == RecordType::A;
    let wildcard = if below_name {
        n("*.w.s.t.")
    } else {
        encloser.prepend_label("*").unwrap()
    };
    let at_ent = tamper == tampering::REPLAY_WILDCARD_AT_ENT
        && *qn == n("ent.w.s.t.")
        && qt == RecordType::A;
    let non_terminal = !at_ent && z.child.keys().any(|(o, _)| qn.zone_of(o) && o != qn);
    if !hidden && !non_terminal {
        for t in [qt, RecordType::CNAME] {
            let Some(rs) = z.child.get(&(wildcard.clone(), t)) else {
                continue;
            };
            m.add_answers(rs.iter().cloned().map(|mut r| {
                r.name = qn.clone();
                if tamper == tampering::FORGE_WILDCARD
                    && let RData::A(a) = &mut r.data
                {
                    *a = A::new(192, 0, 2, 66);
                }
                r
            }));
            if tamper == tampering::SECOND_SIGNATURE
                && wildcard == n("*.w.s.t.")
                && t == RecordType::A
            {
                let mut second = z.second_signature.clone();
                second.name = qn.clone();
                m.add_answers(vec![second]);
            }
            match tamper {
                tampering::NO_WILDCARD_PROOF => {}
                tampering::OTHER_WILDCARD_PROOF => nsec(m, &n("www.s.t.")),
                tampering::UNSIGNED_ZONE_NSEC3_PROOF => {
                    m.add_authorities(vec![unsigned_nsec3(qn, "u.")]);
                }
                tampering::OTHER_ZONE_NSEC3_PROOF => {
                    m.add_authorities(z.covering(qn));
                }
                _ => nsec(m, &covering(qn)),
            }
            if tamper == tampering::BESIDE_UNSIGNED_NSEC3 {
                m.add_authorities(vec![unsigned_nsec3(qn, "s.t.")]);
            }
            return match (&rs[0].data, t == qt) {
                (RData::CNAME(CNAME(target)), false) => Some(target.clone()),
                _ => None,
            };
        }
    }
    add_once(m, z.child[&(apex.clone(), RecordType::SOA)].clone());
    if hidden {
        nsec(m, &n("alias.s.t."));
    } else if non_terminal {
        nsec(m, &covering(qn));
    } else if z.child.contains_key(&(wildcard.clone(), RecordType::NSEC)) {
        // The wildcard exists without the type (RFC 4035 §3.1.3.4): NODATA, with the NSEC that
        // shows no closer name exists and the wildcard's own.
        nsec(m, &covering(qn));
        nsec(m, &wildcard);
    } else {
        m.metadata.response_code = ResponseCode::NXDomain;
        nsec(m, &covering(qn));
        nsec(m, &covering(&wildcard));
    }
    None
}

/// For `qn` below `dn.s.t.` (a DNAME to `s.t.`): adds the DNAME, its signature and the CNAME made
/// from it to `m`'s answer section, and returns the CNAME's target.
fn dname_synthesis(z: &Tld, m: &mut Message, qn: &Name) -> Option<Name> {
    let owner = n("dn.s.t.");
    if *qn == owner || !owner.zone_of(qn) {
        return None;
    }
    let records = z.child.get(&(owner.clone(), RecordType::DNAME))?;
    m.add_answers(records.clone());
    let keep = usize::from(qn.num_labels() - owner.num_labels());
    let prefix: Vec<String> = qn
        .iter()
        .take(keep)
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect();
    let target = n(&format!("{}.s.t.", prefix.join(".")));
    m.add_answers(vec![Record::from_rdata(
        qn.clone(),
        3600,
        RData::CNAME(CNAME(target.clone())),
    )]);
    Some(target)
}

/// `z3.s.t.`'s zone, signed with NSEC3: its records; for a name below the apex that has none, the
/// wildcard's (RFC 4592) with the NSEC3 record covering the next closer name (RFC 5155 §7.2.6);
/// anything else, the SOA.
fn hashed_answer(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) {
    let apex = n("z3.s.t.");
    let tamper = z.tamper.load(Ordering::Relaxed);
    // `*.z3.s.t.`'s address made for `name`.
    let from_wildcard = |name: &Name| {
        z.hashed[&(n("*.z3.s.t."), RecordType::A)]
            .iter()
            .cloned()
            .map(|mut r| {
                r.name = name.clone();
                r
            })
            .collect::<Vec<_>>()
    };
    let h = n("h.z3.s.t.");
    if tamper == tampering::OTHER_WILDCARD_FOR_TARGET && *qn == h && qt == RecordType::A {
        m.add_answers(from_wildcard(qn));
        return;
    }
    if let Some(rs) = z.hashed.get(&(qn.clone(), qt)) {
        m.add_answers(rs.clone());
        return;
    }
    // Below the empty non-terminals `k3.z3.s.t.` and `k4.z3.s.t.`, the wildcard CNAMEs below them
    // with the NSEC3 record covering the next closer name (RFC 5155 §7.2.6), then the target:
    // `h.z3.s.t.`'s address, or for another type the zone's SOA and the target's own NSEC3 record
    // (§7.2.3); `q.z3.s.t.` as `*.z3.s.t.` serves it.
    for (ent, wildcard) in [
        ("k3.z3.s.t.", "*.k3.z3.s.t."),
        ("k4.z3.s.t.", "*.k4.z3.s.t."),
    ] {
        let ent = n(ent);
        if qt == RecordType::DS || *qn == ent || !ent.zone_of(qn) {
            continue;
        }
        let records = &z.hashed[&(n(wildcard), RecordType::CNAME)];
        let RData::CNAME(CNAME(target)) = records[0].data.clone() else {
            return;
        };
        m.add_answers(records.iter().cloned().map(|mut r| {
            r.name = qn.clone();
            r
        }));
        add_once(
            m,
            z.hashed_covering(&qn.trim_to(usize::from(ent.num_labels()) + 1)),
        );
        if qt == RecordType::CNAME || tamper == tampering::WILDCARD_CNAME_ALONE {
            return;
        }
        if tamper == tampering::OTHER_WILDCARD_FOR_TARGET && target == h && qt == RecordType::A {
            m.add_answers(from_wildcard(&target));
        } else if target != h {
            hashed_answer(z, m, &target, qt);
        } else if let Some(rs) = z.hashed.get(&(target.clone(), qt)) {
            m.add_answers(rs.clone());
        } else {
            add_once(m, z.hashed[&(apex.clone(), RecordType::SOA)].clone());
            add_once(
                m,
                z.hashed[&(hashed_owner(&target, "z3.s.t."), RecordType::NSEC3)].clone(),
            );
        }
        if tamper == tampering::TARGET_FIRST && qt == RecordType::A {
            let (at_name, others): (Vec<_>, Vec<_>) = std::mem::take(&mut m.answers)
                .into_iter()
                .partition(|r| r.name == *qn);
            m.answers = others;
            m.answers.extend(at_name);
        }
        return;
    }
    let exists = *qn == apex || z.hashed.keys().any(|(o, _)| o == qn);
    // Below a name that exists, other than the apex: no wildcard of the apex serves it (RFC 4592
    // §3.3.1). NXDOMAIN, with the NSEC3 records of the closest encloser, of the next closer name
    // and of the wildcard below the encloser (RFC 5155 §7.2.2).
    let has_nsec3 = |name: &Name| {
        z.hashed
            .contains_key(&(hashed_owner(name, "z3.s.t."), RecordType::NSEC3))
    };
    let (mut encloser, mut next_closer) = (qn.base_name(), qn.clone());
    while encloser != apex && !has_nsec3(&encloser) {
        next_closer = encloser.clone();
        encloser = encloser.base_name();
    }
    if !exists && qt != RecordType::DS && encloser != apex {
        if tamper == tampering::EXISTING_NAME_FIRST
            && *qn == n("x.h.z3.s.t.")
            && qt == RecordType::A
        {
            m.add_answers(z.hashed[&(encloser.clone(), RecordType::A)].clone());
            m.add_answers(from_wildcard(qn));
            add_once(m, z.hashed_covering(qn));
            return;
        }
        m.metadata.response_code = ResponseCode::NXDomain;
        add_once(m, z.hashed[&(apex.clone(), RecordType::SOA)].clone());
        add_once(
            m,
            z.hashed[&(hashed_owner(&encloser, "z3.s.t."), RecordType::NSEC3)].clone(),
        );
        add_once(m, z.hashed_covering(&next_closer));
        add_once(m, z.hashed_covering(&encloser.prepend_label("*").unwrap()));
        return;
    }
    if !exists && let Some(rs) = z.hashed.get(&(n("*.z3.s.t."), qt)) {
        if tamper == tampering::SOA_IN_ANSWER && qt == RecordType::A {
            m.add_answers(z.hashed[&(apex.clone(), RecordType::SOA)].clone());
        } else {
            m.add_answers(rs.iter().cloned().map(|mut r| {
                r.name = qn.clone();
                r
            }));
        }
        let next_closer = qn.trim_to(usize::from(apex.num_labels()) + 1);
        add_once(m, z.hashed_covering(&next_closer));
        return;
    }
    m.add_authorities(z.hashed[&(apex, RecordType::SOA)].clone());
}

/// `u.t.`'s server, like a parked domain's: every name has an SOA and NS of its own, a DS
/// question gets NODATA with that SOA, and the rest comes from `u.t.`'s records (a CNAME is
/// followed into `v.t.`).
fn parked_answer(z: &Tld, m: &mut Message, qn: &Name, qt: RecordType) {
    let soa = Record::from_rdata(qn.clone(), 300, RData::SOA(soa_of("parked.test.")));
    match qt {
        RecordType::SOA => {
            m.add_answers(vec![soa]);
        }
        RecordType::NS => {
            m.add_answers(vec![Record::from_rdata(
                qn.clone(),
                300,
                RData::NS(NS(n("ns.parked.test."))),
            )]);
        }
        RecordType::DS => {
            m.add_authorities(vec![soa]);
        }
        _ => {
            if !chase(&z.plain, m, qn, qt) {
                m.add_authorities(vec![soa]);
            }
        }
    }
}

/// Answers `qn`/`qt` from `records`, following CNAMEs as a recursive resolver does; false
/// when there is nothing to answer with.
fn chase(
    records: &BTreeMap<(Name, RecordType), Vec<Record>>,
    m: &mut Message,
    qn: &Name,
    qt: RecordType,
) -> bool {
    let mut name = qn.clone();
    for _ in 0..4 {
        if let Some(rs) = records.get(&(name.clone(), qt)) {
            m.add_answers(rs.clone());
            return true;
        }
        let Some(c) = records.get(&(name.clone(), RecordType::CNAME)) else {
            break;
        };
        m.add_answers(c.clone());
        let RData::CNAME(CNAME(target)) = c[0].data.clone() else {
            break;
        };
        name = target;
    }
    !m.answers.is_empty()
}

/// T10.9 — `name` is in the unsigned zone `u.` (the delegation's DS question goes to the root).
fn in_plain(qn: &Name, qt: RecordType) -> bool {
    let u = n("u.");
    (*qn == u && qt != RecordType::DS) || (qn != &u && u.zone_of(qn))
}

/// T10.9 — an answer from the unsigned zone, chasing a CNAME the way a recursive resolver
/// does (also for a DS question about the CNAME's owner).
fn plain_answer(z: &Zone, m: &mut Message, qn: &Name, qt: RecordType) {
    let mut name = qn.clone();
    for _ in 0..4 {
        if let Some(rs) = z.plain.get(&(name.clone(), qt)) {
            m.add_answers(rs.clone());
            return;
        }
        let Some(c) = z.plain.get(&(name.clone(), RecordType::CNAME)) else {
            break;
        };
        m.add_answers(c.clone());
        let RData::CNAME(CNAME(target)) = c[0].data.clone() else {
            break;
        };
        name = target;
    }
    if m.answers.is_empty() {
        if unsigned_nxdomain(qn) {
            m.metadata.response_code = ResponseCode::NXDomain;
        }
        m.add_authorities(z.plain[&(n("u."), RecordType::SOA)].clone());
    }
}

/// DNS-011 — names at or below these don't exist in the unsigned zones `u.` and `v.t.`: they are
/// answered NXDOMAIN (any other name without records there, NODATA).
const UNSIGNED_NXDOMAIN: [&str; 2] = ["nx.u.", "nx.v.t."];

fn unsigned_nxdomain(qn: &Name) -> bool {
    UNSIGNED_NXDOMAIN.iter().any(|zone| n(zone).zone_of(qn))
}

/// DNS-011 — with `unrelated_soa`, the denial of a question of [`UNRELATED_DENIALS`]: the other
/// zone's unsigned SOA, and whether it is an NXDOMAIN.
fn unrelated_denial(z: &Zone, qn: &Name, qt: RecordType) -> Option<(Vec<Record>, bool)> {
    if !z.unrelated_soa.load(Ordering::Relaxed) {
        return None;
    }
    let &(_, _, zone, nxdomain) = UNRELATED_DENIALS
        .iter()
        .find(|&&(name, t, _, _)| *qn == n(name) && t == qt)?;
    let key = (n(zone), RecordType::SOA);
    let soa = z.plain.get(&key).or_else(|| z.tld.plain.get(&key))?;
    Some((soa.clone(), nxdomain))
}

/// The fake root server: answers from the zone (with signatures), NODATA or NXDOMAIN with the
/// SOA and the NSEC records that prove it. Counts the questions it gets.
async fn serve(z: Arc<Zone>, asked: Arc<AtomicUsize>) -> std::net::SocketAddr {
    let s = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((len, from)) = s.recv_from(&mut buf).await else {
                return;
            };
            let Ok(q) = Message::from_vec(&buf[..len]) else {
                continue;
            };
            let Some(question) = q.queries.first().cloned() else {
                continue;
            };
            asked.fetch_add(1, Ordering::Relaxed);
            let lag = z.lag_ms.load(Ordering::Relaxed);
            let (qn, qt) = (question.name().clone(), question.query_type());
            let mut m = Message::response(q.metadata.id, OpCode::Query);
            m.metadata.recursion_desired = true;
            m.metadata.recursion_available = true;
            m.add_query(question);
            let authority = |m: &mut Message, owner: &Name| {
                m.add_authorities(z.sets[&(n("."), RecordType::SOA)].clone());
                m.add_authorities(z.sets[&(owner.clone(), RecordType::NSEC)].clone());
            };
            if z.forge.load(Ordering::Relaxed)
                && qn == n("b.a.")
                && matches!(qt, RecordType::A | RecordType::SOA)
            {
                let data = if qt == RecordType::A {
                    RData::A(A::new(192, 0, 2, 66))
                } else {
                    RData::SOA(SOA::new(
                        n("ns.b.a."),
                        n("x.b.a."),
                        1,
                        1800,
                        900,
                        604_800,
                        300,
                    ))
                };
                m.add_answers(vec![Record::from_rdata(qn.clone(), 300, data)]);
            } else if let Some((soa, nxdomain)) = unrelated_denial(&z, &qn, qt) {
                if nxdomain {
                    m.metadata.response_code = ResponseCode::NXDomain;
                }
                m.add_authorities(soa);
            } else if n("t.").zone_of(&qn) && !(qn == n("t.") && qt == RecordType::DS) {
                tld_answer(&z.tld, &mut m, &qn, qt);
            } else if in_plain(&qn, qt) {
                plain_answer(&z, &mut m, &qn, qt);
            } else if let Some(rs) = z.sets.get(&(qn.clone(), qt)) {
                m.add_answers(rs.clone());
            } else if z.sets.keys().any(|(o, _)| *o == qn) {
                authority(&mut m, &qn);
            } else {
                // NXDOMAIN: the NSEC covering the name (the greatest owner before it), and the
                // root's own NSEC, which covers the wildcard `*.`.
                m.metadata.response_code = ResponseCode::NXDomain;
                let owners: Vec<&Name> = z
                    .sets
                    .keys()
                    .filter(|(_, t)| *t == RecordType::NSEC)
                    .map(|(o, _)| o)
                    .collect();
                let cover = owners
                    .iter()
                    .filter(|o| ***o < qn)
                    .max()
                    .map_or(n("."), |o| (*o).clone());
                authority(&mut m, &cover);
                if cover != n(".") {
                    m.add_authorities(z.sets[&(n("."), RecordType::NSEC)].clone());
                }
            }
            let mut edns = hickory_net::proto::op::Edns::new();
            edns.set_dnssec_ok(true);
            edns.set_max_payload(4096);
            m.set_edns(edns);
            let Ok(out) = m.to_vec() else {
                continue;
            };
            // REQ: NFR-001 — each answer is held back on its own, as a network round trip is:
            // questions asked at once are answered at once (the receive loop never sleeps).
            let late = lag
                + if qt == RecordType::CNAME {
                    z.link_lag_ms.load(Ordering::Relaxed)
                } else {
                    0
                };
            if late > 0 {
                let s = Arc::clone(&s);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(late)).await;
                    let _ = s.send_to(&out, from).await;
                });
            } else {
                let _ = s.send_to(&out, from).await;
            }
        }
    });
    addr
}

fn question(name: &str, qtype: u16) -> Question {
    Question {
        name: NameBuf::from_presentation(name).unwrap(),
        qtype,
        qclass: 1,
        dnssec_ok: true,
        checking_disabled: false,
        client_subnet: 0,
    }
}

async fn setup(
    anchor: bool,
) -> (
    Validator,
    Arc<Group>,
    Arc<AtomicUsize>,
    Arc<Stats>,
    tempfile::TempDir,
) {
    setup_zone(anchor, Arc::new(zone())).await
}

async fn setup_zone(
    anchor: bool,
    z: Arc<Zone>,
) -> (
    Validator,
    Arc<Group>,
    Arc<AtomicUsize>,
    Arc<Stats>,
    tempfile::TempDir,
) {
    let asked = Arc::new(AtomicUsize::new(0));
    let addr = serve(Arc::clone(&z), Arc::clone(&asked)).await;
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let stats = Arc::new(Stats::default());
    let mut v = Validator::new(&[], Arc::clone(&stats)).with_prefetch(prefetch_on());
    if anchor {
        v = v.with_anchors_file(Some(anchors.to_str().unwrap()));
    }
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    let up = Upstream::build(
        1,
        "root",
        ep,
        &UpstreamOptions::default(),
        &TlsOptions::default(),
    )
    .unwrap();
    let group = Arc::new(Group::new(
        "default",
        vec![Arc::new(up)],
        Strategy::Failover,
    ));
    (v, group, asked, stats, dir)
}

fn rcode(bytes: &[u8]) -> u16 {
    wayline_proto::summarize(bytes).unwrap().rcode
}

/// ADR-184 — validates `x.t. A` through `g` first, so that `t.`'s keys are in the group's
/// validation cache, as they are once a node has been running. (On a cold cache, the validation
/// library's own walk through a parked domain's answers can reach its depth limit while it
/// checks `t.`'s key, and then keeps a failure for `t.`'s DS denials for up to a minute; that
/// is a separate matter, left out here.)
async fn warm_tld(v: &Validator, g: &Arc<Group>) {
    let r = v
        .resolve(
            g,
            question("x.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "x.t. A, signed");
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
}

/// REQ: DNS-011 — secure answers (AD for DO clients), signed NODATA and NXDOMAIN, a forged
/// signature is bogus (EDE 6).
#[tokio::test]
async fn dns_011_offline_signed_root() {
    let (v, g, _, _, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    let r = v
        .resolve(&g, question("a", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "a. A");
    assert!(
        wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad(),
        "AD for a DO client"
    );

    let r = v
        .resolve(&g, question("a", rtype::AAAA), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes)),
        (Verdict::Secure, wayline_proto::rcode::NOERROR),
        "NODATA"
    );

    let r = v
        .resolve(&g, question("zz-nope", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes)),
        (Verdict::Secure, wayline_proto::rcode::NXDOMAIN),
        "NXDOMAIN"
    );

    let r = v
        .resolve(&g, question("bad", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "forged signature");
    assert_eq!(r.ede, wayline_proto::ede::DNSSEC_BOGUS);

    // Without DO (and AD not asked): no DNSSEC records, no AD.
    let r = v
        .resolve(&g, question("a", rtype::A), budget, false, false)
        .await
        .unwrap();
    assert!(!wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
}

/// REQ: DNS-011 (T9.16) — RFC 8198: after one signed NXDOMAIN, another name in the same range is
/// answered from the cached NSEC records: no upstream query, counted as synthesized, NXDOMAIN
/// with AD.
#[tokio::test]
async fn dns_011_offline_aggressive_nsec() {
    let (v, g, asked, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    let r = v
        .resolve(&g, question("zz-one", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(rcode(&r.bytes), wayline_proto::rcode::NXDOMAIN);
    let before = asked.load(Ordering::Relaxed);
    let r = v
        .resolve(&g, question("zz-two", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes)),
        (Verdict::Secure, wayline_proto::rcode::NXDOMAIN)
    );
    assert!(wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
    assert_eq!(
        asked.load(Ordering::Relaxed),
        before,
        "answered without asking upstream"
    );
    assert_eq!(stats.synthesized.load(Ordering::Relaxed), 1);
    // Switched off: it asks.
    let (v, g, asked, stats, _dir2) = setup(true).await;
    let v = v.with_aggressive_nsec(false);
    v.resolve(&g, question("zz-one", rtype::A), budget, true, false)
        .await
        .unwrap();
    let before = asked.load(Ordering::Relaxed);
    v.resolve(&g, question("zz-two", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert!(asked.load(Ordering::Relaxed) > before);
    assert_eq!(stats.synthesized.load(Ordering::Relaxed), 0);
}

/// The DNSSEC records (signatures and denials) in an answer's answer and authority sections.
fn dnssec_records(bytes: &[u8]) -> usize {
    let m = Message::from_vec(bytes).unwrap();
    m.answers
        .iter()
        .chain(&m.authorities)
        .filter(|r| {
            matches!(
                r.record_type(),
                RecordType::RRSIG | RecordType::NSEC | RecordType::NSEC3
            )
        })
        .count()
}

/// REQ: DNS-011 (ADR-222) — the pipeline asks the validator for AD on every answer it validates,
/// so that a secure answer is cached with AD whichever client asked first (each client's copy keeps
/// it only if that client set DO or AD). With AD asked for, with and without DO: a secure answer (an
/// address, a NODATA, an NXDOMAIN, and one made from cached NSEC ranges) carries AD, and its DNSSEC
/// records only with DO; an insecure answer (a CNAME into the unsigned zone `u.`) and a bogus one (a
/// forged signature) carry no AD.
#[tokio::test]
async fn dns_011_offline_ad_asked_for_marks_secure_answers_only() {
    use Verdict::{Bogus, Insecure, Secure};
    use wayline_proto::rcode::{NOERROR, NXDOMAIN};
    let budget = Duration::from_secs(5);
    let questions = [
        ("a", rtype::A, Secure, NOERROR),
        ("a", rtype::AAAA, Secure, NOERROR),
        ("zz-one", rtype::A, Secure, NXDOMAIN),
        ("zz-two", rtype::A, Secure, NXDOMAIN),
        ("www.u", rtype::A, Insecure, NOERROR),
        ("bad", rtype::A, Bogus, NOERROR),
    ];
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for client_do in [false, true] {
        let (v, g, _, stats, _dir) = setup(true).await;
        for (name, qtype, verdict, code) in questions {
            let r = v
                .resolve(&g, question(name, qtype), budget, client_do, true)
                .await
                .unwrap();
            let what = format!("{name} {qtype}, DO {client_do}");
            let served = served(&r.bytes).map(|(rc, ad, _)| (rc, ad, dnssec_records(&r.bytes) > 0));
            eprintln!("{what}: {:?} {served:?}", r.verdict);
            if verdict != Bogus {
                // A bogus answer is judged here; whether it has bytes to serve isn't this test's.
                let (rc, _, signed) = served.expect("an answer to serve");
                assert_eq!(rc, code, "{what}: the response code");
                if verdict == Secure {
                    assert_eq!(signed, client_do, "{what}: DNSSEC records only for DO");
                }
            }
            let ad = served.is_some_and(|(_, ad, _)| ad);
            got.push((what.clone(), r.verdict, ad));
            want.push((what, verdict, verdict == Secure));
        }
        assert_eq!(
            stats.synthesized.load(Ordering::Relaxed),
            1,
            "zz-two from the NSEC ranges zz-one left (DO {client_do})"
        );
    }
    assert_eq!(
        got, want,
        "for each question: its verdict, and AD on what is served"
    );
}

/// REQ: DNS-011 — with the real root's anchors (not the test key), the test root's answers
/// can't be proven: bogus.
#[tokio::test]
async fn dns_011_offline_wrong_anchor_is_bogus() {
    let (v, g, _, _, _dir) = setup(false).await;
    let r = v
        .resolve(
            &g,
            question("a", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_ne!(r.verdict, Verdict::Secure);
}

/// REQ: DNS-011 (T10.9, ADR-098) — an answer in a zone delegated without a DS, reached through
/// a CNAME, is insecure (served, no AD), not bogus. Real resolvers answer the validator's DS
/// question about a CNAME's owner with the CNAME, as the fake root does.
#[tokio::test]
async fn dns_011_offline_unsigned_zone_through_cname_is_insecure() {
    let (v, g, _, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    let r = v
        .resolve(&g, question("www.u", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        r.verdict,
        Verdict::Insecure,
        "www.u. A (CNAME into the unsigned zone)"
    );
    assert_ne!(r.bytes.len(), 0, "an answer to serve");
    assert!(!wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
    // REQ: DNS-011 — in resolution order: the CNAME before the address it leads to.
    let m = Message::from_vec(&r.bytes).unwrap();
    let types: Vec<RecordType> = m.answers.iter().map(Record::record_type).collect();
    assert_eq!(types, vec![RecordType::CNAME, RecordType::A], "chain order");
    let r = v
        .resolve(&g, question("cdn.u", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure, "cdn.u. A");
    // The signed root is unaffected: a forged signature is still bogus.
    let r = v
        .resolve(&g, question("bad", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus);
    assert_eq!(
        stats.bogus.load(Ordering::Relaxed),
        1,
        "only the forged signature"
    );
}

/// REQ: DNS-011 (ADR-098) — a spoofed, unsigned answer for a name inside the signed root
/// stays bogus even when the spoofer also forges an SOA for it. The root's secure denial of a
/// DS at `b.a.` proves there is no DS there, not that `b.a.` is a zone cut (its NSEC has no
/// NS), so the unsigned-zone proof must not accept it, and must not remember `b.a.` as an
/// unsigned zone for the questions that follow.
#[tokio::test]
async fn dns_011_offline_forged_apex_inside_signed_zone_stays_bogus() {
    let z = Arc::new(zone());
    let budget = Duration::from_secs(5);
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let r = v
        .resolve(&g, question("b.a", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "b.a. A, signed");

    z.forge.store(true, Ordering::Relaxed);
    let (v, g, _, stats, _dir2) = setup_zone(true, Arc::clone(&z)).await;
    for round in 1..=2 {
        let r = v
            .resolve(&g, question("b.a", rtype::A), budget, true, false)
            .await
            .unwrap();
        assert_eq!(
            r.verdict,
            Verdict::Bogus,
            "an unsigned answer inside the signed root (question {round})"
        );
    }
    assert_eq!(
        stats.insecure.load(Ordering::Relaxed),
        0,
        "never judged insecure"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-098, review 03-05) — a validation that can't finish ends within
/// two query budgets whatever the upstream does (it holds an in-flight permit meanwhile): with
/// every answer taking two thirds of a budget, the lookup is cut off and the proof that would have
/// rescued it gets only what the deadline leaves. The verdict is the conservative one (no
/// answer: stale or SERVFAIL), and a name that couldn't be proven isn't walked again at once.
#[tokio::test]
async fn nfr_004_offline_slow_upstream_ends_within_two_budgets() {
    let z = Arc::new(zone());
    z.forge.store(true, Ordering::Relaxed);
    // Each answer takes two thirds of a budget: every attempt succeeds, but the chain of
    // lookups (the answer, the keys, the proof's SOA and DS) adds up to far more than two.
    z.lag_ms.store(200, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let budget = Duration::from_millis(300);
    let started = std::time::Instant::now();
    let r = v
        .resolve(&g, question("b.a", rtype::A), budget, true, false)
        .await;
    let took = started.elapsed();
    eprintln!("nfr_004: ended after {took:?}, a verdict: {}", r.is_ok());
    assert!(r.is_err(), "no verdict from an upstream this slow: {r:?}");
    assert!(
        took < budget * 2 + Duration::from_millis(250),
        "ended after {took:?}, more than two budgets of {budget:?}"
    );
    assert_eq!(stats.insecure.load(Ordering::Relaxed), 0);
    // Asking again once the upstream is quick: the forged answer is still bogus, and the name
    // that couldn't be proven is not walked again (the proof is skipped for a minute).
    z.lag_ms.store(0, Ordering::Relaxed);
    let r = v
        .resolve(&g, question("b.a", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "the forged answer, still bogus");
    assert_eq!(stats.insecure.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (ADR-098, ADR-184) — a name below a delegation that has no DS and lies inside an
/// NSEC3 Opt-Out span (`u.t.`, whose server answers like a parked domain's) is insecure: served,
/// without AD, also when the validation library judges the answer bogus (`old.u.t.`, with a
/// signature left over). `t.`'s denial of the DS proves it: the NSEC3 matching `t.` (the closest
/// encloser) and an Opt-Out NSEC3 covering `u.t.`'s hash.
#[tokio::test]
async fn dns_011_offline_opt_out_unsigned_delegation_is_insecure() {
    let (v, g, _, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    warm_tld(&v, &g).await;
    for name in ["www.u.t", "old.u.t"] {
        let r = v
            .resolve(&g, question(name, rtype::A), budget, true, false)
            .await
            .unwrap();
        assert_eq!(r.verdict, Verdict::Insecure, "{name} A");
        assert_ne!(r.bytes.len(), 0, "an answer to serve: {name}");
        assert!(!wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
    }
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (ADR-098, ADR-184) — a CNAME chain across two such zones (`mtalk.u.t.` to
/// `x.l.v.t.`; the span covering `v.t.` is `t.`'s apex record itself) is insecure: both zones
/// are proven unsigned.
#[tokio::test]
async fn dns_011_offline_cname_chain_across_opt_out_unsigned_zones_is_insecure() {
    let (v, g, _, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    warm_tld(&v, &g).await;
    let r = v
        .resolve(&g, question("mtalk.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure, "mtalk.u.t. A");
    assert_eq!(
        wayline_proto::summarize(&r.bytes).unwrap().answers,
        2,
        "the CNAME and the address"
    );
    // REQ: DNS-011 (issue #78) — in resolution order: the CNAME before the address it leads to.
    let m = Message::from_vec(&r.bytes).unwrap();
    let types: Vec<RecordType> = m.answers.iter().map(Record::record_type).collect();
    assert_eq!(types, vec![RecordType::CNAME, RecordType::A], "chain order");
    assert!(!wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (ADR-184) — what the validation library makes of an Opt-Out DS denial: an
/// ordinary secure NODATA (not the insecure proof of RFC 5155 §9.2). The unsigned-zone proof is
/// built around that; if a library upgrade changes it, this test fails and the proof needs
/// another look.
#[tokio::test]
async fn dns_011_offline_hickory_opt_out_ds_denial_is_secure() {
    let (v, g, _, _, _dir) = setup(true).await;
    let r = v
        .resolve(
            &g,
            question("u.t", rtype::DS),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes)),
        (Verdict::Secure, wayline_proto::rcode::NOERROR),
        "u.t. DS"
    );
    assert_eq!(
        wayline_proto::summarize(&r.bytes).unwrap().answers,
        0,
        "no DS"
    );
}

/// REQ: DNS-011 (ADR-184) — a signed delegation (`s.t.`: a DS, and an NSEC3 of its own in
/// `t.`) stays validated when the answers for its subtree don't come from it:
/// 1. `s.t. DS` answered without the DS (`t.`'s apex record and another name's span instead):
///    bogus.
/// 2. `www.s.t.` answered from other names' records: an unsigned address, an SOA of its own (so
///    that it looks like a zone apex), and, for its DS, the records of `t.`'s chain matching
///    `s.t.` and covering `www.s.t.`'s hash. They are `t.`'s, but the record matching `s.t.` is
///    a delegation's, which is no closest encloser for names below it (RFC 6840 §4.1): bogus.
/// 3. A DS answer whose insecure record is another zone's: bogus.
///
/// Over two questions each, nothing is judged insecure. The second question is bogus anyway
/// (the proof gate doesn't walk a name that failed again for a minute): what counts is that
/// nothing was judged insecure.
#[tokio::test]
async fn dns_011_offline_signed_delegation_stays_validated() {
    let z = Arc::new(zone());
    let budget = Duration::from_secs(5);
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "www.s.t. A, signed");
    for (flag, what, name) in [
        (&z.tld.no_ds, "s.t. DS without the DS", "www.s.t"),
        (&z.tld.replay, "www.s.t. from other names", "www.s.t"),
        (&z.tld.other_soa, "another zone's insecure SOA", "www.s.t"),
    ] {
        flag.store(true, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        for round in 1..=2 {
            let r = v
                .resolve(&g, question(name, rtype::A), budget, true, false)
                .await
                .unwrap();
            assert_eq!(r.verdict, Verdict::Bogus, "{what} (question {round})");
        }
        assert_eq!(
            stats.insecure.load(Ordering::Relaxed),
            0,
            "{what}: never judged insecure"
        );
        flag.store(false, Ordering::Relaxed);
    }
}

/// REQ: DNS-011 (RFC 4035 §5.4) — a denial is proven by the records of the name's own zone. A
/// negative answer for a name in a signed zone whose authority section holds only another zone's
/// unsigned SOA, and nothing of the name's zone, is bogus, never insecure: `validate` answers it
/// with SERVFAIL. NODATA and NXDOMAIN in the signed root, beside the SOA of `u.` (an
/// unsigned zone the root delegates), and in the signed zone `s.t.`, beside the SOA of `v.t.` (an
/// unsigned zone in `t.`). The genuine denials of the same questions are secure. The case checked
/// by hand in pull request #106, with a stub upstream.
#[tokio::test]
async fn dns_011_offline_denial_beside_an_unrelated_unsigned_soa_is_bogus() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let ask = |name: &str, qtype: RecordType| question(name.trim_end_matches('.'), qtype.into());
    for (name, qtype, _, nxdomain) in UNRELATED_DENIALS {
        let r = v
            .resolve(&g, ask(name, qtype), budget, true, false)
            .await
            .unwrap();
        let code = if nxdomain {
            wayline_proto::rcode::NXDOMAIN
        } else {
            wayline_proto::rcode::NOERROR
        };
        assert_eq!(
            (r.verdict, rcode(&r.bytes)),
            (Verdict::Secure, code),
            "{name} {qtype}, its own zone's signed denial"
        );
    }
    z.unrelated_soa.store(true, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    // Compared at the end, so that a failure shows every question's verdict.
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (name, qtype, other, _) in UNRELATED_DENIALS {
        for round in 1..=2 {
            let r = v.resolve(&g, ask(name, qtype), budget, true, false).await;
            let what =
                format!("{name} {qtype} beside the unsigned SOA of {other} (question {round})");
            got.push((what.clone(), r.map(|r| r.verdict).ok()));
            want.push((what, Some(Verdict::Bogus)));
        }
    }
    assert_eq!(got, want);
    assert_eq!(
        stats.insecure.load(Ordering::Relaxed),
        0,
        "never judged insecure"
    );
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure, "nor secure");
}

/// REQ: DNS-011 (T10.9, ADR-098) — the control of the test above: a genuine denial in an unsigned
/// zone, with that zone's own SOA, stays insecure (served, without AD), never bogus. NODATA and
/// NXDOMAIN in `u.` (delegated from the signed root without a DS) and in `v.t.` (inside `t.`'s
/// NSEC3 Opt-Out span), one and five labels below the zone. (ADR-203) The first denial in `v.t.`
/// also proves that zone unsigned, so the questions after it there are insecure without bytes:
/// the pipeline fetches them without validation. `u.`, a top-level domain, is never remembered.
#[tokio::test]
async fn dns_011_offline_unsigned_zone_denials_stay_insecure() {
    use wayline_proto::rcode::{NOERROR, NXDOMAIN};
    let budget = Duration::from_secs(5);
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let (mut got, mut want) = (Vec::new(), Vec::new());
    let mut v_proven = false;
    for (name, qtype, code) in [
        ("cdn.u", rtype::AAAA, NOERROR),
        ("nope.nx.u", rtype::A, NXDOMAIN),
        ("a.b.c.nope.nx.u", rtype::A, NXDOMAIN),
        ("x.l.v.t", rtype::AAAA, NOERROR),
        ("nope.nx.v.t", rtype::A, NXDOMAIN),
        ("a.b.c.nope.nx.v.t", rtype::A, NXDOMAIN),
    ] {
        for round in 1..=2 {
            let r = v
                .resolve(&g, question(name, qtype), budget, true, false)
                .await;
            let what = format!("{name} {qtype} (question {round})");
            got.push((what.clone(), r.ok().map(|r| (r.verdict, served(&r.bytes)))));
            let in_v = name.ends_with(".v.t");
            let bytes = (!(in_v && v_proven)).then(|| (code, false, vec![]));
            want.push((what, Some((Verdict::Insecure, bytes))));
            v_proven |= in_v;
        }
    }
    assert_eq!(got, want);
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0, "never judged bogus");
}

/// REQ: DNS-011, NFR-001 (ADR-196) — each upstream group's validation cache is bounded. Signed
/// names (wildcard answers in `s.t.`, about two cache entries each) asked twice in turn: while
/// their proofs fit, the second round costs one upstream question per name, the name's own; with
/// more names than the cache holds, every name is validated from scratch again and its zone's
/// keys are asked for again (since ADR-217 the question cache answers those, counted here with the
/// upstream questions). The built-in bound holds the same names.
#[tokio::test]
async fn dns_011_offline_validation_cache_is_bounded() {
    /// The validator's questions of each round, with a cache of `entries` (`None`: the built-in
    /// bound): those it asked upstream, and (ADR-217) those its question cache answered, such as the
    /// zone's keys asked for again when their proofs are gone.
    async fn rounds(entries: Option<usize>, names: usize) -> [usize; 2] {
        let (v, g, asked, stats, _dir) = setup(true).await;
        let kept = || -> usize {
            QuestionKind::ALL
                .iter()
                .map(|k| usize::try_from(stats.question_cache_of(*k, true)).unwrap())
                .sum()
        };
        let v = v.with_aggressive_nsec(false);
        let v = match entries {
            Some(n) => v.with_validation_cache_entries(n),
            None => v,
        };
        warm_tld(&v, &g).await;
        let mut out = [0; 2];
        for round in &mut out {
            let before = asked.load(Ordering::Relaxed) + kept();
            for i in 0..names {
                let r = v
                    .resolve(
                        &g,
                        question(&format!("c{i}.w.s.t"), rtype::A),
                        Duration::from_secs(5),
                        true,
                        false,
                    )
                    .await
                    .unwrap();
                assert_eq!(r.verdict, Verdict::Secure, "c{i}.w.s.t. A");
            }
            *round = asked.load(Ordering::Relaxed) + kept() - before;
        }
        out
    }
    let [_, again] = rounds(Some(64), 4).await;
    assert_eq!(
        again, 4,
        "4 names, a cache of 64 entries: their own questions only"
    );
    let [first, again] = rounds(Some(64), 100).await;
    assert!(
        again > 100,
        "100 names, a cache of 64 entries: validated again ({again} questions, {first} the first time)"
    );
    let [_, again] = rounds(None, 100).await;
    assert_eq!(again, 100, "100 names fit the built-in bound");
}

/// The answer's records, as (owner, type), without signatures and denials.
fn answered(bytes: &[u8]) -> Vec<(String, RecordType)> {
    Message::from_vec(bytes)
        .unwrap()
        .answers
        .iter()
        .filter(|r| r.record_type() != RecordType::RRSIG)
        .map(|r| (r.name.to_ascii(), r.record_type()))
        .collect()
}

/// What is served: the response code, the AD bit and [`answered`].
type Served = (u16, bool, Vec<(String, RecordType)>);

/// [`Served`]; `None` when there are no bytes.
fn served(bytes: &[u8]) -> Option<Served> {
    if bytes.is_empty() {
        return None;
    }
    let ad = wayline_proto::Header::parse(bytes).unwrap().flags.ad();
    Some((rcode(bytes), ad, answered(bytes)))
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, §5.4) — a signed answer whose denial is about the target of a
/// CNAME is validated link by link: a missing type (NSEC, NSEC3, over two links), a missing name,
/// a wildcard's address behind a CNAME, a wildcard's CNAME; and insecure, not secure, when the
/// chain leaves for an unsigned zone. A wildcard's answer is validated without a CNAME too. The
/// same answers without the fix: bogus (all but `out.s.t. A` and the plain `www.s.t.`).
#[tokio::test]
async fn dns_011_offline_denials_behind_a_cname_are_validated() {
    use RecordType::{A, CNAME};
    let budget = Duration::from_secs(5);
    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    for (name, qtype, want, code, owners) in [
        ("www.s.t", rtype::AAAA, Verdict::Secure, 0, vec![]),
        (
            "alias.s.t",
            rtype::A,
            Verdict::Secure,
            0,
            vec![("alias.s.t.", CNAME), ("www.s.t.", A)],
        ),
        (
            "alias.s.t",
            rtype::AAAA,
            Verdict::Secure,
            0,
            vec![("alias.s.t.", CNAME)],
        ),
        (
            "twice.s.t",
            rtype::AAAA,
            Verdict::Secure,
            0,
            vec![("twice.s.t.", CNAME), ("alias.s.t.", CNAME)],
        ),
        (
            "up.s.t",
            rtype::AAAA,
            Verdict::Secure,
            0,
            vec![("up.s.t.", CNAME)],
        ),
        (
            "gone.s.t",
            rtype::A,
            Verdict::Secure,
            3,
            vec![("gone.s.t.", CNAME)],
        ),
        (
            "any.w.s.t",
            rtype::A,
            Verdict::Secure,
            0,
            vec![("any.w.s.t.", A)],
        ),
        (
            "wild.s.t",
            rtype::A,
            Verdict::Secure,
            0,
            vec![("wild.s.t.", CNAME), ("any.w.s.t.", A)],
        ),
        (
            "any.c.s.t",
            rtype::A,
            Verdict::Secure,
            0,
            vec![("any.c.s.t.", CNAME), ("www.s.t.", A)],
        ),
        (
            "via.s.t",
            rtype::AAAA,
            Verdict::Secure,
            0,
            vec![("via.s.t.", CNAME), ("any.c.s.t.", CNAME)],
        ),
        // Through a wildcard CNAME, then a signed CNAME into an unsigned zone without the type:
        // nothing signed says it's missing there.
        (
            "any.o.s.t",
            rtype::AAAA,
            Verdict::Insecure,
            0,
            vec![("any.o.s.t.", CNAME), ("out.s.t.", CNAME)],
        ),
        // An unsigned link between signed ones.
        (
            "round.s.t",
            rtype::AAAA,
            Verdict::Insecure,
            0,
            vec![("round.s.t.", CNAME), ("back.v.t.", CNAME)],
        ),
        (
            "out.s.t",
            rtype::A,
            Verdict::Insecure,
            0,
            vec![("out.s.t.", CNAME), ("x.l.v.t.", A)],
        ),
    ] {
        let r = v
            .resolve(&g, question(name, qtype), budget, true, false)
            .await
            .unwrap();
        assert_eq!(r.verdict, want, "{name} {qtype}");
        assert_eq!(rcode(&r.bytes), code, "{name} {qtype}");
        let got = answered(&r.bytes);
        let owners: Vec<(String, RecordType)> =
            owners.into_iter().map(|(o, t)| (o.to_owned(), t)).collect();
        assert_eq!(got, owners, "{name} {qtype}");
        let m = Message::from_vec(&r.bytes).unwrap();
        assert_eq!(
            m.metadata.authentic_data,
            want == Verdict::Secure,
            "AD: {name} {qtype}"
        );
        assert_eq!(m.queries[0].name().to_ascii(), format!("{name}."));
        // The proofs a validating client needs are still there.
        if got.last().is_some_and(|(_, t)| *t == CNAME) && want == Verdict::Secure {
            assert!(
                m.authorities
                    .iter()
                    .any(|r| matches!(r.record_type(), RecordType::NSEC | RecordType::NSEC3)),
                "a denial: {name} {qtype}"
            );
        }
        // Two: the wildcard's (no closer name) and the type's.
        if name == "via.s.t" {
            let nsecs = m
                .authorities
                .iter()
                .filter(|r| r.record_type() == RecordType::NSEC)
                .count();
            assert_eq!(nsecs, 2, "{name}");
        }
    }
}

/// REQ: DNS-011 — a link that isn't validated, or a wildcard without its proof, stays bogus: a
/// forged CNAME signature, a CNAME made up for a name that has none, a target hidden with
/// another name's denial, a loop, a wildcard's address for a name that exists, and a wildcard's
/// answer without its NSEC or with another name's.
#[tokio::test]
async fn dns_011_offline_links_that_do_not_hold_stay_bogus() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    for (tamper, name, qtype) in [
        (tampering::NONE, "forged.s.t", rtype::A),
        (tampering::NONE, "forged.s.t", rtype::AAAA),
        (tampering::NONE, "loop1.s.t", rtype::A),
        (tampering::HIDE_TARGET, "alias.s.t", rtype::A),
        (tampering::HIDE_TARGET, "twice.s.t", rtype::A),
        (tampering::INJECT_CNAME, "www.s.t", rtype::AAAA),
        (tampering::INJECT_CNAME, "alias.s.t", rtype::AAAA),
        (tampering::REPLAY_WILDCARD, "own.w.s.t", rtype::A),
        (tampering::NO_WILDCARD_PROOF, "any.w.s.t", rtype::A),
        (tampering::NO_WILDCARD_PROOF, "wild.s.t", rtype::A),
        (tampering::NO_WILDCARD_PROOF, "any.c.s.t", rtype::AAAA),
        (tampering::FORGE_WILDCARD, "any.w.s.t", rtype::A),
        (tampering::FORGE_WILDCARD, "wild.s.t", rtype::A),
        (tampering::OTHER_WILDCARD_PROOF, "any.w.s.t", rtype::A),
        (tampering::OTHER_WILDCARD_PROOF, "via.s.t", rtype::AAAA),
    ] {
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let secure = stats.secure.load(Ordering::Relaxed);
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        for round in 1..=2 {
            let r = v
                .resolve(&g, question(name, qtype), budget, true, false)
                .await;
            // Bogus: never secure or insecure, and never "no answer" (an upstream failure).
            assert_eq!(
                r.map(|r| r.verdict).ok(),
                Some(Verdict::Bogus),
                "{name} {qtype}, tampering {tamper} (question {round})"
            );
        }
        assert_eq!(stats.secure.load(Ordering::Relaxed), secure, "{name}");
        assert_eq!(stats.insecure.load(Ordering::Relaxed), 0, "{name}");
        z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    }
}

/// REQ: DNS-011, NFR-004 (ADR-098, ADR-188) — a link of a link-by-link validation that gets no
/// answer in time proves nothing, and the answer stays bogus: `Ok` with EDE 6, as for any answer
/// that doesn't validate. So `validate` answers SERVFAIL with EDE 6 and never a stale answer, and
/// `permissive` serves the answer, as it does when the validation library refuses an answer itself
/// (an upstream failure would be stale or SERVFAIL with EDE 22 in both). Only the links' own
/// questions (CNAME) are slow here: the upstream gives up on them within the group's budget (the
/// first question's, 1 s), or the validation's deadline (two budgets of the question, 1.9 s) runs
/// out before the group's only member gives up on its attempt (2 s after it starts), the group's
/// budget being that of the question that warmed it (5 s). The question's main lookup may take
/// one and a half budgets (1.4 s). Both after the library refused a denial behind a CNAME, and
/// after it judged a chain into an unsigned zone bogus.
#[tokio::test]
async fn dns_011_offline_link_lookup_timeout_stays_bogus() {
    // Each case's outcome: the verdict and EDE (`None`: no verdict), then the bogus, insecure and
    // new secure verdicts counted.
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (name, qtype, first, budget_ms, what) in [
        (
            "gone.s.t",
            rtype::A,
            None,
            1000,
            "a denial behind a CNAME; the upstream gives up on the link",
        ),
        (
            "alias.s.t",
            rtype::AAAA,
            Some("www.s.t"),
            950,
            "a denial behind a CNAME; the deadline runs out",
        ),
        (
            "stale.s.t",
            rtype::A,
            Some("x.t"),
            950,
            "a chain into an unsigned zone; the deadline runs out",
        ),
    ] {
        let z = Arc::new(zone());
        z.link_lag_ms.store(60_000, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        if let Some(first) = first {
            let r = v
                .resolve(
                    &g,
                    question(first, rtype::A),
                    Duration::from_secs(5),
                    true,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(r.verdict, Verdict::Secure, "{first} A, signed");
        }
        let secure = stats.secure.load(Ordering::Relaxed);
        let budget = Duration::from_millis(budget_ms);
        let r = v
            .resolve(&g, question(name, qtype), budget, true, false)
            .await;
        got.push((
            what,
            r.ok().map(|r| (r.verdict, r.ede)),
            stats.bogus.load(Ordering::Relaxed),
            stats.insecure.load(Ordering::Relaxed),
            stats.secure.load(Ordering::Relaxed) - secure,
        ));
        want.push((
            what,
            Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS)),
            1,
            0,
            0,
        ));
    }
    assert_eq!(got, want);
}

/// REQ: DNS-011, NFR-004 (ADR-188) — link-by-link validation runs on slots of its own, apart from
/// the unsigned-zone proofs, so the proof one of its links needs still finds one. `stale.s.t. A`
/// (a signed CNAME to `old.u.t.`, whose address the validation library judges bogus) needs that
/// proof for its second link:
/// 1. with every proof slot taken but one, it is insecure;
/// 2. with every proof slot taken, it stays bogus, and isn't remembered as failed for that: the
///    next question, with the slots free again, is insecure;
/// 3. with every slot of link-by-link validation taken, it stays bogus, and the next question,
///    with them free again, is insecure.
#[tokio::test]
async fn dns_011_link_validation_leaves_slots_for_its_proofs() {
    async fn round(v: &Validator, g: &Arc<Group>) -> Option<Verdict> {
        v.resolve(
            g,
            question("stale.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .ok()
        .map(|r| r.verdict)
    }
    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let held = v.hold_proof_slots(1);
    assert!(!held.is_empty(), "proof slots held");
    assert_eq!(
        round(&v, &g).await,
        Some(Verdict::Insecure),
        "every proof slot but one taken"
    );
    drop(held);

    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let held = v.hold_proof_slots(0);
    assert_eq!(
        round(&v, &g).await,
        Some(Verdict::Bogus),
        "every proof slot taken"
    );
    drop(held);
    assert_eq!(
        round(&v, &g).await,
        Some(Verdict::Insecure),
        "the slots free again: not remembered as failed"
    );

    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let held = v.hold_link_slots(0);
    assert!(!held.is_empty(), "link-by-link slots held");
    assert_eq!(
        round(&v, &g).await,
        Some(Verdict::Bogus),
        "every link-by-link slot taken"
    );
    drop(held);
    assert_eq!(
        round(&v, &g).await,
        Some(Verdict::Insecure),
        "the link-by-link slots free again"
    );
}

/// REQ: DNS-011 (ADR-188) — an answer validated link by link is made of the chain's records: of
/// the last answer, only those owned by the name it answers, and their signatures. With
/// `www.s.t. AAAA` (NODATA) answered with another name's signed address beside its NSEC,
/// `alias.s.t. AAAA` is still a secure NODATA behind the CNAME, without that address.
#[tokio::test]
async fn dns_011_offline_composed_answer_keeps_only_the_chain() {
    let z = Arc::new(zone());
    z.tld
        .tamper
        .store(tampering::EXTRA_RECORD, Ordering::Relaxed);
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let r = v
        .resolve(
            &g,
            question("alias.s.t", rtype::AAAA),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "alias.s.t. AAAA");
    assert_eq!(rcode(&r.bytes), wayline_proto::rcode::NOERROR);
    assert_eq!(
        answered(&r.bytes),
        vec![("alias.s.t.".to_owned(), RecordType::CNAME)],
        "the CNAME only"
    );
    let msg = Message::from_vec(&r.bytes).unwrap();
    assert!(
        msg.answers.iter().all(|r| r.name == n("alias.s.t.")),
        "no signature of another name"
    );
    assert!(
        msg.authorities
            .iter()
            .any(|r| r.name == n("www.s.t.") && r.record_type() == RecordType::NSEC),
        "the target's denial"
    );
}

/// REQ: DNS-011 (RFC 4035 §2.3, §2.5; ADR-188) — a question for NSEC doesn't follow a CNAME: the
/// CNAME's owner has an NSEC of its own. `alias.s.t. NSEC` is secure, with that NSEC; answered as
/// if the CNAME were followed (the CNAME, and the target's NSEC beside it), it stays bogus: no
/// answer is made of the CNAME and another name's NSEC.
#[tokio::test]
async fn dns_011_offline_nsec_question_does_not_follow_a_cname() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let r = v
        .resolve(&g, question("alias.s.t", rtype::NSEC), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "alias.s.t. NSEC");
    assert_eq!(
        answered(&r.bytes),
        vec![("alias.s.t.".to_owned(), RecordType::NSEC)],
        "its own NSEC"
    );
    z.tld
        .tamper
        .store(tampering::CNAME_FOR_NSEC, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    for round in 1..=2 {
        let r = v
            .resolve(&g, question("alias.s.t", rtype::NSEC), budget, true, false)
            .await;
        assert_eq!(
            r.map(|r| r.verdict).ok(),
            Some(Verdict::Bogus),
            "alias.s.t. NSEC through the CNAME (question {round})"
        );
    }
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure);
    assert_eq!(stats.insecure.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (ADR-098, ADR-184) — a signed CNAME into a zone that is unsigned but whose answers
/// the validation library judges bogus (`stale.s.t.` to `old.u.t.`, whose address has a signature
/// left over, without a key) is insecure: served, without AD. The library's verdict on the whole
/// answer is bogus; link by link, the CNAME validates and the target's zone is proven unsigned.
#[tokio::test]
async fn dns_011_offline_signed_cname_into_misjudged_unsigned_zone_is_insecure() {
    let (v, g, _, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    let r = v
        .resolve(&g, question("stale.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure, "stale.s.t. A");
    assert_eq!(rcode(&r.bytes), wayline_proto::rcode::NOERROR);
    assert_eq!(
        answered(&r.bytes),
        vec![
            ("stale.s.t.".to_owned(), RecordType::CNAME),
            ("old.u.t.".to_owned(), RecordType::A)
        ],
        "the CNAME, then the address"
    );
    assert!(!wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad());
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure);
}

/// REQ: DNS-011 (ADR-098, ADR-184, ADR-188; issue #115, `dns.nextdns.io`) — a signed CNAME in a zone
/// signed with NSEC, into a delegation without a DS that the parent's NSEC owned by the delegation
/// proves (`NS RRSIG NSEC`, its next name right after the delegation's), whose server answers its
/// SOA and address unsigned and nothing else: `dns.s.t.` to `steer.s.t.`. `dns.s.t. A` is insecure:
/// NOERROR without AD, the CNAME then the address. `dns.s.t. AAAA` (`steer.s.t.` has none) is served the
/// same way, the CNAME only and without AD, and is judged indeterminate (ADR-195): the chain stops short
/// of the asked type and the target's zone is unsigned, so nothing proves it either way. Nothing is
/// judged bogus or secure.
#[tokio::test]
async fn dns_011_offline_signed_cname_into_unsigned_child_of_nsec_zone_is_insecure() {
    let budget = Duration::from_secs(5);
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, qtype, verdict, records) in [
        (
            "dns.s.t. A",
            rtype::A,
            Verdict::Insecure,
            vec![
                ("dns.s.t.", RecordType::CNAME),
                ("steer.s.t.", RecordType::A),
            ],
        ),
        (
            "dns.s.t. AAAA",
            rtype::AAAA,
            Verdict::Indeterminate,
            vec![("dns.s.t.", RecordType::CNAME)],
        ),
    ] {
        let r = v
            .resolve(&g, question("dns.s.t", qtype), budget, true, false)
            .await;
        got.push((what, r.ok().map(|r| (r.verdict, served(&r.bytes)))));
        let records: Vec<(String, RecordType)> = records
            .into_iter()
            .map(|(owner, kind)| (owner.to_owned(), kind))
            .collect();
        want.push((
            what,
            Some((
                verdict,
                Some((wayline_proto::rcode::NOERROR, false, records)),
            )),
        ));
    }
    assert_eq!(got, want);
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0, "never judged bogus");
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure, "nor secure");
}

/// REQ: DNS-011 (ADR-188; issue #115) — the test above holds through link-by-link validation. With
/// every slot of it taken, `dns.s.t. A` stays bogus (EDE 6): the validation library's verdict on the
/// whole answer, which the unsigned-zone proof of its owners doesn't correct (`dns.s.t.` is a name of
/// the signed `s.t.`). With the slots free again, the same question is insecure.
#[tokio::test]
async fn dns_011_offline_signed_cname_into_unsigned_child_needs_link_by_link() {
    let budget = Duration::from_secs(5);
    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let held = v.hold_link_slots(0);
    assert!(!held.is_empty(), "link-by-link slots held");
    let r = v
        .resolve(&g, question("dns.s.t", rtype::A), budget, true, false)
        .await;
    drop(held);
    let without_a_walk = r.ok().map(|r| (r.verdict, r.ede));
    let r = v
        .resolve(&g, question("dns.s.t", rtype::A), budget, true, false)
        .await;
    let walked = r.ok().map(|r| r.verdict);
    assert_eq!(
        (without_a_walk, walked),
        (
            Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS)),
            Some(Verdict::Insecure)
        ),
        "dns.s.t. A, without and with link-by-link validation"
    );
}

/// REQ: DNS-011 (RFC 4035 §5.3.4) — a wildcard's address replayed for an empty non-terminal
/// (`ent.w.s.t.`, which exists because `x.ent.w.s.t.` does) stays bogus, with the NSEC that covers
/// the name: its next name is below it, so the name exists and no wildcard answers it. Answered as
/// the zone answers it, the same question is a secure NODATA.
#[tokio::test]
async fn dns_011_offline_wildcard_replayed_at_an_empty_non_terminal_stays_bogus() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let r = v
        .resolve(&g, question("ent.w.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes), answered(&r.bytes).len()),
        (Verdict::Secure, wayline_proto::rcode::NOERROR, 0),
        "ent.w.s.t. A, as the zone answers it: NODATA"
    );
    z.tld
        .tamper
        .store(tampering::REPLAY_WILDCARD_AT_ENT, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    for round in 1..=2 {
        let r = v
            .resolve(&g, question("ent.w.s.t", rtype::A), budget, true, false)
            .await
            .unwrap();
        assert_eq!(
            (r.verdict, r.ede),
            (Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS),
            "the wildcard's address at an empty non-terminal (question {round})"
        );
    }
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure);
    assert_eq!(stats.insecure.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 4592; ADR-188) — wildcard answers with the zone's NSEC
/// showing that the next closer name doesn't exist are secure, with AD: one label below the
/// wildcard's parent (`any.w.s.t.`), two labels below it where the name between doesn't exist
/// (`a.b.w.s.t.`), and a wildcard's CNAME two labels below it (`a.b.c.s.t.`, to `www.s.t.`).
#[tokio::test]
async fn dns_011_offline_wildcard_answers_with_their_proof_are_secure() {
    use RecordType::{A, CNAME};
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    for (name, owners) in [
        ("any.w.s.t", vec![("any.w.s.t.", A)]),
        ("a.b.w.s.t", vec![("a.b.w.s.t.", A)]),
        ("a.b.c.s.t", vec![("a.b.c.s.t.", CNAME), ("www.s.t.", A)]),
    ] {
        let r = v
            .resolve(
                &g,
                question(name, rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(r.verdict, Verdict::Secure, "{name} A");
        assert_eq!(rcode(&r.bytes), wayline_proto::rcode::NOERROR, "{name} A");
        let owners: Vec<(String, RecordType)> =
            owners.into_iter().map(|(o, t)| (o.to_owned(), t)).collect();
        assert_eq!(answered(&r.bytes), owners, "{name} A");
        assert!(
            wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad(),
            "AD: {name} A"
        );
    }
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4; ADR-188) — a wildcard's answer is authenticated only with an NSEC
/// showing that the next closer name doesn't exist (the name cut to one label below the wildcard's
/// parent). `a.own.w.s.t. A` answered from `*.w.s.t.` with the NSEC of `own.w.s.t.`, a name that
/// exists between them, is bogus; answered as the zone answers it, it is a secure NXDOMAIN.
#[tokio::test]
async fn dns_011_offline_wildcard_answer_needs_its_next_closer_name_to_be_absent() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    let r = v
        .resolve(&g, question("a.own.w.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, rcode(&r.bytes)),
        (Verdict::Secure, wayline_proto::rcode::NXDOMAIN),
        "a.own.w.s.t. A, as the zone answers it"
    );
    z.tld
        .tamper
        .store(tampering::REPLAY_WILDCARD_BELOW_NAME, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    for round in 1..=2 {
        let r = v
            .resolve(&g, question("a.own.w.s.t", rtype::A), budget, true, false)
            .await;
        assert_eq!(
            r.map(|r| (r.verdict, r.ede)).ok(),
            Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS)),
            "a.own.w.s.t. A from *.w.s.t. (question {round})"
        );
    }
    assert_eq!(stats.secure.load(Ordering::Relaxed), secure);
    assert_eq!(stats.insecure.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §3.1.3.4, §5.4) — a wildcard that exists without the type asked for
/// gives a signed NODATA (the NSEC that shows no closer name exists, and the wildcard's own,
/// without the type): secure when asked directly (`any.w.s.t. AAAA`), and behind a CNAME
/// (`wild.s.t. AAAA`), where the denial is about the CNAME's target.
#[tokio::test]
async fn dns_011_offline_wildcard_nodata_is_validated() {
    let (v, g, _, stats, _dir) = setup(true).await;
    let budget = Duration::from_secs(5);
    warm_tld(&v, &g).await;
    for (name, owners) in [
        ("any.w.s.t", vec![]),
        (
            "wild.s.t",
            vec![("wild.s.t.".to_owned(), RecordType::CNAME)],
        ),
    ] {
        let r = v
            .resolve(&g, question(name, rtype::AAAA), budget, true, false)
            .await
            .unwrap();
        assert_eq!(r.verdict, Verdict::Secure, "{name} AAAA");
        assert_eq!(
            rcode(&r.bytes),
            wayline_proto::rcode::NOERROR,
            "{name} AAAA"
        );
        assert_eq!(answered(&r.bytes), owners, "{name} AAAA");
        let m = Message::from_vec(&r.bytes).unwrap();
        assert!(m.metadata.authentic_data, "AD: {name} AAAA");
        assert!(
            m.authorities
                .iter()
                .any(|r| { r.name == n("*.w.s.t.") && r.record_type() == RecordType::NSEC }),
            "the wildcard's NSEC: {name} AAAA"
        );
    }
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 5155 §8.8; ADR-188) — the wildcard rule of zones signed with
/// NSEC is left to NSEC3 only beside a verified NSEC3 record of the zone that signed the answer: an
/// NSEC3 record that isn't verified, or that is another zone's, doesn't switch the rule off. Each of
/// these answers stays bogus (EDE 6) over two questions, and nothing is counted secure or insecure:
/// - `a.own.w.s.t. A` from `*.w.s.t.` with `own.w.s.t.`'s NSEC, and an unsigned NSEC3 record owned
///   in `s.t.` beside it;
/// - `own.w.s.t. A` from `*.w.s.t.` with only an unsigned NSEC3 record of the unsigned zone `u.`;
/// - the same with only `t.`'s signed NSEC3 record covering the name;
/// - `a.b.c.s.t. A` from the wildcard CNAME `*.c.s.t.` with only that NSEC3 record of `u.`.
#[tokio::test]
async fn dns_011_offline_wildcard_rule_stays_on_beside_an_unverified_or_other_zone_nsec3() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let bogus = Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS));
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (tamper, name, what) in [
        (
            tampering::BESIDE_UNSIGNED_NSEC3,
            "a.own.w.s.t",
            "an unsigned NSEC3 of s.t. beside the NSEC",
        ),
        (
            tampering::UNSIGNED_ZONE_NSEC3_PROOF,
            "own.w.s.t",
            "only an unsigned NSEC3 of u.",
        ),
        (
            tampering::OTHER_ZONE_NSEC3_PROOF,
            "own.w.s.t",
            "only a signed NSEC3 of t.",
        ),
        (
            tampering::UNSIGNED_ZONE_NSEC3_PROOF,
            "a.b.c.s.t",
            "a wildcard CNAME with only an unsigned NSEC3 of u.",
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let secure = stats.secure.load(Ordering::Relaxed);
        let mut verdicts = Vec::new();
        for _ in 1..=2 {
            let r = v
                .resolve(&g, question(name, rtype::A), budget, true, false)
                .await;
            verdicts.push(r.map(|r| (r.verdict, r.ede)).ok());
        }
        got.push((
            what,
            verdicts,
            stats.secure.load(Ordering::Relaxed) - secure,
            stats.insecure.load(Ordering::Relaxed),
        ));
        want.push((what, vec![bogus; 2], 0, 0));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// REQ: DNS-011 (RFC 5155 §7.2.6, §8.8; ADR-188) — wildcard answers in a zone signed with NSEC3
/// (`z3.s.t.`), with the zone's signed NSEC3 record covering the next closer name, are secure, with
/// AD: one label below the wildcard's parent (`a.z3.s.t.`) and two (`a.b.z3.s.t.`).
#[tokio::test]
async fn dns_011_offline_wildcard_answers_in_an_nsec3_zone_are_secure() {
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for name in ["a.z3.s.t", "a.b.z3.s.t"] {
        let r = v
            .resolve(
                &g,
                question(name, rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await;
        got.push((
            name,
            r.ok().map(|r| {
                let nsec3 = Message::from_vec(&r.bytes).is_ok_and(|msg| {
                    msg.authorities.iter().any(|rec| {
                        rec.record_type() == RecordType::NSEC3
                            && rec.name.base_name() == n("z3.s.t.")
                    })
                });
                (r.verdict, served(&r.bytes), nsec3)
            }),
        ));
        let records = vec![(format!("{name}."), RecordType::A)];
        want.push((
            name,
            Some((
                Verdict::Secure,
                Some((wayline_proto::rcode::NOERROR, true, records)),
                true,
            )),
        ));
    }
    assert_eq!(got, want);
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, RFC 6840 §5.4; ADR-188) — a wildcard's answer whose record set has
/// a second signature that isn't verified (by another key of the zone, as during a key rollover) is
/// judged by the signature that is: with its NSEC it is indeterminate (served without AD), as an
/// answer with such a signature is, and not bogus. One label below the wildcard's parent
/// (`any.w.s.t.`) and two (`a.b.w.s.t.`).
#[tokio::test]
async fn dns_011_offline_wildcard_answer_with_a_second_signature_is_indeterminate() {
    let z = Arc::new(zone());
    z.tld
        .tamper
        .store(tampering::SECOND_SIGNATURE, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for name in ["any.w.s.t", "a.b.w.s.t"] {
        let r = v
            .resolve(
                &g,
                question(name, rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await;
        got.push((name, r.ok().map(|r| (r.verdict, served(&r.bytes)))));
        let records = vec![(format!("{name}."), RecordType::A)];
        want.push((
            name,
            Some((
                Verdict::Indeterminate,
                Some((wayline_proto::rcode::NOERROR, false, records)),
            )),
        ));
    }
    assert_eq!(got, want);
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4; ADR-188) — wildcard answers with their proof are secure without
/// link-by-link validation: with every slot of it taken, `any.w.s.t. A`, `a.b.w.s.t. A` and
/// `a.b.c.s.t. A` (from the wildcard CNAME `*.c.s.t.`, two labels below its parent, to `www.s.t.`)
/// are secure, with AD. A wildcard CNAME at the question name that is the answer's only record made
/// from a wildcard is checked as the CNAME's own record set.
#[tokio::test]
async fn dns_011_offline_wildcard_answers_with_their_proof_need_no_link_by_link_validation() {
    use RecordType::{A, CNAME};
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let held = v.hold_link_slots(0);
    assert!(!held.is_empty(), "link-by-link slots held");
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (name, owners) in [
        ("any.w.s.t", vec![("any.w.s.t.", A)]),
        ("a.b.w.s.t", vec![("a.b.w.s.t.", A)]),
        ("a.b.c.s.t", vec![("a.b.c.s.t.", CNAME), ("www.s.t.", A)]),
    ] {
        let r = v
            .resolve(
                &g,
                question(name, rtype::A),
                Duration::from_secs(5),
                true,
                false,
            )
            .await;
        got.push((name, r.ok().map(|r| (r.verdict, served(&r.bytes)))));
        let records: Vec<(String, RecordType)> = owners
            .into_iter()
            .map(|(owner, kind)| (owner.to_owned(), kind))
            .collect();
        want.push((
            name,
            Some((
                Verdict::Secure,
                Some((wayline_proto::rcode::NOERROR, true, records)),
            )),
        ));
    }
    drop(held);
    assert_eq!(got, want);
    assert_eq!(stats.bogus.load(Ordering::Relaxed), 0);
}

/// REQ: DNS-011 (RFC 4035 §5.3.4; ADR-188) — a wildcard CNAME at the question name with its proof
/// stands for itself only: when another record of the answer is made from a wildcard, each needs
/// its own proof. `a.b.k.s.t. A` (from the wildcard CNAME `*.k.s.t.`, to `a.own.w.s.t.`) with the
/// target answered from `*.w.s.t.` and the NSEC of `own.w.s.t.`, a name that exists between them,
/// stays bogus (EDE 6) over two questions, with nothing counted secure or insecure. Answered as the
/// zone answers it, it is a secure NXDOMAIN behind the CNAME.
#[tokio::test]
async fn dns_011_offline_wildcard_cname_to_another_wildcard_record_needs_each_proof() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let r = v
        .resolve(&g, question("a.b.k.s.t", rtype::A), budget, true, false)
        .await;
    assert_eq!(
        r.ok().map(|r| (r.verdict, served(&r.bytes))),
        Some((
            Verdict::Secure,
            Some((
                wayline_proto::rcode::NXDOMAIN,
                true,
                vec![("a.b.k.s.t.".to_owned(), RecordType::CNAME)]
            ))
        )),
        "a.b.k.s.t. A, as the zone answers it"
    );
    z.tld
        .tamper
        .store(tampering::REPLAY_WILDCARD_BELOW_NAME, Ordering::Relaxed);
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    let mut verdicts = Vec::new();
    for _ in 1..=2 {
        let r = v
            .resolve(&g, question("a.b.k.s.t", rtype::A), budget, true, false)
            .await;
        verdicts.push(r.map(|r| (r.verdict, r.ede)).ok());
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    let bogus = Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS));
    assert_eq!(
        (
            verdicts,
            stats.secure.load(Ordering::Relaxed) - secure,
            stats.insecure.load(Ordering::Relaxed)
        ),
        (vec![bogus; 2], 0, 0),
        "a.b.k.s.t. A to a wildcard's address without its proof"
    );
}

/// REQ: DNS-011 (RFC 4035 §5.3.4; ADR-188) — a wildcard CNAME at the question name is checked as its
/// own record set only when the chain in the answer ends in a record of the question's type.
/// `a.b.c.s.t. A` answered with the wildcard's CNAME to `www.s.t.`, its signature and NSEC, without
/// `www.s.t.`'s address, is validated link by link: secure, with AD, and the address is in the
/// answer, from the target's own question. With every slot of link-by-link validation taken, it
/// stays bogus (EDE 6).
#[tokio::test]
async fn dns_011_offline_wildcard_cname_chain_that_stops_short_is_validated_link_by_link() {
    use RecordType::{A, CNAME};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    z.tld
        .tamper
        .store(tampering::CHAIN_CUT_SHORT, Ordering::Relaxed);
    let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let r = v
        .resolve(&g, question("a.b.c.s.t", rtype::A), budget, true, false)
        .await;
    let walked = r.ok().map(|r| (r.verdict, served(&r.bytes)));
    let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    let held = v.hold_link_slots(0);
    assert!(!held.is_empty(), "link-by-link slots held");
    let r = v
        .resolve(&g, question("a.b.c.s.t", rtype::A), budget, true, false)
        .await;
    drop(held);
    let without_a_walk = (
        r.map(|r| (r.verdict, r.ede)).ok(),
        stats.secure.load(Ordering::Relaxed) - secure,
    );
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    let records = vec![("a.b.c.s.t.".to_owned(), CNAME), ("www.s.t.".to_owned(), A)];
    assert_eq!(
        (walked, without_a_walk),
        (
            Some((
                Verdict::Secure,
                Some((wayline_proto::rcode::NOERROR, true, records))
            )),
            (Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS)), 0),
        ),
        "a.b.c.s.t. A, the chain stopping after the CNAME"
    );
}

/// REQ: DNS-011 (RFC 4035 §5.3.4, §5.4; ADR-188) — a NODATA behind a wildcard CNAME at the question
/// name, two labels below the wildcard's parent, is validated link by link: `a.b.c.s.t. AAAA` (from
/// `*.c.s.t.`, to `www.s.t.`, which has no AAAA) is a secure NODATA with AD, the CNAME in the answer
/// and `www.s.t.`'s NSEC in the authority section. With every slot of link-by-link validation taken,
/// it stays bogus (EDE 6).
#[tokio::test]
async fn dns_011_offline_nodata_behind_a_wildcard_cname_is_checked_through_the_walk() {
    let budget = Duration::from_secs(5);
    let (v, g, _, _, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let r = v
        .resolve(&g, question("a.b.c.s.t", rtype::AAAA), budget, true, false)
        .await;
    let walked = r.ok().map(|r| {
        let denial = Message::from_vec(&r.bytes).is_ok_and(|msg| {
            msg.authorities
                .iter()
                .any(|rec| rec.name == n("www.s.t.") && rec.record_type() == RecordType::NSEC)
        });
        (r.verdict, served(&r.bytes), denial)
    });
    let (v, g, _, stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let secure = stats.secure.load(Ordering::Relaxed);
    let held = v.hold_link_slots(0);
    assert!(!held.is_empty(), "link-by-link slots held");
    let r = v
        .resolve(&g, question("a.b.c.s.t", rtype::AAAA), budget, true, false)
        .await;
    drop(held);
    let without_a_walk = (
        r.map(|r| (r.verdict, r.ede)).ok(),
        stats.secure.load(Ordering::Relaxed) - secure,
    );
    let records = vec![("a.b.c.s.t.".to_owned(), RecordType::CNAME)];
    assert_eq!(
        (walked, without_a_walk),
        (
            Some((
                Verdict::Secure,
                Some((wayline_proto::rcode::NOERROR, true, records)),
                true
            )),
            (Some((Verdict::Bogus, wayline_proto::ede::DNSSEC_BOGUS)), 0),
        ),
        "a.b.c.s.t. AAAA, a NODATA behind the wildcard CNAME"
    );
}

/// REQ: DNS-011 (ADR-184) — a zone proven unsigned is remembered per upstream group, and no
/// longer than the TTL of the records that proved it (15 minutes at most): through the group
/// that proved it a later question isn't validated again (no bytes: the pipeline fetches it),
/// through another group it is; and when `t.`'s denials have TTL 0, nothing is remembered.
#[tokio::test]
async fn dns_011_offline_insecure_zone_proof_is_per_group_and_ttl_bounded() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (v, g1, _, _, _d1) = setup_zone(true, Arc::clone(&z)).await;
    let (_, g2, asked2, _, _d2) = setup_zone(true, Arc::clone(&z)).await;
    for g in [&g1, &g2] {
        warm_tld(&v, g).await;
    }
    let old = question("old.u.t", rtype::A);
    let r = v.resolve(&g1, old, budget, true, false).await.unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert_ne!(r.bytes.len(), 0, "validated, and the zone proven unsigned");
    let r = v.resolve(&g1, old, budget, true, false).await.unwrap();
    assert_eq!(
        (r.verdict, r.bytes.len()),
        (Verdict::Insecure, 0),
        "remembered for the group that proved it"
    );
    let before = asked2.load(Ordering::Relaxed);
    let r = v.resolve(&g2, old, budget, true, false).await.unwrap();
    assert_eq!(r.verdict, Verdict::Insecure);
    assert_ne!(r.bytes.len(), 0, "another group proves it itself");
    assert!(
        asked2.load(Ordering::Relaxed) > before,
        "and asks its upstream"
    );
    // Denials with TTL 0: proven each time, never remembered.
    let (v, g, _, _, _d3) = setup_zone(true, Arc::new(zone_with(0))).await;
    warm_tld(&v, &g).await;
    for round in 1..=2 {
        let r = v.resolve(&g, old, budget, true, false).await.unwrap();
        assert_eq!(r.verdict, Verdict::Insecure, "TTL 0 (question {round})");
        assert_ne!(
            r.bytes.len(),
            0,
            "TTL 0: validated again (question {round})"
        );
    }
}

/// REQ: DNS-011 (ADR-195) — an answer that starts with a CNAME at the question name is secure only
/// when its chain reaches the question: a record of the asked type at the chain's last name, or a
/// proof that the last name has none. A validated answer whose chain stops before that is
/// indeterminate: served as it came, without AD (for a client that set DO, and for one that set only
/// AD), counted once as indeterminate and never as secure:
/// - (c) `alias.s.t. A` with its CNAME alone;
/// - (d) `twice.s.t. A` without its second link (its CNAME, then `www.s.t.`'s address), and with both
///   CNAMEs but without the last name's address;
/// - (g) `out.s.t. AAAA`, a signed CNAME into the unsigned zone `v.t.`, whose target has no AAAA,
///   with nothing in the authority section and with `v.t.`'s unsigned SOA there;
/// - (i) `x.k3.z3.s.t. A`, a wildcard CNAME in a zone signed with NSEC3, with its NSEC3 record only.
#[tokio::test]
async fn dns_011_offline_cname_answer_needs_its_chain_to_reach_the_question() {
    use RecordType::{A, CNAME};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, name, qtype, tamper, client, owners) in [
        (
            "c: the CNAME alone",
            "alias.s.t",
            rtype::A,
            tampering::CNAME_ALONE,
            (true, false),
            vec![("alias.s.t.", CNAME)],
        ),
        (
            "c: the CNAME alone, for a client that set only AD",
            "alias.s.t",
            rtype::A,
            tampering::CNAME_ALONE,
            (false, true),
            vec![("alias.s.t.", CNAME)],
        ),
        (
            "d: without the second link",
            "twice.s.t",
            rtype::A,
            tampering::SECOND_LINK_LEFT_OUT,
            (true, false),
            vec![("twice.s.t.", CNAME), ("www.s.t.", A)],
        ),
        (
            "d: without the last name's address",
            "twice.s.t",
            rtype::A,
            tampering::LAST_RECORD_LEFT_OUT,
            (true, false),
            vec![("twice.s.t.", CNAME), ("alias.s.t.", CNAME)],
        ),
        (
            "g: into an unsigned zone, to a name without the type",
            "out.s.t",
            rtype::AAAA,
            tampering::NONE,
            (true, false),
            vec![("out.s.t.", CNAME)],
        ),
        (
            "g: the same, with the target zone's unsigned SOA",
            "out.s.t",
            rtype::AAAA,
            tampering::CNAME_AND_UNSIGNED_SOA,
            (true, false),
            vec![("out.s.t.", CNAME)],
        ),
        (
            "i: a wildcard CNAME in a zone signed with NSEC3, alone",
            "x.k3.z3.s.t",
            rtype::A,
            tampering::WILDCARD_CNAME_ALONE,
            (true, false),
            vec![("x.k3.z3.s.t.", CNAME)],
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let secure = stats.secure.load(Ordering::Relaxed);
        let (client_do, client_ad) = client;
        let r = v
            .resolve(&g, question(name, qtype), budget, client_do, client_ad)
            .await;
        let result = r.ok().map(|r| (r.verdict, served(&r.bytes)));
        eprintln!("{what}: {name} {qtype}: {result:?}");
        got.push((
            what,
            result,
            stats.secure.load(Ordering::Relaxed) - secure,
            stats.indeterminate.load(Ordering::Relaxed),
        ));
        let records: Vec<(String, RecordType)> =
            owners.into_iter().map(|(o, t)| (o.to_owned(), t)).collect();
        want.push((
            what,
            Some((
                Verdict::Indeterminate,
                Some((wayline_proto::rcode::NOERROR, false, records)),
            )),
            0,
            1,
        ));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// REQ: DNS-011 (ADR-195) — answers whose CNAME chain reaches the question keep their verdicts, and
/// so do those whose chain other rules decide: (a) a chain to an address, of one link and of two;
/// (b) a chain to a signed NODATA or NXDOMAIN, validated link by link (ADR-188), also into a zone
/// signed with NSEC3; (e) a question for the CNAME itself; (f) a CNAME made from a DNAME, which has
/// no signature of its own (bogus, as before: ADR-188 follows only CNAMEs); (g) a chain into an
/// unsigned zone, to an address; (h) a chain with an unsigned link between signed ones; (i) a
/// wildcard CNAME in a zone signed with NSEC (to an address; to a NODATA and stopping short, link by
/// link) and in one signed with NSEC3 (to an address; to a NODATA proven by the target's own NSEC3
/// record). AD only for the secure ones.
#[tokio::test]
async fn dns_011_offline_cname_answers_that_reach_the_question_keep_their_verdicts() {
    use Verdict::{Bogus, Insecure, Secure};
    use wayline_proto::rcode::{NOERROR, NXDOMAIN};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, name, qtype, tamper, verdict, code) in [
        (
            "a: a CNAME to an address",
            "alias.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "a: two CNAMEs to an address",
            "twice.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "b: a CNAME to a NODATA",
            "alias.s.t",
            rtype::AAAA,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "b: a CNAME to an NXDOMAIN",
            "gone.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            NXDOMAIN,
        ),
        (
            "b: a CNAME to a NODATA in a zone signed with NSEC3",
            "up.s.t",
            rtype::AAAA,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "e: a question for the CNAME",
            "alias.s.t",
            rtype::CNAME,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "f: a CNAME made from a DNAME",
            "www.dn.s.t",
            rtype::A,
            tampering::NONE,
            Bogus,
            NOERROR,
        ),
        (
            "g: into an unsigned zone, to an address",
            "out.s.t",
            rtype::A,
            tampering::NONE,
            Insecure,
            NOERROR,
        ),
        (
            "h: an unsigned link between signed ones, to an address",
            "round.s.t",
            rtype::A,
            tampering::NONE,
            Insecure,
            NOERROR,
        ),
        (
            "h: an unsigned link between signed ones, to a NODATA",
            "round.s.t",
            rtype::AAAA,
            tampering::NONE,
            Insecure,
            NOERROR,
        ),
        (
            "i: a wildcard CNAME to an address",
            "a.b.c.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "i: a wildcard CNAME to a NODATA",
            "a.b.c.s.t",
            rtype::AAAA,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "i: a wildcard CNAME whose chain stops after it",
            "a.b.c.s.t",
            rtype::A,
            tampering::CHAIN_CUT_SHORT,
            Secure,
            NOERROR,
        ),
        (
            "i: a wildcard CNAME in a zone signed with NSEC3, to an address",
            "x.k3.z3.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
        (
            "i: a wildcard CNAME in a zone signed with NSEC3, to a NODATA",
            "x.k3.z3.s.t",
            rtype::AAAA,
            tampering::NONE,
            Secure,
            NOERROR,
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let r = v
            .resolve(&g, question(name, qtype), budget, true, false)
            .await;
        let result = r.ok().map(|r| {
            let shown = (!r.bytes.is_empty()).then(|| {
                let ad = wayline_proto::Header::parse(&r.bytes).unwrap().flags.ad();
                (rcode(&r.bytes), ad)
            });
            (r.verdict, shown)
        });
        eprintln!("{what}: {name} {qtype}: {result:?}");
        got.push((what, result));
        want.push((what, Some((verdict, Some((code, verdict == Secure))))));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// REQ: DNS-011 (ADR-195) — a positive answer is secure only when it holds the asked type at the
/// question name, or at the end of its CNAME chain, or a denial whose own proof is about that name.
/// Each question as the zone answers it, then with NOERROR and the zone's signed SOA in the answer
/// section beside the NSEC3 record covering the name, and no record of the name:
/// - (b) `a.z3.s.t. A`, a name the wildcard `*.z3.s.t.` serves: secure with its address, then
///   indeterminate, without AD;
/// - (b) `nope.t. A`, a name that doesn't exist in `t.`: a signed NXDOMAIN, then indeterminate,
///   without AD;
/// - (a) `wz.s.t. A`, a signed CNAME to `q.z3.s.t.`, which `*.z3.s.t.` serves, validated link by
///   link: secure with the CNAME and the address, then bogus (EDE 6, nothing served) when the last
///   link's answer holds no address.
#[tokio::test]
async fn dns_011_offline_answer_needs_the_asked_type_or_its_own_denial() {
    use RecordType::{A, CNAME, SOA};
    use Verdict::{Bogus, Indeterminate, Secure};
    use wayline_proto::rcode::{NOERROR, NXDOMAIN};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let records = |owners: &[(&str, RecordType)]| -> Vec<(String, RecordType)> {
        owners.iter().map(|(o, t)| ((*o).to_owned(), *t)).collect()
    };
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, name, tamper, verdict, ede, shown) in [
        (
            "b: a name a wildcard serves",
            "a.z3.s.t",
            tampering::NONE,
            Secure,
            0,
            Some((NOERROR, true, records(&[("a.z3.s.t.", A)]))),
        ),
        (
            "b: the same, with the zone's SOA in the answer section",
            "a.z3.s.t",
            tampering::SOA_IN_ANSWER,
            Indeterminate,
            0,
            Some((NOERROR, false, records(&[("z3.s.t.", SOA)]))),
        ),
        (
            "b: a name that doesn't exist",
            "nope.t",
            tampering::NONE,
            Secure,
            0,
            Some((NXDOMAIN, true, Vec::new())),
        ),
        (
            "b: the same, with the zone's SOA in the answer section",
            "nope.t",
            tampering::SOA_IN_ANSWER,
            Indeterminate,
            0,
            Some((NOERROR, false, records(&[("t.", SOA)]))),
        ),
        (
            "a: link by link, to a name a wildcard serves",
            "wz.s.t",
            tampering::NONE,
            Secure,
            0,
            Some((
                NOERROR,
                true,
                records(&[("wz.s.t.", CNAME), ("q.z3.s.t.", A)]),
            )),
        ),
        (
            "a: the same, the last link with the zone's SOA in its answer section",
            "wz.s.t",
            tampering::SOA_IN_ANSWER,
            Bogus,
            wayline_proto::ede::DNSSEC_BOGUS,
            None,
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let r = v
            .resolve(&g, question(name, rtype::A), budget, true, false)
            .await;
        let result = r.ok().map(|r| (r.verdict, r.ede, served(&r.bytes)));
        eprintln!("{what}: {name} A: {result:?}");
        got.push((what, name, result));
        want.push((what, name, Some((verdict, ede, shown))));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// REQ: DNS-011 (ADR-188, ADR-195) — a wildcard CNAME at the question name with its proof stands
/// for itself only: when another record of the answer is made from a wildcard, each is validated
/// for its own name, in a zone signed with NSEC3 too.
/// - `x.k3.z3.s.t. A` (from `*.k3.z3.s.t.`, to `h.z3.s.t.`, which has an address of its own) is
///   secure with that address; with the address of `*.z3.s.t.` made for `h.z3.s.t.` in its place,
///   it is bogus (EDE 6) over two questions, nothing counted secure or insecure.
/// - `x.k4.z3.s.t. A` (from `*.k4.z3.s.t.`, to `q.z3.s.t.`, which `*.z3.s.t.` serves), answered as
///   the zone answers it, is secure, validated link by link; with every slot of that taken, it is
///   bogus (EDE 6).
#[tokio::test]
async fn dns_011_offline_nsec3_wildcard_cname_to_another_wildcard_record_needs_each_proof() {
    use RecordType::{A, CNAME};
    use Verdict::{Bogus, Secure};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let bogus = (Bogus, wayline_proto::ede::DNSSEC_BOGUS, None);
    let secure_with = |owners: &[(&str, RecordType)]| {
        let records = owners.iter().map(|(o, t)| ((*o).to_owned(), *t)).collect();
        (
            Secure,
            0,
            Some((wayline_proto::rcode::NOERROR, true, records)),
        )
    };
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, name, tamper, hold, rounds, expected) in [
        (
            "the target's own address",
            "x.k3.z3.s.t",
            tampering::NONE,
            false,
            1,
            secure_with(&[("x.k3.z3.s.t.", CNAME), ("h.z3.s.t.", A)]),
        ),
        (
            "the target's address from another wildcard",
            "x.k3.z3.s.t",
            tampering::OTHER_WILDCARD_FOR_TARGET,
            false,
            2,
            bogus.clone(),
        ),
        (
            "to a name another wildcard serves",
            "x.k4.z3.s.t",
            tampering::NONE,
            false,
            1,
            secure_with(&[("x.k4.z3.s.t.", CNAME), ("q.z3.s.t.", A)]),
        ),
        (
            "to a name another wildcard serves, every link-by-link slot taken",
            "x.k4.z3.s.t",
            tampering::NONE,
            true,
            1,
            bogus.clone(),
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let (secure, insecure) = (
            stats.secure.load(Ordering::Relaxed),
            stats.insecure.load(Ordering::Relaxed),
        );
        let held = if hold {
            v.hold_link_slots(0)
        } else {
            Vec::new()
        };
        let mut results = Vec::new();
        for _ in 0..rounds {
            let r = v
                .resolve(&g, question(name, rtype::A), budget, true, false)
                .await;
            // What is served, for a secure answer only.
            results.push(r.ok().map(|r| {
                let shown = (r.verdict == Secure).then(|| served(&r.bytes)).flatten();
                (r.verdict, r.ede, shown)
            }));
        }
        drop(held);
        eprintln!("{what}: {name} A: {results:?}");
        let counted = (
            stats.secure.load(Ordering::Relaxed) - secure,
            stats.insecure.load(Ordering::Relaxed) - insecure,
        );
        got.push((what, results, counted));
        let counted = if expected.0 == Secure { (1, 0) } else { (0, 0) };
        want.push((what, vec![Some(expected); rounds], counted));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// REQ: DNS-011 (ADR-195) — in a zone signed with NSEC3, a record set at the question name made from
/// a wildcard is secure only with its zone's NSEC3 record covering the next closer name for its own
/// signature's label count, whatever comes before it in the answer:
/// - `x.h.z3.s.t. A`, below `h.z3.s.t.`, which exists, is a signed NXDOMAIN as the zone answers it;
///   answered with `h.z3.s.t.`'s address first and the address of `*.z3.s.t.` made for the name, it
///   is bogus (EDE 6) over two questions, nothing counted secure or insecure;
/// - `a.z3.s.t. A`, which `*.z3.s.t.` serves, is secure with its address;
/// - `x.k3.z3.s.t. A`, through the wildcard CNAME `*.k3.z3.s.t.`, is secure also with the target's
///   address before the CNAME.
#[tokio::test]
async fn dns_011_offline_nsec3_wildcard_record_needs_the_cover_of_its_own_next_closer_name() {
    use RecordType::{A, CNAME};
    use Verdict::{Bogus, Secure};
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let bogus = (Bogus, wayline_proto::ede::DNSSEC_BOGUS, None);
    let secure_with = |code: u16, owners: &[(&str, RecordType)]| {
        let records = owners.iter().map(|(o, t)| ((*o).to_owned(), *t)).collect();
        (Secure, 0, Some((code, true, records)))
    };
    let (noerror, nxdomain) = (
        wayline_proto::rcode::NOERROR,
        wayline_proto::rcode::NXDOMAIN,
    );
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for (what, name, tamper, rounds, expected) in [
        (
            "below a name that exists, as the zone answers it",
            "x.h.z3.s.t",
            tampering::NONE,
            1,
            secure_with(nxdomain, &[]),
        ),
        (
            "the same, the existing name's address first and a wildcard's at the name",
            "x.h.z3.s.t",
            tampering::EXISTING_NAME_FIRST,
            2,
            bogus.clone(),
        ),
        (
            "a name the wildcard serves",
            "a.z3.s.t",
            tampering::NONE,
            1,
            secure_with(noerror, &[("a.z3.s.t.", A)]),
        ),
        (
            "a wildcard CNAME, the target's address first",
            "x.k3.z3.s.t",
            tampering::TARGET_FIRST,
            1,
            secure_with(noerror, &[("x.k3.z3.s.t.", CNAME), ("h.z3.s.t.", A)]),
        ),
    ] {
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, _, stats, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let (secure, insecure) = (
            stats.secure.load(Ordering::Relaxed),
            stats.insecure.load(Ordering::Relaxed),
        );
        let mut results = Vec::new();
        for _ in 0..rounds {
            let r = v
                .resolve(&g, question(name, rtype::A), budget, true, false)
                .await;
            // What is served, for a secure answer only.
            results.push(r.ok().map(|r| {
                let shown = (r.verdict == Secure).then(|| served(&r.bytes)).flatten();
                (r.verdict, r.ede, shown)
            }));
        }
        eprintln!("{what}: {name} A: {results:?}");
        let counted = (
            stats.secure.load(Ordering::Relaxed) - secure,
            stats.insecure.load(Ordering::Relaxed) - insecure,
        );
        got.push((what, results, counted));
        let counted = if expected.0 == Secure { (1, 0) } else { (0, 0) };
        want.push((what, vec![Some(expected); rounds], counted));
    }
    z.tld.tamper.store(tampering::NONE, Ordering::Relaxed);
    assert_eq!(got, want);
}

/// The TTLs of a validated answer as served: those of the answer section's records, those of the
/// authority section's, and the shortest of both, the one the cache keeps the answer for.
type Ttls = (
    std::collections::BTreeSet<u32>,
    std::collections::BTreeSet<u32>,
    Option<u32>,
);

fn ttls(bytes: &[u8]) -> Ttls {
    let m = Message::from_vec(bytes).unwrap();
    let set = |records: &[Record]| records.iter().map(|r| r.ttl).collect();
    (
        set(&m.answers),
        set(&m.authorities),
        wayline_proto::summarize(bytes).unwrap().min_ttl,
    )
}

/// REQ: DNS-011 (ADR-195) — an answer made indeterminate because it doesn't reach its question is
/// kept 300 s at most: each record of its answer section with a longer TTL is served, and so
/// cached, with 300 s; a shorter TTL, and the authority section, are left as they are. Every other
/// answer keeps its TTLs (3600 s in the test zones): secure, insecure, bogus, and indeterminate for
/// another reason. Also counts the upstream questions one more validation of the same answer
/// costs, which a shorter cache lifetime repeats.
#[tokio::test]
async fn dns_011_offline_answer_that_does_not_reach_its_question_is_kept_300_s_at_most() {
    use Verdict::{Bogus, Indeterminate, Insecure, Secure};
    let budget = Duration::from_secs(5);
    let set = |ttls: &[u32]| {
        ttls.iter()
            .copied()
            .collect::<std::collections::BTreeSet<u32>>()
    };
    let (mut got, mut want) = (Vec::new(), Vec::new());
    // (what, `t.`'s denial TTL, question, tamper, verdict, answer TTLs, authority TTLs, cache TTL)
    for (what, proof_ttl, name, qtype, tamper, verdict, answer, authority, kept) in [
        (
            "the CNAME alone",
            3600,
            "alias.s.t",
            rtype::A,
            tampering::CNAME_ALONE,
            Indeterminate,
            set(&[300]),
            set(&[]),
            Some(300),
        ),
        (
            "a CNAME into an unsigned zone without the type, with that zone's SOA",
            3600,
            "out.s.t",
            rtype::AAAA,
            tampering::CNAME_AND_UNSIGNED_SOA,
            Indeterminate,
            set(&[300]),
            set(&[3600]),
            Some(300),
        ),
        (
            "the zone's SOA in the answer section, with a TTL below 300 s",
            120,
            "nope.t",
            rtype::A,
            tampering::SOA_IN_ANSWER,
            Indeterminate,
            set(&[120]),
            set(&[120]),
            Some(120),
        ),
        (
            "secure: a CNAME to an address",
            3600,
            "alias.s.t",
            rtype::A,
            tampering::NONE,
            Secure,
            set(&[3600]),
            set(&[]),
            Some(3600),
        ),
        (
            "insecure: into an unsigned zone, to an address",
            3600,
            "out.s.t",
            rtype::A,
            tampering::NONE,
            Insecure,
            set(&[3600]),
            set(&[]),
            Some(3600),
        ),
        (
            "bogus: a CNAME made from a DNAME",
            3600,
            "www.dn.s.t",
            rtype::A,
            tampering::NONE,
            Bogus,
            set(&[3600]),
            set(&[]),
            Some(3600),
        ),
        (
            "indeterminate for another reason: a second signature",
            3600,
            "any.w.s.t",
            rtype::A,
            tampering::SECOND_SIGNATURE,
            Indeterminate,
            set(&[3600]),
            set(&[3600]),
            Some(3600),
        ),
    ] {
        let z = Arc::new(zone_with(proof_ttl));
        z.tld.tamper.store(tamper, Ordering::Relaxed);
        let (v, g, asked, _, _dir) = setup_zone(true, Arc::clone(&z)).await;
        warm_tld(&v, &g).await;
        let r = v
            .resolve(&g, question(name, qtype), budget, true, false)
            .await
            .unwrap();
        let before = asked.load(Ordering::Relaxed);
        v.resolve(&g, question(name, qtype), budget, true, false)
            .await
            .unwrap();
        let again = asked.load(Ordering::Relaxed) - before;
        eprintln!(
            "{what}: {name} {qtype}: {:?} {:?}; upstream questions to validate it again: {again}",
            r.verdict,
            ttls(&r.bytes)
        );
        got.push((what, r.verdict, ttls(&r.bytes)));
        want.push((what, verdict, (answer, authority, kept)));
    }
    assert_eq!(got, want);
}

// REQ: DNS-011, NFR-001 — what validated misses cost: the upstream questions of each shape below
// (the question budget, `dns_011_offline_question_budget_*`) and how long they take with a delay
// per upstream question (`dns_011_offline_validated_miss_timing`, run by `bench/run.sh dnssec`).
// Since ADR-217 the validator keeps the group's answers to its own NS, DS, DNSKEY and SOA questions
// (the question cache): a question that a shape's first questions, or an earlier step of its own
// validation, asked already is answered from it and isn't counted here (the warm-up's keys included,
// which the validation library used to fetch again for each record set they sign).

/// Nothing asked first: a cold validator.
const COLD: &[(&str, u16)] = &[];
/// `x.t. A` asked first, as [`warm_tld`] does: the root's and `t.`'s keys cached, as on a node that
/// has been running.
const TLD_KEYS: &[(&str, u16)] = &[("x.t", rtype::A)];
/// `www.s.t. A` asked first: the keys of the root, `t.` and `s.t.` cached.
const ZONE_KEYS: &[(&str, u16)] = &[("www.s.t", rtype::A)];
/// As `ZONE_KEYS`, then `nope.s.t. A` (a signed NXDOMAIN, whose NSEC records are kept).
const ZONE_NXDOMAIN: &[(&str, u16)] = &[("www.s.t", rtype::A), ("nope.s.t", rtype::A)];
/// As `TLD_KEYS`, then `x.l.v.t. A` (in the unsigned zone `v.t.`).
const V_ZONE: &[(&str, u16)] = &[("x.t", rtype::A), ("x.l.v.t", rtype::A)];
/// As `TLD_KEYS`, then `old.u.t. A` (the unsigned-zone proof of `u.t.`, remembered).
const U_PROVEN: &[(&str, u16)] = &[("x.t", rtype::A), ("old.u.t", rtype::A)];
/// As `TLD_KEYS`, then `nope.nx.v.t. A`, a denial in `v.t.` the validation library judges insecure
/// itself (ADR-203: the zone proven by our own proof, and remembered).
const V_DENIED: &[(&str, u16)] = &[("x.t", rtype::A), ("nope.nx.v.t", rtype::A)];

/// One shape of validated miss: a question asked of a fresh validator and upstream group, after
/// the questions `before` (asked first on the same validator, and not counted), with its verdict
/// and the upstream questions its own `Validator::resolve` asks.
#[derive(Clone, Copy)]
struct Shape {
    /// Its name in the tables.
    label: &'static str,
    before: &'static [(&'static str, u16)],
    /// The question: a name without its trailing dot, and a type.
    name: &'static str,
    qtype: u16,
    verdict: Verdict,
    /// The question budget: the upstream questions it asks.
    questions: usize,
}

const fn shape(
    label: &'static str,
    before: &'static [(&'static str, u16)],
    question: (&'static str, u16),
    verdict: Verdict,
    questions: usize,
) -> Shape {
    Shape {
        label,
        before,
        name: question.0,
        qtype: question.1,
        verdict,
        questions,
    }
}

/// Secure answers: on a cold validator (each key on the way down from the root is asked for), in
/// the root and two zones below it; the same question again and another name of the zone, with its
/// keys cached; a signed NXDOMAIN, and another one that the first one's NSEC records already prove
/// (RFC 8198: nothing asked). ADR-217: with the zone's keys asked first, another name and a signed
/// NXDOMAIN there ask only their own question (`s.t.`'s key set is kept; 2 → 1 and 4 → 1).
#[rustfmt::skip]
static SECURE_SHAPES: [Shape; 6] = [
    //    label                     asked first    question                  verdict          questions
    shape("secure-root-cold",       COLD,          ("a", rtype::A),          Verdict::Secure, 2),
    shape("secure-cold",            COLD,          ("www.s.t", rtype::A),    Verdict::Secure, 6),
    shape("secure-warm",            ZONE_KEYS,     ("www.s.t", rtype::A),    Verdict::Secure, 1),
    shape("secure-zone-warm",       ZONE_KEYS,     ("own.w.s.t", rtype::A),  Verdict::Secure, 1),
    shape("secure-nxdomain",        ZONE_KEYS,     ("nope.s.t", rtype::A),   Verdict::Secure, 1),
    shape("secure-nxdomain-cached", ZONE_NXDOMAIN, ("nope2.s.t", rtype::A),  Verdict::Secure, 0),
];

/// Insecure answers under the signed top-level domain `t.` (NSEC3 Opt-Out, as `.com`): in the
/// ordinary unsigned zone `v.t.`, cold and with `t.`'s keys cached, and a second question there;
/// `old.u.t.`, whose answer the validation library judges bogus, so that the unsigned-zone proof
/// (ADR-098, ADR-184) decides it; and a name of `u.t.` once that proof is remembered (nothing asked:
/// the pipeline fetches it unvalidated). ADR-203: a denial the library judges insecure proves its
/// zone too, once: `insecure-zone-warm` (the zone's first denial) pays that proof's SOA question
/// (ADR-217: its DS, and the NS and DS questions of the library's own walk, the first question's
/// are), and a second, deep name after a denial there asks nothing (`insecure-denial-proven`, a
/// k + 7 question walk before).
#[rustfmt::skip]
static INSECURE_SHAPES: [Shape; 6] = [
    //    label                     asked first  question                       verdict            questions
    shape("insecure-cold",          COLD,        ("x.l.v.t", rtype::A),         Verdict::Insecure, 8),
    shape("insecure-tld-warm",      TLD_KEYS,    ("x.l.v.t", rtype::A),         Verdict::Insecure, 5),
    shape("insecure-zone-warm",     V_ZONE,      ("x.l.v.t", rtype::AAAA),      Verdict::Insecure, 2),
    shape("insecure-proof",         TLD_KEYS,    ("old.u.t", rtype::A),         Verdict::Insecure, 5),
    shape("insecure-proven",        U_PROVEN,    ("www.u.t", rtype::A),         Verdict::Insecure, 0),
    shape("insecure-denial-proven", V_DENIED,    ("a.b.c.nope.nx.v.t", rtype::A), Verdict::Insecure, 0),
];

/// NXDOMAIN in unsigned zones, 2, 5 and 10 labels below the zone's apex: in `u.` (delegated from the
/// signed root without a DS) and in `v.t.` (inside `t.`'s NSEC3 Opt-Out span), with the root's and
/// `t.`'s keys cached. ADR-203: each `v.t.` row is the zone's first denial, which also proves the
/// zone unsigned (its SOA question; ADR-217: its DS question is the library's walk's, kept); `u.`, a
/// top-level domain, is never proven. ADR-217: the NS and DS questions the library's walk repeats
/// within one denial, and the keys the warm-up asked for, are kept.
#[rustfmt::skip]
static DENIAL_SHAPES: [Shape; 6] = [
    //    label              asked first  question                                   verdict            questions
    shape("nx-u-depth-2",    TLD_KEYS,    ("nope.nx.u", rtype::A),                   Verdict::Insecure, 5),
    shape("nx-u-depth-5",    TLD_KEYS,    ("a.b.c.nope.nx.u", rtype::A),             Verdict::Insecure, 8),
    shape("nx-u-depth-10",   TLD_KEYS,    ("a.b.c.d.e.f.g.h.nope.nx.u", rtype::A),   Verdict::Insecure, 13),
    shape("nx-v.t-depth-2",  TLD_KEYS,    ("nope.nx.v.t", rtype::A),                 Verdict::Insecure, 6),
    shape("nx-v.t-depth-5",  TLD_KEYS,    ("a.b.c.nope.nx.v.t", rtype::A),           Verdict::Insecure, 9),
    shape("nx-v.t-depth-10", TLD_KEYS,    ("a.b.c.d.e.f.g.h.nope.nx.v.t", rtype::A), Verdict::Insecure, 14),
];

/// CNAME chains, with the root's and `t.`'s keys cached (ADR-188): a signed chain to an address;
/// the link-by-link cases, a signed chain to a NODATA (one link and two) and to an NXDOMAIN, a
/// signed CNAME into a zone the library misjudges (`stale.s.t.`) and into an unsigned child of an
/// NSEC zone (`dns.s.t.`, issue #115); a signed CNAME into an unsigned zone; the chain-order
/// cases, inside the unsigned `u.` and across the two unsigned zones `u.t.` and `v.t.`; and three
/// CNAMEs inside the unsigned `v.t.` to an address, four owners one label below its apex (the shape
/// of issue #112's names: each owner costs the validation library an NS question at it, one at the
/// apex, and the apex's DS). ADR-217: the apex's NS and DS, asked for each owner, and the keys a
/// link's proof asks for again, are kept (`cname-three-in-unsigned` 15 → 7: the question, an NS
/// question at each owner and at the apex, and the apex's DS).
#[rustfmt::skip]
static CNAME_SHAPES: [Shape; 10] = [
    //    label                    asked first  question                   verdict            questions
    shape("cname-secure",          TLD_KEYS,    ("alias.s.t", rtype::A),    Verdict::Secure,   3),
    shape("cname-nodata-links",    TLD_KEYS,    ("alias.s.t", rtype::AAAA), Verdict::Secure,   7),
    shape("cname-two-links",       TLD_KEYS,    ("twice.s.t", rtype::AAAA), Verdict::Secure,   9),
    shape("cname-nxdomain-links",  TLD_KEYS,    ("gone.s.t", rtype::A),     Verdict::Secure,   7),
    shape("cname-misjudged-links", TLD_KEYS,    ("stale.s.t", rtype::A),    Verdict::Insecure, 11),
    shape("cname-unsigned-child",  TLD_KEYS,    ("dns.s.t", rtype::A),      Verdict::Insecure, 12),
    shape("cname-into-unsigned",   TLD_KEYS,    ("out.s.t", rtype::A),      Verdict::Insecure, 7),
    shape("cname-order-u",         TLD_KEYS,    ("www.u", rtype::A),        Verdict::Insecure, 5),
    shape("cname-order-u.t",       TLD_KEYS,    ("mtalk.u.t", rtype::A),    Verdict::Insecure, 9),
    shape("cname-three-in-unsigned", TLD_KEYS,  ("chain.v.t", rtype::A),    Verdict::Insecure, 7),
];

/// Bogus answers (issue #107 changes this path): a forged signature in the root, on a cold
/// validator; a forged CNAME signature in `s.t.`, with the root's and `t.`'s keys cached. Each is
/// asked through a group of two members at the same fake upstream ([`members_of`]), so its count is
/// the first validation's questions and those of the retry through the second member (ADR-201),
/// which finds it bogus too: `bad. A` 2 + 2. The retry's own validation cache and question cache
/// (ADR-217) start cold (its keys are asked for again), and its unsigned-zone proof and link walk
/// keep memories of failures apart from the first validation's. ADR-217: `forged.s.t. A` 22 → 15,
/// the questions each validation repeats (a link's keys, the proof's DS) being kept within it.
#[rustfmt::skip]
static BOGUS_SHAPES: [Shape; 2] = [
    //    label              asked first  question                  verdict         questions
    shape("bogus-signature", COLD,        ("bad", rtype::A),        Verdict::Bogus, 4),
    shape("bogus-cname",     TLD_KEYS,    ("forged.s.t", rtype::A), Verdict::Bogus, 15),
];

/// REQ: DNS-011 (ADR-201) — the members of the group a shape is asked through: two for a bogus
/// answer, which is validated once more through the second, one for every other shape (a group of
/// one asks nothing again).
fn members_of(s: &Shape) -> usize {
    if s.verdict == Verdict::Bogus { 2 } else { 1 }
}

/// [`setup_zone`] with an anchor, for a group of `n` members at the same fake upstream (as
/// [`slow_to_hedge`] builds them when there are several).
async fn setup_members(
    z: Arc<Zone>,
    n: usize,
) -> (
    Validator,
    Arc<Group>,
    Arc<AtomicUsize>,
    Arc<Stats>,
    tempfile::TempDir,
) {
    if n == 1 {
        return setup_zone(true, z).await;
    }
    let asked = Arc::new(AtomicUsize::new(0));
    let addr = serve(Arc::clone(&z), Arc::clone(&asked)).await;
    let (v, stats, dir) = validator_of(&z);
    (
        v,
        group_at(&vec![addr; n], Strategy::Failover),
        asked,
        stats,
        dir,
    )
}

/// Every shape, in the order of the tables above.
/// Every table must be chained here: the timing bench never times a table left out.
fn shapes() -> impl Iterator<Item = &'static Shape> {
    SECURE_SHAPES
        .iter()
        .chain(&INSECURE_SHAPES)
        .chain(&DENIAL_SHAPES)
        .chain(&CNAME_SHAPES)
        .chain(&BOGUS_SHAPES)
}

/// Asks `s`'s questions before it of `v` through `g`.
async fn warm_up(v: &Validator, g: &Arc<Group>, s: &Shape, budget: Duration) {
    for &(name, qtype) in s.before {
        let r = v
            .resolve(g, question(name, qtype), budget, true, false)
            .await;
        assert!(r.is_ok(), "{}: {name} {qtype} first: {r:?}", s.label);
    }
    // A question of a plan still out ends before the count that follows starts (nothing the
    // warm-up asked is in the sample).
    assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
}

/// The question budget of `shapes`, each on a fresh validator and fake upstream (through the
/// members [`members_of`] gives): the verdict and the upstream questions of each, printed and
/// compared as a whole, so that a failure shows every row. No timing.
async fn check_question_budget(shapes: &[Shape]) {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for s in shapes {
        let (v, g, asked, _, _dir) = setup_members(Arc::clone(&z), members_of(s)).await;
        warm_up(&v, &g, s, budget).await;
        let before = asked.load(Ordering::Relaxed);
        let r = v
            .resolve(&g, question(s.name, s.qtype), budget, true, false)
            .await;
        // A question of the plan the library didn't ask ends on its own: wait for it before counting.
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        let questions = asked.load(Ordering::Relaxed) - before;
        let verdict = r.ok().map(|r| r.verdict);
        eprintln!(
            "{:<24} {questions:>3} questions  {verdict:?}  ({} {})",
            s.label,
            s.name,
            RecordType::from(s.qtype)
        );
        got.push((s.label, verdict, questions));
        want.push((s.label, Some(s.verdict), s.questions));
    }
    assert_eq!(got, want);
}

/// REQ: DNS-011, NFR-001 — the question budget of secure answers ([`SECURE_SHAPES`]): the upstream
/// questions one `Validator::resolve` asks for each. A change that asks more, or fewer, fails here:
/// the test prints the new numbers; take them into the table and say why in the change.
#[tokio::test]
async fn dns_011_offline_question_budget_secure_answers() {
    check_question_budget(&SECURE_SHAPES).await;
}

/// REQ: DNS-011, NFR-001 — the question budget of insecure answers under a signed top-level domain
/// ([`INSECURE_SHAPES`]), as above.
#[tokio::test]
async fn dns_011_offline_question_budget_insecure_under_a_signed_tld() {
    check_question_budget(&INSECURE_SHAPES).await;
}

/// REQ: DNS-011, NFR-001 — the question budget of denials in unsigned zones, 2, 5 and 10 labels
/// deep ([`DENIAL_SHAPES`]), as above.
#[tokio::test]
async fn dns_011_offline_question_budget_unsigned_zone_denials() {
    check_question_budget(&DENIAL_SHAPES).await;
}

/// REQ: DNS-011, NFR-001 — the question budget of CNAME chains ([`CNAME_SHAPES`]: ADR-188's
/// link-by-link and chain-order cases), as above.
#[tokio::test]
async fn dns_011_offline_question_budget_cname_chains() {
    check_question_budget(&CNAME_SHAPES).await;
}

/// REQ: DNS-011, NFR-001 — the question budget of bogus answers ([`BOGUS_SHAPES`]), as above.
#[tokio::test]
async fn dns_011_offline_question_budget_bogus_answers() {
    check_question_budget(&BOGUS_SHAPES).await;
}

/// The validator questions `stats` counted so far, by [`QuestionKind::index`].
fn question_counts(stats: &Stats) -> [u64; 6] {
    QuestionKind::ALL.map(|k| stats.questions_of(k))
}

/// REQ: OBS-001, DNS-011 (ADR-216) — every validator question is counted by what it is for: for
/// every shape of the question budget, the questions counted by kind during its own question add
/// up to the upstream questions it asks. `insecure-tld-warm`'s split is pinned: its question; the
/// NS questions at the name and at each ancestor down from it until `v.t.`, which has NS; and
/// `v.t.`'s DS. (`t.`'s key, which that DS denial's two signed record sets need, is the warm-up's,
/// kept in the question cache since ADR-217: two DNSKEY questions before.)
#[tokio::test]
async fn obs_001_offline_validation_counts_its_questions_by_type() {
    let budget = Duration::from_secs(5);
    let z = Arc::new(zone());
    let (mut wrong, mut split) = (Vec::new(), None);
    for s in shapes() {
        let (v, g, asked, stats, _dir) = setup_members(Arc::clone(&z), members_of(s)).await;
        warm_up(&v, &g, s, budget).await;
        let (before, counted) = (asked.load(Ordering::Relaxed), question_counts(&stats));
        let _ = v
            .resolve(&g, question(s.name, s.qtype), budget, true, false)
            .await;
        // A question of the plan the library didn't ask ends on its own: wait for it before counting.
        assert!(v.wait_prefetch_idle(Duration::from_secs(5)).await);
        let questions = asked.load(Ordering::Relaxed) - before;
        let now = question_counts(&stats);
        let by_kind: Vec<u64> = now.iter().zip(counted).map(|(n, c)| n - c).collect();
        let sum: u64 = by_kind.iter().sum();
        eprintln!("{:<24} {questions:>3} asked  by kind {by_kind:?}", s.label);
        if usize::try_from(sum).unwrap() != questions {
            wrong.push((s.label, questions, by_kind.clone()));
        }
        if s.label == "insecure-tld-warm" {
            split = Some(by_kind);
        }
    }
    assert!(
        wrong.is_empty(),
        "shapes whose counts by kind don't add up to the questions asked (label, asked, by kind \
         question/ns/ds/dnskey/soa/other): {wrong:?}"
    );
    assert_eq!(
        split,
        Some(vec![1, 3, 1, 0, 0, 0]),
        "insecure-tld-warm by kind: question, ns, ds, dnskey, soa, other"
    );
}

/// REQ: OBS-001 (ADR-216) — a question that gets no answer in time is still counted as the
/// validation's own question, and the unsigned-zone proof that runs then as its SOA and DS lookups
/// (with the keys their proof needs), although no answer had come when they were made (ADR-202's
/// slot is empty then too). `old.u.t. A`'s answer is held back past the lookup's share of the
/// validation's deadline (one and a half query budgets of two). The group's validating handle was
/// made by a first validation with a longer budget (a handle keeps the budget it was made with), so
/// the group still waits for that answer when the lookup gives up, and the proof of `u.t.` runs in
/// what is left of the deadline.
#[tokio::test]
async fn obs_001_offline_a_question_without_an_answer_is_told_from_its_proofs() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let held: Lag = Arc::new(|m: &Message| {
        let a = m
            .queries
            .first()
            .is_some_and(|q| q.query_type() == RecordType::A);
        if a && asks_for(m, "old.u.t.") {
            3_000
        } else {
            0
        }
    });
    let relay = member_lagged(server, as_served(), held).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[relay.addr], Strategy::Failover);
    // Made with a 5 s budget: the handle's lookups wait up to 5 s.
    warm_tld(&v, &g).await;
    let (counted, before) = (question_counts(&stats), asked(&relay));
    let r = v
        .resolve(
            &g,
            question("old.u.t", rtype::A),
            Duration::from_secs(1),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.bytes.is_empty()),
        (Verdict::Insecure, true),
        "the lookup gave up, and the proof found u.t. unsigned (fetched without validation)"
    );
    let by_kind: Vec<u64> = question_counts(&stats)
        .iter()
        .zip(counted)
        .map(|(n, c)| n - c)
        .collect();
    let sum: u64 = by_kind.iter().sum();
    assert_eq!(
        usize::try_from(sum).unwrap(),
        asked(&relay) - before,
        "every question counted once: {by_kind:?}"
    );
    let [question, ns, ds, _, soa, other] = by_kind[..] else {
        panic!("six kinds: {by_kind:?}");
    };
    assert_eq!(
        (question, ns, ds, soa, other),
        (1, 0, 1, 1, 0),
        "the question it never got, then the proof's SOA and DS: {by_kind:?}"
    );
    // The keys of t. that the DS denial needs: asked, or (ADR-217) the answer the first validation
    // kept.
    let keys =
        by_kind[QuestionKind::Dnskey.index()] + stats.question_cache_of(QuestionKind::Dnskey, true);
    assert!(keys > 0, "the keys of t. for the DS denial: {by_kind:?}");
}

// REQ: DNS-011, NFR-001, NFR-004 (ADR-217) — the validator's question cache: the group's answers to
// the validator's own NS, DS, DNSKEY and SOA questions, kept for their TTL (15 minutes at most),
// never for the validation's own question, dropped when a validation that used them ends in doubt,
// and apart for a bogus answer's second validation.

/// The questions a [`recorder`] got: each name and type, in order.
type Seen = Arc<std::sync::Mutex<Vec<(Name, RecordType)>>>;

/// A relay in front of `to` that passes every answer on as the server gives it, and records each
/// question it answered.
async fn recorder(to: std::net::SocketAddr, edit: Edit) -> (Member, Seen) {
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let lag: Lag = Arc::new(move |m: &Message| {
        if let Some(q) = m.queries.first() {
            log.lock().unwrap().push((q.name().clone(), q.query_type()));
        }
        0
    });
    (member_lagged(to, edit, lag).await, seen)
}

/// How many of `seen`'s questions from the `from`-th on were `name` `rtype`.
fn seen_from(seen: &Seen, from: usize, name: &str, rtype: RecordType) -> usize {
    seen.lock().unwrap()[from..]
        .iter()
        .filter(|(n_, t)| *n_ == n(name) && *t == rtype)
        .count()
}

/// The questions `seen` holds so far.
fn seen_len(seen: &Seen) -> usize {
    seen.lock().unwrap().len()
}

/// A fresh validator and a group of one member, a [`recorder`] in front of a fresh fake upstream
/// that leaves its answers as `edit` does, with the keys of the root and `t.` validated through it
/// (as [`warm_tld`]): the validator, its counters, the anchors' directory, the group and what the
/// recorder saw.
async fn recorded(edit: Edit) -> (Validator, Arc<Stats>, tempfile::TempDir, Arc<Group>, Seen) {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let (m, seen) = recorder(server, edit).await;
    let (v, stats, dir) = validator_of(&z);
    let g = group_at(&[m.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    (v, stats, dir, g, seen)
}

/// `name` `qtype`'s verdict through `g`.
async fn verdict_of(v: &Validator, g: &Arc<Group>, name: &str, qtype: u16) -> Verdict {
    v.resolve(
        g,
        question(name, qtype),
        Duration::from_secs(5),
        true,
        false,
    )
    .await
    .unwrap()
    .verdict
}

/// REQ: DNS-011, NFR-001 (ADR-217) — a second name in a zone asks again none of the validator's
/// questions the first one asked: after `x.l.v.t. A`, `edge.v.t. A` asks the NS question at its own
/// name, and not `v.t.`'s NS or DS (nor `t.`'s key for that DS denial); same verdicts.
#[tokio::test]
async fn dns_011_offline_validator_questions_are_asked_once_per_ttl() {
    let (v, stats, _dir, g, seen) = recorded(as_served()).await;
    assert_eq!(
        verdict_of(&v, &g, "x.l.v.t", rtype::A).await,
        Verdict::Insecure
    );
    let mark = seen_len(&seen);
    assert_eq!(
        verdict_of(&v, &g, "edge.v.t", rtype::A).await,
        Verdict::Insecure
    );
    let asked = [
        ("edge.v.t.", RecordType::NS),
        ("v.t.", RecordType::NS),
        ("v.t.", RecordType::DS),
        ("t.", RecordType::DNSKEY),
    ]
    .map(|(name, t)| seen_from(&seen, mark, name, t));
    assert_eq!(
        asked,
        [1, 0, 0, 0],
        "the second name: its own NS question only; v.t.'s NS and DS (and t.'s keys) were kept: {:?}",
        &seen.lock().unwrap()[mark..]
    );
    assert!(stats.question_cache_of(QuestionKind::Ns, true) > 0);
    assert!(stats.question_cache_of(QuestionKind::Ds, true) > 0);
}

/// REQ: DNS-011 (ADR-217) — a client's own NS, DS, DNSKEY or SOA question always goes to the
/// upstream group, also while the question cache holds that question's answer from an earlier
/// validation's proof; so the member that answered it is the one the validation names (ADR-201).
#[tokio::test]
async fn dns_011_offline_question_cache_never_answers_the_validations_question() {
    let (v, _stats, _dir, g, seen) = recorded(as_served()).await;
    // Kept: t.'s key (from the warm-up), v.t.'s NS and DS and t.'s SOA... (from this proof).
    assert_eq!(
        verdict_of(&v, &g, "x.l.v.t", rtype::A).await,
        Verdict::Insecure
    );
    for (name, qtype, rt) in [
        ("t", rtype::DNSKEY, RecordType::DNSKEY),
        ("v.t", rtype::NS, RecordType::NS),
        ("v.t", rtype::DS, RecordType::DS),
    ] {
        let mark = seen_len(&seen);
        let r = v
            .resolve(
                &g,
                question(name, qtype),
                Duration::from_secs(5),
                true,
                false,
            )
            .await
            .unwrap();
        assert!(
            seen_from(&seen, mark, &format!("{name}."), rt) >= 1,
            "{name} {rt}: the client's question went upstream: {:?}",
            &seen.lock().unwrap()[mark..]
        );
        assert_eq!(
            r.upstream_id, 1,
            "{name} {rt}: named by the member that answered it"
        );
    }
}

/// The first answer to `s.t. DNSKEY` replaced by a key of another signer (unsigned, not the one the
/// DS names): any record set `s.t.` signs is bogus with it. Every later answer as the server gives
/// it.
fn forges_the_zone_key_once() -> Edit {
    let (_, wrong) = zone_signer(&n("s.t."));
    let done = Arc::new(AtomicBool::new(false));
    Arc::new(move |m: &mut Message| {
        let key = m
            .queries
            .first()
            .is_some_and(|q| *q.name() == n("s.t.") && q.query_type() == RecordType::DNSKEY);
        if key && !done.swap(true, Ordering::Relaxed) {
            let data = RData::DNSSEC(DNSSECRData::DNSKEY(wrong.clone()));
            m.answers = vec![Record::from_rdata(n("s.t."), 3600, data)];
        }
        true
    })
}

/// REQ: DNS-011 (ADR-217) — a forged answer in the question cache isn't served again once a
/// validation used it and ended bogus: the first answer to `s.t.`'s key is forged (and kept), so
/// `www.s.t. A` is bogus; that validation drops what it used, so `own.w.s.t. A`, signed by the same
/// zone, asks for the key again, gets the real one, and is secure. (With the forged key still kept
/// it would be bogus too.)
#[tokio::test]
async fn dns_011_offline_a_bogus_validation_drops_the_questions_it_used() {
    let (v, _stats, _dir, g, seen) = recorded(forges_the_zone_key_once()).await;
    assert_eq!(
        verdict_of(&v, &g, "www.s.t", rtype::A).await,
        Verdict::Bogus,
        "signed by a key the DS doesn't name"
    );
    let mark = seen_len(&seen);
    assert_eq!(
        verdict_of(&v, &g, "own.w.s.t", rtype::A).await,
        Verdict::Secure,
        "the forged key was dropped, and the real one fetched"
    );
    assert_eq!(seen_from(&seen, mark, "s.t.", RecordType::DNSKEY), 1);
}

/// REQ: DNS-011, NFR-004 (ADR-217) — bogus stays bogus with the question cache cold and warm:
/// `bad.` (a forged signature in the root) and `forged.s.t.` (a forged CNAME signature in `s.t.`),
/// through a group of two members (so each is validated once more through the other, ADR-201),
/// on a fresh validator, and again after the keys of the root, `t.` and `s.t.` and other names'
/// proofs are kept; and asked twice.
#[tokio::test]
async fn dns_011_offline_bogus_stays_bogus_with_a_warm_question_cache() {
    let z = Arc::new(zone());
    let budget = Duration::from_secs(5);
    for warm in [false, true] {
        let (v, g, _, _, _dir) = setup_members(Arc::clone(&z), 2).await;
        if warm {
            for (name, qtype) in [
                ("a", rtype::A),
                ("x.t", rtype::A),
                ("www.s.t", rtype::A),
                ("alias.s.t", rtype::A),
                ("x.l.v.t", rtype::A),
            ] {
                let r = v
                    .resolve(&g, question(name, qtype), budget, true, false)
                    .await;
                assert!(
                    r.is_ok_and(|r| matches!(r.verdict, Verdict::Secure | Verdict::Insecure)),
                    "{name}"
                );
            }
            assert!(v.question_cache_entries() > 0, "the question cache is warm");
        }
        for name in ["bad", "forged.s.t", "bad", "forged.s.t"] {
            let r = v
                .resolve(&g, question(name, rtype::A), budget, true, false)
                .await
                .unwrap();
            assert_eq!(r.verdict, Verdict::Bogus, "{name}, warm: {warm}");
        }
    }
}

/// REQ: DNS-011, UPS-006 (ADR-217, ADR-201) — a bogus answer's second validation never reads what
/// the group's question cache kept: `s.t.`'s key, kept by `own.w.s.t. A` through the first member,
/// is asked of the second member again when `www.s.t. A` (stripped of its signature by the first
/// member, so bogus) is validated once more through it, and served secure from there.
#[tokio::test]
async fn dns_011_offline_retry_never_reads_the_groups_question_cache() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let first = member(server, strips_www(), 0).await;
    let (second, seen) = recorder(server, as_served()).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    assert_eq!(
        verdict_of(&v, &g, "own.w.s.t", rtype::A).await,
        Verdict::Secure
    );
    assert_eq!(seen_len(&seen), 0, "the second member wasn't asked yet");
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from, retries(&stats)),
        (Verdict::Secure, 2, 1, [1, 0, 0]),
        "bogus at the first member, served secure from the second"
    );
    assert_eq!(
        seen_from(&seen, 0, "s.t.", RecordType::DNSKEY),
        1,
        "the second validation asked for s.t.'s key itself: {:?}",
        seen.lock().unwrap()
    );
}

/// REQ: DNS-011, NFR-004 (ADR-217) — validations running at once share their questions: the A,
/// AAAA and HTTPS questions of one name in `v.t.`, asked together, ask `edge.v.t.`'s NS, `v.t.`'s
/// NS and `v.t.`'s DS once each (three times each without the question cache), with the same
/// verdicts.
#[tokio::test]
async fn dns_011_offline_concurrent_validations_share_their_questions() {
    let (v, _stats, _dir, g, seen) = recorded(as_served()).await;
    let mark = seen_len(&seen);
    let (a, aaaa, https) = tokio::join!(
        verdict_of(&v, &g, "edge.v.t", rtype::A),
        verdict_of(&v, &g, "edge.v.t", rtype::AAAA),
        verdict_of(&v, &g, "edge.v.t", rtype::HTTPS),
    );
    assert_eq!([a, aaaa, https], [Verdict::Insecure; 3]);
    let asked = [
        ("edge.v.t.", RecordType::NS),
        ("v.t.", RecordType::NS),
        ("v.t.", RecordType::DS),
    ]
    .map(|(name, t)| seen_from(&seen, mark, name, t));
    assert_eq!(
        asked,
        [1, 1, 1],
        "each once: {:?}",
        &seen.lock().unwrap()[mark..]
    );
}

/// REQ: DNS-011, NFR-004 (ADR-217, ADR-098) — a lookup that runs out of time takes the questions
/// it was asking with it, so the unsigned-zone proof that runs then asks them itself: the first
/// answer to `v.t.`'s DS is held back 3 s, so `x.l.v.t. A`'s lookup (whose library walk asks that
/// DS) runs out of its share of the deadline; the proof asks `v.t.`'s SOA and DS again, gets them
/// at once, and proves the zone unsigned: insecure, fetched without validation, and remembered (the
/// next name there asks nothing). The group's handle was made with a 5 s budget, so the held
/// question is still being asked when the lookup gives up.
#[tokio::test]
async fn dns_011_offline_a_timed_out_lookup_does_not_hold_up_its_rescue() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let held = Arc::new(AtomicBool::new(false));
    let first_ds: Lag = Arc::new(move |m: &Message| {
        let ds = m
            .queries
            .first()
            .is_some_and(|q| q.query_type() == RecordType::DS);
        if ds && asks_for(m, "v.t.") && !held.swap(true, Ordering::Relaxed) {
            3_000
        } else {
            0
        }
    });
    let relay = member_lagged(server, as_served(), first_ds).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[relay.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    let r = v
        .resolve(
            &g,
            question("x.l.v.t", rtype::A),
            Duration::from_secs(1),
            true,
            false,
        )
        .await;
    assert!(
        matches!(&r, Ok(v) if v.verdict == Verdict::Insecure && v.bytes.is_empty()),
        "the proof found v.t. unsigned after the lookup gave up: {:?}",
        r.map(|v| v.verdict)
    );
    let before = asked(&relay);
    assert_eq!(
        verdict_of(&v, &g, "edge.v.t", rtype::A).await,
        Verdict::Insecure
    );
    assert_eq!(asked(&relay), before, "v.t. remembered: nothing asked");
}

/// REQ: DNS-011 (ADR-217, ADR-184) — a kept answer is used long after it was kept, with its TTLs
/// lowered: `s.t.`'s key set, kept by `www.s.t. A`, validates `own.w.s.t. A` 20 s later without
/// being asked again (secure); and `v.t.`'s DS denial, kept by `x.l.v.t. A` with the 60 s TTL of
/// `t.`'s denials here, proves `v.t.` unsigned for the zone's first denial 20 s later, remembered
/// only for what is left of those 60 s (40 s), not for 60 s more: 50 s after that, a name in `v.t.`
/// is validated again. The time passes on the test's clock of the question cache and the zone
/// memory (`age_kept_answers_and_zones`), so nothing sleeps; the validation library's own cache,
/// on the real clock, still holds the denial's first validation when the kept answer is used.
#[tokio::test]
async fn dns_011_offline_a_kept_answer_served_later_still_validates() {
    let z = Arc::new(zone_with(60));
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let (relay, seen) = recorder(server, as_served()).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[relay.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    assert_eq!(
        verdict_of(&v, &g, "www.s.t", rtype::A).await,
        Verdict::Secure
    );
    assert_eq!(
        verdict_of(&v, &g, "x.l.v.t", rtype::A).await,
        Verdict::Insecure
    );
    v.age_kept_answers_and_zones(Duration::from_secs(20));
    let mark = seen_len(&seen);
    assert_eq!(
        verdict_of(&v, &g, "own.w.s.t", rtype::A).await,
        Verdict::Secure
    );
    assert_eq!(
        verdict_of(&v, &g, "nope.nx.v.t", rtype::A).await,
        Verdict::Insecure
    );
    assert_eq!(
        [
            seen_from(&seen, mark, "s.t.", RecordType::DNSKEY),
            seen_from(&seen, mark, "v.t.", RecordType::DS),
        ],
        [0, 0],
        "s.t.'s key set and v.t.'s DS denial served from the question cache: {:?}",
        &seen.lock().unwrap()[mark..]
    );
    let under = v
        .resolve(
            &g,
            question("a.nope.nx.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert!(
        under.bytes.is_empty(),
        "v.t. remembered right after the proof"
    );
    v.age_kept_answers_and_zones(Duration::from_secs(50));
    let mark = seen_len(&seen);
    assert_eq!(
        verdict_of(&v, &g, "b.nope.nx.v.t", rtype::A).await,
        Verdict::Insecure
    );
    assert!(
        seen_len(&seen) > mark,
        "v.t. remembered no longer than its DS denial held: validated again"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-217) — a question that waited for the same question of another
/// validation, which then failed, asks with its whole budget: the group's handle was made with a
/// 1 s budget; `x.l.v.t. A`'s validation asks `v.t.`'s DS first, and gets SERVFAIL 800 ms later;
/// `edge.v.t. A`'s, started meanwhile, waited for that question, and then asks it itself, answered
/// 400 ms later: within its 1 s, so the validation library proves the answer insecure itself. The
/// unsigned-zone proof's slots are taken meanwhile, so that is the only way the answer can be
/// insecure: with only the 200 ms its wait left it, its question would fail too, and nothing would
/// show the answer insecure.
#[tokio::test]
async fn dns_011_offline_a_waiting_question_whose_leader_failed_asks_with_its_whole_budget() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let is_ds = |m: &Message| {
        asks_for(m, "v.t.")
            && m.queries
                .first()
                .is_some_and(|q| q.query_type() == RecordType::DS)
    };
    let held = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let asked_ds = Arc::new(tokio::sync::Notify::new());
    // When each answer to `v.t. DS` came back to the relay.
    let ds_at = Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
    let lag: Lag = {
        let (asked_ds, ds_at) = (Arc::clone(&asked_ds), Arc::clone(&ds_at));
        Arc::new(move |m: &Message| {
            if !is_ds(m) {
                return 0;
            }
            ds_at.lock().unwrap().push(std::time::Instant::now());
            if held.swap(true, Ordering::Relaxed) {
                400
            } else {
                asked_ds.notify_one();
                800
            }
        })
    };
    let servfail_once: Edit = Arc::new(move |m: &mut Message| {
        if is_ds(&*m) && !failed.swap(true, Ordering::Relaxed) {
            m.metadata.response_code = ResponseCode::ServFail;
            m.answers.clear();
            m.authorities.clear();
        }
        true
    });
    let relay = member_lagged(server, servfail_once, lag).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[relay.addr], Strategy::Failover);
    // The first question through the group makes its handle, with this question's budget.
    let r = v
        .resolve(
            &g,
            question("x.t", rtype::A),
            Duration::from_secs(1),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Secure, "x.t. A, signed");
    let budget = Duration::from_secs(5);
    let slots = v.hold_proof_slots(0);
    let (first, waiting) = tokio::join!(
        v.resolve(&g, question("x.l.v.t", rtype::A), budget, true, false),
        async {
            asked_ds.notified().await;
            v.resolve(&g, question("edge.v.t", rtype::A), budget, true, false)
                .await
        }
    );
    drop(slots);
    let at = ds_at.lock().unwrap().clone();
    let after: Vec<Duration> = at.iter().map(|t| t.duration_since(at[0])).collect();
    assert!(
        after
            .get(1)
            .is_some_and(|d| *d >= Duration::from_millis(700)),
        "the second validation waited for the first one's DS question: {after:?}"
    );
    assert!(
        matches!(&waiting, Ok(r) if r.verdict == Verdict::Insecure && !r.bytes.is_empty()),
        "proven insecure by the library, with its whole budget: {:?} (the first: {:?})",
        waiting.as_ref().map(|r| (r.verdict, r.bytes.len())),
        first.as_ref().map(|r| (r.verdict, r.bytes.len())),
    );
}

/// NFR-001 — `SplitMix64` (Vigna's mixer, public domain), the timing bench's seeded generator: the
/// harness needs no dependency for it.
#[derive(Clone, Copy, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// NFR-001 — how long the timing bench's relay holds back the answer to a question: one delay for
/// every question, or (`DNSSEC_BENCH_HOP_ZONES`, `v.t=300,t=12,.=12`) one per zone, as the servers
/// of different zones are different distances away: the entry of the longest zone the name lies in,
/// a DS question taking its parent's entry (the parent's servers answer it), and none: no delay.
#[derive(Debug, Default)]
struct Hops {
    uniform: AtomicU64,
    zones: Vec<(Name, u64)>,
}

impl Hops {
    /// The zones of `spec`: `zone=milliseconds`, separated by commas (a zone without its final dot
    /// gets one; `.` is the root).
    #[allow(clippy::panic)] // a mistyped setting stops the run
    fn parse_zones(spec: &str) -> Vec<(Name, u64)> {
        spec.split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(|part| {
                let (zone, ms) = part
                    .split_once('=')
                    .unwrap_or_else(|| panic!("a hop zone is zone=ms, not {part:?}"));
                let zone = zone.trim();
                let zone = if zone.ends_with('.') {
                    zone.to_owned()
                } else {
                    format!("{zone}.")
                };
                (n(&zone), ms.trim().parse().unwrap())
            })
            .collect()
    }

    /// Hops of `zones`; with none, every question takes what [`Self::uniform`] says.
    fn per_zone(zones: Vec<(Name, u64)>) -> Self {
        Self {
            uniform: AtomicU64::new(0),
            zones,
        }
    }

    /// Milliseconds the answer to `name` `qtype` is held back.
    fn ms_of(&self, name: &Name, qtype: RecordType) -> u64 {
        if self.zones.is_empty() {
            return self.uniform.load(Ordering::Relaxed);
        }
        let owner = if qtype == RecordType::DS {
            name.base_name()
        } else {
            name.clone()
        };
        self.zones
            .iter()
            .filter(|(zone, _)| zone.zone_of(&owner))
            .max_by_key(|(zone, _)| zone.num_labels())
            .map_or(0, |(_, ms)| *ms)
    }
}

/// NFR-001 — the timing bench's relay: what it holds answers back by ([`Hops`]), the answers it
/// drops (`DNSSEC_BENCH_DROP_PCT`, seeded: whether an answer is dropped depends on the seed, the
/// question and how many times it was asked, not on the order answers come in), and what it saw:
/// the packets it got, the most in flight at once, and the longest chain of dependent questions.
/// A question's depth is 1 and the largest depth among the answers already sent back when it
/// arrived: an upper bound on the questions in a chain that is exact when each question waits for
/// the one before and answers take long against the validator's own work (a hop of 15 ms does).
#[derive(Debug)]
struct Bench {
    hops: Hops,
    /// Whether answers are held back and dropped: off while a shape warms up.
    armed: AtomicBool,
    /// The share of answers dropped, in percent, and in hundredths of a percent.
    drop_pct: f64,
    drop_bp: u64,
    seed: u64,
    /// How many armed samples have started: each sample gets draws of its own, so that the samples
    /// of a run are not one pattern of drops repeated (the same seed and the same sample number
    /// drop the same answers, in two binaries as in two runs).
    sample: AtomicU64,
    /// A sample's count of each question asked, so that a question asked again gets another draw.
    asked_before: std::sync::Mutex<std::collections::HashMap<(Vec<u8>, u16), u64>>,
    /// Add the packets a recursive upstream would send for an NS question (`model`).
    model: bool,
    packets: AtomicUsize,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    /// The largest depth among the answers sent back so far, and the largest depth of any question.
    answered_depth: AtomicUsize,
    depth: AtomicUsize,
    modelled: AtomicUsize,
}

/// The zones of the test root, for the recursive upstream model: an NS question for a name below
/// one of them is `1 +` its labels below the zone's apex packets (qname minimization, at most 10).
const MODEL_APEXES: [&str; 6] = [".", "t.", "s.t.", "v.t.", "u.t.", "u."];

impl Bench {
    fn new(hops: Hops, drop_pct: f64, seed: u64, model: bool) -> Arc<Self> {
        // Hundredths of a percent: a share is between 0 and 100, so nothing is lost but the
        // fraction below that.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let drop_bp = (drop_pct.clamp(0.0, 100.0) * 100.0).round() as u64;
        Arc::new(Self {
            hops,
            armed: AtomicBool::new(false),
            drop_pct,
            drop_bp,
            seed,
            sample: AtomicU64::new(0),
            asked_before: std::sync::Mutex::default(),
            model,
            packets: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            answered_depth: AtomicUsize::new(0),
            depth: AtomicUsize::new(0),
            modelled: AtomicUsize::new(0),
        })
    }

    /// Starts counting again from nothing (after a warm-up), with answers held back and dropped
    /// from now on when `armed`.
    fn start_sample(&self, armed: bool) {
        self.armed.store(armed, Ordering::Relaxed);
        if armed {
            self.sample.fetch_add(1, Ordering::Relaxed);
        }
        self.asked_before.lock().unwrap().clear();
        for c in [
            &self.packets,
            &self.in_flight,
            &self.peak,
            &self.answered_depth,
            &self.depth,
            &self.modelled,
        ] {
            c.store(0, Ordering::Relaxed);
        }
    }

    /// A question arrived (`wire`): its depth.
    fn arrived(&self, wire: &[u8]) -> u64 {
        self.packets.fetch_add(1, Ordering::Relaxed);
        let now = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak.fetch_max(now, Ordering::Relaxed);
        let depth = self.answered_depth.load(Ordering::Relaxed) + 1;
        self.depth.fetch_max(depth, Ordering::Relaxed);
        let packets = Message::from_vec(wire)
            .ok()
            .and_then(|m| m.queries.first().cloned())
            .filter(|q| self.model && q.query_type() == RecordType::NS)
            .map_or(1, |q| {
                let apex = MODEL_APEXES
                    .iter()
                    .map(|a| n(a))
                    .filter(|a| a.zone_of(q.name()))
                    .max_by_key(Name::num_labels)
                    .map_or(0, |a| a.iter().count());
                1 + q.name().iter().count().saturating_sub(apex).min(10)
            });
        self.modelled.fetch_add(packets, Ordering::Relaxed);
        u64::try_from(depth).unwrap()
    }

    /// The answer of the question that arrived with `depth` is sent back (`sent`) or dropped.
    fn left(&self, depth: u64, sent: bool) {
        let _ = self
            .in_flight
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                Some(c.saturating_sub(1))
            });
        if sent {
            self.answered_depth
                .fetch_max(usize::try_from(depth).unwrap(), Ordering::Relaxed);
        }
    }

    /// Milliseconds to hold back the answer `m` (0 while not armed).
    fn lag(&self, m: &Message) -> u64 {
        match m.queries.first() {
            Some(q) if self.armed.load(Ordering::Relaxed) => {
                self.hops.ms_of(q.name(), q.query_type())
            }
            _ => 0,
        }
    }

    /// Whether the answer `m` is passed on (false: dropped). The draw depends on the seed, the
    /// number of the sample, the question and how many times it was asked since the sample started.
    fn keeps(&self, m: &Message) -> bool {
        let Some(q) = m.queries.first() else {
            return true;
        };
        if self.drop_bp == 0 || !self.armed.load(Ordering::Relaxed) {
            return true;
        }
        let key = (
            q.name().to_ascii().to_ascii_lowercase().into_bytes(),
            u16::from(q.query_type()),
        );
        let nth = {
            let mut asked = self.asked_before.lock().unwrap();
            let c = asked.entry(key.clone()).or_insert(0);
            *c += 1;
            *c
        };
        let sample = self.sample.load(Ordering::Relaxed);
        let mut h = self.seed
            ^ nth.wrapping_mul(0xD6E8_FEB8_6659_FD93)
            ^ sample.wrapping_mul(0xA24B_AED4_963E_E407)
            ^ u64::from(key.1);
        for b in &key.0 {
            h = h.rotate_left(5) ^ u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01B3);
        }
        SplitMix64(h).draw() % 10_000 >= self.drop_bp
    }
}

/// Runs the future `make` builds on a runtime of its own, on a thread of its own, and waits for what
/// it comes to: what it spawns (a fake server, relays) ends with it and its sockets are closed, so a
/// test that runs thousands of validations (the generated faults) doesn't run out of file descriptors.
async fn apart<T, F, Fut>(make: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = T>,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _ = tx.send(rt.block_on(make()));
    });
    rx.await.unwrap()
}

/// NFR-001 — the fake root server behind a [`Bench`] relay, both on a thread and runtime of their
/// own, so that their work doesn't compete with the validator's for its thread (it is still part
/// of each round trip's time): the relay's address. Each answer is held back on its own, as a
/// network round trip, so questions asked at once are answered at once.
fn serve_apart(z: Arc<Zone>, bench: Arc<Bench>) -> std::net::SocketAddr {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let upstream = serve(z, Arc::new(AtomicUsize::new(0))).await;
            let (for_lag, for_edit) = (Arc::clone(&bench), Arc::clone(&bench));
            let (arrived, left) = (Arc::clone(&bench), Arc::clone(&bench));
            let m = member_watched(
                upstream,
                Arc::new(move |m: &mut Message| for_edit.keeps(m)),
                Arc::new(move |m: &Message| for_lag.lag(m)),
                Watch {
                    arrived: Some(Arc::new(move |wire: &[u8]| arrived.arrived(wire))),
                    left: Some(Arc::new(move |depth: u64, sent: bool| {
                        left.left(depth, sent);
                    })),
                },
            )
            .await;
            tx.send(m.addr).unwrap();
            std::future::pending::<()>().await;
        });
    });
    rx.recv().unwrap()
}

/// A fresh validator whose root anchor is the test root's key (in `anchors`), its counters, and a
/// group of one upstream at `addr`, as [`setup_zone`] builds them; or of `members` at `addr`, as
/// [`setup_members`] builds them.
fn connect(
    addr: std::net::SocketAddr,
    anchors: &std::path::Path,
    members: usize,
) -> (Validator, Arc<Group>, Arc<Stats>) {
    let stats = Arc::new(Stats::default());
    // `DNSSEC_BENCH_PREFETCH=0` times the validator with its prefetch off (the control of a run).
    let v = Validator::new(&[], Arc::clone(&stats))
        .with_anchors_file(anchors.to_str())
        .with_prefetch(prefetch_on() && bench_setting("DNSSEC_BENCH_PREFETCH", "1") != "0");
    if members > 1 {
        return (v, group_at(&vec![addr; members], Strategy::Failover), stats);
    }
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    let up = Upstream::build(
        1,
        "root",
        ep,
        &UpstreamOptions::default(),
        &TlsOptions::default(),
    )
    .unwrap();
    let group = Group::new("default", vec![Arc::new(up)], Strategy::Failover);
    (v, Arc::new(group), stats)
}

/// REQ: DNS-011 (ADR-230) — whether the validators of these tests prefetch: yes, unless
/// `WAYLINE_TEST_DNSSEC_PREFETCH=0` (CI runs the whole binary both ways: the verdicts and the
/// question budget are the same).
fn prefetch_on() -> bool {
    std::env::var("WAYLINE_TEST_DNSSEC_PREFETCH")
        .ok()
        .is_none_or(|v| v != "0")
}

/// A setting of the timing bench, from the environment, or `default`.
fn bench_setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

/// The `pct` percentile of `sorted` (nearest rank), in microseconds.
fn percentile_us(sorted: &[Duration], pct: usize) -> f64 {
    let rank = (sorted.len() * pct).div_ceil(100).clamp(1, sorted.len());
    sorted[rank - 1].as_secs_f64() * 1e6
}

/// `values` as the bench prints a count that may differ between samples: `lo`, or `lo-hi`.
fn spread(values: &mut [usize]) -> String {
    values.sort_unstable();
    let (lo, hi) = (values[0], values[values.len() - 1]);
    if lo == hi {
        lo.to_string()
    } else {
        format!("{lo}-{hi}")
    }
}

/// The questions `stats` counted so far, of every kind.
fn questions_total(stats: &Stats) -> usize {
    usize::try_from(question_counts(stats).iter().sum::<u64>()).unwrap()
}

/// The prefetch's asked, used, skipped and late questions, over its types.
fn prefetch_totals(stats: &Stats) -> [u64; 4] {
    PrefetchResult::ALL.map(|r| {
        PrefetchType::ALL
            .iter()
            .map(|t| stats.prefetch_of(*t, r))
            .sum::<u64>()
    })
}

/// The process's resident set, in KiB (`/proc/self/status`; 0 where there is none).
fn rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next().and_then(|k| k.parse().ok()))
        })
        .unwrap_or(0)
}

/// What the timing bench's runs share: the settings from the environment, the fake upstream behind
/// its relay, and the anchors' file.
struct BenchEnv {
    bench: Arc<Bench>,
    addr: std::net::SocketAddr,
    anchors: std::path::PathBuf,
    /// The delays to run, in turn (uniform delays); with `DNSSEC_BENCH_HOP_ZONES`, one run.
    hops: Vec<u64>,
    zones: String,
    loss: bool,
    _dir: tempfile::TempDir,
}

impl BenchEnv {
    fn from_env() -> Self {
        let zones = bench_setting("DNSSEC_BENCH_HOP_ZONES", "");
        let hops: Vec<u64> = if zones.is_empty() {
            bench_setting("DNSSEC_BENCH_HOPS_MS", "0,5,20")
                .split(',')
                .map(|h| h.trim().parse().unwrap())
                .collect()
        } else {
            vec![0]
        };
        let drop_pct: f64 = bench_setting("DNSSEC_BENCH_DROP_PCT", "0").parse().unwrap();
        let seed: u64 = bench_setting("DNSSEC_BENCH_SEED", "1").parse().unwrap();
        let model = bench_setting("DNSSEC_BENCH_RECURSOR_MODEL", "0") == "1";
        let z = Arc::new(zone());
        let bench = Bench::new(
            Hops::per_zone(Hops::parse_zones(&zones)),
            drop_pct,
            seed,
            model,
        );
        let addr = serve_apart(Arc::clone(&z), Arc::clone(&bench));
        let dir = tempfile::tempdir().unwrap();
        let anchors = dir.path().join("root.key");
        std::fs::write(
            &anchors,
            format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
        )
        .unwrap();
        Self {
            bench,
            addr,
            anchors,
            hops,
            zones,
            loss: drop_pct > 0.0,
            _dir: dir,
        }
    }

    /// What a run is called in the rows: its uniform delay, or the zones' delays.
    fn run_label(&self, ms: u64) -> String {
        if self.zones.is_empty() {
            format!("hop {ms:>2} ms")
        } else {
            format!("zones {}", self.zones)
        }
    }

    /// Which binary and build made the numbers, and the settings, on stdout with them (a debug
    /// binary, or the wrong copy, would otherwise show only in the magnitudes).
    #[allow(clippy::print_stdout)] // the bench prints its rows
    fn print_header(&self, what: &str, extra: &str) {
        let exe = std::env::current_exe()
            .map_or_else(|e| format!("unknown ({e})"), |p| p.display().to_string());
        let build = if cfg!(debug_assertions) {
            "debug assertions on"
        } else {
            "optimized, no debug assertions"
        };
        println!("dnssec {what}: {exe} ({build})");
        let delays = if self.zones.is_empty() {
            format!("delays {:?} ms per upstream question", self.hops)
        } else {
            format!("delays by zone {}", self.zones)
        };
        println!(
            "{extra}query budget {:?}, {delays}, loss {} %",
            wayline_upstream::DEFAULT_BUDGET,
            self.bench.drop_pct
        );
        if self.loss {
            println!(
                "loss run: answers are dropped from the seed on (DNSSEC_BENCH_SEED), so the verdicts and \
                 question counts are not checked: `failed` counts what didn't end as the budget says"
            );
        }
    }
}

/// REQ: NFR-001, DNS-011 — the timing bench of validated misses (`bench/run.sh dnssec`, see
/// `bench/README.md`): each shape of the question budget, `DNSSEC_BENCH_SAMPLES` times (50) after one
/// untimed sample, each time on a fresh validator and upstream group, with each upstream answer held
/// back by each delay of `DNSSEC_BENCH_HOPS_MS` in turn (0, 5 and 20 ms), every answer on its own as
/// a round trip, or by zone (`DNSSEC_BENCH_HOP_ZONES`, `v.t=300,t=12,.=12`); prints the binary and
/// its build, then the p50, p90 and p99 of each shape at each delay, with the validator's questions,
/// the packets the relay saw, the most in flight at once, the longest chain of dependent questions
/// and the samples that didn't end as the budget says. Only the shape's own question is timed and
/// delayed (what it asks first is answered at once), with the default query budget. The fake
/// upstream runs on a thread of its own. `DNSSEC_BENCH_ONLY` keeps the shapes whose label holds it,
/// and one must. `DNSSEC_BENCH_DROP_PCT` drops that share of the answers, seeded by
/// `DNSSEC_BENCH_SEED` (1), and `DNSSEC_BENCH_RECURSOR_MODEL=1` adds the packets a recursive
/// upstream would send for each NS question (`model`). After printing the rows, it checks every
/// sample's verdict and the packets against the budget (a count that changes with a delay is a
/// finding), never the times, and not at all in a run with loss.
#[tokio::test]
#[ignore = "timing: run by bench/run.sh dnssec"]
async fn dns_011_offline_validated_miss_timing() {
    let samples: usize = bench_setting("DNSSEC_BENCH_SAMPLES", "50")
        .parse::<usize>()
        .unwrap()
        .max(1);
    let only = bench_setting("DNSSEC_BENCH_ONLY", "");
    // A run that times nothing must not pass (a mistyped filter).
    let chosen: Vec<&Shape> = shapes()
        .filter(|s| s.label.contains(only.as_str()))
        .collect();
    assert!(
        !chosen.is_empty(),
        "no row to time: no shape matched DNSSEC_BENCH_ONLY={only:?}"
    );
    let budget = wayline_upstream::DEFAULT_BUDGET;
    let env = BenchEnv::from_env();
    let bench = &env.bench;
    env.print_header(
        "validated misses",
        &format!("{samples} timed samples per shape and delay after 1 untimed, "),
    );
    let (mut off, mut miscounted) = (Vec::new(), Vec::new());
    for &ms in &env.hops {
        for &s in &chosen {
            let (mut took, mut questions, mut packets) = (Vec::new(), Vec::new(), Vec::new());
            let (mut peak, mut depth, mut model) = (Vec::new(), Vec::new(), Vec::new());
            // The last sample's asked, used, skipped and late of the plan, over its types.
            let mut prefetch = [0u64; 4];
            let mut other = 0;
            // The first sample isn't timed: a one-time cost in the process (lazy setup, cold
            // caches) is not one of the samples. Its verdict and count are checked like the rest.
            for i in 0..=samples {
                let (v, g, stats) = connect(env.addr, &env.anchors, members_of(s));
                bench.start_sample(false);
                warm_up(&v, &g, s, budget).await;
                bench.hops.uniform.store(ms, Ordering::Relaxed);
                bench.start_sample(true);
                let counted = questions_total(&stats);
                let t0 = std::time::Instant::now();
                let r = v
                    .resolve(&g, question(s.name, s.qtype), budget, true, false)
                    .await;
                if i > 0 {
                    took.push(t0.elapsed());
                }
                // Questions of the plan still out are counted once they end (never in the time).
                let _ = v.wait_prefetch_idle(Duration::from_secs(2)).await;
                questions.push(questions_total(&stats) - counted);
                prefetch = prefetch_totals(&stats);
                packets.push(bench.packets.load(Ordering::Relaxed));
                peak.push(bench.peak.load(Ordering::Relaxed));
                depth.push(bench.depth.load(Ordering::Relaxed));
                model.push(bench.modelled.load(Ordering::Relaxed));
                bench.armed.store(false, Ordering::Relaxed);
                if r.ok().map(|r| r.verdict) != Some(s.verdict) {
                    other += 1;
                }
            }
            took.sort();
            let counted = spread(&mut packets.clone());
            let mut notes = Vec::new();
            if !env.loss && packets.iter().any(|&p| p != s.questions) {
                notes.push(format!("(budget {})", s.questions));
                miscounted.push(format!(
                    "{} at {}: {counted} questions, budget {}",
                    s.label,
                    env.run_label(ms),
                    s.questions
                ));
            }
            if other > 0 && !env.loss {
                notes.push(format!(
                    "({other} with another verdict than {:?})",
                    s.verdict
                ));
                off.push(format!(
                    "{} at {}: {other} of {}",
                    s.label,
                    env.run_label(ms),
                    samples + 1
                ));
            }
            let note = if notes.is_empty() {
                String::new()
            } else {
                format!("  {}", notes.join("  "))
            };
            let modelled = if bench_setting("DNSSEC_BENCH_RECURSOR_MODEL", "0") == "1" {
                format!("  model {}", spread(&mut model))
            } else {
                String::new()
            };
            println!(
                "{:<24} {}: {:>4} samples  {:>5} questions  {counted:>5} packets  peak {}  depth {}  \
                 failed {other} of {}  prefetch {}/{}/{}/{}{modelled}  p50 {:.1} µs  p90 {:.1} µs  p99 {:.1} µs{note}",
                s.label,
                env.run_label(ms),
                took.len(),
                spread(&mut questions),
                spread(&mut peak),
                spread(&mut depth),
                samples + 1,
                prefetch[0],
                prefetch[1],
                prefetch[2],
                prefetch[3],
                percentile_us(&took, 50),
                percentile_us(&took, 90),
                percentile_us(&took, 99),
            );
        }
    }
    assert!(
        off.is_empty() && miscounted.is_empty(),
        "rows that differ from the question budget: verdicts {off:?}, question counts {miscounted:?}"
    );
}

/// REQ: NFR-001, DNS-011 — the burst row of the timing bench (`DNSSEC_BENCH_BURST` names asked at
/// once, 100): `nNNN.nx.v.t. A`, distinct names in the unsigned zone `v.t.`, all asked at once of
/// one cold validator whose `t.` keys are cached, at each delay of `DNSSEC_BENCH_HOPS_MS` (or by
/// zone, as the timing bench). Prints, per delay, the wall time and the p50 and p99 of one
/// validation, the validator's questions, the plans started and the keys skipped (`-` until the
/// plan counts them), the packets and most in flight at the relay, and the process's resident set
/// before and after. Nothing is checked but that every name ends insecure.
#[tokio::test]
#[ignore = "timing: run by bench/run.sh dnssec"]
async fn dns_011_offline_validated_burst_timing() {
    let burst: usize = bench_setting("DNSSEC_BENCH_BURST", "100")
        .parse::<usize>()
        .unwrap()
        .max(1);
    let budget = wayline_upstream::DEFAULT_BUDGET;
    let env = BenchEnv::from_env();
    let bench = &env.bench;
    env.print_header("burst", &format!("{burst} distinct names at once, "));
    let mut wrong = Vec::new();
    for &ms in &env.hops {
        let (v, g, stats) = connect(env.addr, &env.anchors, 1);
        bench.start_sample(false);
        warm_tld(&v, &g).await;
        bench.hops.uniform.store(ms, Ordering::Relaxed);
        bench.start_sample(true);
        let (rss_before, counted) = (rss_kib(), questions_total(&stats));
        let t0 = std::time::Instant::now();
        let mut done = futures_util::future::join_all((0..burst).map(|i| {
            let (v, g) = (&v, &g);
            async move {
                let started = std::time::Instant::now();
                let r = v
                    .resolve(
                        g,
                        question(&format!("n{i:03}.nx.v.t"), rtype::A),
                        budget,
                        true,
                        false,
                    )
                    .await;
                (started.elapsed(), r.ok().map(|r| r.verdict))
            }
        }))
        .await;
        let wall = t0.elapsed();
        let _ = v.wait_prefetch_idle(Duration::from_secs(5)).await;
        bench.armed.store(false, Ordering::Relaxed);
        let failed = done
            .iter()
            .filter(|(_, verdict)| *verdict != Some(Verdict::Insecure))
            .count();
        if failed > 0 && !env.loss {
            wrong.push(format!(
                "{} {}: {failed} of {burst} not insecure",
                env.run_label(ms),
                burst
            ));
        }
        let mut took: Vec<Duration> = done.drain(..).map(|(t, _)| t).collect();
        took.sort();
        println!(
            "burst {burst:>5} {}: wall {:.1} ms  p50 {:.1} ms  p99 {:.1} ms  failed {failed}  \
             questions {}  plans {}  skipped {}  packets {}  peak {}  RSS {} -> {} KiB",
            env.run_label(ms),
            wall.as_secs_f64() * 1e3,
            percentile_us(&took, 50) / 1e3,
            percentile_us(&took, 99) / 1e3,
            questions_total(&stats) - counted,
            stats.prefetch_plans.load(Ordering::Relaxed),
            prefetch_totals(&stats)[2],
            bench.packets.load(Ordering::Relaxed),
            bench.peak.load(Ordering::Relaxed),
            rss_before,
            rss_kib(),
        );
    }
    assert!(
        wrong.is_empty(),
        "names that didn't end insecure: {wrong:?}"
    );
}

/// REQ: OBS-001 (ADR-202) — the validation's own time starts when its
/// question's answer arrives, which `resolve_timed` says (within the call); a validation that asks
/// nothing, for a name under a zone proven unsigned, has no such time. `old.u.t. A` (whose answer
/// the validation library judges bogus) is validated, and its rescue proves `u.t.` unsigned; then
/// `www.u.t. A` asks nothing.
#[tokio::test]
async fn obs_001_offline_validation_time_starts_when_the_answer_arrives() {
    let (v, g, _asked, _stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let budget = Duration::from_secs(5);
    let before = std::time::Instant::now();
    let (r, at) = v
        .resolve_timed(&g, question("old.u.t", rtype::A), budget, true, false)
        .await;
    let after = std::time::Instant::now();
    assert_eq!(
        r.unwrap().verdict,
        Verdict::Insecure,
        "rescued: u.t. unsigned"
    );
    assert!(
        at.is_some_and(|at| at > before && at < after),
        "its answer arrived during the call: {at:?}"
    );
    let (r, at) = v
        .resolve_timed(&g, question("www.u.t", rtype::A), budget, true, false)
        .await;
    let r = r.unwrap();
    assert_eq!(
        (r.verdict, r.bytes.is_empty(), at),
        (Verdict::Insecure, true, None),
        "under the proven zone: nothing asked, no time"
    );
}

// REQ: DNS-011, UPS-006, OBS-019 (ADR-201) — a bogus answer is validated once more through another
// member of the group. Two members stand in front of the same fake root server, each through a
// relay of its own that counts the questions it gets and may change the answers it passes on.

/// What a member's relay does to an answer of the fake root server before it passes it on: changes
/// it in place, or, returning `false`, keeps it back.
type Edit = Arc<dyn Fn(&mut Message) -> bool + Send + Sync>;

/// Every answer as the server gives it.
fn as_served() -> Edit {
    Arc::new(|_: &mut Message| true)
}

/// The answer to `www.s.t. A` without its signature (as the stub of issue #107 strips it): bogus at
/// a validator. Every other answer as the server gives it.
fn strips_www() -> Edit {
    Arc::new(|m: &mut Message| {
        let www = m
            .queries
            .first()
            .is_some_and(|q| *q.name() == n("www.s.t.") && q.query_type() == RecordType::A);
        if www {
            m.answers.retain(|r| r.record_type() != RecordType::RRSIG);
        }
        true
    })
}

/// No signature in any answer, and no SOA record in the answer to an SOA question: nothing
/// validates through this member, and no zone is an apex there, so no unsigned-zone proof can pass
/// through it either.
fn breaks_everything() -> Edit {
    Arc::new(|m: &mut Message| {
        let soa = m
            .queries
            .first()
            .is_some_and(|q| q.query_type() == RecordType::SOA);
        m.answers.retain(|r| {
            r.record_type() != RecordType::RRSIG && !(soa && r.record_type() == RecordType::SOA)
        });
        m.authorities
            .retain(|r| r.record_type() != RecordType::RRSIG);
        m.additionals
            .retain(|r| r.record_type() != RecordType::RRSIG);
        true
    })
}

/// One member: its relay's address, and the questions the relay got.
struct Member {
    addr: std::net::SocketAddr,
    asked: Arc<AtomicUsize>,
}

/// A relay in front of `to`: counts each question, asks `to`, holds the answer back by `lag_ms`
/// (each answer on its own), and passes it on as `edit` leaves it.
async fn member(to: std::net::SocketAddr, edit: Edit, lag_ms: u64) -> Member {
    member_lagged(to, edit, Arc::new(move |_: &Message| lag_ms)).await
}

/// How long a member's relay holds back an answer (milliseconds), by the answer (and so its
/// question).
type Lag = Arc<dyn Fn(&Message) -> u64 + Send + Sync>;

/// [`member`], with the hold-back chosen per answer.
async fn member_lagged(to: std::net::SocketAddr, edit: Edit, lag: Lag) -> Member {
    member_watched(to, edit, lag, Watch::default()).await
}

/// What a [`Watch`] is told when a question arrives (its wire form): the ticket that goes with it.
type Arrived = Arc<dyn Fn(&[u8]) -> u64 + Send + Sync>;

/// NFR-001 — what a relay tells its owner of each round trip, besides `edit` and `lag`: a question
/// arrived (it returns the ticket that goes with it), and the answer to the question of a ticket was
/// passed on (`true`) or dropped (`false`: also when it never came).
#[derive(Default)]
struct Watch {
    arrived: Option<Arrived>,
    left: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
}

/// One round trip of a watched relay: tells how it ended, once.
struct Round {
    left: Option<Arc<dyn Fn(u64, bool) + Send + Sync>>,
    ticket: u64,
    passed: bool,
}

impl Round {
    /// The answer is passed on (told before it is sent, so that a question its receiver asks next
    /// sees it answered).
    fn pass(&mut self) {
        if !self.passed {
            self.passed = true;
            if let Some(f) = &self.left {
                f(self.ticket, true);
            }
        }
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        if !self.passed
            && let Some(f) = &self.left
        {
            f(self.ticket, false);
        }
    }
}

/// [`member_lagged`], telling `watch` of each round trip.
async fn member_watched(to: std::net::SocketAddr, edit: Edit, lag: Lag, watch: Watch) -> Member {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = front.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&asked);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((len, from)) = front.recv_from(&mut buf).await else {
                return;
            };
            seen.fetch_add(1, Ordering::Relaxed);
            let ticket = watch.arrived.as_ref().map_or(0, |f| f(&buf[..len]));
            let mut round = Round {
                left: watch.left.clone(),
                ticket,
                passed: false,
            };
            let (query, front, edit, lag) = (
                buf[..len].to_vec(),
                Arc::clone(&front),
                Arc::clone(&edit),
                Arc::clone(&lag),
            );
            tokio::spawn(async move {
                let back = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                back.send_to(&query, to).await.unwrap();
                let mut answer = vec![0u8; 65_535];
                let wait = Duration::from_secs(10);
                let Ok(Ok((len, _))) =
                    tokio::time::timeout(wait, back.recv_from(&mut answer)).await
                else {
                    return;
                };
                let Ok(mut m) = Message::from_vec(&answer[..len]) else {
                    return;
                };
                let lag_ms = lag(&m);
                if lag_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(lag_ms)).await;
                }
                if !edit(&mut m) {
                    return;
                }
                round.pass();
                let _ = front.send_to(&m.to_vec().unwrap(), from).await;
            });
        }
    });
    Member { addr, asked }
}

/// Questions `m` got so far.
fn asked(m: &Member) -> usize {
    m.asked.load(Ordering::Relaxed)
}

/// An upstream with ID `id` at `addr` whose latency average starts very high, so that a group
/// never hedges to the member after it while it answers in time: the hedge waits for the attempt
/// timeout (400 ms), and each answer lowers the average by a fifth, which keeps it there for about
/// 70 answers. With two members, which member a question reaches then doesn't depend on the
/// machine's speed.
fn slow_to_hedge(id: u16, addr: std::net::SocketAddr) -> Arc<Upstream> {
    slow_to_hedge_with(id, addr, &UpstreamOptions::default())
}

/// [`slow_to_hedge`] with `options`.
fn slow_to_hedge_with(
    id: u16,
    addr: std::net::SocketAddr,
    options: &UpstreamOptions,
) -> Arc<Upstream> {
    let ep = Endpoint::parse(&format!("udp://{addr}")).unwrap();
    let up = Upstream::build(
        id,
        format!("member{id}"),
        ep,
        options,
        &TlsOptions::default(),
    )
    .unwrap();
    up.health.record(
        true,
        Duration::from_secs(1_000_000),
        std::time::Instant::now(),
    );
    Arc::new(up)
}

/// A group of the upstreams at `addrs`, with IDs 1, 2, ... in that order, as [`slow_to_hedge`]
/// builds them.
fn group_at(addrs: &[std::net::SocketAddr], strategy: Strategy) -> Arc<Group> {
    let ups = addrs
        .iter()
        .zip(1u16..)
        .map(|(addr, id)| slow_to_hedge(id, *addr))
        .collect();
    Arc::new(Group::new("default", ups, strategy))
}

/// A fresh validator whose root anchor is `z`'s key, its counters, and the directory that holds the
/// anchors file.
fn validator_of(z: &Zone) -> (Validator, Arc<Stats>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let anchors = dir.path().join("root.key");
    std::fs::write(
        &anchors,
        format!(". 3600 IN DNSKEY 257 3 15 {}\n", b64(&z.key[4..])),
    )
    .unwrap();
    let stats = Arc::new(Stats::default());
    let v = Validator::new(&[], Arc::clone(&stats))
        .with_anchors_file(anchors.to_str())
        .with_prefetch(prefetch_on());
    (v, stats, dir)
}

/// REQ: DNS-011, UPS-006 (ADR-201) — issue #107: with `failover`, the first member strips the
/// signature of an answer, which makes it bogus, and the second member serves it whole. The answer
/// is validated once more through the second member, and served secure, with AD, as that member's.
/// Before ADR-201: SERVFAIL (bogus), the second member never asked.
#[tokio::test]
async fn dns_011_offline_bogus_answer_is_asked_again_at_another_member() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let first = member(server, strips_www(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let budget = Duration::from_secs(5);
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id),
        (Verdict::Secure, 2),
        "secure, through the second member"
    );
    assert_eq!(
        served(&r.bytes),
        Some((
            wayline_proto::rcode::NOERROR,
            true,
            vec![("www.s.t.".to_owned(), RecordType::A)]
        )),
        "the address, with AD for a DO client"
    );
    assert!(asked(&first) > 0, "the first member answered first");
    assert_eq!(r.retried_from, 1, "the bogus answer was the first member's");
    assert_eq!(
        retries(&stats),
        [1, 0, 0],
        "one retry, served (served, bogus, failed)"
    );
    assert_eq!(
        (
            stats.secure.load(Ordering::Relaxed),
            stats.bogus.load(Ordering::Relaxed)
        ),
        (1, 0),
        "one question, counted once, with the verdict it ends with"
    );
}

/// REQ: UPS-013, DNS-011 (ADR-201, ADR-264) — the retry of a bogus answer never asks a backup: with a
/// second member it goes to that member (the backup is asked nothing), and a group whose only member
/// answers bogus has nobody else to ask (a backup is not "another member"), so the answer stays
/// bogus and the backup is asked nothing.
#[tokio::test]
async fn ups_013_dnssec_bogus_retry_never_asks_a_backup() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let budget = Duration::from_secs(5);
    let first = member(server, strips_www(), 0).await;
    let second = member(server, as_served(), 0).await;
    let backup = member(server, as_served(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = Arc::new(
        Group::new(
            "default",
            vec![slow_to_hedge(1, first.addr), slow_to_hedge(2, second.addr)],
            Strategy::Failover,
        )
        .with_backups(vec![slow_to_hedge(3, backup.addr)]),
    );
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 2, 1),
        "the retry went to the second member"
    );
    assert_eq!(asked(&backup), 0, "the backup was asked nothing");

    // One member and a backup: no other member, so no retry; the backup is not asked either.
    let first = member(server, strips_www(), 0).await;
    let backup = member(server, as_served(), 0).await;
    let (v, stats2, _dir) = validator_of(&z);
    let g = Arc::new(
        Group::new(
            "default",
            vec![slow_to_hedge(1, first.addr)],
            Strategy::Failover,
        )
        .with_backups(vec![slow_to_hedge(2, backup.addr)]),
    );
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "nobody else to ask");
    assert_eq!(retries(&stats2), [0, 0, 0], "no retry was made");
    assert_eq!(asked(&backup), 0, "the backup was asked nothing");
    assert_eq!(retries(&stats), [1, 0, 0], "the first group's retry only");
}

/// The retries counted in `stats`: served, bogus, failed.
fn retries(stats: &Stats) -> [u64; 3] {
    [
        stats.retry_served.load(Ordering::Relaxed),
        stats.retry_bogus.load(Ordering::Relaxed),
        stats.retry_failed.load(Ordering::Relaxed),
    ]
}

/// REQ: DNS-011, UPS-006 (ADR-201) — every lookup of the retry stays off the member that gave the
/// bogus answer: the question, the keys (DNSKEY and DS), and the unsigned-zone proof's SOA and DS.
/// The first member here breaks every answer (no signatures anywhere, no SOA records), so a single
/// lookup of the retry through it would leave the answer bogus; and it gets exactly the questions it
/// gets as a group's only member. `old.u.t. A` needs the proof: the validation library judges it
/// bogus (a signature left over from a key that is gone), and `u.t.` is a delegation without a DS.
#[tokio::test]
async fn dns_011_offline_retry_keeps_every_lookup_off_the_first_member() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let budget = Duration::from_secs(5);
    // The first member alone: what it is asked when nothing is asked again.
    let alone = member(server, breaks_everything(), 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[alone.addr], Strategy::Failover);
    let r = v
        .resolve(&g, question("old.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "through the broken member alone");
    let first_pass = asked(&alone);

    let first = member(server, breaks_everything(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let r = v
        .resolve(&g, question("old.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id),
        (Verdict::Insecure, 2),
        "proven insecure through the second member"
    );
    assert_eq!((r.retried_from, retries(&stats)), (1, [1, 0, 0]));
    assert_eq!(
        served(&r.bytes),
        Some((
            wayline_proto::rcode::NOERROR,
            false,
            vec![("old.u.t.".to_owned(), RecordType::A)]
        )),
        "served without AD"
    );
    assert_eq!(
        asked(&first),
        first_pass,
        "the first member got no question of the retry"
    );
    assert!(asked(&second) > 0, "the second member was asked");
}

/// REQ: DNS-011, NFR-004 (ADR-201) — a name whose answer is bogus at every member (`bad.` carries a
/// forged signature in the zone itself) is asked again once; then, for a minute, not again: the
/// next question for it costs the first member's lookups only. A minute later it is asked again.
#[tokio::test]
async fn dns_011_offline_bogus_at_every_member_is_not_retried_for_a_minute() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let first = member(server, as_served(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let budget = Duration::from_secs(5);
    let r = v
        .resolve(&g, question("bad", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "bogus everywhere");
    assert_eq!(
        (r.upstream_id, r.retried_from),
        (1, 0),
        "the first member's verdict stands"
    );
    assert!(asked(&second) > 0, "asked again at the second member");
    assert_eq!(retries(&stats), [0, 1, 0], "one retry, bogus too");
    let (at_a, at_b) = (asked(&first), asked(&second));
    let r = v
        .resolve(&g, question("bad", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "still bogus");
    assert!(asked(&first) > at_a, "the first member is asked as before");
    assert_eq!(asked(&second), at_b, "not asked again within the minute");
    assert_eq!(retries(&stats), [0, 1, 0], "no second retry");
    // A minute on (the retries' memory aged by 61 s), the question is asked again.
    v.age_retry_memory(Duration::from_secs(61));
    let r = v
        .resolve(&g, question("bad", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus, "bogus everywhere still");
    assert!(
        asked(&second) > at_b,
        "asked again at the second member after the minute"
    );
    assert_eq!(retries(&stats), [0, 2, 0]);
    assert_eq!(
        stats.bogus.load(Ordering::Relaxed),
        3,
        "three questions, three bogus verdicts"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-201, review 03-05) — the retry ends within the validation's deadline
/// (two query budgets from the start), the first validation's, not one of its own: the first
/// member answers the question after 500 ms (a budget is 600 ms), and the second answers each
/// question after 450 ms, so the retry runs out of time at the deadline, and the bogus verdict
/// stands. A retry with a deadline of its own would end about 1.7 s after the start, past the
/// bound of two budgets and 250 ms.
#[tokio::test]
async fn dns_011_offline_retry_ends_within_the_validation_deadline() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let slow_question: Lag = Arc::new(|m: &Message| {
        let www = m
            .queries
            .first()
            .is_some_and(|q| *q.name() == n("www.s.t.") && q.query_type() == RecordType::A);
        if www { 500 } else { 0 }
    });
    let first = member_lagged(server, strips_www(), slow_question).await;
    let second = member(server, as_served(), 450).await;
    let (v, stats, _dir) = validator_of(&z);
    // The first member's attempts may take a second (its own timeout), so its slow answer isn't
    // cut off before the group's budget.
    let options = UpstreamOptions {
        timeout: Duration::from_secs(1),
        ..UpstreamOptions::default()
    };
    let g = Arc::new(Group::new(
        "default",
        vec![
            slow_to_hedge_with(1, first.addr, &options),
            slow_to_hedge(2, second.addr),
        ],
        Strategy::Failover,
    ));
    let budget = Duration::from_millis(600);
    let started = std::time::Instant::now();
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    let took = started.elapsed();
    assert_eq!(r.verdict, Verdict::Bogus, "the retry had no time to finish");
    assert!(asked(&second) > 0, "the retry was made");
    assert!(
        took < budget * 2 + Duration::from_millis(250),
        "ended after {took:?}, more than two budgets of {budget:?}"
    );
    assert_eq!(
        (r.upstream_id, r.retried_from),
        (1, 0),
        "the first member's verdict stands"
    );
    assert_eq!(
        retries(&stats),
        [0, 0, 1],
        "one retry, with nothing to serve"
    );
}

/// REQ: UPS-005, DNS-011 (ADR-201) — a group of one member has no other member to ask: a bogus
/// answer is never validated again, and costs what it did.
#[tokio::test]
async fn ups_005_single_member_group_is_not_retried() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let budget = Duration::from_secs(5);
    let mut counts = Vec::new();
    for _ in 0..2 {
        let first = member(server, strips_www(), 0).await;
        let (v, stats, _dir) = validator_of(&z);
        let g = group_at(&[first.addr], Strategy::Failover);
        let r = v
            .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
            .await
            .unwrap();
        assert_eq!((r.verdict, r.retried_from), (Verdict::Bogus, 0));
        assert_eq!(retries(&stats), [0; 3], "no retry");
        counts.push(asked(&first));
    }
    assert_eq!(
        counts[0], counts[1],
        "the same questions each time: {counts:?}"
    );
}

/// REQ: UPS-006, DNS-011 (ADR-201) — a bogus answer is asked again only at a member whose breaker
/// is closed: with the other member benched, it isn't.
#[tokio::test]
async fn ups_006_a_bogus_answer_is_not_asked_again_at_a_benched_member() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let first = member(server, strips_www(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    for _ in 0..3 {
        g.members()[1]
            .health
            .record(false, Duration::from_millis(400), std::time::Instant::now());
    }
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Bogus);
    assert_eq!(asked(&second), 0, "the benched member is not asked");
    assert_eq!(retries(&stats), [0; 3], "no retry");
}

/// REQ: OBS-019, DNS-011 (ADR-201) — a validation names the member that answered its question,
/// not the one that answered its last key lookup: with `round_robin`, `bad. A` (bogus in the zone)
/// goes to the first member and the root's DNSKEY to the second, and the bogus verdict is the first
/// member's (`Validated::upstream_id`, which the per-upstream DNSSEC counts use).
#[tokio::test]
async fn obs_019_bogus_verdict_is_counted_for_the_member_that_gave_it() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let first = member(server, as_served(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::RoundRobin);
    let r = v
        .resolve(
            &g,
            question("bad", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id),
        (Verdict::Bogus, 1),
        "the bogus verdict is the first member's"
    );

    // A bogus answer that the retry replaced: the answer is the second member's, and the bogus
    // verdict, which the pipeline counts for `retried_from`, is the first member's.
    let first = member(server, strips_www(), 0).await;
    let second = member(server, as_served(), 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::RoundRobin);
    let r = v
        .resolve(
            &g,
            question("www.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 2, 1),
        "secure from the second member, bogus from the first"
    );
}

// REQ: DNS-011 (ADR-203) — after the validation library judges a denial insecure, the zone it is
// in is proven unsigned by our own proof and remembered (at most 15 minutes and the proof's TTL),
// so the names under it aren't validated again; the denial's SOA only says where the proof starts.

/// The upstream questions `v` asks for `name` `qtype` through `g` (counted by `asked`), with its
/// verdict and whether it gave bytes to serve.
async fn cost(
    v: &Validator,
    g: &Arc<Group>,
    asked: &dyn Fn() -> usize,
    name: &str,
    qtype: u16,
) -> (Verdict, usize, bool) {
    let before = asked();
    let r = v
        .resolve(
            g,
            question(name, qtype),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    (r.verdict, asked() - before, !r.bytes.is_empty())
}

/// REQ: DNS-011 (ADR-203) — a denial in the unsigned zone `v.t.` (its NXDOMAIN carries the zone's
/// SOA) proves the zone unsigned, once; a second name, however deep under it, then asks nothing
/// (the pipeline fetches it without validation). The unsigned top-level domain `u.` is never
/// proven (one label): a second denial there costs as the first.
#[tokio::test]
async fn dns_011_offline_a_second_deep_name_under_a_proven_zone_asks_nothing() {
    let (v, g, asked, _stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let count = || asked.load(Ordering::Relaxed);
    let (verdict, _, has_bytes) = cost(&v, &g, &count, "nope.nx.v.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes),
        (Verdict::Insecure, true),
        "the first denial"
    );
    assert_eq!(
        cost(&v, &g, &count, "a.b.c.d.e.nope.nx.v.t", rtype::A).await,
        (Verdict::Insecure, 0, false),
        "a second name under the proven zone"
    );
    assert_eq!(
        cost(&v, &g, &count, "x.l.v.t", rtype::AAAA).await,
        (Verdict::Insecure, 0, false),
        "another name and type there"
    );
    let first = cost(&v, &g, &count, "nope.nx.u", rtype::A).await;
    let second = cost(&v, &g, &count, "a.b.nope.nx.u", rtype::A).await;
    assert_eq!((first.0, second.0), (Verdict::Insecure, Verdict::Insecure));
    assert!(
        second.1 > 0,
        "a top-level domain isn't remembered: {second:?}"
    );
}

/// The SOA record of `zone` in `records`.
fn soa_record(records: &BTreeMap<(Name, RecordType), Vec<Record>>, zone: &str) -> Record {
    records[&(n(zone), RecordType::SOA)][0].clone()
}

/// REQ: DNS-011 (ADR-203, ADR-184) — a signed zone is never remembered as unsigned, by the proof
/// this decision adds or by the one before it (they are one proof, which remembers only a zone whose
/// DS its parent validly denies):
/// - once a denial in `v.t.` has proven it unsigned (this decision's trigger: the validation library
///   judges the denial insecure), names in the signed `t.` and `s.t.` are still validated, secure;
/// - the proof walks from the top, so the signed zone on its way is passed: a denial in
///   `steer.s.t.` (unsigned, delegated from the signed `s.t.`; its server here sends its SOA with
///   each denial, as a typical authoritative server does; the library refuses these denials, so the
///   proof of ADR-184 answers them) proves `steer.s.t.`, and a second name there asks nothing, while
///   `s.t.` is still validated.
#[tokio::test]
async fn dns_011_offline_a_signed_zone_is_never_remembered() {
    let (v, g, asked_total, _stats, _dir) = setup(true).await;
    warm_tld(&v, &g).await;
    let total = || asked_total.load(Ordering::Relaxed);
    let (verdict, _, has_bytes) = cost(&v, &g, &total, "nope.nx.v.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes),
        (Verdict::Insecure, true),
        "v.t.'s denial"
    );
    for (name, what) in [
        ("x.t", "the signed top-level domain"),
        ("www.s.t", "a signed zone below it"),
    ] {
        let (verdict, questions, has_bytes) = cost(&v, &g, &total, name, rtype::A).await;
        assert_eq!((verdict, has_bytes), (Verdict::Secure, true), "{what}");
        assert!(questions > 0, "{what} is asked for");
    }

    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let steer_soa = soa_record(&z.tld.steer, "steer.s.t.");
    let with_soa: Edit = Arc::new(move |m: &mut Message| {
        let steer = m
            .queries
            .first()
            .is_some_and(|q| n("steer.s.t.").zone_of(q.name()) && q.query_type() != RecordType::DS);
        if steer && m.answers.is_empty() && m.authorities.is_empty() {
            m.authorities.push(steer_soa.clone());
        }
        true
    });
    let only = member(server, with_soa, 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[only.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    let count = || asked(&only);
    let (verdict, _, _) = cost(&v, &g, &count, "nope.steer.s.t", rtype::A).await;
    assert_eq!(verdict, Verdict::Insecure, "the first denial in steer.s.t.");
    assert_eq!(
        cost(&v, &g, &count, "other.steer.s.t", rtype::A).await,
        (Verdict::Insecure, 0, false),
        "the unsigned zone is remembered"
    );
    let (verdict, questions, has_bytes) = cost(&v, &g, &count, "www.s.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes),
        (Verdict::Secure, true),
        "the signed parent is validated"
    );
    assert!(questions > 0, "and asked for");
}

/// REQ: DNS-011 (ADR-203) — an SOA of another zone in a denial proves nothing: with `u.t.`'s SOA in
/// place of `v.t.`'s, no zone is remembered, and a second denial in `v.t.` costs as before, as does
/// a name in `u.t.`.
#[tokio::test]
async fn dns_011_offline_an_unrelated_soa_hint_proves_nothing() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let foreign = Record::from_rdata(n("u.t."), 300, RData::SOA(soa_of("u.t.")));
    let other_soa: Edit = Arc::new(move |m: &mut Message| {
        let in_v = m
            .queries
            .first()
            .is_some_and(|q| n("v.t.").zone_of(q.name()) && *q.name() != n("v.t."));
        if in_v && m.answers.is_empty() {
            m.authorities.retain(|r| r.record_type() != RecordType::SOA);
            m.authorities.push(foreign.clone());
        }
        true
    });
    let only = member(server, other_soa, 0).await;
    let (v, _stats, _dir) = validator_of(&z);
    let g = group_at(&[only.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    let count = || asked(&only);
    let (verdict, _, has_bytes) = cost(&v, &g, &count, "x.l.v.t", rtype::AAAA).await;
    assert_eq!(
        (verdict, has_bytes),
        (Verdict::Insecure, true),
        "the first denial"
    );
    let (verdict, questions, _) = cost(&v, &g, &count, "nope.nx.v.t", rtype::A).await;
    assert_eq!(verdict, Verdict::Insecure);
    assert!(questions > 0, "nothing remembered for v.t.");
    let (_, questions, _) = cost(&v, &g, &count, "www.u.t", rtype::A).await;
    assert!(questions > 0, "nor for u.t.");
}

/// Whether the question of `m` is for `name`, of any type.
fn asks_for(m: &Message, name: &str) -> bool {
    m.queries.first().is_some_and(|q| *q.name() == n(name))
}

/// No signature on any answer about `name` (any type): bogus at a validator, also each link of a
/// chain that starts there. Every other answer as the server gives it.
fn strips(name: &'static str) -> Edit {
    Arc::new(move |m: &mut Message| {
        if asks_for(m, name) {
            m.answers.retain(|r| r.record_type() != RecordType::RRSIG);
            m.authorities
                .retain(|r| r.record_type() != RecordType::RRSIG);
        }
        true
    })
}

/// The answer to `alias.s.t. A` without its target's records: the CNAME alone, signed. Every other
/// answer as the server gives it.
fn cname_alone() -> Edit {
    Arc::new(|m: &mut Message| {
        let alias = m
            .queries
            .first()
            .is_some_and(|q| *q.name() == n("alias.s.t.") && q.query_type() == RecordType::A);
        if alias {
            m.answers.retain(|r| r.name == n("alias.s.t."));
        }
        true
    })
}

/// [`breaks_everything`], and every DNSKEY answer replaced by a key of another signer: no key
/// lookup validates through this member either (an unsigned DNSKEY set whose key matches the DS
/// or the anchor still would).
fn breaks_keys_too() -> Edit {
    let (_, wrong) = zone_signer(&n("wrong."));
    let rest = breaks_everything();
    Arc::new(move |m: &mut Message| {
        let key = m
            .queries
            .first()
            .filter(|q| q.query_type() == RecordType::DNSKEY)
            .map(|q| q.name().clone());
        if let Some(owner) = key {
            let data = RData::DNSSEC(DNSSECRData::DNSKEY(wrong.clone()));
            m.answers = vec![Record::from_rdata(owner, 3600, data)];
            return true;
        }
        rest(m)
    })
}

/// A `failover` group of two members in front of `z`'s server, as `first` and `second` leave its
/// answers, with a fresh validator: the validator, its counters, the members and the group.
async fn two_members(
    z: &Arc<Zone>,
    first: Edit,
    second: Edit,
) -> (
    Validator,
    Arc<Stats>,
    tempfile::TempDir,
    Member,
    Member,
    Arc<Group>,
) {
    let server = serve(Arc::clone(z), Arc::new(AtomicUsize::new(0))).await;
    let (one, two) = (
        member(server, first, 0).await,
        member(server, second, 0).await,
    );
    let (validator, stats, dir) = validator_of(z);
    let group = group_at(&[one.addr, two.addr], Strategy::Failover);
    (validator, stats, dir, one, two, group)
}

/// REQ: DNS-011 (ADR-201) — a retry serves only a secure or insecure answer: when
/// the other member's answer is indeterminate (here a signed CNAME without its target, which
/// doesn't reach the question, ADR-195), the bogus verdict stands and the retry counts as failed.
/// (An indeterminate verdict without bytes, the library's depth limit, isn't served either; this
/// harness has no answer that reaches that limit.)
#[tokio::test]
async fn dns_011_offline_an_indeterminate_retry_is_not_served() {
    let z = Arc::new(zone());
    let (v, stats, _dir, _first, second, g) =
        two_members(&z, strips("alias.s.t."), cname_alone()).await;
    let r = v
        .resolve(
            &g,
            question("alias.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert!(asked(&second) > 0, "asked again at the second member");
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Bogus, 1, 0),
        "the bogus verdict stands"
    );
    assert_eq!(retries(&stats), [0, 0, 1], "a retry with nothing to serve");
}

/// REQ: DNS-011, OBS-019 (ADR-201) — the minute's memory of a retry that was bogus
/// too is kept per member left out. In a `round_robin` group the question can go to the good
/// member and a key lookup to the bad one: that retry leaves out the good member and fails. A
/// later question that goes to the bad member is still asked again (leaving out the bad one), and
/// served secure from the good one.
#[tokio::test]
async fn dns_011_offline_the_retry_memory_is_per_member_left_out() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let good = member(server, as_served(), 0).await;
    let bad = member(server, breaks_keys_too(), 0).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[good.addr, bad.addr], Strategy::RoundRobin);
    let budget = Duration::from_secs(5);
    // The group's first lookup goes to the good member (the question), the next to the bad one
    // (the root's key).
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id),
        (Verdict::Bogus, 1),
        "bogus, the question answered by the good member"
    );
    assert_eq!(retries(&stats), [0, 1, 0], "asked again without it: bogus");
    // Turn the rotation so that the next lookup goes to the bad member: a lookup the good member
    // answers is followed by one the bad member answers first.
    for _ in 0..4 {
        let probe = g.resolve(question("x.t", rtype::A), budget).await.unwrap();
        if probe.upstream_id == 1 {
            break;
        }
    }
    let r = v
        .resolve(&g, question("www.s.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 1, 2),
        "asked again without the bad member, within the minute: secure"
    );
}

/// REQ: DNS-011 (ADR-201, ADR-188) — a CNAME chain broken at one member only (no signatures on
/// `alias.s.t.`'s answers there, so link-by-link validation fails there too) is validated through
/// the other member: secure, the chain and its address.
#[tokio::test]
async fn dns_011_offline_a_cname_chain_bogus_at_one_member_is_asked_again() {
    let z = Arc::new(zone());
    let (v, stats, _dir, _first, _second, g) =
        two_members(&z, strips("alias.s.t."), as_served()).await;
    let r = v
        .resolve(
            &g,
            question("alias.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 2, 1)
    );
    assert_eq!(
        served(&r.bytes),
        Some((
            wayline_proto::rcode::NOERROR,
            true,
            vec![
                ("alias.s.t.".to_owned(), RecordType::CNAME),
                ("www.s.t.".to_owned(), RecordType::A)
            ]
        ))
    );
    assert_eq!(retries(&stats), [1, 0, 0]);
}

/// REQ: DNS-011 (ADR-201) — a denial bogus at one member (an NXDOMAIN whose NSEC records come
/// without their signatures there) is validated through the other member: a secure NXDOMAIN, with
/// AD.
#[tokio::test]
async fn dns_011_offline_a_denial_bogus_at_one_member_is_asked_again() {
    let z = Arc::new(zone());
    let (v, stats, _dir, _first, _second, g) =
        two_members(&z, strips("nope.s.t."), as_served()).await;
    let r = v
        .resolve(
            &g,
            question("nope.s.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.upstream_id, r.retried_from),
        (Verdict::Secure, 2, 1)
    );
    assert_eq!(
        served(&r.bytes),
        Some((wayline_proto::rcode::NXDOMAIN, true, vec![])),
        "a secure NXDOMAIN"
    );
    assert_eq!(retries(&stats), [1, 0, 0]);
}

/// REQ: DNS-011 (ADR-201, ADR-098) — a retry that ends insecure without an answer of
/// its own: the second member is slow on the question and its zone's key (500 ms each, a budget
/// is 600 ms), so the retry's lookup runs out of time, and the unsigned-zone proof, through the
/// second member, proves `u.t.` unsigned. The verdict is insecure without bytes (the pipeline then
/// fetches the answer without validation, through the whole group, as for every name of a zone
/// proven unsigned), and the zone is remembered for the group: the next name there asks nothing.
#[tokio::test]
async fn dns_011_offline_an_insecure_retry_without_an_answer_is_served() {
    let z = Arc::new(zone());
    let server = serve(Arc::clone(&z), Arc::new(AtomicUsize::new(0))).await;
    let slow: Lag = Arc::new(|m: &Message| {
        let slow = m.queries.first().is_some_and(|q| {
            (*q.name() == n("old.u.t.") && q.query_type() == RecordType::A)
                || (*q.name() == n("u.t.") && q.query_type() == RecordType::DNSKEY)
        });
        if slow { 500 } else { 0 }
    });
    let first = member(server, breaks_everything(), 0).await;
    let second = member_lagged(server, as_served(), slow).await;
    let (v, stats, _dir) = validator_of(&z);
    let g = group_at(&[first.addr, second.addr], Strategy::Failover);
    let budget = Duration::from_millis(600);
    let r = v
        .resolve(&g, question("old.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.bytes.is_empty(), r.retried_from),
        (Verdict::Insecure, true, 1),
        "proven insecure through the second member, without an answer of its own"
    );
    assert_eq!(retries(&stats), [1, 0, 0]);
    let before = asked(&first) + asked(&second);
    let r = v
        .resolve(&g, question("www.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        (r.verdict, r.bytes.is_empty()),
        (Verdict::Insecure, true),
        "the zone is remembered"
    );
    assert_eq!(asked(&first) + asked(&second), before, "nothing asked");
}

// REQ: DNS-011, NFR-004 (ADR-203) — what the proof a denial starts may take: half of
// the unsigned-zone proof slots at most, one walk per zone at once, and a memory of failures apart
// from the rescues'; and only a NOERROR or NXDOMAIN denial starts it.

/// Counts the answers to `zone SOA` in `count`, and holds each back by `lag_ms`; every other
/// answer at once.
fn soa_answers(count: &Arc<AtomicUsize>, zone: &'static str, lag_ms: u64) -> Lag {
    let count = Arc::clone(count);
    Arc::new(move |m: &Message| {
        let soa = m
            .queries
            .first()
            .is_some_and(|q| *q.name() == n(zone) && q.query_type() == RecordType::SOA);
        if soa {
            count.fetch_add(1, Ordering::Relaxed);
            lag_ms
        } else {
            0
        }
    })
}

/// A fresh validator in front of `z`'s server through one relay, which leaves the answers as `edit`
/// does and holds them back as `lag` says, with the keys of the root and `t.` cached: the
/// validator, the directory of its anchors, the relay, and the group of that one member.
async fn relayed(
    z: &Arc<Zone>,
    edit: Edit,
    lag: Lag,
) -> (Validator, tempfile::TempDir, Member, Arc<Group>) {
    let server = serve(Arc::clone(z), Arc::new(AtomicUsize::new(0))).await;
    let only = member_lagged(server, edit, lag).await;
    let (v, _stats, dir) = validator_of(z);
    let g = group_at(&[only.addr], Strategy::Failover);
    warm_tld(&v, &g).await;
    (v, dir, only, g)
}

/// REQ: DNS-011, NFR-004 (ADR-203) — the proof a denial starts leaves at
/// least half of the unsigned-zone proof slots to the proofs that rescue an answer: with 4 of the 8
/// free, a first denial in `v.t.` walks nothing (no SOA question, and a second name there is
/// validated again), and `old.u.t. A`, whose answer the validation library judges bogus, is still
/// proven insecure; with 5 free, the next denial in `v.t.` walks it, and the zone is remembered.
#[tokio::test]
async fn dns_011_offline_insecure_denial_proof_leaves_slots_for_rescues() {
    let z = Arc::new(zone());
    let soa = Arc::new(AtomicUsize::new(0));
    let (v, _dir, only, g) = relayed(&z, as_served(), soa_answers(&soa, "v.t.", 0)).await;
    let count = || asked(&only);
    let held = v.hold_proof_slots(4);
    assert_eq!(held.len(), 4, "half of the slots taken");
    let (verdict, _, has_bytes) = cost(&v, &g, &count, "nope.nx.v.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes),
        (Verdict::Insecure, true),
        "the first denial"
    );
    let (verdict, questions, has_bytes) = cost(&v, &g, &count, "a.b.nope.nx.v.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes, questions > 0),
        (Verdict::Insecure, true, true),
        "validated again, {questions} questions: nothing remembered"
    );
    assert_eq!(soa.load(Ordering::Relaxed), 0, "no proof walked v.t.");
    let (verdict, _, _) = cost(&v, &g, &count, "old.u.t", rtype::A).await;
    assert_eq!(verdict, Verdict::Insecure, "a rescue still finds a slot");
    drop(held);

    let held = v.hold_proof_slots(5);
    assert_eq!(held.len(), 3, "3 of the slots taken: 5 free");
    let (verdict, _, _) = cost(&v, &g, &count, "c.nope.nx.v.t", rtype::A).await;
    assert_eq!(verdict, Verdict::Insecure, "the next denial");
    assert_eq!(soa.load(Ordering::Relaxed), 1, "its proof walked v.t.");
    assert_eq!(
        cost(&v, &g, &count, "d.nope.nx.v.t", rtype::A).await,
        (Verdict::Insecure, 0, false),
        "the zone is remembered"
    );
    drop(held);
}

/// REQ: DNS-011, NFR-004 (ADR-203) — a denial's proof that is dropped in the middle of
/// its walk (its validation cut short by a 1 s timeout while `v.t.`'s SOA answer is held back for
/// 10 s) leaves no mark: the next first denial in `v.t.` walks the zone again (a second SOA
/// question), and the zone is remembered.
#[tokio::test]
async fn dns_011_offline_a_dropped_denial_proof_lets_the_next_walk() {
    let z = Arc::new(zone());
    let soa = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(AtomicBool::new(true));
    let lag: Lag = {
        let (soa, first) = (Arc::clone(&soa), Arc::clone(&first));
        Arc::new(move |m: &Message| {
            let is_soa = m
                .queries
                .first()
                .is_some_and(|q| *q.name() == n("v.t.") && q.query_type() == RecordType::SOA);
            if !is_soa {
                return 0;
            }
            soa.fetch_add(1, Ordering::Relaxed);
            if first.swap(false, Ordering::Relaxed) {
                10_000
            } else {
                0
            }
        })
    };
    let (v, _dir, only, g) = relayed(&z, as_served(), lag).await;
    let budget = Duration::from_secs(5);
    let cut = tokio::time::timeout(
        Duration::from_secs(1),
        v.resolve(&g, question("one.nx.v.t", rtype::A), budget, true, false),
    )
    .await;
    assert!(cut.is_err(), "dropped in the middle of its walk");
    // The held-back SOA question reached the relay before the cut: a bounded wait for its count.
    let start = std::time::Instant::now();
    while soa.load(Ordering::Relaxed) == 0 && start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        soa.load(Ordering::Relaxed),
        1,
        "its walk had asked for v.t.'s SOA"
    );
    let r = v
        .resolve(&g, question("two.nx.v.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(r.verdict, Verdict::Insecure, "the next denial");
    assert_eq!(soa.load(Ordering::Relaxed), 2, "walked again");
    let count = || asked(&only);
    assert_eq!(
        cost(&v, &g, &count, "three.nx.v.t", rtype::A).await,
        (Verdict::Insecure, 0, false),
        "the zone is remembered"
    );
}

/// REQ: DNS-011, NFR-004 (ADR-203) — first denials in one zone that come together walk
/// it once: three at once in `v.t.`, while the proof's SOA answer takes 300 ms, ask that question
/// once; each is answered as the validation library judged it, and the zone, proven by that one
/// walk, is remembered.
#[tokio::test]
async fn dns_011_offline_concurrent_first_denials_walk_their_zone_once() {
    let z = Arc::new(zone());
    let soa = Arc::new(AtomicUsize::new(0));
    let (v, _dir, only, g) = relayed(&z, as_served(), soa_answers(&soa, "v.t.", 300)).await;
    let budget = Duration::from_secs(5);
    let (vr, gr) = (&v, &g);
    let ask =
        move |name: &'static str| vr.resolve(gr, question(name, rtype::A), budget, true, false);
    let (one, two, three) = tokio::join!(ask("one.nx.v.t"), ask("two.nx.v.t"), ask("three.nx.v.t"));
    let verdicts = [one, two, three].map(|r| r.unwrap().verdict);
    assert_eq!(verdicts, [Verdict::Insecure; 3]);
    assert_eq!(soa.load(Ordering::Relaxed), 1, "one walk of v.t.");
    let count = || asked(&only);
    assert_eq!(
        cost(&v, &g, &count, "four.nx.v.t", rtype::A).await,
        (Verdict::Insecure, 0, false),
        "the zone is remembered"
    );
}

/// REQ: DNS-011 (ADR-203) — a denial's proof that runs out of time doesn't keep the
/// proof that rescues an answer from running. `old.u.t. AAAA` is a denial whose SOA is its own (the
/// parked `u.t.` sends an SOA for every name), so its proof walks `u.t.` and `old.u.t.`; their SOA
/// answers are held back past the validation's deadline, and the denial is answered at that
/// deadline, not later. `old.u.t. A`, whose answer the validation library judges bogus, is then
/// still proven insecure: the rescue's walk for `old.u.t.` isn't held back by the failed one.
#[tokio::test]
async fn dns_011_offline_a_denial_proof_out_of_time_leaves_the_rescue_alone() {
    let z = Arc::new(zone());
    let slow = Arc::new(AtomicBool::new(false));
    let held = Arc::new(AtomicUsize::new(0));
    let lag: Lag = {
        let (slow, held) = (Arc::clone(&slow), Arc::clone(&held));
        Arc::new(move |m: &Message| {
            let soa = m
                .queries
                .first()
                .is_some_and(|q| q.query_type() == RecordType::SOA && n("u.t.").zone_of(q.name()));
            if soa && slow.load(Ordering::Relaxed) {
                held.fetch_add(1, Ordering::Relaxed);
                10_000
            } else {
                0
            }
        })
    };
    let (v, _dir, _only, g) = relayed(&z, as_served(), lag).await;
    let budget = Duration::from_millis(500);
    slow.store(true, Ordering::Relaxed);
    let started = std::time::Instant::now();
    let r = v
        .resolve(&g, question("old.u.t", rtype::AAAA), budget, true, false)
        .await
        .unwrap();
    let took = started.elapsed();
    slow.store(false, Ordering::Relaxed);
    assert_eq!(
        r.verdict,
        Verdict::Insecure,
        "the denial, as the library judged it"
    );
    assert!(
        held.load(Ordering::Relaxed) > 0,
        "its proof asked for an SOA in u.t."
    );
    let deadline = budget * 2;
    assert!(
        took >= deadline && took < deadline + Duration::from_millis(500),
        "the proof ran to the validation's deadline, and no further: {took:?}"
    );
    let r = v
        .resolve(&g, question("old.u.t", rtype::A), budget, true, false)
        .await
        .unwrap();
    assert_eq!(
        r.verdict,
        Verdict::Insecure,
        "rescued: u.t. proven unsigned"
    );
}

/// REQ: DNS-011 (ADR-203) — only a NOERROR or NXDOMAIN denial starts the proof: a
/// SERVFAIL that carries `v.t.`'s SOA (a group passes one on when it is all it has) asks no SOA
/// question and proves nothing, so `v.t.`'s first NXDOMAIN after it is still validated.
#[tokio::test]
async fn dns_011_offline_a_servfail_with_an_soa_starts_no_proof() {
    let z = Arc::new(zone());
    let soa = Arc::new(AtomicUsize::new(0));
    let servfail: Edit = Arc::new(|m: &mut Message| {
        if asks_for(m, "bad.nx.v.t.") {
            m.metadata.response_code = ResponseCode::ServFail;
        }
        true
    });
    let (v, _dir, only, g) = relayed(&z, servfail, soa_answers(&soa, "v.t.", 0)).await;
    let r = v
        .resolve(
            &g,
            question("bad.nx.v.t", rtype::A),
            Duration::from_secs(5),
            true,
            false,
        )
        .await;
    assert_eq!(
        soa.load(Ordering::Relaxed),
        0,
        "no proof walked v.t.: {:?}",
        r.map(|r| r.verdict)
    );
    let count = || asked(&only);
    let (verdict, questions, has_bytes) = cost(&v, &g, &count, "nope.nx.v.t", rtype::A).await;
    assert_eq!(
        (verdict, has_bytes, questions > 0),
        (Verdict::Insecure, true, true),
        "validated, {questions} questions: nothing remembered"
    );
}
