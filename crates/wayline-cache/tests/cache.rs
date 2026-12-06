//! DNS-006/007/008 behavior of the response cache.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wayline_cache::{
    Cache, CacheKey, CachePolicy, Client, Flight, Lookup, Outcome, Singleflight, Uncacheable,
};
use wayline_proto::{
    EdnsOut, NameBuf, Query, ResponseBuilder, build_query, ede, parse_query, rcode, records, rtype,
    summarize, ttl_at,
};

const SEED: u64 = 0x00C0_FFEE;

fn query_bytes(name: &str, qtype: u16, edns: Option<EdnsOut<'_>>, id: u16) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let n = NameBuf::from_presentation(name).unwrap();
    let len = build_query(&mut buf, id, &n, qtype, 1, true, edns).unwrap();
    buf[..len].to_vec()
}

/// An upstream answer with A records at the given TTLs, carrying an upstream OPT + EDE.
fn upstream_a(q: &Query<'_>, ttls: &[u32]) -> Vec<u8> {
    let mut out = [0u8; 1500];
    let mut b = ResponseBuilder::new(q, &mut out, rcode::NOERROR).unwrap();
    for (i, t) in ttls.iter().enumerate() {
        b.answer_a(*t, Ipv4Addr::new(192, 0, 2, i as u8)).unwrap();
    }
    let opt = EdnsOut {
        udp_payload: 4096,
        dnssec_ok: false,
        ede: Some((ede::OTHER, "from upstream")),
    };
    let len = b.finish(Some(opt)).unwrap();
    let mut v = out[..len].to_vec();
    v[0] = 0x55; // upstream ID differs from the client's
    v
}

fn upstream_negative(q: &Query<'_>, rc: u16, soa_ttl: Option<u32>) -> Vec<u8> {
    let mut out = [0u8; 512];
    let mut b = ResponseBuilder::new(q, &mut out, rc).unwrap();
    if let Some(t) = soa_ttl {
        b.authority_soa(t).unwrap();
    }
    let len = b.finish(None).unwrap();
    out[..len].to_vec()
}

fn key(q: &Query<'_>) -> CacheKey {
    CacheKey::new(q, q.qname.hash64(SEED), 0)
}

fn answer_ttls(resp: &[u8]) -> Vec<u32> {
    records(resp)
        .unwrap()
        .map(Result::unwrap)
        .filter(|r| !r.is_opt())
        .map(|r| ttl_at(resp, r.ttl_off).unwrap())
        .collect()
}

#[test]
fn dns_006_hit_rewrites_id_case_and_counts_down_ttls() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let msg = query_bytes("cdn.example.com", rtype::A, Some(EdnsOut::new(1232)), 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[300, 60]), t0)
        .unwrap();

    // A different client asks with 0x20 mixed case and a different ID.
    let mut msg2 = query_bytes(
        "cdn.example.com",
        rtype::A,
        Some(EdnsOut::new(1232)),
        0xBEEF,
    );
    msg2[13] = b'C';
    let q2 = parse_query(&msg2).unwrap();
    let mut out = [0u8; 1500];
    let client = Client::from_query(&q2, Some(EdnsOut::new(1232)));
    let Lookup::Hit { len, prefetch } = cache.get(
        &key(&q2),
        &q2.qname,
        &client,
        t0 + Duration::from_secs(20),
        &mut out,
    ) else {
        panic!("expected hit");
    };
    assert!(!prefetch);
    let resp = &out[..len];
    assert_eq!(u16::from_be_bytes([resp[0], resp[1]]), 0xBEEF);
    assert_eq!(resp[13], b'C', "client's question case echoed");
    assert_eq!(answer_ttls(resp), vec![280, 40]);
    let s = summarize(resp).unwrap();
    assert_eq!(s.answers, 2);
    // Upstream OPT (4096, EDE 0 "from upstream") replaced by ours (1232) carrying only the
    // upstream's numeric EDE info code with empty extra text (REQ: DNS-013, DNS-005, ADR-242).
    let opt = records(resp)
        .unwrap()
        .map(Result::unwrap)
        .find(wayline_proto::Record::is_opt)
        .unwrap();
    assert_eq!(opt.rclass, 1232);
    assert_eq!(opt.rdata(resp), &[0, 15, 0, 2, 0, 0]);
    assert!(
        !resp
            .windows(b"from upstream".len())
            .any(|w| w == b"from upstream"),
        "upstream EDE extra text must not be forwarded"
    );

    // Non-EDNS client: no OPT at all.
    let msg3 = query_bytes("cdn.example.com", rtype::A, Some(EdnsOut::new(1232)), 3);
    let q3 = parse_query(&msg3).unwrap();
    let client = Client::from_query(&q3, None);
    let Lookup::Hit { len, .. } = cache.get(&key(&q3), &q3.qname, &client, t0, &mut out) else {
        panic!()
    };
    assert!(summarize(&out[..len]).unwrap().opt_off.is_none());
}

#[test]
fn dns_006_key_separates_do_bit_and_view() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
        .unwrap();

    let mut d = EdnsOut::new(1232);
    d.dnssec_ok = true;
    let msg_do = query_bytes("example.com", rtype::A, Some(d), 2);
    let q_do = parse_query(&msg_do).unwrap();
    let mut out = [0u8; 1500];
    let c = Client::from_query(&q_do, None);
    assert_eq!(
        cache.get(&key(&q_do), &q_do.qname, &c, t0, &mut out),
        Lookup::Miss
    );

    let view1 = CacheKey::new(&q, q.qname.hash64(SEED), 1);
    let c = Client::from_query(&q, None);
    assert_eq!(cache.get(&view1, &q.qname, &c, t0, &mut out), Lookup::Miss);
}

/// REQ: DNS-006, DNS-011 (RFC 6840 §5.8; ADR-222) — an answer cached with AD gives it only to the
/// clients that set DO or AD, whichever client's query cached it: a client that set neither gets it
/// without AD; one that set AD, with or without an OPT record, or DO, gets AD. The same from the
/// cache, as a stale answer (serve-stale), and as a miss's answer is rendered; only that bit of the
/// header differs between them.
#[test]
fn dns_006_ad_reaches_only_clients_that_ask() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let stale = t0 + Duration::from_secs(400);
    let plain = Some(EdnsOut::new(1232));
    let with_do = Some(EdnsOut {
        dnssec_ok: true,
        ..EdnsOut::new(1232)
    });
    // A client's query for `ad.example` A: its ID, OPT record, and whether it sets AD.
    let ask = |id: u16, edns: Option<EdnsOut<'static>>, ad: bool| {
        let mut msg = query_bytes("ad.example", rtype::A, edns, id);
        if ad {
            msg[3] |= 0x20;
        }
        msg
    };
    // The upstream's answer to `q`, with AD.
    let with_ad = |q: &Query<'_>| {
        let mut resp = upstream_a(q, &[300]);
        resp[3] |= 0x20;
        resp
    };
    // Cached by a client that set neither (the key without DO) and by one that set DO.
    for edns in [plain, with_do] {
        let msg = ask(1, edns, false);
        let q = parse_query(&msg).unwrap();
        cache.insert(&key(&q), &q, &with_ad(&q), t0).unwrap();
    }
    let mut got = Vec::new();
    let mut others = Vec::new();
    for (id, (what, edns, ad)) in (2u16..).zip([
        ("neither", plain, false),
        ("AD only", plain, true),
        ("AD only, no OPT", None, true),
        ("DO only", with_do, false),
        ("DO and AD", with_do, true),
    ]) {
        let msg = ask(id, edns, ad);
        let q = parse_query(&msg).unwrap();
        let client = Client::from_query(&q, edns.map(|_| EdnsOut::new(1232)));
        let mut out = [0u8; 1500];
        let Lookup::Hit { len, .. } = cache.get(&key(&q), &q.qname, &client, t0, &mut out) else {
            panic!("{what}: a hit");
        };
        let fresh = u16::from_be_bytes([out[2], out[3]]);
        let len_stale = cache
            .get_stale(&key(&q), &q.qname, &client, stale, &mut out)
            .unwrap();
        let from_stale = u16::from_be_bytes([out[2], out[3]]);
        let len_render = Cache::render(&q, &with_ad(&q), &client, &mut out).unwrap();
        let rendered = u16::from_be_bytes([out[2], out[3]]);
        assert!(len > 0 && len_stale > 0 && len_render > 0, "{what}");
        let ad_of = |flags: u16| flags & 0x0020 != 0;
        got.push((what, [ad_of(fresh), ad_of(from_stale), ad_of(rendered)]));
        others.extend([fresh, from_stale, rendered].map(|f| f & !0x0020));
    }
    assert_eq!(
        got,
        [
            ("neither", [false; 3]),
            ("AD only", [true; 3]),
            ("AD only, no OPT", [true; 3]),
            ("DO only", [true; 3]),
            ("DO and AD", [true; 3]),
        ],
        "for each client: AD from the cache, from a stale entry, and on a miss's answer"
    );
    others.dedup();
    assert_eq!(
        others.len(),
        1,
        "the other flags are the same: {others:04x?}"
    );
}

#[test]
fn dns_006_hash_collision_is_a_miss_not_a_wrong_answer() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let a = query_bytes("a.example", rtype::A, None, 1);
    let qa = parse_query(&a).unwrap();
    let b = query_bytes("b.example", rtype::A, None, 1);
    let qb = parse_query(&b).unwrap();
    // Force identical keys for different names.
    let ka = CacheKey::new(&qa, 42, 0);
    let kb = CacheKey::new(&qb, 42, 0);
    assert_eq!(ka, kb);
    cache
        .insert(&ka, &qa, &upstream_a(&qa, &[300]), t0)
        .unwrap();
    let mut out = [0u8; 1500];
    let c = Client::from_query(&qb, None);
    assert_eq!(cache.get(&kb, &qb.qname, &c, t0, &mut out), Lookup::Miss);
}

#[test]
fn dns_006_ttl_clamps() {
    let policy = CachePolicy {
        min_ttl: 60,
        max_ttl: 600,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy);
    let t0 = Instant::now();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[5, 999_999]), t0)
        .unwrap();
    let mut out = [0u8; 1500];
    let c = Client::from_query(&q, None);
    let Lookup::Hit { len, .. } = cache.get(&key(&q), &q.qname, &c, t0, &mut out) else {
        panic!()
    };
    assert_eq!(answer_ttls(&out[..len]), vec![60, 600]);
    // Entry lifetime follows the clamped minimum (60 s).
    assert!(matches!(
        cache.get(
            &key(&q),
            &q.qname,
            &c,
            t0 + Duration::from_secs(59),
            &mut out
        ),
        Lookup::Hit { .. }
    ));
    assert_eq!(
        cache.get(
            &key(&q),
            &q.qname,
            &c,
            t0 + Duration::from_secs(61),
            &mut out
        ),
        Lookup::Expired
    );
}

#[test]
fn dns_006_negative_and_servfail_caching() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let msg = query_bytes("nope.example", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();

    // RFC 2308: negative answers without SOA are not cached.
    assert_eq!(
        cache.insert(
            &key(&q),
            &q,
            &upstream_negative(&q, rcode::NXDOMAIN, None),
            t0
        ),
        Err(Uncacheable::NegativeWithoutSoa)
    );
    // With SOA: cached for min(SOA ttl, minimum, negative_ttl_max).
    cache
        .insert(
            &key(&q),
            &q,
            &upstream_negative(&q, rcode::NXDOMAIN, Some(120)),
            t0,
        )
        .unwrap();
    let mut out = [0u8; 512];
    let c = Client::from_query(&q, None);
    let Lookup::Hit { len, .. } = cache.get(
        &key(&q),
        &q.qname,
        &c,
        t0 + Duration::from_secs(100),
        &mut out,
    ) else {
        panic!()
    };
    assert_eq!(summarize(&out[..len]).unwrap().rcode, rcode::NXDOMAIN);
    assert_eq!(
        cache.get(
            &key(&q),
            &q.qname,
            &c,
            t0 + Duration::from_secs(121),
            &mut out
        ),
        Lookup::Expired
    );

    // RFC 9520: SERVFAIL cached briefly (5 s default).
    let sf = query_bytes("broken.example", rtype::A, None, 1);
    let qs = parse_query(&sf).unwrap();
    cache
        .insert(
            &key(&qs),
            &qs,
            &upstream_negative(&qs, rcode::SERVFAIL, None),
            t0,
        )
        .unwrap();
    let c = Client::from_query(&qs, None);
    assert!(matches!(
        cache.get(
            &key(&qs),
            &qs.qname,
            &c,
            t0 + Duration::from_secs(4),
            &mut out
        ),
        Lookup::Hit { .. }
    ));
    assert_eq!(
        cache.get(
            &key(&qs),
            &qs.qname,
            &c,
            t0 + Duration::from_secs(6),
            &mut out
        ),
        // DNS-007: an expired SERVFAIL is a miss, never served stale.
        Lookup::Miss
    );

    // REFUSED and truncated answers are never cached.
    assert_eq!(
        cache.insert(
            &key(&q),
            &q,
            &upstream_negative(&q, rcode::REFUSED, Some(60)),
            t0
        ),
        Err(Uncacheable::Rcode(rcode::REFUSED))
    );
    let mut tc = upstream_a(&q, &[60]);
    tc[2] |= 0x02;
    assert_eq!(
        cache.insert(&key(&q), &q, &tc, t0),
        Err(Uncacheable::Truncated)
    );
}

#[test]
fn dns_006_rejects_mismatched_question() {
    let cache = Cache::new(CachePolicy::default());
    let a = query_bytes("asked.example", rtype::A, None, 1);
    let qa = parse_query(&a).unwrap();
    let b = query_bytes("other.example", rtype::A, None, 1);
    let qb = parse_query(&b).unwrap();
    let resp_for_b = upstream_a(&qb, &[300]);
    assert_eq!(
        cache.insert(&key(&qa), &qa, &resp_for_b, Instant::now()),
        Err(Uncacheable::QuestionMismatch)
    );
}

// REQ: DNS-007 — an expired SERVFAIL is a miss, not a stale answer: an hourly lookup that
// failed once must not get the old failure back for the whole stale window.
#[test]
fn dns_007_an_expired_servfail_is_never_served_stale() {
    let policy = CachePolicy {
        stale_max_age: 3600,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy);
    let t0 = Instant::now();
    let msg = query_bytes("10.10.168.192.in-addr.arpa", rtype::PTR, None, 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(
            &key(&q),
            &q,
            &upstream_negative(&q, rcode::SERVFAIL, None),
            t0,
        )
        .unwrap();
    let mut out = [0u8; 1500];
    let c = Client::from_query(&q, None);
    // Fresh for 5 s (RFC 9520).
    assert!(matches!(
        cache.get(
            &key(&q),
            &q.qname,
            &c,
            t0 + Duration::from_secs(2),
            &mut out
        ),
        Lookup::Hit { .. }
    ));
    // Then a miss, and nothing to serve stale.
    let later = t0 + Duration::from_secs(60);
    assert_eq!(
        cache.get(&key(&q), &q.qname, &c, later, &mut out),
        Lookup::Miss
    );
    assert!(
        cache
            .get_stale(&key(&q), &q.qname, &c, later, &mut out)
            .is_none()
    );
    // A good answer for the same name is still served stale.
    let msg = query_bytes("ok.example", rtype::A, None, 2);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[5]), t0)
        .unwrap();
    assert_eq!(
        cache.get(&key(&q), &q.qname, &c, later, &mut out),
        Lookup::Expired
    );
}

#[test]
fn dns_007_serve_stale_window() {
    let policy = CachePolicy {
        stale_max_age: 100,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy);
    let t0 = Instant::now();
    let msg = query_bytes("stale.example", rtype::A, Some(EdnsOut::new(1232)), 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[60]), t0)
        .unwrap();
    let mut out = [0u8; 1500];
    let edns = EdnsOut {
        udp_payload: 1232,
        dnssec_ok: false,
        ede: Some((ede::STALE_ANSWER, "")),
    };
    let c = Client::from_query(&q, Some(edns));
    let t = t0 + Duration::from_secs(90);
    assert_eq!(
        cache.get(&key(&q), &q.qname, &c, t, &mut out),
        Lookup::Expired
    );
    let len = cache
        .get_stale(&key(&q), &q.qname, &c, t, &mut out)
        .unwrap();
    assert_eq!(
        answer_ttls(&out[..len]),
        vec![30],
        "RFC 8767: stale TTL 30 s"
    );
    assert!(
        out[..len]
            .windows(2)
            .any(|w| w == ede::STALE_ANSWER.to_be_bytes())
    );
    // Beyond the stale window: gone.
    let late = t0 + Duration::from_secs(161);
    assert!(
        cache
            .get_stale(&key(&q), &q.qname, &c, late, &mut out)
            .is_none()
    );
    assert_eq!(
        cache.get(&key(&q), &q.qname, &c, late, &mut out),
        Lookup::Miss
    );
}

#[test]
fn dns_008_prefetch_signal_fires_once_when_hot_and_near_expiry() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let msg = query_bytes("hot.example", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[100]), t0)
        .unwrap();
    let c = Client::from_query(&q, None);
    let get = |secs| {
        cache.get(
            &key(&q),
            &q.qname,
            &c,
            t0 + Duration::from_secs(secs),
            &mut [0u8; 1500],
        )
    };
    // Hot but far from expiry: no prefetch.
    for _ in 0..3 {
        assert!(matches!(
            get(10),
            Lookup::Hit {
                prefetch: false,
                ..
            }
        ));
    }
    assert!(
        matches!(get(95), Lookup::Hit { prefetch: true, .. }),
        "hot + <10% TTL left"
    );
    assert!(
        matches!(
            get(96),
            Lookup::Hit {
                prefetch: false,
                ..
            }
        ),
        "only once"
    );
}

#[test]
fn dns_008_cold_entries_are_not_prefetched() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let msg = query_bytes("cold.example", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    cache
        .insert(&key(&q), &q, &upstream_a(&q, &[100]), t0)
        .unwrap();
    let c = Client::from_query(&q, None);
    let r = cache.get(
        &key(&q),
        &q.qname,
        &c,
        t0 + Duration::from_secs(95),
        &mut [0u8; 1500],
    );
    assert!(matches!(
        r,
        Lookup::Hit {
            prefetch: false,
            ..
        }
    ));
}

#[test]
fn dns_006_flush_by_name_and_subtree() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    for n in [
        "a.example.com",
        "b.example.com",
        "example.com",
        "example.net",
    ] {
        let m = query_bytes(n, rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    let ex = NameBuf::from_presentation("example.com").unwrap();
    assert_eq!(cache.flush_name(&ex, false), 1);
    assert_eq!(cache.flush_name(&ex, true), 2);
    assert_eq!(cache.stats().entries, 1);
    cache.flush_all();
    assert_eq!(cache.stats().entries, 0);
}

/// REQ: DNS-011, DNS-009 — several subtrees are flushed in one pass: every name at or below any of
/// them goes, and only those.
#[test]
fn dns_011_flush_several_subtrees_at_once() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    for n in [
        "a.corp.example",
        "corp.example",
        "x.lan.example",
        "keep.example",
    ] {
        let m = query_bytes(n, rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    let names = ["corp.example", "lan.example"].map(|n| NameBuf::from_presentation(n).unwrap());
    assert_eq!(cache.flush_subtrees(&names), 3);
    assert_eq!(cache.flush_subtrees(&[]), 0);
    assert_eq!(cache.stats().entries, 1, "keep.example stays");
}

/// REQ: DNS-011, DNS-009 — a conditional insert goes in only while its condition holds, checked
/// when the entry's shard is locked; an uncacheable answer is refused either way.
#[test]
fn dns_011_insert_if_checks_its_condition() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let m = query_bytes("cond.example", rtype::A, None, 1);
    let q = parse_query(&m).unwrap();
    let a = upstream_a(&q, &[300]);
    assert_eq!(cache.insert_if(&key(&q), &q, &a, t0, || false), Ok(false));
    assert_eq!(cache.stats().entries, 0, "not inserted");
    assert_eq!(cache.insert_if(&key(&q), &q, &a, t0, || true), Ok(true));
    assert_eq!(cache.stats().entries, 1, "inserted");
}

/// REQ: DNS-006 (T6.13) — inspecting a name lists each cached variant with its TTL and age,
/// without counting as a hit; the counted flush reports how many entries went.
#[test]
fn dns_006_inspect_and_counted_flush() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    for (n, t) in [
        ("www.example.com", rtype::A),
        ("www.example.com", rtype::AAAA),
        ("other.example", rtype::A),
    ] {
        let m = query_bytes(n, t, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    let name = NameBuf::from_presentation("WWW.Example.com").unwrap();
    let later = t0 + std::time::Duration::from_secs(40);
    let seen = cache.inspect(&name, later);
    assert_eq!(seen.len(), 2, "A and AAAA, not the other name");
    assert_eq!(seen[0].qtype, rtype::A);
    assert_eq!(seen[1].qtype, rtype::AAAA);
    assert!(
        seen.iter()
            .all(|e| e.ttl == 300 && e.age_secs == 40 && e.rcode == 0)
    );
    assert_eq!(cache.stats().hits, 0, "inspection isn't a hit");
    let none = cache.inspect(
        &NameBuf::from_presentation("nothing.example").unwrap(),
        later,
    );
    assert_eq!(none.len(), 0);
    assert_eq!(cache.flush_all_counted(), 3);
    assert_eq!(cache.stats().entries, 0);
}

/// REQ: DNS-006, OBS-003 (T6.15) — the top entries by hits, size, and nearest expiry, bounded
/// by the limit, and the makeup by kind (positive, NXDOMAIN, NODATA, stale) in one pass.
#[test]
fn dns_006_top_entries_and_makeup() {
    use wayline_cache::{Makeup, TopBy};
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let mut out = [0u8; 512];
    // a: TTL 300, 5 hits; b: TTL 60, 2 hits; c: TTL 600, no hits.
    for (n, ttl, hits) in [
        ("a.example", 300, 5),
        ("b.example", 60, 2),
        ("c.example", 600, 0),
    ] {
        let m = query_bytes(n, rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[ttl]), t0)
            .unwrap();
        let c = Client::from_query(&q, None);
        for _ in 0..hits {
            assert!(matches!(
                cache.get(&key(&q), &q.qname, &c, t0, &mut out),
                Lookup::Hit { .. }
            ));
        }
    }
    let m = query_bytes("gone.example", rtype::A, None, 1);
    let q = parse_query(&m).unwrap();
    cache
        .insert(
            &key(&q),
            &q,
            &upstream_negative(&q, rcode::NXDOMAIN, Some(30)),
            t0,
        )
        .unwrap();
    let hits_before = cache.stats().hits;
    let names = |v: &[wayline_cache::TopEntry]| -> Vec<String> {
        v.iter()
            .map(|e| {
                let mut n = NameBuf::default();
                wayline_proto::read_name_uncompressed(&e.name, 0, &mut n).unwrap();
                n.display().to_string()
            })
            .collect()
    };
    let later = t0 + std::time::Duration::from_secs(45);
    let (top, makeup) = cache.top(TopBy::Hits, 2, later);
    assert_eq!(names(&top), ["a.example", "b.example"]);
    assert_eq!(top[0].info.hits, 5);
    assert_eq!(
        makeup,
        Makeup {
            positive: 3,
            nxdomain: 1,
            nodata: 0,
            servfail: 0,
            stale: 1,
            validated: 0
        },
        "gone.example (NXDOMAIN, TTL 30) is stale at 45 s"
    );
    // Nearest expiry: only fresh entries; b (60 s) before a (300 s) before c (600 s).
    let (top, _) = cache.top(TopBy::Expiring, 10, later);
    assert_eq!(names(&top), ["b.example", "a.example", "c.example"]);
    let (top, _) = cache.top(TopBy::Bytes, 10, later);
    assert_eq!(top.len(), 4);
    assert!(top.windows(2).all(|w| w[0].info.bytes >= w[1].info.bytes));
    // limit 0: the makeup alone.
    let (top, m0) = cache.top(TopBy::Hits, 0, later);
    assert!(top.is_empty() && m0 == makeup);
    assert_eq!(cache.stats().hits, hits_before, "looking isn't a hit");
}

/// REQ: DNS-006 — `top` bounds what it allocates whatever limit it is given: the API clamps to 200,
/// but the function is public, so an absurd limit must neither overflow (`limit + 1`) nor reserve
/// that much memory (`CodeQL` `rust/uncontrolled-allocation-size`).
#[test]
fn dns_006_top_bounds_its_limit() {
    use wayline_cache::TopBy;
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    for name in ["a.example", "b.example", "c.example"] {
        let m = query_bytes(name, rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    for limit in [
        usize::MAX,
        usize::MAX - 1,
        1 << 40,
        wayline_cache::MAX_TOP + 1,
    ] {
        let (top, makeup) = cache.top(TopBy::Hits, limit, t0);
        assert_eq!(top.len(), 3, "limit {limit}");
        assert_eq!(makeup.positive, 3, "limit {limit}");
    }
}

/// REQ: DNS-006 (T6.15) — what a full scan costs: run with
/// `cargo test --release -p wayline-cache --test cache dns_006_top_cost -- --ignored --nocapture`.
#[test]
#[ignore = "timing: run by hand"]
fn dns_006_top_cost() {
    use wayline_cache::TopBy;
    let cache = Cache::new(CachePolicy {
        max_bytes: 256 << 20,
        ..CachePolicy::default()
    });
    let t0 = Instant::now();
    for i in 0..100_000 {
        let m = query_bytes(&format!("host{i}.example.com"), rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    let entries = cache.stats().entries;
    let start = Instant::now();
    let (top, _) = cache.top(TopBy::Hits, 50, t0);
    let took = start.elapsed();
    println!(
        "top 50 of {entries} entries: {took:?} ({} returned)",
        top.len()
    );
}

#[test]
fn dns_006_byte_budget_is_respected() {
    let policy = CachePolicy {
        max_bytes: 64 * 1024,
        shards: 4,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy);
    let t0 = Instant::now();
    for i in 0..5000 {
        let m = query_bytes(&format!("host{i}.example.com"), rtype::A, None, 1);
        let q = parse_query(&m).unwrap();
        cache
            .insert(&key(&q), &q, &upstream_a(&q, &[300]), t0)
            .unwrap();
    }
    let s = cache.stats();
    assert!(s.bytes <= 64 * 1024, "{} bytes", s.bytes);
    assert!(s.evictions > 0);
}

/// REQ: OBS-021 (T11.2) — names asked again after they were evicted, while their answers would
/// still be fresh, count as hits a bigger cache would have served (estimated, cumulative by
/// size); the peak memory is kept. Lookups themselves are untouched.
#[test]
fn obs_021_cache_sizing_estimates() {
    let policy = CachePolicy {
        max_bytes: 64 * 1024,
        shards: 4,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy);
    let t0 = Instant::now();
    // About 1.5 times what fits, asked in a cycle: each round re-inserts evicted names.
    let names = 64 * 1024 / 250 * 3 / 2;
    for round in 0..10u64 {
        let now = t0 + Duration::from_secs(round);
        for i in 0..names {
            let m = query_bytes(&format!("host{i}.example.com"), rtype::A, None, 1);
            let q = parse_query(&m).unwrap();
            cache
                .insert(&key(&q), &q, &upstream_a(&q, &[300]), now)
                .unwrap();
        }
    }
    let s = cache.stats();
    assert!(s.ghost_hits[2] > 0, "{s:?}");
    assert!(
        s.ghost_hits[0] <= s.ghost_hits[1] && s.ghost_hits[1] <= s.ghost_hits[2],
        "cumulative: {s:?}"
    );
    assert_eq!(s.ghost_hits[2] % 16, 0, "a 1-in-16 sample, scaled");
    assert!(s.peak_bytes >= s.bytes && s.peak_bytes > 0);
    // Answers that would have expired don't count: a TTL of 1 s, re-inserted 5 s later.
    let cache = Cache::new(CachePolicy {
        max_bytes: 64 * 1024,
        shards: 4,
        ..CachePolicy::default()
    });
    for round in 0..10u64 {
        let now = t0 + Duration::from_secs(round * 5);
        for i in 0..names {
            let m = query_bytes(&format!("host{i}.example.com"), rtype::A, None, 1);
            let q = parse_query(&m).unwrap();
            cache
                .insert(&key(&q), &q, &upstream_a(&q, &[1]), now)
                .unwrap();
        }
    }
    assert_eq!(cache.stats().ghost_hits, [0; 3]);
}

#[tokio::test]
async fn dns_006_singleflight_coalesces_identical_misses() {
    let sf = Singleflight::new();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    let k = key(&q);
    let soon = Instant::now() + Duration::from_secs(2);
    let Flight::Leader(guard) = sf.join(k, q.qname.as_wire(), soon) else {
        panic!("first is leader")
    };
    let Flight::Follower(w) = sf.join(k, q.qname.as_wire(), soon) else {
        panic!("second follows")
    };
    let waiter = tokio::spawn(w.wait());
    guard.complete(Arc::from(&b"answer"[..]), 3);
    assert_eq!(
        waiter.await.unwrap(),
        Outcome::Answered(Arc::from(&b"answer"[..]), 3)
    );
    assert!(sf.is_empty());

    // REQ: DNS-006 (ADR-197) — a leader that goes away without an outcome leaves its followers
    // to resolve on their own.
    let Flight::Leader(guard) = sf.join(k, q.qname.as_wire(), soon) else {
        panic!()
    };
    let Flight::Follower(w) = sf.join(k, q.qname.as_wire(), soon) else {
        panic!()
    };
    drop(guard);
    assert_eq!(w.wait().await, Outcome::Abandoned);
}

/// REQ: DNS-006 (ADR-197) — a request that got no answer gives that outcome to every query
/// waiting on it, however many: none of them resolves on its own. The request leaves the map
/// first, so a query that arrives after it leads a request of its own.
#[tokio::test]
async fn dns_006_a_failed_request_gives_every_waiting_query_its_outcome() {
    let sf = Singleflight::new();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    let (k, name) = (key(&q), q.qname.as_wire());
    let soon = Instant::now() + Duration::from_secs(2);
    let Flight::Leader(guard) = sf.join(k, name, soon) else {
        panic!("first is leader")
    };
    let waiting: Vec<_> = (0..100)
        .map(|_| match sf.join(k, name, soon) {
            Flight::Follower(w) => tokio::spawn(w.wait()),
            Flight::Leader(_) => panic!("one leader"),
        })
        .collect();
    assert_eq!(guard.followers(), 100);
    assert_eq!(sf.len(), 1);
    guard.fail();
    assert!(sf.is_empty(), "the request has left the map");
    for w in waiting {
        assert_eq!(w.await.unwrap(), Outcome::Failed);
    }
    assert!(
        matches!(sf.join(k, name, soon), Flight::Leader(_)),
        "a query after it leads its own"
    );
}

/// REQ: DNS-006 (ADR-197) — when the leader's own try fails, it may try once more within the
/// time left until the latest deadline of the queries waiting on it: not when none waits (its
/// own deadline doesn't count), not once every deadline has passed, and never past the latest
/// (an earlier deadline that joins later doesn't shorten it).
#[test]
fn dns_006_a_second_try_runs_within_the_waiting_queries_time() {
    let sf = Singleflight::new();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    let (k, name) = (key(&q), q.qname.as_wire());
    let (t, s, any) = (Instant::now(), Duration::from_secs(1), Duration::ZERO);
    let Flight::Leader(guard) = sf.join(k, name, t + 2 * s) else {
        panic!("first is leader")
    };
    assert_eq!(
        guard.retry_within(t, any),
        None,
        "no query waits: no second try"
    );
    let Flight::Follower(_a) = sf.join(k, name, t + s) else {
        panic!("follows")
    };
    assert_eq!(guard.retry_within(t, any), Some(s));
    let Flight::Follower(_b) = sf.join(k, name, t + 3 * s) else {
        panic!("follows")
    };
    let Flight::Follower(_c) = sf.join(k, name, t + 2 * s) else {
        panic!("follows")
    };
    assert_eq!(
        guard.retry_within(t, any),
        Some(3 * s),
        "the latest deadline"
    );
    assert_eq!(
        guard.retry_within(t + 2 * s, any),
        Some(s),
        "what is left of it"
    );
    assert_eq!(
        guard.retry_within(t + 3 * s, any),
        None,
        "every deadline has passed"
    );
    assert_eq!(guard.retry_within(t + 4 * s, any), None);
}

/// REQ: DNS-006 (ADR-197) — no second try with less than the least time the leader asks for:
/// 99 ms left of a 100 ms least is none; 100 ms is a try of 100 ms.
#[test]
fn dns_006_no_second_try_with_less_than_the_least_time_left() {
    let sf = Singleflight::new();
    let msg = query_bytes("example.com", rtype::A, None, 1);
    let q = parse_query(&msg).unwrap();
    let (k, name) = (key(&q), q.qname.as_wire());
    let (t, least) = (Instant::now(), Duration::from_millis(100));
    let Flight::Leader(guard) = sf.join(k, name, t) else {
        panic!("first is leader")
    };
    let end = t + Duration::from_secs(2);
    let Flight::Follower(_waiting) = sf.join(k, name, end) else {
        panic!("follows")
    };
    let at = |left_ms: u64| end.checked_sub(Duration::from_millis(left_ms)).unwrap();
    assert_eq!(guard.retry_within(at(99), least), None, "99 ms left");
    assert_eq!(
        guard.retry_within(at(100), least),
        Some(least),
        "100 ms left"
    );
    assert_eq!(
        guard.retry_within(at(1_000), least),
        Some(Duration::from_secs(1))
    );
}

/// REQ: DNS-015 (T9.9) — keys scoped to different client subnets never share an entry; an
/// unscoped key is unchanged by `with_ecs(0)`.
#[test]
fn dns_015_ecs_scoped_keys() {
    let req = query_bytes("cdn.example", rtype::A, None, 1);
    let q = parse_query(&req).unwrap();
    let base = CacheKey::new(&q, q.qname.hash64(SEED), 0);
    assert_eq!(base.with_ecs(0), base);
    assert_eq!(base.ecs(), 0);
    let (a, b) = (
        base.with_ecs((1 << 62) | 0xCB_0071),
        base.with_ecs((1 << 62) | 0xCB_0072),
    );
    assert_ne!(a, b);
    assert_ne!(a, base);
    let cache = Cache::new(CachePolicy::default());
    let client = Client::from_query(&q, None);
    let resp = upstream_a(&q, &[300]);
    let now = Instant::now();
    cache.insert(&a, &q, &resp, now).unwrap();
    let mut out = [0u8; 1500];
    assert!(matches!(
        cache.get(&a, &q.qname, &client, now, &mut out),
        Lookup::Hit { .. }
    ));
    assert!(matches!(
        cache.get(&b, &q.qname, &client, now, &mut out),
        Lookup::Miss
    ));
    assert!(matches!(
        cache.get(&base, &q.qname, &client, now, &mut out),
        Lookup::Miss
    ));
}

/// An upstream answer whose only record is an OPT counted as an answer is unusable: neither
/// rendered (it used to come out with ANCOUNT 1, no records, and ARCOUNT underflowed) nor
/// cached.
#[test]
fn dns_006_opt_counted_as_an_answer_is_unusable() {
    let req = query_bytes("opt.example", rtype::A, None, 7);
    let q = parse_query(&req).unwrap();
    let mut resp = [0u8; 512];
    let b = ResponseBuilder::new(&q, &mut resp, rcode::NOERROR).unwrap();
    let len = b.finish(Some(EdnsOut::new(1232))).unwrap();
    resp[7] = 1; // ANCOUNT
    resp[11] = 0; // ARCOUNT
    let client = Client::from_query(&q, None);
    let mut out = [0u8; 512];
    assert!(Cache::render(&q, &resp[..len], &client, &mut out).is_none());
    let cache = Cache::new(CachePolicy::default());
    assert_eq!(
        cache.insert(&key(&q), &q, &resp[..len], Instant::now()),
        Err(Uncacheable::Malformed)
    );
}

/// REQ: NFR-004 — bytes after an upstream answer's last record (fuzz target `cache_response`)
/// are dropped: kept, they sat between the records and the client's OPT, and the answer
/// didn't parse.
#[test]
fn nfr_004_bytes_after_the_last_record_are_dropped() {
    let req = query_bytes("fuzz.example.com", rtype::A, Some(EdnsOut::new(1232)), 7);
    let q = parse_query(&req).unwrap();
    let client = Client::from_query(&q, Some(EdnsOut::new(1232)));
    for with_opt in [false, true] {
        let mut resp = [0u8; 512];
        let mut b = ResponseBuilder::new(&q, &mut resp, rcode::NOERROR).unwrap();
        b.answer_a(300, Ipv4Addr::new(192, 0, 2, 1)).unwrap();
        let len = b.finish(with_opt.then(|| EdnsOut::new(1232))).unwrap();
        let mut v = resp[..len].to_vec();
        v.extend_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00]);
        let mut out = [0u8; 512];
        let n = Cache::render(&q, &v, &client, &mut out).unwrap();
        assert!(summarize(&out[..n]).is_ok(), "render, opt {with_opt}");
        let cache = Cache::new(CachePolicy::default());
        let now = Instant::now();
        cache.insert(&key(&q), &q, &v, now).unwrap();
        let Lookup::Hit { len, .. } = cache.get(&key(&q), &q.qname, &client, now, &mut out) else {
            panic!("cached but missed");
        };
        assert!(summarize(&out[..len]).is_ok(), "get, opt {with_opt}");
        assert_eq!(answer_ttls(&out[..len]), vec![300]);
    }
}

/// REQ: DNS-005, DNS-006 — a cached answer larger than the caller's buffer (a UDP worker's
/// 4 KiB) is served truncated from the cache: TC=1, the client's question and OPT, no
/// records. It is a hit, not a miss that resolves the name upstream again.
#[test]
fn dns_005_oversized_cached_answer_is_truncated_not_missed() {
    let cache = Cache::new(CachePolicy::default());
    let now = Instant::now();
    let req = query_bytes("big.example", rtype::TXT, Some(EdnsOut::new(1232)), 9);
    let q = parse_query(&req).unwrap();
    let mut resp = vec![0u8; 8192];
    let mut b = ResponseBuilder::new(&q, &mut resp, rcode::NOERROR).unwrap();
    let mut rdata = vec![255u8];
    rdata.extend_from_slice(&[b'x'; 255]);
    for _ in 0..20 {
        b.answer_rdata(None, rtype::TXT, 300, &rdata).unwrap();
    }
    let len = b.finish(None).unwrap();
    assert!(len > 4096);
    cache.insert(&key(&q), &q, &resp[..len], now).unwrap();
    let client = Client::from_query(&q, Some(EdnsOut::new(1232)));

    let mut small = [0u8; 4096];
    let got = cache.get(&key(&q), &q.qname, &client, now, &mut small);
    let Lookup::Hit { len: n, .. } = got else {
        unreachable!("a cached answer that doesn't fit must still be a hit: {got:?}");
    };
    let s = summarize(&small[..n]).unwrap();
    assert!(s.header.flags.tc(), "truncated");
    assert_eq!(
        (s.header.ancount, s.header.arcount),
        (0, 1),
        "question and OPT only"
    );
    assert_eq!(&small[12..q.question_end], q.question_bytes());

    let mut big = [0u8; 8192];
    let got = cache.get(&key(&q), &q.qname, &client, now, &mut big);
    let Lookup::Hit { len: n, .. } = got else {
        unreachable!("{got:?}");
    };
    let s = summarize(&big[..n]).unwrap();
    assert!(!s.header.flags.tc());
    assert_eq!(s.header.ancount, 20);
    assert_eq!(cache.stats().hits, 2);
}

/// The answer section of `resp`: each record's owner, type and RDATA, in order.
fn answer_records(resp: &[u8]) -> Vec<(String, u16, Vec<u8>)> {
    records(resp)
        .unwrap()
        .map(Result::unwrap)
        .filter(|r| r.section == wayline_proto::Section::Answer)
        .map(|r| {
            let mut owner = NameBuf::default();
            wayline_proto::read_name(resp, r.name_off, &mut owner).unwrap();
            (owner.display().to_string(), r.rtype, r.rdata(resp).to_vec())
        })
        .collect()
}

/// REQ: DNS-011 (issue #78) — a validated answer is put in CNAME-chain order once, before it
/// is cached; the cache then serves its records in the order they were stored: from a hit, as
/// a stale answer, and after a dump and reload (`cache.bin`).
#[test]
fn dns_011_order_cache_hit_stale_and_reload_keep_the_record_order() {
    let policy = CachePolicy {
        stale_max_age: 100,
        ..CachePolicy::default()
    };
    let cache = Cache::new(policy.clone());
    let t0 = Instant::now();
    let req = query_bytes("www.example.com", rtype::A, Some(EdnsOut::new(1232)), 1);
    let q = parse_query(&req).unwrap();
    let www = NameBuf::from_presentation("www.example.com").unwrap();
    let cdn = NameBuf::from_presentation("cdn.example.net").unwrap();
    // Stand-in RRSIG RDATA: the cache doesn't read it.
    let sig = [7u8; 24];
    let mut buf = [0u8; 1500];
    let mut builder = ResponseBuilder::new(&q, &mut buf, rcode::NOERROR).unwrap();
    builder
        .answer_rdata(Some(&www), rtype::CNAME, 300, cdn.as_wire())
        .unwrap();
    builder
        .answer_rdata(Some(&www), rtype::RRSIG, 300, &sig)
        .unwrap();
    builder
        .answer_rdata(Some(&cdn), rtype::A, 60, &[192, 0, 2, 2])
        .unwrap();
    builder
        .answer_rdata(Some(&cdn), rtype::A, 60, &[192, 0, 2, 1])
        .unwrap();
    builder
        .answer_rdata(Some(&cdn), rtype::RRSIG, 60, &sig)
        .unwrap();
    let len = builder.finish(Some(EdnsOut::new(1232))).unwrap();
    let stored = answer_records(&buf[..len]);
    assert_eq!(stored.len(), 5);
    cache.insert(&key(&q), &q, &buf[..len], t0).unwrap();
    let client = Client::from_query(&q, Some(EdnsOut::new(1232)));
    let mut out = [0u8; 1500];

    let Lookup::Hit { len, .. } = cache.get(
        &key(&q),
        &q.qname,
        &client,
        t0 + Duration::from_secs(10),
        &mut out,
    ) else {
        panic!("expected a hit");
    };
    assert_eq!(answer_records(&out[..len]), stored, "a hit");

    // Past the addresses' 60 s, inside the stale window.
    let stale_at = t0 + Duration::from_secs(90);
    assert_eq!(
        cache.get(&key(&q), &q.qname, &client, stale_at, &mut out),
        Lookup::Expired
    );
    let len = cache
        .get_stale(&key(&q), &q.qname, &client, stale_at, &mut out)
        .unwrap();
    assert_eq!(answer_records(&out[..len]), stored, "a stale answer");

    let mut dump = Vec::new();
    assert_eq!(cache.dump(t0, 1, &mut dump).unwrap(), 1);
    let after = Cache::new(policy);
    let hash = |wire: &[u8]| {
        let mut name = NameBuf::default();
        wayline_proto::read_name_uncompressed(wire, 0, &mut name).ok()?;
        Some(name.hash64(SEED))
    };
    assert_eq!(after.load(&dump, t0, 1, hash).unwrap(), 1);
    let Lookup::Hit { len, .. } = after.get(&key(&q), &q.qname, &client, t0, &mut out) else {
        panic!("expected a hit after the reload");
    };
    assert_eq!(answer_records(&out[..len]), stored, "after a reload");
}

fn upstream_with_ede(
    q: &Query<'_>,
    rc: u16,
    ip: Option<Ipv4Addr>,
    code: u16,
    text: &str,
) -> Vec<u8> {
    let mut buf = [0u8; 512];
    let mut b = ResponseBuilder::new(q, &mut buf, rc).unwrap();
    if let Some(a) = ip {
        b.answer_a(60, a).unwrap();
    }
    let len = b
        .finish(Some(EdnsOut {
            udp_payload: 4096,
            dnssec_ok: false,
            ede: Some((code, text)),
        }))
        .unwrap();
    buf[..len].to_vec()
}

fn opt_rdata(msg: &[u8]) -> Option<Vec<u8>> {
    records(msg)
        .unwrap()
        .map(Result::unwrap)
        .find(wayline_proto::Record::is_opt)
        .map(|r| r.rdata(msg).to_vec())
}

/// REQ: DNS-013, DNS-005, DNS-006, DNS-007 (ADR-242) — cached answers (including RFC 9520
/// cached SERVFAILs) and rendered answers preserve the upstream's numeric EDE info code without
/// extra text for EDNS clients, omit OPT/EDE for non-EDNS clients, and let Wayline's own EDE
/// (such as EDE 3 Stale Answer) override the stored code.
#[test]
fn dns_013_cache_preserves_upstream_ede_code_without_text() {
    let cache = Cache::new(CachePolicy::default());
    let t0 = Instant::now();
    let mut out = [0u8; 1500];

    // 1. Positive NOERROR answer with EDE 17 ("filtered by upstream policy").
    let msg = query_bytes("filtered.example", rtype::A, Some(EdnsOut::new(1232)), 10);
    let q = parse_query(&msg).unwrap();
    let upstream_resp = upstream_with_ede(
        &q,
        rcode::NOERROR,
        Some(Ipv4Addr::UNSPECIFIED),
        ede::FILTERED,
        "filtered by upstream policy",
    );
    cache.insert(&key(&q), &q, &upstream_resp, t0).unwrap();

    let edns_client = Client::from_query(&q, Some(EdnsOut::new(1232)));
    let Lookup::Hit { len, .. } = cache.get(&key(&q), &q.qname, &edns_client, t0, &mut out) else {
        panic!("expected cache hit");
    };
    assert_eq!(opt_rdata(&out[..len]), Some(vec![0, 15, 0, 2, 0, 17]));
    assert!(!out[..len].windows(20).any(|w| w == b"filtered by upstream"));

    let no_edns_client = Client::from_query(&q, None);
    let Lookup::Hit { len, .. } = cache.get(&key(&q), &q.qname, &no_edns_client, t0, &mut out)
    else {
        panic!("expected cache hit");
    };
    assert_eq!(opt_rdata(&out[..len]), None);

    // Serve-stale overrides the stored upstream EDE 17 with Wayline's own EDE 3.
    let stale_client = Client::from_query(
        &q,
        Some(EdnsOut {
            udp_payload: 1232,
            dnssec_ok: false,
            ede: Some((ede::STALE_ANSWER, "")),
        }),
    );
    let len = cache
        .get_stale(
            &key(&q),
            &q.qname,
            &stale_client,
            t0 + Duration::from_secs(90),
            &mut out,
        )
        .unwrap();
    assert_eq!(
        opt_rdata(&out[..len]),
        Some(vec![0, 15, 0, 2, 0, ede::STALE_ANSWER as u8])
    );

    // 2. RFC 9520 cached SERVFAIL with upstream EDE 6 ("upstream dnssec detail").
    let sf_msg = query_bytes("bogus.example", rtype::A, Some(EdnsOut::new(1232)), 11);
    let sf_q = parse_query(&sf_msg).unwrap();
    let sf_resp = upstream_with_ede(
        &sf_q,
        rcode::SERVFAIL,
        None,
        ede::DNSSEC_BOGUS,
        "upstream dnssec detail",
    );
    cache.insert(&key(&sf_q), &sf_q, &sf_resp, t0).unwrap();
    let sf_client = Client::from_query(&sf_q, Some(EdnsOut::new(1232)));
    let Lookup::Hit { len, .. } = cache.get(&key(&sf_q), &sf_q.qname, &sf_client, t0, &mut out)
    else {
        panic!("expected cached SERVFAIL hit");
    };
    assert_eq!(summarize(&out[..len]).unwrap().rcode, rcode::SERVFAIL);
    assert_eq!(
        opt_rdata(&out[..len]),
        Some(vec![0, 15, 0, 2, 0, ede::DNSSEC_BOGUS as u8])
    );
    assert!(!out[..len].windows(15).any(|w| w == b"upstream dnssec"));

    // 3. Uncacheable REFUSED + EDE 15 rendered directly via `Cache::render` keeps code only.
    let ref_msg = query_bytes("refused.example", rtype::A, Some(EdnsOut::new(1232)), 12);
    let ref_q = parse_query(&ref_msg).unwrap();
    let ref_resp = upstream_with_ede(
        &ref_q,
        rcode::REFUSED,
        None,
        ede::BLOCKED,
        "upstream block note",
    );
    let len = Cache::render(
        &ref_q,
        &ref_resp,
        &Client::from_query(&ref_q, Some(EdnsOut::new(1232))),
        &mut out,
    )
    .unwrap();
    assert_eq!(summarize(&out[..len]).unwrap().rcode, rcode::REFUSED);
    assert_eq!(
        opt_rdata(&out[..len]),
        Some(vec![0, 15, 0, 2, 0, ede::BLOCKED as u8])
    );
    let len = Cache::render(
        &ref_q,
        &ref_resp,
        &Client::from_query(&ref_q, None),
        &mut out,
    )
    .unwrap();
    assert_eq!(opt_rdata(&out[..len]), None);
}
