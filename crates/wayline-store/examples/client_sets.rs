//! REQ: OBS-041 — what the distinct-clients sets of a `rollups.db` hold, as one line of JSON, for the
//! benchmark harness (`bench/bench.py multi`) and for a person who wants to see them:
//!
//!   `client_sets <rollups.db>`
//!
//! It reads through the same readers the server's reads use (`Rollups::client_sets` and
//! `Rollups::client_counts`), so what it says is what the store holds, not a second reading of its
//! format. Opening a database creates the tables a build expects, so give it a copy of a file that
//! belongs to a running or finished server, never the file itself.
//!
//! The line has: `slots` (rows of `client_set` that can be read), `damaged` (rows that can't),
//! `estimate_min`, `estimate_max` and `estimate_last` (the sets' estimates, the last by slot),
//! `partial`, `capped`, `lossy` and `or_more` (sets that carry the flag), `kids` (how many keys
//! the sets were made under), and for the hour and day rows `hours`, `hours_with_count`,
//! `hour_count_max`, `days`, `days_with_count`, `day_count_max`, and `per_set`: each set's slot start,
//! estimate and flag bits, `[start, estimate, flags]`, oldest first.

// A diagnostic tool, not a runtime path: printing and a message on a bad argument are fine.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use wayline_store::rollup::{Level, Rollups};
use wayline_telemetry::clients::flags;

/// The end of every range: later than any time a database holds.
const FOREVER: u64 = u64::MAX / 2;

fn main() -> ExitCode {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: client_sets <rollups.db>");
        return ExitCode::from(2);
    };
    match report(Path::new(&path)) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("client_sets: {path}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn report(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let db = Rollups::open(path)?;
    let held = db.client_sets(0, FOREVER)?;
    let estimates: Vec<u32> = held.sets.iter().map(|(_, s)| s.estimate()).collect();
    let with = |bit: u8| held.sets.iter().filter(|(_, s)| s.flags & bit != 0).count();
    let kids: BTreeSet<u16> = held.sets.iter().map(|(_, s)| s.kid).collect();
    let count_of = |level: Level| -> Result<(usize, usize, u32), Box<dyn std::error::Error>> {
        let rows = db.range(level, 0, FOREVER)?.len();
        let counts = db.client_counts(level, 0, FOREVER)?;
        let best = counts.iter().map(|(_, s)| s.estimate()).max().unwrap_or(0);
        Ok((rows, counts.len(), best))
    };
    let (hours, hours_with_count, hour_count_max) = count_of(Level::Hour)?;
    let (days, days_with_count, day_count_max) = count_of(Level::Day)?;
    let per_set: Vec<String> = held
        .sets
        .iter()
        .map(|(start, s)| format!("[{start},{},{}]", s.estimate(), s.flags))
        .collect();
    let per_set = per_set.join(",");
    Ok(format!(
        "{{\"slots\":{},\"damaged\":{},\"estimate_min\":{},\"estimate_max\":{},\"estimate_last\":{},\
         \"partial\":{},\"capped\":{},\"lossy\":{},\"or_more\":{},\"kids\":{},\
         \"hours\":{hours},\"hours_with_count\":{hours_with_count},\"hour_count_max\":{hour_count_max},\
         \"days\":{days},\"days_with_count\":{days_with_count},\"day_count_max\":{day_count_max},\"per_set\":[{per_set}]}}",
        held.sets.len(),
        held.damaged,
        estimates.iter().min().copied().unwrap_or(0),
        estimates.iter().max().copied().unwrap_or(0),
        estimates.last().copied().unwrap_or(0),
        with(flags::PARTIAL),
        with(flags::CAPPED),
        with(flags::LOSSY),
        with(flags::OR_MORE),
        kids.len(),
    ))
}
