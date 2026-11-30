//! REQ: FLT-004, API-002 (ADR-206; GitHub issue #125) — Check now and Refresh now for one
//! configured list, on the node that downloads lists: this node when it is on its own, the
//! primary in a cluster (a synced replica takes the primary's compiled lists and downloads none:
//! `server.rs`, `replication::follows_primary`). A replica's request reaches the primary over the
//! cluster channel ([`send`], answered by [`handle`], which audits it with the user and the entry
//! node).
//!
//! Check now downloads (or reads) the list's saved source once, with the fetcher's own client and
//! limits, and says what a refresh would do with it; it stores nothing and records nothing.
//! Refresh now is the fetcher's refresh of that one list (`Fetcher::refresh_now`). One of either
//! per list every 10 s, and two at once, per node. Nothing here is on the query path.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use wayline_api::ListNowWrite;
use wayline_api::auth::Actor;
use wayline_api::model::ListNowResult;
use wayline_api::problem::{Code, Problem};
use wayline_cluster::net::Cluster;
use wayline_config::Config;
use wayline_filter::fetch::{ListSource, ListSpec, Outcome, content_hash, count_lines};
use wayline_filter::parse::{ListOptions, ParseStats, parse_list};
use wayline_telemetry::prom::PromWriter;

use crate::http::Sources;
use crate::lists::ListsShared;

/// The RPC of a replica's request; its body is a JSON [`ListNowWrite`].
pub(crate) const KIND: &str = "lists.now";
/// One check, and one refresh, of a list per this long, per node.
pub(crate) const PER_LIST: Duration = Duration::from_secs(10);
/// Checks and refreshes running at once on a node.
pub(crate) const AT_ONCE: usize = 2;
/// What a request over [`AT_ONCE`] is told to wait, in seconds.
const BUSY_RETRY_SECS: u64 = 5;
/// Beyond the download's own time limit: parsing and storing a large list, and the reply.
const MARGIN: Duration = Duration::from_secs(60);
/// Lines a check names, as the pre-save check does.
const SAMPLES: usize = 10;

/// Check now or Refresh now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    Check,
    Refresh,
}

impl Op {
    const fn name(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Refresh => "refresh",
        }
    }

    /// The past tense, for a refusal.
    const fn done(self) -> &'static str {
        match self {
            Self::Check => "checked",
            Self::Refresh => "refreshed",
        }
    }
}

/// REQ: FLT-004 (ADR-206) — how often Check now and Refresh now may run on this node: each once
/// per list every [`PER_LIST`] (a check doesn't hold back the refresh it suggests), and
/// [`AT_ONCE`] at a time. A request over either gets 429 `rate_limited` with `Retry-After`; a
/// refused request uses up nothing.
#[derive(Debug, Default)]
pub(crate) struct Limits {
    /// When each list was last checked, and last refreshed, on request (entries older than
    /// [`PER_LIST`] are dropped as others come in).
    last: Mutex<HashMap<(Op, String), Instant>>,
    running: Arc<AtomicUsize>,
}

/// One of the [`AT_ONCE`] places, given back when the check or refresh ends.
#[derive(Debug)]
pub(crate) struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Limits {
    /// A place for `op` of `name` at `now`, or why not.
    pub(crate) fn admit(&self, name: &str, op: Op, now: Instant) -> Result<Slot, Problem> {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if self.running.load(Ordering::SeqCst) >= AT_ONCE {
            return Err(Problem::new(
                Code::RateLimited,
                format!("{AT_ONCE} list checks or refreshes are running on this node already"),
            )
            .hint("Retry in a few seconds.")
            .retry_after(BUSY_RETRY_SECS));
        }
        let key = (op, name.to_owned());
        if let Some(at) = last.get(&key) {
            let since = now.saturating_duration_since(*at);
            if since < PER_LIST {
                let left = PER_LIST.saturating_sub(since);
                let wait = (left.as_secs() + u64::from(left.subsec_nanos() > 0)).max(1);
                return Err(Problem::new(
                    Code::RateLimited,
                    format!(
                        "`{name}` was {} {} s ago: one {} of a list every {} s",
                        op.done(),
                        since.as_secs(),
                        op.name(),
                        PER_LIST.as_secs()
                    ),
                )
                .hint(format!(
                    "Retry in {wait} s; the answer of the last one is on the Lists page."
                ))
                .retry_after(wait));
            }
        }
        last.retain(|_, at| now.saturating_duration_since(*at) < PER_LIST);
        last.insert(key, now);
        self.running.fetch_add(1, Ordering::SeqCst);
        Ok(Slot(Arc::clone(&self.running)))
    }
}

/// What a result counts as in `wayline_list_manual_total`: the outcomes, and refusals.
const RESULTS: [&str; 5] = ["updated", "unchanged", "held", "failed", "refused"];

/// REQ: FLT-004, OBS-005 (ADR-206) — checks and refreshes run on this node since it started, by
/// op and result.
static COUNTS: [[AtomicU64; RESULTS.len()]; 2] =
    [const { [const { AtomicU64::new(0) }; RESULTS.len()] }; 2];

fn count(op: Op, result: &str) {
    if let Some(i) = RESULTS.iter().position(|r| *r == result) {
        COUNTS[usize::from(op == Op::Refresh)][i].fetch_add(1, Ordering::Relaxed);
    }
}

/// The count for `op` (`check`, `refresh`) and `result` (tests).
#[cfg(test)]
pub(crate) fn counted(op: &str, result: &str) -> u64 {
    let o = usize::from(op == "refresh");
    RESULTS
        .iter()
        .position(|r| *r == result)
        .map_or(0, |i| COUNTS[o][i].load(Ordering::Relaxed))
}

/// REQ: FLT-004, OBS-005 (ADR-206) — `wayline_list_manual_total{op,result}`.
pub(crate) fn render_metrics(w: &mut PromWriter) {
    let name = "wayline_list_manual_total";
    w.family(
        name,
        "counter",
        "Check now and Refresh now of one list run on this node since it started, by op (check, \
         refresh) and result: what the refresh did, or what the check found a refresh would do \
         (updated, unchanged, held, failed); refused: over the limit of one per list every 10 s, \
         or of two at once.",
    );
    for (o, op) in ["check", "refresh"].into_iter().enumerate() {
        for (i, result) in RESULTS.into_iter().enumerate() {
            w.sample(
                name,
                &[("op", op), ("result", result)],
                COUNTS[o][i].load(Ordering::Relaxed),
            );
        }
    }
}

/// How long a check or refresh may take on a node with `cfg`: one download's time limit
/// (`[filter] fetch_timeout_secs`, shared by the cluster) and a margin. A refresh that waits for
/// one of the same list already under way can take longer: it is answered after this, and goes
/// on.
pub(crate) fn deadline(cfg: &Config) -> Duration {
    Duration::from_secs(u64::from(cfg.filter.fetch_timeout_secs)).saturating_add(MARGIN)
}

/// What a node that doesn't download lists answers.
fn not_here() -> Problem {
    Problem::unavailable("lists aren't downloaded on this node")
        .hint("Lists are downloaded where they are compiled: a node of role `all` or `controller` with lists configured, and in a cluster the primary (an emergency primary keeps the lists it last received). Ask that node.")
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// REQ: FLT-004, API-002 (ADR-206) — Check now or Refresh now of `w.name` with this node's
/// fetcher (the API's local backend; on a primary, a replica's request too).
pub(crate) async fn run(src: Arc<Sources>, w: ListNowWrite) -> Result<ListNowResult, Problem> {
    let cfg = src.config.load_full();
    let Some(list) = cfg.list.iter().find(|l| l.name.as_str() == w.name) else {
        return Err(
            Problem::not_found(format!("no list `{}` is configured", w.name))
                .hint("GET /api/v1/lists names the configured lists."),
        );
    };
    let Some(shared) = src.lists.load_full() else {
        return Err(not_here());
    };
    let Some(spec) = ListSpec::from_config(&cfg)
        .into_iter()
        .find(|s| s.name == w.name)
    else {
        return Err(Problem::new(
            Code::InvalidConfig,
            format!("the list `{}` has no url, path, or rules", w.name),
        ));
    };
    let op = if w.refresh { Op::Refresh } else { Op::Check };
    let slot = shared
        .limits
        .admit(&w.name, op, Instant::now())
        .inspect_err(|_| count(op, "refused"))?;
    let local_file = matches!(spec.source, ListSource::Path(_));
    let opts = ListOptions {
        kind: list.kind,
        match_mode: list.match_mode,
    };
    let base = ListNowResult {
        list: w.name.clone(),
        node: crate::http::node_name(&cfg),
        op: op.name().to_owned(),
        enabled: list.enabled,
        ..ListNowResult::default()
    };
    // A task of its own: a caller that goes away doesn't stop a download half way, and the place
    // is given back when the work ends.
    let task = tokio::spawn(async move {
        let _slot = slot;
        let started = Instant::now();
        let mut r = match op {
            Op::Check => check(&shared, &spec, opts, base).await,
            Op::Refresh => refresh(&shared, &spec, base).await,
        };
        r.elapsed_ms = ms(started.elapsed());
        count(op, &r.outcome);
        r
    });
    let mut r = match tokio::time::timeout(deadline(&cfg), task).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Err(Problem::internal(format!("the list worker failed: {e}"))),
        Err(_) => {
            let what = match op {
                Op::Refresh => "a refresh of it that was already under way hasn't ended",
                Op::Check => "the check hasn't ended",
            };
            return Err(Problem::unavailable(format!(
                "`{}` is still downloading after {} s: {what}",
                w.name,
                deadline(&cfg).as_secs()
            ))
            .hint("It goes on: the Lists page shows the list's state when it ends.")
            .retry_after(30));
        }
    };
    if !r.enabled {
        r.detail.push_str(
            "; the list is off: its copy is kept for when it's switched on, and isn't used for blocking",
        );
    }
    // REQ: FLT-004, API-002 (ADR-180) — what reading a list's local file went wrong with (a line of
    // it, whether it is there) and its lines are an administrator's to see; the node's log has the
    // message. Below admin, a check or refresh that didn't make the list current says only that,
    // with the same reason the Lists page gives; one that did keeps its counts, and how many
    // lines couldn't be used and why, without their text.
    if local_file && !w.by_admin {
        scrub_local_file(&mut r, &w.name, op);
    }
    Ok(r)
}

/// What a caller below admin is told of a check or refresh of a list read from a local file.
fn scrub_local_file(r: &mut ListNowResult, name: &str, op: Op) {
    if let Some(e) = r.error.take() {
        tracing::info!(list = %name, error = %e, "list {} on request: the local file couldn't be used", op.name());
    }
    if r.ok {
        r.warnings = wayline_api::config_api::unusable_summary(&r.warnings, "an administrator");
        return;
    }
    r.error = Some(wayline_api::LOCAL_LIST_ERROR.to_owned());
    r.detail = String::new();
    r.warnings.clear();
    (
        r.bytes,
        r.lines,
        r.rules,
        r.invalid_lines,
        r.unsupported_lines,
    ) = (None, None, None, None, None);
}

/// The lines it couldn't use, as the pre-save check names them.
fn samples(stats: &ParseStats) -> Vec<String> {
    stats
        .samples
        .iter()
        .take(SAMPLES)
        .map(|s| {
            format!(
                "line {}: {} ({})",
                s.line,
                s.text.chars().take(120).collect::<String>(),
                s.reason
            )
        })
        .collect()
}

/// Check now: the source once, judged and parsed; nothing stored.
async fn check(
    shared: &ListsShared,
    spec: &ListSpec,
    opts: ListOptions,
    mut r: ListNowResult,
) -> ListNowResult {
    let data = match shared.fetcher.read_now(spec).await {
        Ok(d) => d,
        Err(e) => {
            "failed".clone_into(&mut r.outcome);
            match spec.source {
                ListSource::Url(_) => "not downloaded",
                ListSource::Path(_) => "not read",
                ListSource::Inline(_) => "not taken",
            }
            .clone_into(&mut r.detail);
            r.error = Some(e);
            return r;
        }
    };
    let (fetcher, spec) = (Arc::clone(&shared.fetcher), spec.clone());
    let judged = tokio::task::spawn_blocking(move || {
        let verdict = fetcher.judge(&spec, &data);
        let stored = fetcher
            .status()
            .into_iter()
            .find(|(n, _)| *n == spec.name)
            .map(|(_, m)| m)
            .unwrap_or_default();
        let second_look = stored.held_hash.as_deref() == Some(content_hash(&data).as_str());
        let stats = parse_list(&data, opts, |_, _| {});
        (
            verdict,
            stored.has_content(),
            second_look,
            stats,
            data.len() as u64,
            count_lines(&data),
        )
    })
    .await;
    let Ok((verdict, has_copy, second_look, stats, bytes, lines)) = judged else {
        "failed".clone_into(&mut r.outcome);
        r.error = Some("checking the list failed".to_owned());
        return r;
    };
    r.bytes = Some(bytes);
    r.lines = Some(lines);
    r.rules = Some(stats.rules);
    r.invalid_lines = Some(stats.invalid);
    r.unsupported_lines = Some(stats.unsupported);
    r.warnings = samples(&stats);
    let counts = format!(
        "{} rules from {} lines ({} invalid, {} unsupported), {bytes} bytes",
        stats.rules, stats.lines, stats.invalid, stats.unsupported
    );
    let (outcome, said) = match verdict {
        Outcome::Updated if second_look => (
            "updated",
            "the source still serves the content that was held back: a refresh takes it now",
        ),
        Outcome::Updated if !has_copy => {
            ("updated", "no copy is stored yet: a refresh would store it")
        }
        Outcome::Updated => (
            "updated",
            "it differs from the stored copy: a refresh would store it",
        ),
        Outcome::Unchanged => ("unchanged", "the same as the stored copy"),
        Outcome::Held(why) => {
            r.error = Some(why);
            ("held", "a refresh would hold it for a second look")
        }
        Outcome::Failed(why) => {
            r.error = Some(why);
            ("failed", "a refresh would refuse it")
        }
    };
    outcome.clone_into(&mut r.outcome);
    r.detail = format!("{counts}: {said}");
    r.ok = matches!(outcome, "updated" | "unchanged") && stats.rules > 0;
    if !r.ok && r.error.is_none() {
        r.error = Some(
            "no rules found: is it a block list (hosts, domains, or Adblock syntax)?".to_owned(),
        );
    }
    r
}

/// Refresh now: the fetcher's refresh of this one list; the compiler is told about new content.
async fn refresh(shared: &ListsShared, spec: &ListSpec, mut r: ListNowResult) -> ListNowResult {
    let outcome = shared.fetcher.refresh_now(spec).await;
    if outcome == Outcome::Updated {
        shared.changed.send_modify(|g| *g += 1);
    }
    let meta = shared
        .fetcher
        .status()
        .into_iter()
        .find(|(n, _)| *n == spec.name)
        .map(|(_, m)| m);
    r.state = Some(crate::lists::state_of(meta.as_ref()).to_owned());
    let copy = meta.filter(wayline_filter::fetch::ListMeta::has_content);
    if let Some(m) = &copy {
        r.bytes = Some(m.bytes);
        r.lines = Some(m.lines);
    }
    match outcome {
        Outcome::Updated => {
            r.ok = true;
            "updated".clone_into(&mut r.outcome);
            r.detail = format!(
                "new content stored ({} lines, {} bytes): the filter is compiled again with it",
                r.lines.unwrap_or(0),
                r.bytes.unwrap_or(0)
            );
        }
        Outcome::Unchanged => {
            r.ok = true;
            "unchanged".clone_into(&mut r.outcome);
            "the stored copy is current".clone_into(&mut r.detail);
        }
        Outcome::Held(why) => {
            "held".clone_into(&mut r.outcome);
            "held for a second look: the previous copy stays in use".clone_into(&mut r.detail);
            r.error = Some(why);
        }
        Outcome::Failed(e) => {
            "failed".clone_into(&mut r.outcome);
            if copy.is_some() {
                "nothing stored: the previous copy stays in use"
            } else {
                "nothing stored: there is no copy yet"
            }
            .clone_into(&mut r.detail);
            r.error = Some(e);
        }
    }
    r
}

/// A replica's request on this node (the primary): run here, and audited with the user and the
/// entry node, as a forwarded change is.
pub(crate) async fn handle(
    src: Arc<Sources>,
    cluster: Arc<Cluster>,
    peer: String,
    body: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let w: ListNowWrite = serde_json::from_slice(&body).map_err(|e| format!("bad request: {e}"))?;
    if !cluster.is_primary() {
        return crate::forward::encode_answer::<()>(Err(Problem::new(
            Code::Conflict,
            "this node isn't the primary any more",
        )
        .hint("Retry: the entry node asks the current primary.")));
    }
    let via = cluster
        .members()
        .into_iter()
        .find(|m| m.node_id == peer)
        .map(|m| m.site)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| peer.clone());
    let by = format!("{} via {via}", w.by);
    let (name, refresh) = (w.name.clone(), w.refresh);
    let r = run(
        Arc::clone(&src),
        ListNowWrite {
            by: by.clone(),
            ..w
        },
    )
    .await;
    if let (Ok(res), Some(auth)) = (&r, src.auth.get()) {
        let actor = Actor {
            name: by,
            kind: "cluster",
            remote: Some(format!("node {peer}")),
            reason: None,
        };
        auth.record(
            &actor,
            if refresh {
                "list.refresh"
            } else {
                "list.check"
            },
            &name,
            &serde_json::json!({ "ok": res.ok, "outcome": res.outcome, "error": res.error }),
        );
    }
    crate::forward::encode_answer(r)
}

/// Sends `w` to the primary (its node ID, and the label the answer names it by) and decodes the
/// answer; waits at most `deadline`.
pub(crate) async fn send(
    cluster: Arc<Cluster>,
    primary: Option<(String, String)>,
    w: ListNowWrite,
    deadline: Duration,
) -> Result<ListNowResult, Problem> {
    let Some((primary, label)) = primary else {
        return Err(Problem::new(
            Code::NodeUnreachable,
            "this node is a cluster replica, and the primary, which downloads the lists, can't be reached",
        )
        .hint("Retry when the primary is back, or use the primary's UI; DNS keeps working, with the lists this node has."));
    };
    let body = serde_json::to_vec(&w).map_err(|e| Problem::internal(e.to_string()))?;
    let reply = cluster
        .call(&primary, KIND, body, deadline)
        .await
        .map_err(|e| {
            // An older primary answers, but doesn't know the call.
            if e.contains("unknown call") {
                Problem::unavailable(
                    "the primary runs an older version, which can't check or refresh a list on request",
                )
                .hint("Upgrade the primary; until then its lists refresh on their schedule, and SIGUSR1 on the primary refreshes them all.")
            } else {
                Problem::new(Code::NodeUnreachable, format!("the primary didn't answer: {e}"))
                    .hint("Retry when the primary is back, or use the primary's UI; DNS keeps working, with the lists this node has.")
            }
        })?;
    let mut r: ListNowResult = crate::forward::decode_answer(&reply)?;
    r.node = label;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: FLT-004 (ADR-206) — one check and one refresh per list every 10 s (another list is not
    /// held back, and a check doesn't hold back the refresh it suggests), two at once, and a
    /// refused request uses up nothing; the wait is rounded up.
    #[test]
    fn flt_004_one_per_list_every_ten_seconds_and_two_at_once() {
        let limits = Limits::default();
        let t0 = Instant::now();
        let first = limits.admit("a", Op::Check, t0).unwrap();
        let again = limits
            .admit("a", Op::Check, t0 + Duration::from_millis(2_500))
            .unwrap_err();
        assert_eq!(
            (again.code, again.retry_after),
            (Code::RateLimited, Some(8)),
            "{again:?}"
        );
        assert!(
            again
                .detail
                .contains("was checked 2 s ago: one check of a list every 10 s"),
            "{again:?}"
        );
        let refresh = limits.admit("a", Op::Refresh, t0).unwrap();
        let third = limits.admit("c", Op::Check, t0).unwrap_err();
        assert_eq!(
            (third.code, third.retry_after),
            (Code::RateLimited, Some(BUSY_RETRY_SECS))
        );
        assert!(
            third.detail.contains("2 list checks or refreshes"),
            "{third:?}"
        );
        drop(first);
        let now_free = limits.admit("c", Op::Check, t0).unwrap();
        drop((refresh, now_free));
        let refused = limits
            .admit("a", Op::Refresh, t0 + Duration::from_secs(1))
            .unwrap_err();
        assert!(
            refused
                .detail
                .contains("was refreshed 1 s ago: one refresh"),
            "{refused:?}"
        );
        assert!(limits.admit("b", Op::Refresh, t0).is_ok());
        assert!(
            limits
                .admit("a", Op::Check, t0 + Duration::from_secs(9))
                .is_err()
        );
        assert!(
            limits.admit("a", Op::Check, t0 + PER_LIST).is_ok(),
            "10 s later"
        );
    }
}
