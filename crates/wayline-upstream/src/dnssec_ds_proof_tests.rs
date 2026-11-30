use super::*;
use RecordType::{A, DNSKEY, NS, NSEC3PARAM, RRSIG, SOA};
use hickory_net::proto::dnssec::Nsec3HashAlgorithm;
use hickory_net::proto::dnssec::rdata::NSEC3;

/// What an apex's own NSEC3 lists.
const APEX: &[RecordType] = &[NS, SOA, DNSKEY, NSEC3PARAM, RRSIG];

fn name(s: &str) -> Name {
    Name::from_ascii(s).unwrap()
}

fn hash_with(n: &str, salt: &[u8], iterations: u16) -> Vec<u8> {
    Nsec3HashAlgorithm::SHA1
        .hash(salt, &name(n), iterations)
        .unwrap()
        .as_ref()
        .to_vec()
}

fn h(n: &str) -> Vec<u8> {
    hash_with(n, &[], 0)
}

/// The hash one step above or below `hash`.
fn step(hash: &[u8], up: bool) -> Vec<u8> {
    let mut v = hash.to_vec();
    for b in v.iter_mut().rev() {
        if up {
            *b = b.wrapping_add(1);
            if *b != 0 {
                break;
            }
        } else {
            *b = b.wrapping_sub(1);
            if *b != 0xff {
                break;
            }
        }
    }
    v
}

/// A secure NSEC3 owned by `hash` under `zone`, with the given hash parameters.
fn nsec3_with(
    zone: &str,
    hash: &[u8],
    next: Vec<u8>,
    opt_out: bool,
    types: &[RecordType],
    (salt, iterations): (&[u8], u16),
) -> Record {
    let n = NSEC3::try_new(
        Nsec3HashAlgorithm::SHA1,
        opt_out,
        iterations,
        salt.to_vec(),
        next,
        types.iter().copied(),
    )
    .unwrap();
    let owner = name(&format!("{}.{zone}", base32hex(hash)));
    let mut r = Record::from_rdata(owner, 300, RData::DNSSEC(DNSSECRData::NSEC3(n)));
    r.proof = Proof::Secure;
    r
}

fn nsec3(zone: &str, hash: &[u8], next: Vec<u8>, opt_out: bool, types: &[RecordType]) -> Record {
    nsec3_with(zone, hash, next, opt_out, types, (&[], 0))
}

/// The NSEC3 matching `owner` in `zone`; its span ends at the next hash, so it covers nothing.
fn matching(zone: &str, owner: &str, types: &[RecordType]) -> Record {
    let hash = h(owner);
    nsec3(zone, &hash, step(&hash, true), true, types)
}

/// An Opt-Out NSEC3 in `zone` whose span covers `n`'s hash and its neighbours only.
fn span(zone: &str, n: &str) -> Record {
    let hash = h(n);
    nsec3(zone, &step(&hash, false), step(&hash, true), true, &[NS])
}

fn soa(owner: &str, proof: Proof) -> Record {
    let data = RData::SOA(hickory_net::proto::rr::rdata::SOA::new(
        name("ns.example."),
        name("admin.example."),
        1,
        1800,
        900,
        604_800,
        300,
    ));
    let mut r = Record::from_rdata(name(owner), 300, data);
    r.proof = proof;
    r
}

/// A NOERROR answer to a DS question with nothing in the answer section.
fn nodata(authorities: Vec<Record>) -> Message {
    let mut m = Message::response(1, OpCode::Query);
    m.authorities = authorities;
    m
}

/// What a response with these authority records proves about `apex`.
fn proves(authorities: Vec<Record>, apex: &str) -> Option<bool> {
    ds_denial_verdict(DsAnswer::Response(&nodata(authorities)), &name(apex))
}

/// REQ: DNS-011 (ADR-184) — the `.org` shape: `org.`'s SOA, its apex NSEC3 (the closest
/// encloser of `smithsonianmag.org.`) and an Opt-Out NSEC3 covering the name's hash, all
/// `org.`'s, prove an unsigned delegation; so do the same without the SOA, one record
/// doing both jobs (the apex record's own span reaches past the name), and an ordinary
/// name of the parent zone as the closest encloser (`b.org.` for `a.b.org.`).
#[test]
fn dns_011_opt_out_accepts_parent_apex_and_span() {
    let apex = "smithsonianmag.org.";
    let encloser = matching("org.", "org.", APEX);
    assert_eq!(
        proves(
            vec![
                soa("org.", Proof::Secure),
                encloser.clone(),
                span("org.", apex)
            ],
            apex
        ),
        Some(false)
    );
    assert_eq!(
        proves(vec![encloser, span("org.", apex)], apex),
        Some(false),
        "without the SOA"
    );
    let wide = nsec3("org.", &h("org."), step(&h(apex), true), true, APEX);
    assert_eq!(
        proves(vec![soa("org.", Proof::Secure), wide], apex),
        Some(false),
        "one record for both"
    );
    assert_eq!(
        proves(
            vec![
                soa("org.", Proof::Secure),
                matching("org.", "b.org.", &[A, RRSIG]),
                span("org.", "a.b.org.")
            ],
            "a.b.org."
        ),
        Some(false),
        "an ordinary name as the closest encloser"
    );
}

/// REQ: DNS-011 (ADR-184) — fails closed when the closest provable encloser is above the
/// delegation's parent name (RFC 5155 §8.6 allows that, through an Opt-Out empty
/// non-terminal): `b.org.` has no NSEC3 here, so `a.b.org.` isn't proven unsigned.
#[test]
fn dns_011_opt_out_closest_encloser_above_parent_is_not_proof() {
    let apex = "a.b.org.";
    let records = vec![
        soa("org.", Proof::Secure),
        matching("org.", "org.", APEX),
        span("org.", "b.org."),
        span("org.", apex),
    ];
    assert_eq!(proves(records, apex), None);
}

/// REQ: DNS-011 (ADR-184) — NSEC3 hashes: RFC 5155 Appendix A (salt `aabbccdd`, 12
/// iterations), and an owner label read back as the hash it encodes, in either case
/// (RFC 4648 §10's vectors too); anything that isn't base32hex is no hash.
#[test]
fn dns_011_nsec3_hash_rfc5155_vectors() {
    let salt = [0xaa, 0xbb, 0xcc, 0xdd];
    for (n, want) in [
        ("example.", "0p9mhaveqvm6t7vbl5lop2u3t2rp3tom"),
        ("a.example.", "35mthgpgcu1qg68fab165klnsnk3dpvl"),
    ] {
        let hash = hash_with(n, &salt, 12);
        assert_eq!(base32hex(&hash), want, "H({n})");
        assert_eq!(base32hex_decode(want.as_bytes()), Some(hash.clone()));
        let upper = want.to_ascii_uppercase();
        assert_eq!(base32hex_decode(upper.as_bytes()), Some(hash));
    }
    for (data, text) in [
        (&b""[..], ""),
        (b"f", "co"),
        (b"fo", "cpng"),
        (b"foo", "cpnmu"),
        (b"foob", "cpnmuog"),
        (b"fooba", "cpnmuoj1"),
        (b"foobar", "cpnmuoj1e8"),
    ] {
        assert_eq!(
            base32hex_decode(text.as_bytes()),
            Some(data.to_vec()),
            "{text}"
        );
    }
    assert_eq!(base32hex_decode(b"0p9mhave-"), None, "not base32hex");
    assert_eq!(base32hex_decode(b"0w"), None, "w isn't base32hex");
    assert_eq!(base32hex_decode(b"cp"), None, "trailing bits set");
}

/// One case: what it is, the authority records, what they should prove.
type Case = (&'static str, Vec<Record>, Option<bool>);

/// The cases whose verdict for `apex` isn't what it should be (all of them are checked,
/// so a failure lists every case that is wrong).
fn wrong(apex: &str, cases: Vec<Case>) -> Vec<&'static str> {
    cases
        .into_iter()
        .filter(|(_, records, want)| proves(records.clone(), apex) != *want)
        .map(|(what, ..)| what)
        .collect()
}

/// REQ: DNS-011 (ADR-184) — the NSEC3 matching the closest encloser must not be a
/// delegation's (NS without SOA, or DNAME; RFC 6840 §4.1): the parent's record at
/// `bank.test.` says only that `bank.test.` is delegated, nothing about names below it.
#[test]
fn dns_011_opt_out_rejects_delegation_nsec3_as_encloser() {
    use RecordType::{DNAME, DS};
    let apex = "www.bank.test.";
    let with = |types: &[RecordType]| {
        vec![
            soa("test.", Proof::Secure),
            matching("test.", "bank.test.", types),
            span("test.", apex),
        ]
    };
    let cases = vec![
        ("an ordinary name: a proof", with(&[A, RRSIG]), Some(false)),
        ("a signed delegation's record", with(&[NS, DS, RRSIG]), None),
        ("an unsigned delegation's record", with(&[NS, RRSIG]), None),
        ("a DNAME", with(&[DNAME, RRSIG]), None),
    ];
    assert_eq!(wrong(apex, cases), Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — every NSEC3 of the proof is owned under one zone, a proper
/// ancestor of the delegation, with one set of hash parameters; an SOA in the answer is
/// that zone's.
#[test]
fn dns_011_opt_out_requires_one_parent_zone() {
    let apex = "shop.example.";
    let encloser = |zone: &str| {
        let hash = h("example.");
        nsec3(zone, &hash, step(&hash, true), true, APEX)
    };
    let soa_ex = || soa("example.", Proof::Secure);
    let ok = vec![soa_ex(), encloser("example."), span("example.", apex)];
    let mut extra = ok.clone();
    extra.push(span("other.test.", "x.other.test."));
    // A span around the name's hash as the other records compute it, but with another salt.
    let salted = {
        let hash = h(apex);
        let (from, to) = (step(&hash, false), step(&hash, true));
        nsec3_with("example.", &from, to, true, &[NS], (&[0xab], 0))
    };
    let cases = vec![
        ("all of example.: a proof", ok, Some(false)),
        (
            "two zones",
            vec![encloser("example."), span("other.test.", apex)],
            None,
        ),
        (
            "a zone that isn't above the name",
            vec![encloser("other.test."), span("other.test.", apex)],
            None,
        ),
        (
            "under the name itself",
            vec![encloser("shop.example."), span("shop.example.", apex)],
            None,
        ),
        (
            "another zone's SOA",
            vec![
                soa("other.test.", Proof::Secure),
                encloser("example."),
                span("example.", apex),
            ],
            None,
        ),
        ("an NSEC3 of another zone besides", extra, None),
        (
            "two sets of hash parameters",
            vec![soa_ex(), encloser("example."), salted],
            None,
        ),
    ];
    assert_eq!(wrong(apex, cases), Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — when the parent zone has an NSEC3 matching the name itself,
/// that record alone decides (the cut test), whatever span claims to cover the same hash.
#[test]
fn dns_011_opt_out_rejected_when_apex_has_own_nsec3() {
    use RecordType::DS;
    let apex = "shop.example.";
    let base = vec![
        soa("example.", Proof::Secure),
        matching("example.", "example.", APEX),
        span("example.", apex),
    ];
    let with = |types: &[RecordType]| {
        let mut v = base.clone();
        v.push(matching("example.", apex, types));
        v
    };
    let cases = vec![
        ("without it: a proof", base.clone(), Some(false)),
        ("an ordinary name", with(&[A, RRSIG]), None),
        ("a signed delegation", with(&[NS, DS, RRSIG]), None),
        ("an unsigned delegation", with(&[NS, RRSIG]), Some(false)),
    ];
    assert_eq!(wrong(apex, cases), Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — the NSEC3 that shows the cut (NS, neither SOA nor DS, at the
/// name's hash) must be the parent zone's: not a record with that hash as its first label
/// under another zone, and not next to another zone's records.
#[test]
fn dns_011_cut_nsec3_must_be_in_parent_zone() {
    let apex = "www.bank.test.";
    let cut = |zone: &str| matching(zone, apex, &[NS, RRSIG]);
    let cases = vec![
        (
            "the parent zone's record: a proof",
            vec![soa("bank.test.", Proof::Secure), cut("bank.test.")],
            Some(false),
        ),
        ("another zone's", vec![cut("other.test.")], None),
        ("under the name itself", vec![cut("www.bank.test.")], None),
        (
            "an ordinary name's record, and a cut from another zone",
            vec![
                matching("bank.test.", apex, &[A, RRSIG]),
                cut("other.test."),
            ],
            None,
        ),
        (
            "another zone's SOA",
            vec![soa("other.test.", Proof::Secure), cut("bank.test.")],
            None,
        ),
    ];
    assert_eq!(wrong(apex, cases), Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — an answer the validating handle calls insecure proves an
/// unsigned zone only through an insecure record of an unsigned top-level domain: the
/// name's own top-level domain, or the name itself when it has one label.
#[test]
fn dns_011_insecure_denial_needs_unsigned_tld() {
    let only = |owner: &str| vec![soa(owner, Proof::Insecure)];
    let apex = "bank.test.";
    let cases = vec![
        ("the name's top-level domain", only("test."), Some(false)),
        ("the name's own", only("bank.test."), None),
        ("an unrelated zone's", only("other.example."), None),
        ("an unrelated top-level domain's", only("other."), None),
        ("a name below", only("www.bank.test."), None),
        (
            "an unrelated zone's, next to secure records",
            vec![soa("other.example.", Proof::Insecure), span("test.", apex)],
            None,
        ),
        (
            "the top-level domain's signed SOA, next to an unrelated unsigned record",
            vec![
                soa("test.", Proof::Secure),
                soa("other.example.", Proof::Insecure),
            ],
            None,
        ),
    ];
    let deeper = vec![
        (
            "a deeper name: a two-label zone above it",
            only("bank.test."),
            None,
        ),
        (
            "a deeper name: a three-label zone above it",
            only("www.bank.test."),
            None,
        ),
        (
            "a deeper name: its top-level domain",
            only("test."),
            Some(false),
        ),
    ];
    let tld = vec![("a top-level domain: its own", only("xx."), Some(false))];
    let wildcard = vec![(
        "a wildcard below a top-level domain: its own (two labels)",
        only("*.com."),
        None,
    )];
    let mut all = wrong(apex, cases);
    all.extend(wrong("a.www.bank.test.", deeper));
    all.extend(wrong("xx.", tld));
    all.extend(wrong("*.com.", wildcard));
    assert_eq!(all, Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — a negative answer the validating handle returns as an error with
/// its proof (`DsAnswer::Denial`) proves nothing, whatever the proof and the records: that
/// arm returns `None` for every one.
#[test]
fn dns_011_ds_denial_returned_as_error_is_not_proof() {
    let apex = name("shop.example.");
    // Records that prove an unsigned delegation in an ordinary response.
    let m = nodata(vec![
        soa("example.", Proof::Secure),
        matching("example.", "example.", APEX),
        span("example.", "shop.example."),
    ]);
    let all = [
        Proof::Secure,
        Proof::Insecure,
        Proof::Bogus,
        Proof::Indeterminate,
    ];
    let wrong: Vec<_> = all
        .into_iter()
        .filter(|&proof| {
            ds_denial_verdict(
                DsAnswer::Denial {
                    proof,
                    response: &m,
                },
                &apex,
            )
            .is_some()
        })
        .collect();
    assert_eq!(wrong, Vec::<Proof>::new());
}

/// REQ: DNS-011 (ADR-184) — the proof reads NSEC3 records with at most 100 iterations
/// (RFC 9276 §3.2); records with more prove nothing, for the cut check and the Opt-Out rule
/// alike.
#[test]
fn dns_011_nsec3_iteration_cap_is_not_proof() {
    let cut = |iterations: u16| {
        let hash = hash_with("www.bank.test.", &[], iterations);
        let next = step(&hash, true);
        vec![
            soa("bank.test.", Proof::Secure),
            nsec3_with(
                "bank.test.",
                &hash,
                next,
                false,
                &[NS, RRSIG],
                (&[], iterations),
            ),
        ]
    };
    let cases = vec![
        ("a cut, 100 iterations", cut(100), Some(false)),
        ("a cut, 101 iterations", cut(101), None),
    ];
    let mut all = wrong("www.bank.test.", cases);
    let opt_out = |iterations: u16| {
        let (parent, apex) = (
            hash_with("example.", &[], iterations),
            hash_with("shop.example.", &[], iterations),
        );
        let params = (&[][..], iterations);
        vec![
            soa("example.", Proof::Secure),
            nsec3_with("example.", &parent, step(&parent, true), true, APEX, params),
            nsec3_with(
                "example.",
                &step(&apex, false),
                step(&apex, true),
                true,
                &[NS],
                params,
            ),
        ]
    };
    let cases = vec![
        ("an Opt-Out span, 100 iterations", opt_out(100), Some(false)),
        ("an Opt-Out span, 101 iterations", opt_out(101), None),
    ];
    all.extend(wrong("shop.example.", cases));
    assert_eq!(all, Vec::<&str>::new());
}

/// REQ: DNS-011 (ADR-184) — the proof hashes each name once, however many NSEC3 records the
/// answer holds (they share one set of parameters): the name for the cut check, the name
/// and its parent for the Opt-Out rule.
#[test]
fn dns_011_proof_hashes_each_name_once() {
    let apex = "www.bank.test.";
    let hash = h(apex);
    let mut records = vec![soa("bank.test.", Proof::Secure)];
    for i in 0..40 {
        records.push(span("bank.test.", &format!("n{i}.bank.test.")));
    }
    records.push(nsec3(
        "bank.test.",
        &hash,
        step(&hash, true),
        false,
        &[NS, RRSIG],
    ));
    let count = |f: &dyn Fn() -> bool| {
        NSEC3_HASHES.with(|c| c.set(0));
        let proven = f();
        (proven, NSEC3_HASHES.with(std::cell::Cell::get))
    };
    assert_eq!(
        count(&|| denies_ds_at_cut(&records, &name(apex))),
        (true, 1),
        "the cut check"
    );
    assert_eq!(
        count(&|| denies_ds_by_opt_out(&records, &name(apex))),
        (false, 2),
        "the Opt-Out rule (the name has an NSEC3 of its own: the cut check decides)"
    );
}

/// REQ: DNS-011 (ADR-184) — a zone proven unsigned is remembered for the smallest TTL of the
/// records that proved it, 15 minutes at most, and for the group that proved it only.
#[test]
fn dns_011_proven_zone_is_remembered_for_its_proof_ttl() {
    let v = Validator::new(&[], Arc::default());
    let t0 = std::time::Instant::now();
    let at = |secs| t0 + Duration::from_secs(secs);
    v.remember_insecure_at(1, "u.test".into(), Duration::from_mins(5), t0);
    assert!(
        v.known_insecure_at(1, "www.u.test", at(299)),
        "within its TTL"
    );
    assert!(
        !v.known_insecure_at(1, "www.u.test", at(300)),
        "not past it"
    );
    assert!(
        !v.known_insecure_at(2, "www.u.test", at(1)),
        "another group"
    );
    v.remember_insecure_at(1, "v.test".into(), Duration::from_hours(24), t0);
    assert!(v.known_insecure_at(1, "www.v.test", at(899)), "a day's TTL");
    assert!(
        !v.known_insecure_at(1, "www.v.test", at(900)),
        "capped at 15 minutes"
    );
    // The TTL is the smallest of the answer's authority records.
    let with_ttl = |ttl| {
        let mut r = soa("test.", Proof::Secure);
        r.ttl = ttl;
        r
    };
    let mut m = Message::response(1, OpCode::Query);
    m.authorities = vec![with_ttl(900), with_ttl(300), with_ttl(3600)];
    assert_eq!(proof_ttl(&m), Duration::from_mins(5));
    assert_eq!(
        proof_ttl(&Message::response(2, OpCode::Query)),
        Duration::ZERO,
        "no records: nothing to remember"
    );
}

/// REQ: DNS-011, NFR-001 (ADR-203) — when the memory of zones proven
/// unsigned is full, the zones whose proof expired make room first; only when every zone in it
/// still holds does the half that expires soonest go.
#[test]
fn dns_011_expired_proven_zones_make_room_first() {
    let t0 = std::time::Instant::now();
    let later = t0 + Duration::from_mins(2);
    let v = Validator::new(&[], Arc::default());
    // Half of the zones expire after a minute, the other half hold for 15 minutes.
    for i in 0..MAX_INSECURE_ZONES {
        let ttl = if i % 2 == 0 {
            Duration::from_mins(1)
        } else {
            INSECURE_FOR
        };
        v.remember_insecure_at(1, format!("z{i}.test"), ttl, t0);
    }
    v.remember_insecure_at(1, "new.test".into(), INSECURE_FOR, later);
    assert!(
        v.known_insecure_at(1, "www.z1.test", later),
        "a zone that still holds is kept"
    );
    assert!(
        v.known_insecure_at(1, "www.new.test", later),
        "the new zone"
    );
    assert_eq!(
        v.insecure.lock().len(),
        MAX_INSECURE_ZONES / 2 + 1,
        "the expired zones made room"
    );

    let v = Validator::new(&[], Arc::default());
    for i in 0..MAX_INSECURE_ZONES {
        v.remember_insecure_at(1, format!("z{i}.test"), INSECURE_FOR, t0);
    }
    v.remember_insecure_at(1, "new.test".into(), INSECURE_FOR, later);
    assert_eq!(
        v.insecure.lock().len(),
        MAX_INSECURE_ZONES / 2 + 1,
        "every zone still holds: half of them go, not all"
    );
    assert!(v.known_insecure_at(1, "www.new.test", later));
}

/// REQ: DNS-011, NFR-001 (ADR-203) — a memory full of zones that all still hold
/// keeps the half that holds longest: the soonest-expiring half goes, so a zone proven to hold
/// longer (as a rescue's proof with a long TTL) stays, and the new zone is added.
#[test]
fn dns_011_a_full_memory_evicts_the_soonest_expiring_half() {
    let t0 = std::time::Instant::now();
    let v = Validator::new(&[], Arc::default());
    // Each zone holds a millisecond longer than the one before; the rescued one longest.
    for i in 0..MAX_INSECURE_ZONES - 1 {
        let ttl = Duration::from_millis(1_000 + u64::try_from(i).unwrap());
        v.remember_insecure_at(1, format!("z{i}.test"), ttl, t0);
    }
    v.remember_insecure_at(1, "rescued.test".into(), Duration::from_mins(10), t0);
    v.remember_insecure_at(1, "new.test".into(), INSECURE_FOR, t0);
    let half = MAX_INSECURE_ZONES / 2;
    let known = |zone: &str| v.known_insecure_at(1, &format!("www.{zone}"), t0);
    assert_eq!(
        [
            known("z0.test"),
            known(&format!("z{}.test", half - 1)),
            known(&format!("z{half}.test")),
            known(&format!("z{}.test", MAX_INSECURE_ZONES - 2)),
            known("rescued.test"),
            known("new.test"),
        ],
        [false, false, true, true, true, true],
        "the soonest-expiring half went; the later half, the rescued zone and the new one stay"
    );
    assert_eq!(v.insecure.lock().len(), MAX_INSECURE_ZONES - half + 1);
}

/// REQ: DNS-011 (ADR-203) — a denial's SOA gives a hint only for a denial (NOERROR
/// or NXDOMAIN, no answer records), only when it is at or above the question's name, and only
/// with at least two labels; the deepest such SOA is the hint.
#[test]
fn dns_011_denial_zone_hint_needs_a_denial_and_an_ancestor_soa() {
    let q = name("x.u.test.");
    let reply = |rcode: ResponseCode, owners: &[&str], answer: bool| {
        let mut m = Message::response(1, OpCode::Query);
        m.metadata.response_code = rcode;
        m.authorities = owners.iter().map(|o| soa(o, Proof::Insecure)).collect();
        if answer {
            let data = RData::A(hickory_net::proto::rr::rdata::A::new(192, 0, 2, 1));
            m.answers = vec![Record::from_rdata(q.clone(), 300, data)];
        }
        m
    };
    let hint = |m: Message| denial_zone_hint(&m, &q);
    let u = Some("u.test".to_owned());
    assert_eq!(
        [
            ResponseCode::NoError,
            ResponseCode::NXDomain,
            ResponseCode::ServFail,
            ResponseCode::Refused,
            ResponseCode::FormErr,
            ResponseCode::NotImp,
        ]
        .map(|rc| hint(reply(rc, &["u.test."], false))),
        [u.clone(), u.clone(), None, None, None, None],
        "NODATA and NXDOMAIN only"
    );
    assert_eq!(
        hint(reply(ResponseCode::NoError, &["u.test."], true)),
        None,
        "answers"
    );
    assert_eq!(
        hint(reply(ResponseCode::NXDomain, &["other.test."], false)),
        None,
        "an SOA not at or above the name"
    );
    assert_eq!(
        hint(reply(ResponseCode::NXDomain, &["test."], false)),
        None,
        "an SOA of one label"
    );
    assert_eq!(
        hint(reply(ResponseCode::NXDomain, &["test.", "u.test."], false)),
        u,
        "the deepest of several"
    );
}

/// REQ: DNS-011 (ADR-184) — a name's zone candidates are its ancestors by label: a dot inside a
/// label (the label `a.z` under `example.`, as RFC 6763 instance names may have) is no zone cut,
/// so a remembered `z.example.` doesn't cover that name, while an ordinary name under it is.
#[test]
fn dns_011_a_dot_inside_a_label_is_not_a_zone_cut() {
    let v = Validator::new(&[], Arc::default());
    let t0 = std::time::Instant::now();
    v.remember_insecure_at(1, "z.example".into(), INSECURE_FOR, t0);
    let dotted = Name::from_ascii(r"a\.z.example.").unwrap();
    assert_eq!(dotted.num_labels(), 2, "one label holds the dot");
    let key = zone_key(&dotted);
    assert_eq!(
        key, r"a\.z.example",
        "the dot inside the label is escaped in the key"
    );
    assert_eq!(
        zone_candidates(&key),
        vec![key.clone()],
        "its only candidate"
    );
    assert!(
        !v.known_insecure_at(1, &key, t0),
        "not covered by z.example."
    );
    assert!(
        v.known_insecure_at(1, "www.z.example", t0),
        "an ordinary name under it is"
    );
}

/// REQ: DNS-011 (ADR-184) — a zone key keeps everything but the root's dot: a last label that
/// ends with a dot byte keeps its escape, so its candidates are its own ancestors by label;
/// and a key whose last backslash escapes nothing is no name and has no candidates.
#[test]
fn dns_011_a_zone_key_keeps_its_escapes() {
    let not_fqdn = Name::from_ascii(r"www.foo.com\.").unwrap();
    assert!(!not_fqdn.is_fqdn());
    assert_eq!(zone_key(&not_fqdn), r"www.foo.com\.", "not fully qualified");
    let labels: [&[u8]; 3] = [b"www", b"foo", b"com."];
    let fqdn = Name::from_labels(labels).unwrap();
    assert_eq!(zone_key(&fqdn), r"www.foo.com\.", "fully qualified");
    assert_eq!(
        zone_candidates(&zone_key(&fqdn)),
        vec![r"foo.com\.", r"www.foo.com\."],
        "its ancestors by label, none of them under `com.`"
    );
    assert_eq!(zone_candidates(r"www.foo.com\"), Vec::<String>::new());
    assert_eq!(zone_key(&Name::root()), "");
}

/// REQ: DNS-011 (ADR-203) — a denial's SOA gives a hint only when its owner has at least two
/// labels, counted as labels: an owner of one label that holds a dot (`a\.b`) gives none.
#[test]
fn dns_011_a_one_label_soa_owner_is_no_hint() {
    let denial = |owner: &str| {
        let mut m = Message::response(1, OpCode::Query);
        m.metadata.response_code = ResponseCode::NXDomain;
        m.authorities = vec![soa(owner, Proof::Insecure)];
        m
    };
    assert_eq!(
        denial_zone_hint(&denial(r"a\.b."), &name(r"x.a\.b.")),
        None,
        "one label"
    );
    assert_eq!(
        denial_zone_hint(&denial("u.test."), &name("x.u.test.")),
        Some("u.test".to_owned()),
        "two labels"
    );
}
