//! REQ: OBS-040, OBS-015 (ADR-225) — the history store's errors and `history_unavailable`.

use super::*;

const T0: u64 = 1_791_072_000_000;

// REQ: OBS-040 (ADR-225) — minutes another node shipped here that can't be stored
// count as write errors, without making this node's own history unavailable (its own flushes
// work; the shipping node retries).
#[test]
fn obs_040_a_shipped_minute_that_cant_be_stored_is_a_write_error() {
    let e = RollupErrors::new();
    for _ in 0..5 {
        e.shipped_write_failed();
    }
    assert_eq!(e.count(Op::Write), 5);
    assert!(e.unavailable(T0).is_none());
}

// REQ: OBS-040 (ADR-225) — every failure is counted by its operation, and the metric shows all
// three (zero included).
#[test]
fn obs_040_rollup_errors_are_counted_by_operation() {
    let e = RollupErrors::new();
    let mut w = PromWriter::default();
    e.render(&mut w);
    let text = w.finish();
    for op in ["open", "write", "read"] {
        assert!(
            text.contains(&format!("wayline_rollup_errors_total{{op=\"{op}\"}} 0")),
            "{text}"
        );
    }
    e.opened(false);
    e.flushed(false);
    e.flushed(false);
    e.flushed(true);
    e.read_failed(T0);
    assert_eq!(
        (e.count(Op::Open), e.count(Op::Write), e.count(Op::Read)),
        (1, 2, 1)
    );
    let mut w = PromWriter::default();
    e.render(&mut w);
    let text = w.finish();
    assert!(
        text.contains("wayline_rollup_errors_total{op=\"write\"} 2"),
        "{text}"
    );
    assert!(
        text.contains("# TYPE wayline_rollup_errors_total counter"),
        "{text}"
    );
}

// REQ: OBS-040, OBS-015 (ADR-225) — history is unavailable after three flushes fail in a row (not
// two; one that works clears it), for five minutes after a read fails, and while the store
// couldn't be opened.
#[test]
fn obs_040_history_unavailable_after_three_failed_flushes_or_a_read_error() {
    let e = RollupErrors::new();
    assert_eq!(e.unavailable(T0), None);
    e.flushed(false);
    e.flushed(false);
    assert_eq!(e.unavailable(T0), None, "two failed flushes are a blip");
    e.flushed(false);
    assert_eq!(
        e.unavailable(T0),
        Some(Unavailable {
            op: Op::Write,
            failures: 3
        })
    );
    e.flushed(true);
    assert_eq!(e.unavailable(T0), None, "a flush that works clears it");

    e.read_failed(T0);
    assert_eq!(e.unavailable(T0 + 1000).map(|u| u.op), Some(Op::Read));
    assert_eq!(
        e.unavailable(T0 + READ_WINDOW_MS - 1).map(|u| u.op),
        Some(Op::Read)
    );
    assert_eq!(
        e.unavailable(T0 + READ_WINDOW_MS),
        None,
        "five minutes later"
    );

    let off = RollupErrors::new();
    off.opened(false);
    assert_eq!(
        off.unavailable(T0),
        Some(Unavailable {
            op: Op::Open,
            failures: 1
        })
    );
    let on = RollupErrors::new();
    on.opened(true);
    assert_eq!(on.unavailable(T0), None);
}

// REQ: OBS-015, OBS-040 (ADR-225) — the reason is degraded, never severe, says what failed and
// that DNS answers, and carries its numbers for the page.
#[test]
fn obs_040_history_unavailable_degrades_never_severe() {
    for (op, failures, words) in [
        (Op::Open, 1, "couldn't be opened"),
        (Op::Write, 7, "failed 7 minute flushes in a row"),
        (Op::Read, 2, "couldn't be read"),
    ] {
        let r = reason(&Unavailable { op, failures });
        assert_eq!(
            (r.level.as_str(), r.code.as_str()),
            ("degraded", "history_unavailable")
        );
        assert!(r.summary.contains(words), "{}", r.summary);
        assert!(r.summary.contains("DNS answers"), "{}", r.summary);
        assert_eq!(
            r.params.get("op"),
            Some(&wayline_api::health_overview::CodedParam::Text(
                op.label().into()
            ))
        );
        let h = crate::health::summarize(vec![r], vec![], String::new());
        assert_eq!(h.level, "degraded");
    }
}
