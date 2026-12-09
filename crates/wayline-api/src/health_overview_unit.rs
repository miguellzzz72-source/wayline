//! REQ: OBS-040, OBS-045 (ADR-225) — unit tests of the Service health overview's pure parts.

// Fixtures name nodes and parts with their one-letter labels.
#![allow(clippy::many_single_char_names)]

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

// ---- The overview from parts (ADR-225).

use super::parts::{
    LAT_BUCKETS, OverviewPart, PART_BYTES, PART_MARKERS, PART_PEERS, PART_REASONS, PART_TEXT,
    PART_UPSTREAMS, PartQuery, PartRecent, PartUpstream, PeerReport, SLO_MINUTES, SelfReport,
};
use crate::model::{Annotation, ClusterNode, ClusterSource, ClusterView, Health, TimeBucket};

/// OBS-015's own thresholds (the server hands in its constants).
fn obs015() -> Thresholds {
    Thresholds {
        servfail_degraded_pct: 5.0,
        servfail_severe_pct: 25.0,
        min_queries: 50,
    }
}

fn reason(level: &str, code: &str, node: Option<&str>) -> HealthReason {
    HealthReason {
        level: level.into(),
        code: code.into(),
        summary: format!("{code} in words"),
        params: BTreeMap::new(),
        node: node.map(Into::into),
        link: Some("#/".into()),
    }
}

fn health(reasons: Vec<HealthReason>) -> Health {
    let level = if reasons.iter().any(|r| r.level == "severe") {
        "severe"
    } else if reasons.is_empty() {
        "healthy"
    } else {
        "degraded"
    };
    Health {
        level: level.into(),
        reasons,
        checked_at: String::new(),
        missing_nodes: Vec::new(),
        maintenance: Vec::new(),
    }
}

fn view(enabled: bool, nodes: Vec<ClusterNode>) -> ClusterView {
    ClusterView {
        enabled,
        cluster_id: None,
        name: None,
        this_node: None,
        newest_config_seq: 1,
        healthy: true,
        checks: Vec::new(),
        nodes,
        events: Vec::new(),
        authority: None,
        conflicts: Vec::new(),
        failover: None,
        source: None,
        host: None,
        rollout: None,
    }
}

fn node(id: &str, role: &str, up: bool) -> ClusterNode {
    ClusterNode {
        node_id: id.into(),
        site: id.into(),
        role: role.into(),
        version: "0.9.0".into(),
        up,
        connected: up,
        last_seen_seconds_ago: if up { 2 } else { 40 },
        ..ClusterNode::default()
    }
}

fn recent(queries: u64, servfail: u64, stale: u64) -> PartRecent {
    let mut hist = vec![0; LAT_BUCKETS];
    hist[2] = queries; // every answer within 0.25 ms
    PartRecent {
        queries,
        answered: queries,
        servfail,
        stale,
        slow: 0,
        hist,
    }
}

fn part(id: &str) -> OverviewPart {
    OverviewPart {
        node_id: id.into(),
        version: "0.9.0".into(),
        me: SelfReport {
            ready: true,
            ..SelfReport::default()
        },
        ..OverviewPart::default()
    }
}

fn inputs(parts: Vec<(&str, OverviewPart)>, v: ClusterView, h: Health) -> Inputs {
    let this = parts.first().map_or("local", |(id, _)| *id).to_owned();
    Inputs {
        range: Range::Hour,
        detail: Detail::Full,
        plan: Plan::new(Range::Hour, NOW),
        now_s: NOW,
        this_id: this.clone(),
        this_label: this,
        parts: parts
            .into_iter()
            .map(|(id, p)| LabelledPart {
                id: id.into(),
                label: id.into(),
                part: p,
            })
            .collect(),
        view: v,
        health: h,
        missing: Vec::new(),
        thresholds: obs015(),
        slo: crate::slo::Settings::default(),
        in_scope: None,
    }
}

// REQ: OBS-040, OBS-015 (ADR-225) — one health model: the Resolution signal takes
// OBS-015's own SERVFAIL thresholds over the same 5 minutes, so at 4 % SERVFAIL the banner and the
// signal are both healthy, at 6 % both degraded, at 30 % both severe; under 50 queries nothing is
// judged; answers served stale count against resolution; a burning objective degrades its signal.
#[test]
fn obs_040_signal_levels_follow_obs_015() {
    let at = |servfail: u64, stale: u64, reasons: Vec<HealthReason>| {
        let mut p = part("local");
        p.recent = recent(1000, servfail, stale);
        assemble(inputs(
            vec![("local", p)],
            view(false, vec![]),
            health(reasons),
        ))
    };
    let o = at(40, 0, vec![]);
    assert_eq!(
        (o.status.level.as_str(), o.signals.resolution.level.as_str()),
        ("healthy", "healthy"),
        "4 %"
    );
    assert_eq!(o.signals.resolution.servfail_pct, Some(4.0));
    assert_eq!(o.signals.resolution.success_pct, Some(96.0));
    assert_eq!(o.status.headline.code, "all_healthy");
    let o = at(60, 0, vec![reason("degraded", "servfail_rate", None)]);
    assert_eq!(
        (o.status.level.as_str(), o.signals.resolution.level.as_str()),
        ("degraded", "degraded"),
        "6 %"
    );
    assert_eq!(o.status.headline.code, "servfail_rate");
    let o = at(300, 0, vec![reason("severe", "servfail_rate", None)]);
    assert_eq!(
        (o.status.level.as_str(), o.signals.resolution.level.as_str()),
        ("severe", "severe"),
        "30 %"
    );
    // Stale answers count against resolution (the banner's servfail_rate counts SERVFAIL only).
    let o = at(30, 30, vec![]);
    assert_eq!(o.signals.resolution.level, "degraded", "3 % + 3 % stale");
    assert_eq!(o.signals.resolution.stale_pct, Some(3.0));
    // Too few to judge.
    let mut p = part("local");
    p.recent = recent(20, 20, 0);
    let o = assemble(inputs(
        vec![("local", p)],
        view(false, vec![]),
        health(vec![]),
    ));
    assert_eq!(o.signals.resolution.level, "healthy");
    // A burning objective: its signal at least degraded, and no thresholds of their own.
    let burn = |objective: &str| {
        let mut r = reason("degraded", "slo_burn", None);
        r.params.insert("objective".into(), objective.into());
        r
    };
    let o = at(1, 0, vec![burn("availability"), burn("latency")]);
    assert_eq!(o.signals.resolution.level, "degraded");
    assert!(o.signals.resolution.burning);
    assert_eq!(o.signals.latency.level, "degraded");
    assert_eq!(o.signals.resolution.target_pct, Some(99.9));
    assert_eq!(o.signals.latency.target_ms, Some(250));
    let o = at(1, 0, vec![]);
    assert_eq!(o.signals.latency.level, "healthy");
    assert_eq!(
        o.signals.latency.p95_ms,
        Some(0.25),
        "the bucket's upper edge"
    );
}

// REQ: OBS-040, OBS-015 (ADR-225) — the tile is never healthier than
// the banner: OBS-015 judges SERVFAIL per node, so a small node at 30 % beside a busy one at 0 %
// makes the banner severe (its `servfail_rate`), and the tile too, though the cluster's sum is 3 %.
#[test]
fn obs_040_the_tile_is_never_healthier_than_the_banner() {
    let mut pi = part("pi");
    pi.recent = recent(1000, 300, 0);
    let mut hl = part("hl");
    hl.recent = recent(9000, 0, 0);
    let banner = health(vec![reason("severe", "servfail_rate", Some("pi"))]);
    let o = assemble(inputs(
        vec![("pi", pi.clone()), ("hl", hl.clone())],
        view(false, vec![]),
        banner,
    ));
    assert_eq!(o.signals.resolution.servfail_pct, Some(3.0), "the sum");
    assert_eq!(
        (o.status.level.as_str(), o.signals.resolution.level.as_str()),
        ("severe", "severe")
    );
    let degraded = health(vec![reason("degraded", "servfail_rate", Some("pi"))]);
    let o = assemble(inputs(
        vec![("pi", pi), ("hl", hl)],
        view(false, vec![]),
        degraded,
    ));
    assert_eq!(o.signals.resolution.level, "degraded");
}

// REQ: OBS-040, OBS-042 (ADR-225) — a node's state says what was
// measured: its own checks carried by heartbeats, from more than one observer. Not heard here but
// heard by another node: "no contact" (a link, not the node). Heard by nobody: "unreachable",
// never "not answering" (reachability alone never draws that). Its own probes failing: "not
// answering". A witness is "reachable"; a node in maintenance is "maintenance".
#[test]
#[allow(clippy::too_many_lines)] // one cluster, every state
fn obs_040_nodes_say_what_was_measured() {
    let mut me = node("a1", "primary", true);
    me.this_node = true;
    let pi = node("pi", "replica", false);
    let gone = node("gone", "replica", false);
    let sick = node("sick", "replica", true);
    let mut w = node("w", "replica", true);
    w.witness = true;
    let mut m = node("m", "replica", false);
    m.maintenance = Some(NodeMaintenance {
        until: "2026-10-04T02:00:00Z".into(),
        ..NodeMaintenance::default()
    });
    // Known here from the registry only (no link by design): not judged by this node.
    let mut far = node("far", "replica", false);
    far.link = "none".into();
    // Its heartbeat here is older than 15 s, but its part of the read arrived.
    let late = node("late", "replica", false);
    let mut a1 = part("a1");
    a1.peers = vec![PeerReport {
        node_id: "pi".into(),
        up: false,
        seen_ago_seconds: 40,
        ..PeerReport::default()
    }];
    // `sick` hears pi, whose last report says it answers 120 a minute, and `far`.
    let mut sick_part = part("sick");
    sick_part.me.probe_failing = true;
    let heard = |id: &str, ago: u64| PeerReport {
        node_id: id.into(),
        up: true,
        seen_ago_seconds: ago,
        ready: true,
        probe_failing: false,
        answers_last_minute: 120,
        sync_error: None,
    };
    sick_part.peers = vec![heard("pi", 3), heard("far", 4)];
    let mut i = inputs(
        vec![("a1", a1), ("sick", sick_part), ("late", part("late"))],
        view(true, vec![me, pi, gone, sick, w, m, far, late]),
        health(vec![reason("degraded", "node_down", Some("gone"))]),
    );
    i.missing = vec![
        MissingNode {
            node: "gone".into(),
            reason: "not_connected".into(),
        },
        MissingNode {
            node: "pi".into(),
            reason: "older_version".into(),
        },
    ];
    let o = assemble(i);
    let row = |id: &str| o.nodes.iter().find(|n| n.id == id).unwrap().clone();
    assert_eq!(o.nodes[0].id, "a1", "this node first");
    assert_eq!(
        (row("a1").state.as_str(), row("a1").contact.as_str()),
        ("answering", "heard")
    );
    assert_eq!(row("a1").observer.as_deref(), Some("a1"));
    let pi = row("pi");
    assert_eq!(
        (pi.state.as_str(), pi.contact.as_str()),
        ("no_contact", "partial")
    );
    assert_eq!(pi.observer.as_deref(), Some("sick"), "whose observation");
    assert_eq!(pi.answers_last_minute, Some(120));
    assert_eq!(pi.seen_ago_seconds, Some(3), "the freshest observer");
    assert_eq!(pi.history, "older_version", "not \"missing\"");
    assert!(pi.history_note.is_some());
    let gone = row("gone");
    assert_eq!(
        (gone.state.as_str(), gone.contact.as_str()),
        ("unreachable", "silent")
    );
    assert_eq!(gone.observer, None);
    assert_eq!(gone.history, "missing");
    // Not linked here by design, heard by `sick`: what `sick` hears, not "no contact".
    let far = row("far");
    assert_eq!(
        (far.state.as_str(), far.contact.as_str()),
        ("answering", "heard")
    );
    assert_eq!(far.observer.as_deref(), Some("sick"));
    // Its part arrived over this node's link: heard, whatever its heartbeat's age.
    let late = row("late");
    assert_eq!(
        (late.state.as_str(), late.contact.as_str()),
        ("answering", "heard")
    );
    assert_eq!(late.observer.as_deref(), Some("a1"));
    assert_eq!(
        late.seen_ago_seconds,
        Some(0),
        "the part's age (now), not its heartbeat's (40 s)"
    );
    assert_eq!(row("sick").state, "not_answering");
    assert_eq!(row("w").state, "reachable");
    assert_eq!(row("w").role, "witness");
    assert_eq!(row("w").history, "none");
    assert_eq!(row("m").state, "maintenance");
    let s = &o.signals.nodes;
    assert_eq!(
        (
            s.total,
            s.answering,
            s.no_contact,
            s.unreachable,
            s.not_answering,
            s.maintenance
        ),
        (7, 3, 1, 1, 1, 1),
        "the witness isn't counted"
    );
    assert_eq!(s.level, "degraded", "node_down's own level");
    assert!(
        o.nodes.iter().all(|n| n.link.is_none()),
        "not available yet"
    );
}

// REQ: OBS-040, OBS-045, OBS-011 (ADR-225) — upstreams by name, every node
// together: answers summed, the worst breaker and where it isn't closed, shares; never an address
// or a URL; past 16, the quietest fold into `other`.
#[test]
#[allow(clippy::too_many_lines)] // one fixture, several rules
fn obs_045_upstreams_by_name_never_by_address() {
    let up = |name: &str, total: u64, breaker: &str| PartUpstream {
        name: name.into(),
        transport: "dot".into(),
        groups: vec!["default".into()],
        breaker: breaker.into(),
        configured: true,
        answers: vec![total; 60],
        total,
        servfail: total / 10,
        hist: vec![total; LAT_BUCKETS],
        ..PartUpstream::default()
    };
    // Every bucket has data, but the first ten (a new install).
    let with_data = |mut p: OverviewPart| {
        p.series.answers = (0..60).map(|b| (b >= 10).then_some(1)).collect();
        p
    };
    let mut a = with_data(part("a"));
    a.upstreams = vec![up("quad9", 600, "closed"), up("cloudflare", 200, "closed")];
    let mut b = with_data(part("b"));
    b.upstreams = vec![up("quad9", 400, "open")];
    let mut i = inputs(
        vec![("a", a.clone()), ("b", b)],
        view(false, vec![]),
        health(vec![]),
    );
    i.health = health(vec![reason("degraded", "upstream_down", Some("b"))]);
    let o = assemble(i);
    let q = o.upstreams.iter().find(|u| u.name == "quad9").unwrap();
    assert_eq!((q.answers_total, q.breaker.as_str()), (1000, "open"));
    assert_eq!(q.benched_on, vec!["b".to_owned()]);
    assert_eq!(q.share_pct, Some(83.33));
    assert_eq!(q.success_pct, Some(90.0));
    assert_eq!(q.answers.len(), 60);
    assert_eq!(q.answers[10], Some(1000), "both nodes, per bucket");
    assert_eq!(q.answers[9], None, "no data there: null, not 0");
    assert_eq!(q.transport, "dot");
    assert!(q.configured && !q.folded);
    assert_eq!(
        (o.signals.upstreams.total, o.signals.upstreams.benched),
        (2, 1)
    );
    assert_eq!(o.signals.upstreams.level, "degraded");
    let text = serde_json::to_string(&o).unwrap();
    assert!(!text.contains("://"), "no URL: {text}");
    // REQ: OBS-040 — a node that counted quad9 without sending its answers per
    // bucket: they aren't known, so none are drawn; the total still holds them.
    let mut c = with_data(part("c"));
    c.upstreams = vec![PartUpstream {
        answers: Vec::new(),
        ..up("quad9", 50, "closed")
    }];
    let o = assemble(inputs(
        vec![("a", a.clone()), ("c", c)],
        view(false, vec![]),
        health(vec![]),
    ));
    let q = o.upstreams.iter().find(|u| u.name == "quad9").unwrap();
    assert_eq!(q.answers_total, 650);
    assert!(q.answers.is_empty(), "{:?}", q.answers);
    // REQ: OBS-040 — an upstream really named `other` stays its own row beside a
    // node's sum past its cap; one no node is configured with any more still shows its answers,
    // with its state unknown, and isn't counted among the upstreams.
    let mut d = with_data(part("d"));
    d.upstreams = vec![
        up("other", 300, "closed"),
        PartUpstream {
            folded: true,
            ..up("other", 70, "closed")
        },
        PartUpstream {
            configured: false,
            breaker: String::new(),
            transport: "other".into(),
            ..up("retired", 20, "closed")
        },
    ];
    let o = assemble(inputs(vec![("d", d)], view(false, vec![]), health(vec![])));
    let named: Vec<(&str, bool, u64)> = o
        .upstreams
        .iter()
        .map(|u| (u.name.as_str(), u.folded, u.answers_total))
        .collect();
    assert_eq!(
        named,
        [
            ("other", false, 300),
            ("retired", false, 20),
            ("other", true, 70)
        ],
        "the folded row last"
    );
    let retired = o.upstreams.iter().find(|u| u.name == "retired").unwrap();
    assert_eq!(
        (retired.breaker.as_str(), retired.configured),
        ("unknown", false)
    );
    assert_eq!(
        o.signals.upstreams.total, 1,
        "only `other`, the configured one"
    );
    // Past the cap.
    let mut many = part("a");
    many.upstreams = (0..20)
        .map(|k| up(&format!("u{k:02}"), 100 - k, "closed"))
        .collect();
    let o = assemble(inputs(
        vec![("a", many)],
        view(false, vec![]),
        health(vec![]),
    ));
    assert_eq!(o.upstreams.len(), MAX_UPSTREAMS);
    let other = o.upstreams.last().unwrap();
    assert_eq!((other.name.as_str(), other.folded), ("other", true));
    assert_eq!(other.answers_total, (15..20).map(|k| 100 - k).sum::<u64>());
    assert_eq!(o.signals.upstreams.total, 20, "the signal counts them all");
}

fn bucket(start: u64, total: u32, servfail: &[(&str, u32)], stale: u32) -> TimeBucket {
    let mut b = TimeBucket {
        start_unix_seconds: start,
        total,
        ..TimeBucket::default()
    };
    let sf: u32 = servfail.iter().map(|(_, n)| n).sum();
    if sf > 0 {
        b.by_rcode.insert("SERVFAIL".into(), sf);
    }
    b.by_rcode.insert("NOERROR".into(), total - sf);
    for (status, n) in servfail {
        b.servfail_by_status.insert((*status).into(), *n);
    }
    if stale > 0 {
        b.by_status.insert("stale".into(), stale);
    }
    b.by_status.insert("dropped".into(), 0);
    let mut row = vec![0u32; LAT_BUCKETS];
    row[7] = total; // ≤ 10 ms
    b.latency_hist.insert("upstream".into(), row.clone());
    b.latency_hist.insert("upstream:quad9".into(), row);
    b.flow.insert("su:forwarded/quad9".into(), total - sf);
    b.flow.insert("ur:quad9/SERVFAIL".into(), sf);
    b
}

// REQ: OBS-040 (ADR-225) — a node sums its own buckets: answers, SERVFAIL split
// into what an upstream said and what the resolver gave itself, stale, latency from the buckets,
// its upstreams' answers from the flow joints; the cluster sums the parts; nothing is drawn before
// the first data.
#[test]
fn obs_040_series_are_summed_and_start_with_the_data() {
    let plan = Plan::new(Range::Hour, NOW);
    let t = plan.times();
    let buckets = vec![
        bucket(t[50], 100, &[("forwarded", 3), ("servfail", 2)], 4),
        bucket(t[51], 200, &[("servfail", 5)], 0),
        bucket(t[51] + 30, 1, &[], 0), // a second row for the same minute: summed
    ];
    let (s, ups) = parts::part_series(&buckets, &plan);
    assert_eq!(s.answers[49], None);
    assert_eq!(s.answers[50], Some(100));
    assert_eq!(s.answers[51], Some(201));
    assert_eq!((s.servfail_upstream[50], s.servfail_resolver[50]), (3, 2));
    assert_eq!(s.stale[50], 4);
    assert_eq!(
        (s.queries[50], s.queries[51]),
        (100, 201),
        "queries per bucket"
    );
    assert_eq!(ups.len(), 1);
    assert_eq!(ups[0].name, "quad9");
    assert_eq!(ups[0].total, 95 + 195 + 1);
    assert_eq!(ups[0].servfail, 10);
    assert_eq!(ups[0].answers[51], 196);
    let mut p = part("local");
    p.series = s;
    p.upstreams = ups;
    let o = assemble(inputs(
        vec![("local", p.clone()), ("other", p)],
        view(false, vec![]),
        health(vec![]),
    ));
    let series = o.series.unwrap();
    assert_eq!(series.answers[50], Some(200), "two nodes");
    assert_eq!(series.answers[10], None, "before the first data");
    assert_eq!(o.collecting_since_unix_seconds, Some(t[50]));
    let cause = |c: &str| {
        series
            .servfail_causes
            .iter()
            .find(|x| x.cause == c)
            .unwrap()
            .counts[50]
    };
    assert_eq!(
        (cause("upstream"), cause("resolver"), cause("other")),
        (Some(6), Some(4), Some(0))
    );
    let before = |c: &str| {
        series
            .servfail_causes
            .iter()
            .find(|x| x.cause == c)
            .unwrap()
            .counts[10]
    };
    assert_eq!(
        before("upstream"),
        None,
        "before the first data: null, not 0"
    );
    assert_eq!(series.p95_ms[50], Some(10.0));
    assert_eq!(series.clients[50], None, "parts carry no client sets");
    assert_eq!(series.clients_or_more.len(), series.clients.len());
    assert!(!series.clients_or_more[50]);
    assert!(!o.signals.clients.available);
}

// REQ: OBS-040 (ADR-225) — a percentile is the edge of the bucket it falls in (5 s
// and more is 5000); no answers, none.
#[test]
fn obs_040_percentiles_are_bucket_edges() {
    let mut h = vec![0u64; LAT_BUCKETS];
    h[3] = 90; // ≤ 0.5 ms
    h[16] = 10; // over 5 s
    assert_eq!(bound_ms(&h, 0.50), Some(0.5));
    assert_eq!(bound_ms(&h, 0.95), Some(5000.0));
    assert_eq!(bound_ms(&[0; LAT_BUCKETS], 0.5), None);
}

/// A part at every cap, each name and sentence at its longest, every count as a node answering
/// 10,000 queries a second has them (an hour's answers in a bucket: 8 digits).
fn part_at_the_caps() -> OverviewPart {
    use parts::{PART_GROUPS, PART_NAME, PART_PARAMS};
    let n = MAX_BUCKETS;
    let hour = 36_000_000_u64;
    let long = "x".repeat(PART_TEXT);
    let width = PART_NAME;
    let named = |k: usize| format!("{k:0>width$}");
    let mut p = part(&named(0));
    p.series = parts::PartSeries {
        answers: vec![Some(hour); n],
        queries: vec![hour; n],
        servfail: vec![hour; n],
        stale: vec![hour; n],
        servfail_upstream: vec![hour; n],
        servfail_resolver: vec![hour; n],
        hist: vec![vec![hour; LAT_BUCKETS]; n],
    };
    p.upstreams = (0..PART_UPSTREAMS)
        .map(|k| PartUpstream {
            name: named(k),
            transport: "dnscrypt".into(),
            groups: (0..PART_GROUPS).map(named).collect(),
            breaker: "half_open".into(),
            configured: true,
            folded: false,
            answers: vec![hour; n],
            total: hour * 168,
            servfail: hour * 168,
            hist: vec![hour * 168; LAT_BUCKETS],
        })
        .collect();
    p.recent = PartRecent {
        hist: vec![hour; LAT_BUCKETS],
        ..recent(hour, hour, hour)
    };
    p.slo_minutes = (0..SLO_MINUTES as u64)
        .map(|m| [NOW + m * 60, 600_000, 600_000, 600_000, 600_000])
        .collect();
    p.reasons = (0..PART_REASONS)
        .map(|k| {
            let mut r = HealthReason {
                summary: long.clone(),
                node: Some(named(k)),
                link: Some(long.clone()),
                ..reason("degraded", "list_failing", None)
            };
            for q in 0..PART_PARAMS {
                r.params.insert(named(q), named(q).into());
            }
            r
        })
        .collect();
    p.markers = (0..PART_MARKERS)
        .map(|k| Annotation {
            t: "2026-10-04T00:20:34.000Z".into(),
            t_unix_ms: NOW * 1000 + k as u64,
            kind: "upstream.breaker".into(),
            summary: "x".repeat(crate::annotations_api::MAX_TEXT),
            seq: Some(u64::MAX),
            source: Some(named(k)),
            version: Some(named(k)),
            unclean_shutdown: Some(true),
            rules_delta: Some(i64::MIN),
            stage: Some(named(k)),
            upstream: Some(named(k)),
            state: Some(named(k)),
            href: Some(named(k)),
            ..Annotation::default()
        })
        .collect();
    p.peers = (0..PART_PEERS)
        .map(|k| PeerReport {
            node_id: named(k),
            up: true,
            seen_ago_seconds: u64::from(u32::MAX),
            ready: true,
            probe_failing: true,
            answers_last_minute: 600_000,
            sync_error: Some(long.clone()),
        })
        .collect();
    p
}

// REQ: OBS-045, CLU-004 (ADR-225) — what a peer sends is already summed: a 7-day
// part at every cap (300 buckets, 32 upstreams, 64 peers, 50 markers, 48 reasons, the longest
// texts) is at most 256 KiB, well under the cluster channel's 1 MiB frame; and a part that came
// bigger is cut back to the caps before it is used.
#[test]
fn obs_045_a_part_at_the_caps_is_small() {
    // What a node sends: its part, bounded.
    let p = part_at_the_caps().bounded(MAX_BUCKETS);
    let bytes = serde_json::to_vec(&p).unwrap().len();
    eprintln!("obs_045: a part at every cap is {bytes} bytes");
    assert!(bytes <= 256 * 1024, "{bytes} bytes");
    // A peer that sends more than the caps.
    let mut big = p.clone();
    big.series.answers = vec![Some(1); 5000];
    big.upstreams.extend(p.upstreams.clone());
    big.peers.extend(p.peers.clone());
    big.markers.extend(p.markers.clone());
    big.reasons.extend(p.reasons.clone());
    big.reasons[0].summary = "y".repeat(50_000);
    let cut = big.bounded(MAX_BUCKETS);
    assert_eq!(cut.series.answers.len(), MAX_BUCKETS);
    assert_eq!(cut.upstreams.len(), PART_UPSTREAMS);
    assert_eq!(cut.peers.len(), PART_PEERS);
    assert_eq!(cut.markers.len(), PART_MARKERS);
    assert_eq!(cut.reasons.len(), PART_REASONS);
    assert_eq!(cut.reasons[0].summary.chars().count(), PART_TEXT);
    let bytes = serde_json::to_vec(&cut).unwrap().len();
    assert!(bytes <= 256 * 1024, "{bytes} bytes once cut");
}

/// Every text of `p` (names, sentences, parameters) filled with `c`, as long as its cap allows
/// in characters.
fn filled(mut p: OverviewPart, c: char) -> OverviewPart {
    let fill = |s: &mut String| *s = std::iter::repeat_n(c, s.chars().count().max(1)).collect();
    fill(&mut p.node_id);
    fill(&mut p.version);
    for u in &mut p.upstreams {
        fill(&mut u.name);
        u.groups.iter_mut().for_each(fill);
    }
    for r in &mut p.reasons {
        fill(&mut r.level);
        fill(&mut r.code);
        fill(&mut r.summary);
        r.node.iter_mut().for_each(fill);
        r.link.iter_mut().for_each(fill);
        let params = std::mem::take(&mut r.params);
        r.params = params
            .into_iter()
            .enumerate()
            .map(|(k, (_, _))| {
                let key: String = std::iter::repeat_n(c, 60)
                    .chain(format!("{k}").chars())
                    .collect();
                (key, CodedParam::Text(std::iter::repeat_n(c, 64).collect()))
            })
            .collect();
    }
    for a in &mut p.markers {
        a.t = std::iter::repeat_n(c, 64).collect();
        fill(&mut a.kind);
        fill(&mut a.summary);
        for s in [
            &mut a.source,
            &mut a.version,
            &mut a.stage,
            &mut a.upstream,
            &mut a.state,
            &mut a.href,
        ] {
            s.iter_mut().for_each(fill);
        }
    }
    for peer in &mut p.peers {
        fill(&mut peer.node_id);
        peer.sync_error.iter_mut().for_each(fill);
    }
    p.me.sync_error = Some(std::iter::repeat_n(c, PART_TEXT).collect());
    p
}

// REQ: OBS-045, CLU-004 (ADR-225) — the 256 KiB bound holds whatever the texts hold: names and
// sentences are cut by characters, and a part whose texts take 4 bytes a character, or 6 once
// escaped (control characters), is trimmed to the budget (the oldest markers, then the least
// serious reasons, ...), keeping its most serious reason.
#[test]
fn obs_045_the_part_bound_holds_for_any_text() {
    for c in ['\u{1D11E}', '\u{1}', 'é'] {
        let p = filled(part_at_the_caps(), c).bounded(MAX_BUCKETS);
        let bytes = serde_json::to_vec(&p).unwrap().len();
        eprintln!("obs_045: a part of {c:?} at every cap is {bytes} bytes once bounded");
        assert!(bytes <= PART_BYTES, "{c:?}: {bytes} bytes");
        assert!(
            !p.reasons.is_empty(),
            "{c:?}: the most serious reason stays"
        );
        assert!(
            p.reasons
                .iter()
                .all(|r| r.summary.chars().count() <= PART_TEXT)
        );
        assert!(
            p.upstreams
                .iter()
                .all(|u| u.name.chars().count() <= parts::PART_NAME),
            "{c:?}"
        );
        assert_eq!(p.series.answers.len(), MAX_BUCKETS, "the counts stay");
    }
    // A cut never splits a character.
    let p = filled(part_at_the_caps(), '\u{1D11E}').bounded(MAX_BUCKETS);
    assert!(
        p.peers
            .iter()
            .all(|x| x.node_id.chars().all(|c| c == '\u{1D11E}'))
    );
}

// REQ: OBS-045, CLU-004 (ADR-225) — a note and a name in any script come out whole: a note is
// cut at the 200 characters the notes API allows (not at 200 bytes: 150 characters of Japanese or
// Russian are 300 to 450 bytes), and an upstream's name at 64 characters; the part's size is held
// by the 256 KiB bound alone.
#[test]
fn obs_045_a_note_and_a_name_in_any_script_come_out_whole() {
    for c in ['é', '界', '\u{1D11E}'] {
        let note: String = std::iter::repeat_n(c, crate::annotations_api::MAX_TEXT).collect();
        let name: String = std::iter::repeat_n(c, 22).collect();
        let mut p = part("a");
        p.markers = vec![Annotation {
            t_unix_ms: 1,
            kind: "note".into(),
            summary: note.clone(),
            ..Annotation::default()
        }];
        p.upstreams = vec![PartUpstream {
            name: name.clone(),
            configured: true,
            total: 1,
            ..PartUpstream::default()
        }];
        // As a node sends it, and as a peer's is kept.
        let p = p.bounded(MAX_BUCKETS);
        assert_eq!(p.markers[0].summary, note, "{c:?}: the note, whole");
        assert_eq!(p.upstreams[0].name, name, "{c:?}: the name, whole");
        let o = assemble(inputs(vec![("a", p)], view(false, vec![]), health(vec![])));
        assert_eq!(o.events[0].text.text, note, "{c:?}: in What changed");
        assert_eq!(o.upstreams[0].name, name, "{c:?}: in the upstream rows");
    }
    // Past the cap it is still cut, at a character.
    let mut p = part("a");
    p.markers = vec![Annotation {
        kind: "note".into(),
        summary: "界".repeat(300),
        ..Annotation::default()
    }];
    p.upstreams = vec![PartUpstream {
        name: "界".repeat(100),
        ..PartUpstream::default()
    }];
    let p = p.bounded(MAX_BUCKETS);
    assert_eq!(p.markers[0].summary.chars().count(), 200);
    assert_eq!(p.upstreams[0].name.chars().count(), parts::PART_NAME);
}

// REQ: CLU-004 (ADR-225) — a node answers a peer's part only for a plan the overview makes: one of
// the four ranges' (a minute a bucket over an hour, 5 minutes over 6 or 24 hours, an hour over 7
// days), ending at most a bucket (and a minute of clock difference) after now. A peer can't ask for
// 7 days of minute rows.
#[test]
fn clu_004_a_part_is_answered_only_for_a_plan_the_overview_makes() {
    for range in [Range::Hour, Range::SixHours, Range::Day, Range::Week] {
        let q = PartQuery {
            plan: Plan::new(range, NOW),
            series: true,
        };
        assert_eq!(q.check(NOW), Ok(()), "{range:?}");
        assert_eq!(q.check(NOW - 30), Ok(()), "{range:?}: a clock 30 s behind");
    }
    let ok = Plan::new(Range::Hour, NOW);
    // What a hostile peer sends: a normal end (the end of the bucket that holds now, as the
    // overview makes it), so that only the plan's own shape can refuse it.
    let week_of_minutes = Plan {
        from_s: ok.to_s - 7 * 86_400,
        ..ok
    };
    let five = Plan::new(Range::Day, NOW);
    let week_of_5_minutes = Plan {
        from_s: five.to_s - 7 * 86_400,
        ..five
    };
    for (p, what) in [
        (week_of_minutes, "7 days of minute rows"),
        (week_of_5_minutes, "7 days of 5-minute buckets"),
    ] {
        assert!(
            p.to_s <= NOW + p.step_s + parts::PLAN_CLOCK_SLACK_S,
            "{what}: its end is one the end rule lets through"
        );
        let e = PartQuery {
            plan: p,
            series: true,
        }
        .check(NOW)
        .expect_err(what);
        assert!(
            e.contains("aren't a plan the overview makes"),
            "{what}: refused for the plan's shape, not for another reason: {e}"
        );
    }
    for (bad, what) in [
        (Plan { step_s: 1, ..ok }, "a second a bucket"),
        (Plan { step_s: 0, ..ok }, "no bucket"),
        (
            Plan {
                from_s: ok.to_s - 400 * 86_400,
                step_s: 3600,
                ..ok
            },
            "400 days",
        ),
        (
            Plan {
                from_s: ok.to_s + 60,
                ..ok
            },
            "ends before it starts",
        ),
        (
            Plan {
                to_s: NOW + 86_400,
                from_s: NOW + 86_400 - 3600,
                ..ok
            },
            "tomorrow",
        ),
        (week_of_minutes, "7 days of minute rows (10,080 buckets)"),
        (
            week_of_5_minutes,
            "7 days of 5-minute buckets (2,016 buckets)",
        ),
        (
            Plan {
                step_s: 3600,
                from_s: ok.to_s - 6 * 3600,
                ..ok
            },
            "6 hours of hour buckets (no range asks for it)",
        ),
        (
            Plan {
                step_s: 300,
                from_s: ok.to_s - 3600,
                ..ok
            },
            "an hour of 5-minute buckets (no range asks for it)",
        ),
        (
            Plan {
                from_s: ok.to_s - 3600 - 60,
                ..ok
            },
            "a minute more than the hour",
        ),
    ] {
        let q = PartQuery {
            plan: bad,
            series: true,
        };
        assert!(q.check(NOW).is_err(), "{what}");
    }
}

// REQ: OBS-011 (ADR-225) — the transport comes from the scheme only, and a DNSCrypt
// upstream is `dnscrypt` (its endpoint shows as `dnscrypt://…`).
#[test]
fn obs_011_the_transport_comes_from_the_scheme() {
    for (endpoint, transport) in [
        ("udp://192.0.2.1:53", "udp"),
        ("tls://192.0.2.1:853", "dot"),
        ("https://192.0.2.1:443/dns-query", "doh"),
        ("h3://192.0.2.1:443/dns-query", "doh3"),
        ("quic://192.0.2.1:853", "doq"),
        ("dnscrypt://192.0.2.1:443", "dnscrypt"),
        ("sdns://AQcAAAAAAAAA", "dnscrypt"),
        ("recursive://", "recursive"),
        ("192.0.2.1", "other"),
    ] {
        assert_eq!(parts::transport_of(endpoint), transport, "{endpoint}");
    }
}

// REQ: OBS-045 (ADR-225) — a summary (what the MCP tool reads) is at most 4 KB,
// whatever the reasons and events: the oldest events go first, then the least serious reasons; the
// level and the headline stay.
#[test]
fn obs_045_a_summary_fits_4_kb() {
    let mut p = part_at_the_caps();
    p.recent = recent(1000, 300, 0);
    let mut reasons: Vec<HealthReason> = (0..64)
        .map(|k| HealthReason {
            summary: "z".repeat(300),
            node: Some(format!("node-{k}")),
            ..reason("degraded", "list_failing", None)
        })
        .collect();
    reasons.insert(0, reason("severe", "servfail_rate", None));
    let mut i = inputs(vec![("a", p)], view(false, vec![]), health(reasons));
    i.detail = Detail::Summary;
    let o = assemble(i);
    let bytes = serde_json::to_vec(&HealthSummary::from(&o)).unwrap().len();
    assert!(bytes <= SUMMARY_BYTES, "{bytes} bytes");
    assert!(o.truncated);
    assert_eq!(o.status.level, "severe");
    assert_eq!(o.status.headline.code, "servfail_rate");
    assert!(o.series.is_none() && o.nodes.is_empty() && o.upstreams.is_empty());
    assert!(o.events.len() <= SUMMARY_EVENTS);
    // A calm summary has room for all of it.
    let mut quiet = part("a");
    quiet.recent = recent(1000, 0, 0);
    let mut i = inputs(vec![("a", quiet)], view(false, vec![]), health(vec![]));
    i.detail = Detail::Summary;
    let o = assemble(i);
    assert!(!o.truncated);
}

// REQ: OBS-045 (ADR-225) — a summary says each thing once, so a small cluster's fits
// whole: two nodes with every upstream down and both objectives burning, twelve configuration
// changes and a note, and no reason or newest event is left out. No `detail` (it repeats
// `reasons`); each event as its English sentence (no RFC 3339 time, code, parameters, or link).
#[test]
#[allow(clippy::too_many_lines)] // one cluster's worth of fixtures, then what is sent
fn obs_045_a_small_clusters_summary_isnt_cut() {
    let change = |seq: u64, node_ms: u64| Annotation {
        t: "2026-12-01T02:17:13.123Z".into(),
        t_unix_ms: NOW * 1000 - node_ms,
        kind: "config.applied".into(),
        summary: format!("configuration {seq} applied: rules +1, upstreams 0, lists 0"),
        seq: Some(seq),
        source: Some("api".into()),
        rules_delta: Some(1),
        href: Some("#/settings?tab=history".into()),
        ..Annotation::default()
    };
    let mut parts = Vec::new();
    for (id, offset) in [("default", 0), ("r", 500)] {
        let mut p = part(id);
        p.recent = recent(60, 60, 0);
        p.markers = (1..=6).map(|s| change(s, offset + s * 1000)).collect();
        parts.push((id, p));
    }
    parts[1].1.markers.push(Annotation {
        t: "2026-12-01T02:17:00.000Z".into(),
        t_unix_ms: NOW * 1000 - 100,
        kind: "note".into(),
        summary: "e2e moved the AP".into(),
        ..Annotation::default()
    });
    let down = |node: &str| {
        let mut r = reason("severe", "upstream_group_down", Some(node));
        r.summary =
            "no upstream in group default is answering (nowhere): its devices' lookups fail".into();
        r.params.insert("group".into(), "default".into());
        r.params.insert("upstreams".into(), "nowhere".into());
        r.link = Some("#/upstreams".into());
        r
    };
    let slo = |objective: &str| {
        let mut r = reason("degraded", "slo_burn", None);
        r.summary = format!(
            "the {objective} objective spends its error budget 14.4 times too fast (the last hour and 5 minutes)"
        );
        r.params.insert("objective".into(), objective.into());
        r.params.insert("alert".into(), "fast".into());
        r
    };
    let mut i = inputs(
        parts,
        view(false, vec![]),
        health(vec![
            down("default"),
            down("r"),
            slo("availability"),
            slo("latency"),
        ]),
    );
    i.detail = Detail::Summary;
    i.missing = vec![MissingNode {
        node: "w".into(),
        reason: "older_version".into(),
    }];
    let o = assemble(i);
    let bytes = serde_json::to_vec(&HealthSummary::from(&o)).unwrap().len();
    eprintln!("obs_045: a two-node summary is {bytes} bytes");
    assert!(!o.truncated, "{bytes} bytes");
    assert_eq!(o.events.len(), SUMMARY_EVENTS);
    assert_eq!(o.status.reasons.len(), 4);
    assert!(o.status.detail.is_empty(), "it repeats reasons");
    assert_eq!(o.status.headline.code, "upstream_group_down");
    // What is sent: the summary's own type, each event with exactly these five fields.
    let v = serde_json::to_value(HealthSummary::from(&o)).unwrap();
    assert_eq!(v["detail"], "summary");
    assert_eq!(v["events"].as_array().unwrap().len(), SUMMARY_EVENTS);
    for e in v["events"].as_array().unwrap() {
        let mut keys: Vec<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["kind", "level", "node", "tUnixMs", "text"], "{e}");
        let text: Vec<&str> = e["text"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(text, ["text"], "{e}");
        assert!(e["tUnixMs"].is_u64() && e["node"].is_string(), "{e}");
    }
    for field in [
        "times",
        "series",
        "nodes",
        "upstreams",
        "checks",
        "collectingSinceUnixSeconds",
    ] {
        assert!(v.get(field).is_none(), "{field}");
    }
    assert_eq!(
        serde_json::from_value::<HealthSummary>(v).unwrap(),
        HealthSummary::from(&o),
        "it reads back as what it is"
    );
    // A full answer keeps them all.
    let mut parts = Vec::new();
    let mut p = part("default");
    p.markers = vec![change(1, 0)];
    parts.push(("default", p));
    let o = assemble(inputs(parts, view(false, vec![]), health(vec![])));
    let e = &o.events[0];
    assert!(!e.t.is_empty() && e.text.code == "config.applied");
    assert_eq!(
        e.text.params.get("node"),
        Some(&CodedParam::from("default"))
    );
}

// REQ: OBS-040, OBS-033 (ADR-225) — markers from every node are checked like this
// node's own before they become events: a kind nobody writes is left out, a summary longer than a
// note is cut, a link that leaves the web UI is dropped; each is labelled with its node.
#[test]
fn obs_040_events_from_parts_are_checked() {
    let marker = |kind: &str, summary: &str, href: &str, ms: u64| Annotation {
        t_unix_ms: ms,
        kind: kind.into(),
        summary: summary.into(),
        href: Some(href.into()),
        ..Annotation::default()
    };
    let mut p = part("b");
    p.markers = vec![
        marker(
            "config.applied",
            &"s".repeat(1000),
            "https://example.invalid/",
            3,
        ),
        marker("made.up", "anything", "#/", 2),
        marker("upstream.breaker", "benched", "#/upstreams", 1),
        marker("note", "hi", "javascript:alert(1)", 0),
    ];
    p.markers[2].state = Some("open".into());
    p.markers[2].upstream = Some("quad9".into());
    let o = assemble(inputs(vec![("b", p)], view(false, vec![]), health(vec![])));
    let kinds: Vec<&str> = o.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["config.applied", "upstream.breaker", "note"]);
    assert_eq!(o.events[0].text.text.chars().count(), 200);
    assert_eq!(o.events[0].href, None);
    assert_eq!(o.events[1].href.as_deref(), Some("#/upstreams"));
    assert_eq!(o.events[1].level, "degraded");
    assert_eq!(o.events[2].href, None);
    assert!(o.events.iter().all(|e| e.node.as_deref() == Some("b")));
}

/// Pages of the web UI's route table that no marker opens: the dashboard is the page the charts
/// are on, so a marker's link to it would open the page the reader is already on; the Service
/// health page is the page the markers are shown on.
const NO_MARKER_OPENS: &[&str] = &["/", "/health"];

/// The web UI's pages as `ui/src/App.svelte` lists them: the `path: '/…'` entries of its route
/// table, and the routes its page switch handles before the table (full-screen displays).
fn ui_routes() -> (Vec<String>, Vec<String>) {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/src/App.svelte");
    let text = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
    let after = |marker: &str| -> Vec<String> {
        let mut found: Vec<String> = text
            .match_indices(marker)
            .filter_map(|(at, _)| {
                let rest = &text[at + marker.len()..];
                let path = &rest[..rest.find('\'')?];
                path.starts_with('/').then(|| path.to_owned())
            })
            .collect();
        found.sort();
        found.dedup();
        found
    };
    (after("path: '"), after("route.path === '"))
}

/// The link an event shows for a change marker that carries `link` (the marker itself always
/// stays).
fn event_link(link: &str) -> Option<String> {
    let mut p = part("b");
    p.markers = vec![Annotation {
        t_unix_ms: 1,
        kind: "config.applied".into(),
        summary: "configuration 7 applied".into(),
        href: Some(link.into()),
        ..Annotation::default()
    }];
    let o = assemble(inputs(vec![("b", p)], view(false, vec![]), health(vec![])));
    assert_eq!(o.events.len(), 1, "{link:?}: the marker stays");
    o.events[0].href.clone()
}

/// What the nodes write as a marker's link: the page, and the forms with a query (a Settings tab,
/// the Cluster page's rollouts, one failover drill's report).
const PRODUCED_LINKS: &[&str] = &[
    "#/settings?tab=system",
    "#/upstreams",
    "#/lists",
    "#/cluster",
    "#/cluster?tab=rollouts",
    "#/cluster?drill=d1764700000000-0123abcd",
];

// REQ: OBS-040, OBS-033 (ADR-225) — a marker's link comes from the server's data, and only the
// app's own pages are links: `#/` and one of the pages in the web UI's route table, then
// optionally a short query of plain characters. A link to each page is kept; anything else (an
// unknown or doubled path, a `..` step, an absolute URL, a script, a second `#`, a query
// character outside the plain set, a link over 64 characters, another case, percent-encoding,
// white space or control characters) is dropped, and the marker stays without a link.
#[test]
#[allow(clippy::too_many_lines)] // one list of links, grouped by what is wrong with them
fn obs_040_marker_links_open_only_the_apps_own_pages() {
    let (table, full_screen) = ui_routes();
    let pages: Vec<&String> = table
        .iter()
        .filter(|p| !NO_MARKER_OPENS.contains(&p.as_str()))
        .collect();
    assert!(pages.len() >= 15, "the route table was read: {table:?}");
    for p in pages {
        for link in [format!("#{p}"), format!("#{p}?tab=system")] {
            assert_eq!(event_link(&link).as_deref(), Some(link.as_str()), "{link}");
        }
    }
    for link in PRODUCED_LINKS
        .iter()
        .copied()
        .chain(["#/clients?tab=workloads"])
    {
        assert_eq!(event_link(link).as_deref(), Some(link), "{link}");
    }
    // Exactly at the length limit.
    let longest = format!("#/cluster?tab={}", "a".repeat(50));
    assert_eq!(longest.len(), 64);
    assert_eq!(event_link(&longest), Some(longest.clone()));

    let over = format!("#/cluster?tab={}", "a".repeat(51));
    let screens: Vec<String> = full_screen.iter().map(|p| format!("#{p}")).collect();
    let dropped: Vec<&str> = [
        // Nothing, or no page.
        "",
        "#",
        "#/",
        "#/health",
        "#?",
        "#/cluster?",
        "#/cluster?#",
        // A path that is not one of the pages.
        "#/nowhere",
        "#/clusters",
        "#/cluster2",
        "#/cluster/",
        "#/cluster//",
        "#/cluster/extra",
        "#/settings/system",
        "#/ cluster",
        "#/api/v1/config",
        "#/login",
        "#//cluster",
        // Steps up and down.
        "#/..",
        "#/../cluster",
        "#/cluster/..",
        "#/cluster/../lists",
        "#/./cluster",
        "#/cluster/.",
        "#/settings/../../x",
        "#/cluster?tab=../x",
        // Another place.
        "https://example.invalid/",
        "http://example.invalid/#/cluster",
        "//example.invalid/cluster",
        "/cluster",
        "cluster",
        "#https://example.invalid/",
        "#//example.invalid/",
        "#/cluster@example.invalid",
        // Scripts and data.
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "#javascript:alert(1)",
        "#/javascript:alert(1)",
        "data:text/html,x",
        // A second `#`.
        "##/cluster",
        "#/cluster#section",
        "#/cluster?tab=system#x",
        "#/cluster?tab=a#b",
        // A query character outside the plain set.
        "#/cluster?tab=<script>",
        "#/cluster?tab=a b",
        "#/cluster?tab=a;b",
        "#/cluster?tab=\"x\"",
        "#/cluster?tab='x'",
        "#/cluster?tab=a?b",
        "#/cluster?tab=a/b",
        "#/cluster?tab=a\\b",
        "#/cluster?tab=a+b",
        "#/cluster?tab=a(b)",
        "#/cluster?tab=a|b",
        "#/cluster?tab=a@b",
        "#/cluster?tab=a$b",
        "#/cluster?tab=a`b",
        "#/cluster?tab={x}",
        "#/cluster?tab=\u{e9}",
        "#/cluster?tab=a\u{ff0f}b",
        // Too long.
        over.as_str(),
        // Another case.
        "#/Cluster",
        "#/CLUSTER",
        "#/cLuSteR",
        "#/Settings?tab=system",
        // Percent-encoding, slashes among it.
        "#/%2e%2e/cluster",
        "#/cluster%2Fextra",
        "#%2Fcluster",
        "#/%63luster",
        "#/cluster?next=%2F%2Fevil.example",
        "#/cluster?tab=%2e%2e%2f",
        "#/cluster?tab=a%20b",
        // White space and control characters.
        " #/cluster",
        "#/cluster ",
        "#/clu ster",
        "#/cluster\n",
        "#/cluster\t?tab=a",
        "#/cluster\r\n?tab=a",
        "#/cluster?tab=a\u{0}",
        "#/cluster?tab=a\u{7f}",
        "#/cluster?tab=a\u{a0}b",
        "\u{feff}#/cluster",
    ]
    .into_iter()
    .chain(screens.iter().map(String::as_str))
    .collect();
    for link in dropped {
        assert_eq!(event_link(link), None, "{link:?}");
    }
}

// REQ: OBS-040, OBS-033 (ADR-225) — this node's own part is checked like every peer's: the links
// the nodes write (`PRODUCED_LINKS`) are kept for both, and a link of either that leaves the
// app's pages is dropped, the marker staying.
#[test]
fn obs_040_this_nodes_markers_are_checked_like_a_peers() {
    let marker = |ms: u64, link: &str| Annotation {
        t_unix_ms: ms,
        kind: "config.applied".into(),
        summary: format!("a change {ms}"),
        href: Some(link.into()),
        ..Annotation::default()
    };
    let mut links: Vec<&str> = PRODUCED_LINKS.to_vec();
    links.push("https://example.invalid/");
    links.push("#/nowhere");
    let (mut own, mut peer) = (part("a"), part("b"));
    own.markers = links
        .iter()
        .zip(1u64..)
        .map(|(l, ms)| marker(ms, l))
        .collect();
    peer.markers = links
        .iter()
        .zip(1u64..)
        .map(|(l, ms)| marker(ms + 100, l))
        .collect();
    let o = assemble(inputs(
        vec![("a", own), ("b", peer)],
        view(false, vec![]),
        health(vec![]),
    ));
    assert_eq!(o.events.len(), 2 * links.len(), "every marker stays");
    for node in ["a", "b"] {
        let mut shown: Vec<(String, Option<String>)> = o
            .events
            .iter()
            .filter(|e| e.node.as_deref() == Some(node))
            .map(|e| (e.text.text.clone(), e.href.clone()))
            .collect();
        shown.sort();
        assert_eq!(shown.len(), links.len(), "{node}");
        for (kept, link) in shown.iter().zip(&links) {
            let want = PRODUCED_LINKS.contains(link).then(|| (*link).to_owned());
            assert_eq!(kept.1, want, "{node}: {link}");
        }
    }
}

// REQ: OBS-045, CLU-004 (ADR-225) — a part carries a marker's link whole or not at all: one of
// 64 characters stays, a longer one is dropped rather than cut to a shorter link.
#[test]
fn obs_045_an_over_long_marker_link_is_dropped_not_cut() {
    let link_of = |link: String| {
        let mut p = part("a");
        p.markers = vec![Annotation {
            t_unix_ms: 1,
            kind: "config.applied".into(),
            summary: "configuration 7 applied".into(),
            href: Some(link),
            ..Annotation::default()
        }];
        p.bounded(MAX_BUCKETS).markers.remove(0).href
    };
    let fits = format!("#/cluster?tab={}", "a".repeat(50));
    assert_eq!(link_of(fits.clone()), Some(fits));
    assert_eq!(
        link_of(format!("#/cluster?tab={}", "a".repeat(51))),
        None,
        "65 characters"
    );
    assert_eq!(link_of(format!("#/cluster?tab={}", "a".repeat(400))), None);
}

// REQ: OBS-040 (ADR-225) — the pages a marker's link may open are the web UI's own: the server's
// list is the route table of `ui/src/App.svelte` less the dashboard and the Service health page,
// and the only routes outside that table are the full-screen displays. A page added to the web UI is added to
// `links::ROUTES` (or named here as one no marker opens).
#[test]
fn obs_040_the_marker_link_pages_are_the_web_uis_routes() {
    // Routes handled before the table: the displays for a wall monitor, without the navigation.
    const FULL_SCREEN: &[&str] = &["/display", "/wall"];
    let (table, outside) = ui_routes();
    let mut ui: Vec<&str> = table
        .iter()
        .map(String::as_str)
        .filter(|p| !NO_MARKER_OPENS.contains(p))
        .collect();
    ui.sort_unstable();
    let mut server = links::ROUTES.to_vec();
    server.sort_unstable();
    assert_eq!(
        server, ui,
        "links::ROUTES is the web UI's route table (ui/src/App.svelte) without {NO_MARKER_OPENS:?}"
    );
    let outside: Vec<&str> = outside.iter().map(String::as_str).collect();
    assert_eq!(
        outside, FULL_SCREEN,
        "a route outside the table is a full-screen display, or belongs in the table"
    );
    // Each entry is one lower-case path, once.
    let mut seen = std::collections::BTreeSet::new();
    for p in links::ROUTES {
        assert!(
            p.len() > 1
                && p.starts_with('/')
                && p[1..].bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{p}"
        );
        assert!(seen.insert(*p), "{p} twice");
    }
}

// REQ: OBS-040 (ADR-225) — the links the overview writes itself (its checks') open the same pages a
// marker's link may.
#[test]
fn obs_040_the_overviews_own_links_open_the_apps_own_pages() {
    let mut p = part("a");
    p.checks.alerts = Some(parts::AlertsBrief {
        firing: 1,
        destinations: 2,
        failing: 0,
    });
    let h = health(vec![reason("degraded", "kubernetes_stale", None)]);
    let o = assemble(inputs(
        vec![("a", p)],
        view(true, vec![node("a", "primary", true)]),
        h,
    ));
    let keys: Vec<&str> = o.checks.iter().map(|c| c.key.as_str()).collect();
    for key in ["certificates", "alerts", "config", "kubernetes"] {
        assert!(keys.contains(&key), "{key} in {keys:?}");
    }
    for c in &o.checks {
        assert!(links::is_app_link(&c.href), "{}: {}", c.key, c.href);
    }
}

// REQ: OBS-040, FLT-017 (ADR-225, ADR-249) — a resolver pod that went without the workload table
// it waited for shows on the overview's Kubernetes line, at the level of its reason; a stale table
// keeps the line's first word when both are there.
#[test]
fn flt_017_a_missing_workload_table_shows_on_the_kubernetes_line() {
    let line = |reasons: Vec<HealthReason>| {
        let o = assemble(inputs(
            vec![("a", part("a"))],
            view(true, vec![node("a", "primary", true)]),
            health(reasons),
        ));
        o.checks
            .into_iter()
            .find(|c| c.key == "kubernetes")
            .map(|c| (c.level, c.value.code))
    };
    assert_eq!(line(vec![]), None, "nothing to say");
    assert_eq!(
        line(vec![reason("degraded", "kubernetes_table_missing", None)]),
        Some(("degraded".into(), "kubernetes_table_missing".into()))
    );
    assert_eq!(
        line(vec![
            reason("degraded", "kubernetes_table_missing", None),
            reason("degraded", "kubernetes_stale", None),
        ]),
        Some(("degraded".into(), "kubernetes_stale".into()))
    );
}

// REQ: OBS-040, OBS-015 (ADR-225) — "Earlier:" comes only from what is stored: a
// stretch of minutes whose SERVFAIL share passed OBS-015's thresholds over its 5-minute window and
// has cleared since, or an upstream benched and answering again by its markers; a stretch that
// runs to now isn't "earlier".
#[test]
fn obs_040_an_earlier_problem_comes_from_what_is_stored() {
    let plan = Plan::new(Range::Hour, NOW);
    let t = plan.times();
    let mut p = part("local");
    let n = plan.buckets();
    p.series.answers = vec![Some(100); n];
    p.series.queries = vec![100; n];
    p.series.servfail = vec![0; n];
    p.series.stale = vec![0; n];
    for b in 20..25 {
        p.series.servfail[b] = 30; // 30 %: severe
    }
    // Judged as the tile is: SERVFAIL and stale over queries. 3 % SERVFAIL
    // and 3 % stale is 6 %: degraded.
    let mut tile = p.clone();
    tile.series.servfail = vec![0; n];
    for b in 40..45 {
        tile.series.servfail[b] = 3;
        tile.series.stale[b] = 3;
    }
    let o = assemble(inputs(
        vec![("local", tile)],
        view(false, vec![]),
        health(vec![]),
    ));
    let e = o.status.earlier.expect("SERVFAIL and stale together");
    assert_eq!(e.level, "degraded");
    let o = assemble(inputs(
        vec![("local", p.clone())],
        view(false, vec![]),
        health(vec![]),
    ));
    let e = o.status.earlier.expect("a cleared stretch");
    assert_eq!(e.level, "severe");
    assert_eq!(e.text.code, "earlier_servfail_rate");
    assert_eq!(e.from_unix_seconds, t[20]);
    assert_eq!(
        e.to_unix_seconds,
        t[28] + 60,
        "the last window over it ends at minute 28"
    );
    // Still on at the newest complete minute: not earlier.
    let mut on = p.clone();
    on.series.servfail = vec![0; n];
    for b in n - 6..n {
        on.series.servfail[b] = 30;
    }
    let o = assemble(inputs(
        vec![("local", on)],
        view(false, vec![]),
        health(vec![]),
    ));
    assert!(o.status.earlier.is_none());
    // A breaker that opened and closed again.
    let mut q = part("local");
    let mk = |state: &str, at: u64| Annotation {
        t_unix_ms: at * 1000,
        kind: "upstream.breaker".into(),
        upstream: Some("quad9".into()),
        state: Some(state.into()),
        ..Annotation::default()
    };
    q.markers = vec![mk("closed", t[40]), mk("open", t[30])];
    let o = assemble(inputs(
        vec![("local", q)],
        view(false, vec![]),
        health(vec![]),
    ));
    let e = o.status.earlier.expect("a benched stretch");
    assert_eq!(e.text.code, "earlier_upstream_benched");
    assert_eq!((e.from_unix_seconds, e.to_unix_seconds), (t[30], t[40]));
}

// REQ: OBS-016, OBS-040 (ADR-225) — the parts' SLO counts rebuild exactly what the burn rates read
// from the time buckets, so the overview's `slo_burn` is the one `GET /system/health` finds.
#[test]
fn obs_045_slo_counts_rebuild_what_the_burn_rates_read() {
    let mut buckets = Vec::new();
    for m in 0..10u64 {
        let mut b = bucket(
            NOW - 600 + m * 60,
            100 + u32::try_from(m).unwrap(),
            &[("servfail", 7)],
            0,
        );
        b.slow = 3;
        b.by_status.insert("dropped".into(), 2);
        buckets.push(b);
    }
    let mut p = part("a");
    p.slo_minutes = parts::part_slo_minutes(&buckets);
    let rebuilt = parts::slo_buckets([&p, &p]);
    for kind in [crate::slo::Kind::Availability, crate::slo::Kind::Latency] {
        let sum = |bs: &[TimeBucket]| {
            bs.iter()
                .map(|b| crate::slo::tally(b, kind))
                .fold((0, 0), |(a, b), (x, y)| (a + x, b + y))
        };
        let (a, b) = sum(&buckets);
        assert_eq!(sum(&rebuilt), (2 * a, 2 * b), "{kind:?}");
    }
}

// REQ: OBS-040, OBS-042 (ADR-225) — `signals.nodes.level` comes from the health reasons about
// nodes, not from the rows, so the two can differ: `node_down` still fires for a member that only
// the registry knows and that another node hears, whose row says `answering` (the page shows both).
#[test]
fn obs_040_the_nodes_level_comes_from_the_reasons_not_the_rows() {
    let mut me = node("a1", "primary", true);
    me.this_node = true;
    let mut far = node("far", "replica", false);
    far.link = "none".into();
    let mut sick = part("sick");
    sick.peers = vec![PeerReport {
        node_id: "far".into(),
        up: true,
        seen_ago_seconds: 2,
        ready: true,
        answers_last_minute: 60,
        ..PeerReport::default()
    }];
    let o = assemble(inputs(
        vec![("a1", part("a1")), ("sick", sick)],
        view(true, vec![me, far, node("sick", "replica", true)]),
        health(vec![reason("degraded", "node_down", Some("far"))]),
    ));
    let far = o.nodes.iter().find(|n| n.id == "far").unwrap();
    assert_eq!(far.state, "answering", "another node hears it");
    assert_eq!(o.signals.nodes.level, "degraded", "the reason's level");
    assert_eq!(o.signals.nodes.answering, 3, "every row answers");
}

// REQ: OBS-040 (ADR-225) — the configuration check never says `healthy` beside a sentence that says
// something is wrong: the Git source's two words (the newest commit was refused, the source can't
// be read) have no health reason to take a level from, so the check is `info`; with nothing wrong
// with the source it is `healthy`, and a reason that covers it still sets the level.
#[test]
fn obs_040_the_git_words_of_the_config_check_are_info() {
    let source = |refused: bool, error: Option<&str>| ClusterSource {
        repo: "https://git.example/net.git".into(),
        git_ref: "main".into(),
        path: "wayline".into(),
        commit: Some("abc1234".into()),
        author: None,
        committed_at: None,
        subject: None,
        signed_by: None,
        checked_at: None,
        error: error.map(Into::into),
        refused,
    };
    let check = |source: Option<ClusterSource>, reasons: Vec<HealthReason>| {
        let mut me = node("a1", "primary", true);
        me.this_node = true;
        let mut v = view(true, vec![me]);
        v.source = source;
        let o = assemble(inputs(vec![("a1", part("a1"))], v, health(reasons)));
        let c = o.checks.into_iter().find(|c| c.key == "config").unwrap();
        (c.level, c.value.code)
    };
    assert_eq!(
        check(Some(source(true, None)), vec![]),
        ("info".into(), "config_git_refused".into())
    );
    assert_eq!(
        check(Some(source(false, Some("fetch failed"))), vec![]),
        ("info".into(), "config_git_failing".into())
    );
    assert_eq!(
        check(Some(source(false, None)), vec![]),
        ("healthy".into(), "config_ok".into())
    );
    // A reason that covers the check still sets its level, and its words.
    assert_eq!(
        check(
            Some(source(true, None)),
            vec![reason("degraded", "cluster_pinned", None)]
        ),
        ("degraded".into(), "config_pinned".into())
    );
}

// REQ: OBS-040 (ADR-225) — the configuration check's words come from
// the reasons that set its level: nodes behind, a pin, a stuck rollout; "every node takes the
// primary's configuration" only when none of them is on.
#[test]
fn obs_040_the_config_check_says_what_sets_its_level() {
    let check = |reasons: Vec<HealthReason>| {
        let mut me = node("a1", "primary", true);
        me.this_node = true;
        let o = assemble(inputs(
            vec![("a1", part("a1"))],
            view(true, vec![me]),
            health(reasons),
        ));
        let c = o.checks.into_iter().find(|c| c.key == "config").unwrap();
        (c.level, c.value.code, c.value.params.get("nodes").cloned())
    };
    assert_eq!(check(vec![]), ("healthy".into(), "config_ok".into(), None));
    let behind = |n: &str| reason("degraded", "sync_lag", Some(n));
    assert_eq!(
        check(vec![behind("pi"), behind("nas")]),
        (
            "degraded".into(),
            "config_behind".into(),
            Some(CodedParam::from(2_u64))
        )
    );
    assert_eq!(
        check(vec![
            reason("degraded", "cluster_pinned", None),
            behind("pi")
        ])
        .1,
        "config_pinned"
    );
    assert_eq!(
        check(vec![reason("degraded", "rollout_stuck", None)]).1,
        "config_rollout_stuck"
    );
}

/// An answer to give back.
fn an_answer() -> Result<Answer, Problem> {
    Answer::of(HealthOverview::default())
}

/// A computation whose task ends without an answer (what a panic does).
fn stops() -> Result<Answer, Problem> {
    panic!("the computation stopped before it said anything")
}

// REQ: OBS-045, CLU-004 (ADR-225) — a computation nobody waits for any more is not started: its
// callers went away and the memo let its slot go, so by the time its turn comes a full read would
// be work for nobody; its turn is given back. With a caller waiting, it runs.
#[tokio::test]
async fn obs_045_a_computation_nobody_waits_for_is_not_started() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let turns = Arc::new(tokio::sync::Semaphore::new(1));
    let started = Arc::new(AtomicBool::new(false));
    let run = |started: &Arc<AtomicBool>| {
        let started = Arc::clone(started);
        move |_turn: tokio::sync::OwnedSemaphorePermit| async move {
            started.store(true, Ordering::SeqCst);
            an_answer()
        }
    };
    let (tx, rx) = tokio::sync::watch::channel(None);
    drop(rx);
    compute_into(
        Arc::clone(&turns),
        Duration::from_secs(30),
        tx,
        Arc::default(),
        run(&started),
    )
    .await;
    assert!(!started.load(Ordering::SeqCst), "nobody waits: not started");
    assert_eq!(turns.available_permits(), 1, "its turn is given back");
    let (tx, rx) = tokio::sync::watch::channel(None);
    compute_into(
        Arc::clone(&turns),
        Duration::from_secs(30),
        tx,
        Arc::default(),
        run(&started),
    )
    .await;
    assert!(started.load(Ordering::SeqCst), "a caller waits: it runs");
    assert!(matches!(&*rx.borrow(), Some(Ok(_))));
}

// REQ: OBS-045, CLU-004 (ADR-225) — waiting for a turn and working the answer out take at most the
// limit together: past it the callers get a 503 instead of waiting for as long as the work takes,
// whether it is stuck in the work or in the queue for its turn.
#[tokio::test]
async fn obs_045_a_computation_past_its_limit_answers_503() {
    let limit = Duration::from_millis(50);
    // Stuck in the work.
    let turns = Arc::new(tokio::sync::Semaphore::new(1));
    let (tx, rx) = tokio::sync::watch::channel(None);
    // Without its limit it would never end: that is a failure, not a hang.
    tokio::time::timeout(
        Duration::from_secs(20),
        compute_into(
            Arc::clone(&turns),
            limit,
            tx,
            Arc::default(),
            |_turn| async { std::future::pending::<Result<Answer, Problem>>().await },
        ),
    )
    .await
    .expect("it ends within its limit");
    let outcome = rx.borrow();
    let Some(Err(p)) = &*outcome else {
        panic!("the callers must get an error: {:?}", outcome.is_some());
    };
    assert_eq!(p.code_status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    drop(outcome);
    // Stuck in the queue: another computation holds the only turn.
    let held = Arc::clone(&turns).acquire_owned().await.unwrap();
    let (tx, rx) = tokio::sync::watch::channel(None);
    tokio::time::timeout(
        Duration::from_secs(20),
        compute_into(
            Arc::clone(&turns),
            limit,
            tx,
            Arc::default(),
            |_turn| async { an_answer() },
        ),
    )
    .await
    .expect("it ends within its limit");
    assert!(matches!(&*rx.borrow(), Some(Err(_))), "no turn, no answer");
    drop(held);
}

// REQ: OBS-045, CLU-004 (ADR-225) — a computation whose task stops without saying anything (a
// panic outside the blocking work) fails its callers at once, and its slot counts as failed: the
// next caller tries again instead of getting a 503 for the 10 s the slot would be kept.
#[tokio::test]
async fn obs_045_a_computation_that_stops_without_an_answer_is_tried_again() {
    let memo = Memo::default();
    let key = (Range::Hour, Detail::Full, String::new(), 0);
    let first = memo.get(key.clone(), |_turn| async { stops() }).await;
    assert_eq!(
        first.unwrap_err().code_status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let second = memo.get(key.clone(), |_turn| async { an_answer() }).await;
    assert!(second.is_ok(), "the next caller isn't refused for 10 s");
}

// REQ: OBS-045 (ADR-225) — an answer is serialized once: every caller of a kept answer gets the
// same bytes (a reference count), and what an agent reads is made once beside what a user reads.
#[tokio::test]
async fn obs_045_an_answer_is_serialized_once_and_shared() {
    let memo = Memo::default();
    let key = (Range::Hour, Detail::Full, String::new(), 0);
    let first = memo
        .get(key.clone(), |_turn| async { an_answer() })
        .await
        .unwrap();
    let second = memo
        .get(key, |_turn| async { stops() })
        .await
        .expect("kept: no second computation");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.user.as_ptr(), second.user.as_ptr(), "the same bytes");
    // A failing list's line is in what a user reads, and not in what an agent does.
    let mut o = HealthOverview::default();
    o.status.reasons = vec![HealthReason {
        summary: "list x fails to update: not a usable list: 0 rules, 3 invalid lines (first: `bad!line-7f3a`: invalid character in name)".into(),
        ..reason("degraded", "list_failing", None)
    }];
    let a = Answer::of(o).unwrap();
    assert!(String::from_utf8_lossy(&a.user).contains("bad!line-7f3a"));
    assert!(!String::from_utf8_lossy(&a.agent).contains("bad!line-7f3a"));
}

#[path = "health_overview_clients_tests.rs"]
mod clients_tests;
