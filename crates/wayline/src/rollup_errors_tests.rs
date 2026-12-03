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

// REQ: OBS-041 — damaged client-set rows and refused sets are counted (and exported on /metrics)
// and each logs a warning at most once a minute, without marking history unavailable.
#[test]
fn obs_041_damaged_and_refused_sets_are_counted_and_logged_once_a_minute() {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, SubscriberExt};

    #[derive(Clone, Default)]
    struct Warnings(Arc<Mutex<usize>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::WARN
                && let Ok(mut n) = self.0.lock()
            {
                *n += 1;
            }
        }
    }
    let count_warnings = |f: &dyn Fn()| -> usize {
        let seen = Warnings::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(seen.clone()), f);
        seen.0.lock().map_or(0, |n| *n)
    };

    let e = RollupErrors::new();
    let said_damaged = count_warnings(&|| {
        e.record_damaged_sets(2, 1_000);
        e.record_damaged_sets(3, 1_030);
        e.record_damaged_sets(1, 1_059);
        e.record_damaged_sets(4, 1_060);
    });
    assert_eq!(said_damaged, 2, "logged once at t=1000 and once at t=1060");
    assert_eq!(e.damaged_sets(), 10);
    assert_eq!(e.count(Op::Read), 10);
    assert!(e.unavailable(T0).is_none());

    let said_refused = count_warnings(&|| {
        e.record_refused_sets(1, 2_000);
        e.record_refused_sets(2, 2_059);
        e.record_refused_sets(1, 2_060);
    });
    assert_eq!(said_refused, 2, "logged once at t=2000 and once at t=2060");
    assert_eq!(e.refused_sets(), 4);
    assert_eq!(e.count(Op::Write), 4);
    assert!(e.unavailable(T0).is_none());

    let mut w = PromWriter::default();
    e.render(&mut w);
    let text = w.finish();
    assert!(
        text.contains("wayline_client_set_errors_total{kind=\"damaged\"} 10"),
        "{text}"
    );
    assert!(
        text.contains("wayline_client_set_errors_total{kind=\"refused\"} 4"),
        "{text}"
    );
    assert!(
        text.contains("reads of damaged rows"),
        "help text should say reads of damaged rows: {text}"
    );
}

// REQ: OBS-041, CLU-004 — peer client sets that fail validation are counted per peer node,
// exported on /metrics, and logged once per peer.
#[test]
fn obs_041_invalid_peer_client_sets_are_counted_by_node_and_logged_once() {
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, SubscriberExt};

    #[derive(Clone, Default)]
    struct Warnings(Arc<Mutex<usize>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::WARN
                && let Ok(mut n) = self.0.lock()
            {
                *n += 1;
            }
        }
    }
    let e = RollupErrors::new();
    let seen = Warnings::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(seen.clone()), || {
        e.record_invalid_peer_sets("beta", 2);
        e.record_invalid_peer_sets("beta", 3);
        e.record_invalid_peer_sets("gamma", 1);
        e.record_invalid_peer_sets("gamma", 4);
    });
    assert_eq!(
        *seen.0.lock().unwrap(),
        2,
        "warn logged once per peer node (beta once, gamma once)"
    );
    assert_eq!(e.invalid_peer_sets_for("beta"), 5);
    assert_eq!(e.invalid_peer_sets_for("gamma"), 5);
    assert!(e.unavailable(T0).is_none());

    let mut w = PromWriter::default();
    e.render(&mut w);
    let text = w.finish();
    assert!(
        text.contains("wayline_peer_client_set_invalid_total{node=\"beta\"} 5"),
        "{text}"
    );
    assert!(
        text.contains("wayline_peer_client_set_invalid_total{node=\"gamma\"} 5"),
        "{text}"
    );
}
