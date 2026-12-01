//! REQ: OBS-040, OBS-045 (ADR-225) — unit tests of the Service health overview's pure parts.

use super::*;

const NOW: u64 = 1_791_072_000 + 1234; // 2026-10-04T00:20:34Z

// REQ: OBS-045 — the four ranges, their buckets (each at most 300, the last holding now),
// and the two levels of detail; anything else is the caller's mistake.
#[test]
fn obs_045_range_detail_and_buckets() {
    assert_eq!(Range::parse(None).unwrap(), Range::SixHours);
    assert_eq!(Range::parse(Some("")).unwrap(), Range::SixHours);
    for (text, range, step, buckets, read) in [
        ("1h", Range::Hour, 60, 60, Step::Minute),
        ("6h", Range::SixHours, 300, 72, Step::Minute),
        ("24h", Range::Day, 300, 288, Step::Minute),
        ("7d", Range::Week, 3600, 168, Step::Hour),
    ] {
        let r = Range::parse(Some(text)).unwrap();
        assert_eq!((r, r.label(), r.step_seconds()), (range, text, step));
        let p = Plan::new(r, NOW);
        assert_eq!(p.buckets(), buckets, "{text}");
        assert!(p.buckets() <= MAX_BUCKETS);
        assert_eq!(p.to_s - p.from_s, r.seconds(), "{text}");
        assert!(
            p.from_s <= NOW && NOW < p.to_s,
            "{text}: the last bucket holds now"
        );
        assert_eq!(p.to_s % step, 0, "{text}: buckets start on their step");
        assert_eq!(p.read_step(), read, "{text}");
        let times = p.times();
        assert_eq!(times.len(), buckets);
        assert_eq!(p.index(times[0]), Some(0));
        assert_eq!(p.index(times[buckets - 1] + step - 1), Some(buckets - 1));
        assert_eq!(p.index(p.from_s - 1), None);
        assert_eq!(p.index(p.to_s), None);
    }
    for bad in ["2h", "1d", "week", "-6h"] {
        let e = Range::parse(Some(bad)).unwrap_err();
        assert_eq!(e.status, 400, "{bad}");
        assert!(e.detail.contains("`range`"), "{}", e.detail);
    }
    assert_eq!(Detail::parse(None).unwrap(), Detail::Full);
    assert_eq!(Detail::parse(Some("summary")).unwrap(), Detail::Summary);
    assert_eq!(Detail::parse(Some("full")).unwrap().label(), "full");
    assert_eq!(Detail::parse(Some("brief")).unwrap_err().status, 400);
}

// REQ: OBS-040 (ADR-225) — a sentence travels as a code, its parameters (whole numbers,
// numbers, or texts), and its English; names stay data.
#[test]
fn obs_040_coded_sentences_carry_numbers_and_names() {
    let c = Coded::new("upstream_down", "upstream quad9 isn't answering")
        .with("upstream", "quad9")
        .with("failures", 12_u64)
        .with("pct", 4.5);
    let v = serde_json::to_value(&c).unwrap();
    assert_eq!(
        v,
        serde_json::json!({
            "code": "upstream_down",
            "params": {"failures": 12, "pct": 4.5, "upstream": "quad9"},
            "text": "upstream quad9 isn't answering"
        })
    );
    let back: Coded = serde_json::from_value(v).unwrap();
    assert_eq!(back, c);
    // No parameters: none sent.
    let bare = serde_json::to_value(Coded::new("all_healthy", "all good")).unwrap();
    assert!(bare.get("params").is_none(), "{bare}");
}
