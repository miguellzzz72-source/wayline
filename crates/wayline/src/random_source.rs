//! REQ: OPS-001, NFR-005 (ADR-247) — the start-up check of the operating system's random source.
//!
//! `ring` returned an error when the kernel's random source failed; `aws-lc` does not: its
//! `RAND_bytes` always reports success, and a failed `getrandom` or a missing `/dev/urandom` prints
//! a line from the C library and aborts the process at the draw. A node that cannot get random
//! bytes should fail where it starts, before it locks its data directory, opens a file or binds a
//! listener, not at the first TLS handshake or the first token it makes. [`check`] draws a few
//! bytes through the library the TLS code uses, once, at the top of `run` (after the log is set up,
//! before the configuration is read).
//!
//! What it can and cannot do: it moves a failure that is there at start-up to start-up. Where the
//! library returns an error, the line below is printed and logged and the node exits with a failure
//! status without panicking; with `aws-lc` 0.47 an unavailable source aborts inside the draw, after
//! the C library's own line on stderr, and never reaches the error branch. A source that works at
//! start-up and fails later (a thread that draws for the first time after a sandbox started
//! blocking `getrandom`) can still abort the process at that draw.

use std::fmt::Display;

/// How many bytes the check draws.
const PROBE_LEN: usize = 16;

/// The one line a failed check prints and logs.
fn refusal(error: &dyn Display) -> String {
    format!("the operating system's random source is not available: {error}; refusing to start")
}

/// Draws a few bytes with `fill` (which is `aws_lc_rs::rand::fill` in [`check`]; a test gives its
/// own, so the failure path can be run without breaking the operating system). `Err` carries the
/// line to print and log.
pub(crate) fn check_with<E: Display>(
    fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
) -> Result<(), String> {
    let mut probe = [0_u8; PROBE_LEN];
    fill(&mut probe).map_err(|e| refusal(&e))
}

/// The check on the operating system's source, through the library the TLS code uses.
pub(crate) fn check() -> Result<(), String> {
    check_with(aws_lc_rs::rand::fill)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    // REQ: OPS-001 (ADR-247) — a source that gives bytes passes, and the check draws once, into a
    // buffer of the size it says (a filler that is never asked to fill anything proves nothing).
    #[test]
    fn ops_001_a_working_random_source_passes_the_start_up_check() {
        let calls = Cell::new(0);
        let drawn = Cell::new(0);
        let got = check_with(|buf: &mut [u8]| -> Result<(), String> {
            calls.set(calls.get() + 1);
            drawn.set(buf.len());
            buf.fill(7);
            Ok(())
        });
        assert_eq!(got, Ok(()));
        assert_eq!(calls.get(), 1, "the filler is called once");
        assert_eq!(drawn.get(), PROBE_LEN, "and asked for the probe's size");
        // The real source of the machine the tests run on.
        assert_eq!(check(), Ok(()));
    }

    // REQ: OPS-001 (ADR-247) — a source that fails gives exactly this line, and the error is returned
    // to the caller, never raised as a panic.
    #[test]
    fn ops_001_a_failing_random_source_gives_the_refusal_line_and_does_not_panic() {
        let got = std::panic::catch_unwind(|| {
            check_with(|_: &mut [u8]| -> Result<(), String> { Err("getrandom blocked".to_owned()) })
        });
        assert!(
            got.is_ok(),
            "the check returns its error, it does not panic"
        );
        assert_eq!(
            got.unwrap(),
            Err(
                "the operating system's random source is not available: getrandom blocked; \
                 refusing to start"
                    .to_owned()
            )
        );
    }

    // REQ: OPS-001 (ADR-247) — the check comes first in `run`: before the data-directory lock
    // (which creates a file), before anything is served, and a failure leaves with a failure status.
    // A source-order check on `main.rs`: the repository has no test that starts the binary with a
    // broken random source, which cannot be made without breaking the machine.
    #[test]
    fn ops_001_the_random_source_is_checked_before_anything_locks_binds_or_serves() {
        let main = include_str!("main.rs");
        let from = main.find("fn run(config: Vec<PathBuf>) -> io::Result<ExitCode> {");
        assert!(from.is_some(), "run() is in main.rs");
        let run = &main[from.unwrap()..];
        let end = run.find("\nfn run_lists");
        assert!(end.is_some(), "run() ends before run_lists");
        let run = &run[..end.unwrap()];
        // Where `needle` is first used in code: a comment that names it (an old one, left behind
        // when the call moved) is not the call.
        let at = |needle: &str| {
            let mut offset = 0;
            for line in run.split_inclusive('\n') {
                if !line.trim_start().starts_with("//")
                    && let Some(i) = line.find(needle)
                {
                    return Some(offset + i);
                }
                offset += line.len();
            }
            None
        };
        let check = at("random_source::check()");
        assert!(check.is_some(), "run() calls random_source::check()");
        let check = check.unwrap();
        for later in [
            "server::load(",
            "datadir::lock(",
            "support_log::global().attach(",
            "server::serve(",
        ] {
            assert!(
                at(later).is_some_and(|l| check < l),
                "the check must come before `{later}`"
            );
        }
        let arm = &run[check..];
        let arm = &arm[..arm.find("\n    }\n").unwrap_or(arm.len())];
        assert!(
            arm.contains("error!(") && arm.contains("return Ok(ExitCode::FAILURE)"),
            "a failed check is logged and leaves with a failure status:\n{arm}"
        );
    }
}
