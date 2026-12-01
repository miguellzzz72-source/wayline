//! REQ: CLU-001, OBS-005 — the cluster port's bookkeeping, without sockets: the limits' ratios,
//! when a request counts as having its whole body, and the counters and their log lines.

use super::*;

/// REQ: CLU-001 — the production limits, and the test constructor keeps every ratio, the request
/// budget and the places.
#[test]
fn clu_001_limits_keep_their_ratios_when_scaled() {
    let s = Duration::from_secs;
    assert_eq!(
        Limits::default(),
        Limits {
            client_hello: s(5),
            tls_handshake: s(10),
            first_request: s(5),
            unauthenticated_lifetime: s(10),
            grace: s(2),
            unauthenticated_requests: 2,
            tls_places: 256,
            tls_places_per_address: 32,
            unauthenticated_places: 64,
            unauthenticated_places_per_address: 16,
        }
    );
    let ms = Duration::from_millis;
    assert_eq!(
        Limits::scaled(ms(100)),
        Limits {
            client_hello: ms(500),
            tls_handshake: ms(1_000),
            first_request: ms(500),
            unauthenticated_lifetime: ms(1_000),
            grace: ms(200),
            ..Limits::default()
        }
    );
    assert_eq!(Limits::default().tls_handshake, CONNECT_TIMEOUT);
}

/// REQ: CLU-001 — a request counts as working (so a connection that reaches its lifetime gives it
/// its grace) from the moment its whole body has come in until its handler returns; a handler
/// that returns first (it didn't read its body) leaves nothing counted, and a race between the
/// two never leaves a count behind.
#[test]
fn clu_001_a_request_counts_as_working_from_its_whole_body_until_its_handler_returns() {
    let conn = Arc::new(Requests::default());
    let working = || conn.working.load(Ordering::Acquire);
    let m = RequestMark::new(&conn);
    let handling = Handling(Arc::clone(&m));
    assert_eq!(working(), 0, "its body is still coming in");
    m.whole_body();
    m.whole_body();
    assert_eq!(working(), 1, "the whole body counts once");
    drop(handling);
    assert_eq!(working(), 0, "its handler returned");
    let m = RequestMark::new(&conn);
    drop(Handling(Arc::clone(&m)));
    m.whole_body();
    assert_eq!(working(), 0, "the handler returned before the body ended");

    for _ in 0..8 {
        let pairs: Vec<_> = (0..1_000)
            .map(|_| {
                let m = RequestMark::new(&conn);
                (Arc::clone(&m), Handling(m))
            })
            .collect();
        let (marks, handlings): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
        std::thread::scope(|s| {
            s.spawn(|| {
                for m in &marks {
                    m.whole_body();
                }
            });
            s.spawn(move || drop(handlings));
        });
        assert_eq!(working(), 0, "after a race");
    }
}

/// REQ: CLU-001, OBS-005 — connections the port ended are counted by reason; each reason's line is
/// due at the first, then at most once a minute with the number since the last; reasons don't
/// share a minute. Open connections are counted while their guard lives.
#[test]
fn clu_001_port_endings_are_counted_and_logged_once_a_minute() {
    let s = PortStats::default();
    assert_eq!(s.record(PortEnd::Handshake, 0), Some(1));
    for t in 1..60 {
        assert_eq!(s.record(PortEnd::Handshake, t * 1_000), None, "{t} s");
    }
    assert_eq!(s.record(PortEnd::RequestBudget, 30_000), Some(1));
    assert_eq!(s.record(PortEnd::Handshake, 60_000), Some(60));
    assert_eq!(
        s.ended[PortEnd::Handshake.index()].load(Ordering::Relaxed),
        61
    );
    assert_eq!(
        s.ended[PortEnd::RequestBudget.index()].load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        s.ended[PortEnd::UnauthenticatedLifetime.index()].load(Ordering::Relaxed),
        0
    );
    let member = |s: &PortStats| s.open[PortKind::Member.index()].load(Ordering::Relaxed);
    let (a, b) = (s.open(PortKind::Member), s.open(PortKind::Member));
    let h = s.open(PortKind::Handshake);
    assert_eq!(member(&s), 2);
    drop(a);
    assert_eq!(member(&s), 1);
    drop((b, h));
    assert_eq!(member(&s), 0);
    assert_eq!(
        s.open[PortKind::Handshake.index()].load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        PortEnd::ALL.map(PortEnd::label),
        [
            "handshake",
            "unauthenticated_lifetime",
            "request_budget",
            "unauthenticated_limit"
        ]
    );
    assert_eq!(
        PortKind::ALL.map(PortKind::label),
        ["handshake", "unauthenticated", "member"]
    );
}
