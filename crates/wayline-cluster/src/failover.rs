//! Automatic failover at runtime (REQ: CLU-005; ADR-056): runs [`crate::election`] over the
//! cluster channel.
//!
//! It's on when the cluster's failover mode is `auto` (set on the primary, carried in signed
//! manifests) and the registry has at least three voters (eligible nodes plus witnesses), this
//! node among them. Otherwise the cluster stays in manual mode (ADR-051) and nothing here
//! changes roles.
//!
//! - Votes travel as RPCs (`elect.ask`) on the streams. A candidate can only ask for itself:
//!   the peer ID comes from the stream's certificate.
//! - The ballot is made durable before a vote is answered: the file synced, renamed, and the
//!   directory synced ([`Identity::save_ballot`]). A vote that couldn't be stored isn't
//!   answered.
//! - The primary publishes only while its lease is valid ([`Cluster::may_publish`]). A primary
//!   that can't renew stops publishing before anyone else can be elected. DNS keeps answering
//!   throughout (CLU-004): none of this is on the query path.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use crate::election::{Ask, Ballot, Elector, LEASE_MS, Out, Reply};
use crate::net::Cluster;
use crate::node::{BallotRead, Identity, NodeRecord, Role};

/// The vote RPC.
pub const KIND: &str = "elect.ask";
/// REQ: CLU-005 (ADR-154, GitHub issue #3) — a Git-managed node asks an emergency primary to
/// hand over (automatic failover under the `GitOps` authority).
pub const HANDOVER_KIND: &str = "elect.handover";
/// How often the election advances.
const TICK: Duration = Duration::from_millis(250);
/// How long a vote request may take.
const ASK_DEADLINE: Duration = Duration::from_secs(2);
/// How often the registry and mode are re-read.
const RELOAD: Duration = Duration::from_secs(5);

/// The cluster's voters (eligible nodes and witnesses), sorted.
pub fn voters(id: &Identity) -> Vec<String> {
    voters_in(&id.registry())
}

/// The voters among `registry`, sorted: for a caller that has read the registry once and needs
/// more than the voters from it.
pub fn voters_in(registry: &[crate::node::NodeRecord]) -> Vec<String> {
    let mut v: Vec<String> = registry
        .iter()
        .filter(|n| n.voter())
        .map(|n| n.node_id.clone())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Whether automatic failover runs on this node: `auto` mode, three or more voters, and this
/// node one of them.
pub fn active(id: &Identity) -> bool {
    active_among(id, &voters(id))
}

/// [`active`], given the registry's voters ([`voters_in`]) already.
pub fn active_among(id: &Identity, voters: &[String]) -> bool {
    id.meta.failover == "auto" && voters.len() >= 3 && voters.contains(&id.meta.node_id)
}

/// REQ: CLU-005 (review 05-05) — leases are timed on the election clock, which never steps:
/// on the wall clock, NTP setting a Pi's time after boot made every lease it granted look
/// expired at once.
fn now_ms() -> u64 {
    crate::clock::now_ms()
}

/// This node's ballot on this process's election clock ([`Ballot::adopt`]). A ballot moved
/// from another clock is stored at once, so later reads don't extend its lease again.
///
/// REQ: CLU-005 (ADR-056) — `Err` when the vote record can't be read (it is there, and isn't a
/// vote record this node can use: [`BallotRead::Unreadable`]; the text names the file and the
/// error, and is logged once a minute): this node can't tell what it voted before, so the caller
/// must not vote. No file at all is a node that never voted: the empty ballot, as always.
pub(crate) fn load_ballot(cluster: &Cluster, now: u64) -> Result<Ballot, String> {
    let mut b = match cluster.identity.read_ballot() {
        BallotRead::Missing => Ballot::default(),
        BallotRead::Stored(b) => b,
        BallotRead::Unreadable(e) => {
            log_ballot_unreadable(&BALLOT_UNREADABLE_LOG, now_ms(), &e);
            return Err(e);
        }
    };
    if b.adopt(crate::clock::id(), now)
        && let Err(e) = cluster.identity.save_ballot(&b)
    {
        log_ballot_failure(&e);
    }
    Ok(b)
}

/// REQ: CLU-005 (T10.7) — what a voter answers a node it won't give a vote to (the candidate side
/// recognises it by this text).
pub const NOT_ELIGIBLE: &str = "only an eligible node can ask for votes";

/// REQ: CLU-005 (ADR-228) — the keys a refusal was logged for, and when (ms on the election clock):
/// one line per key per minute, and no more than [`LogEvery::KEYS`] keys kept.
#[derive(Default)]
struct LogEvery(BTreeMap<String, u64>);

impl LogEvery {
    const EVERY_MS: u64 = 60_000;
    const KEYS: usize = 64;

    /// Whether a line for `key` is due at `now`; when it is, it is taken as written.
    fn due(&mut self, key: &str, now: u64) -> bool {
        if let Some(last) = self.0.get_mut(key) {
            if now.saturating_sub(*last) < Self::EVERY_MS {
                return false;
            }
            *last = now;
            return true;
        }
        if self.0.len() >= Self::KEYS {
            self.0
                .retain(|_, last| now.saturating_sub(*last) < Self::EVERY_MS);
            if self.0.len() >= Self::KEYS {
                return false;
            }
        }
        self.0.insert(key.to_owned(), now);
        true
    }
}

/// The askers this node has logged a refused vote request for.
static REFUSALS_LOGGED: Mutex<LogEvery> = Mutex::new(LogEvery(BTreeMap::new()));
/// The line a candidate logs when a voter refuses its vote request (one key for the process).
static NOT_GRANTED_LOGGED: Mutex<LogEvery> = Mutex::new(LogEvery(BTreeMap::new()));

fn log_due(slot: &Mutex<LogEvery>, key: &str, now: u64) -> bool {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .due(key, now)
}

/// REQ: CLU-005 (ADR-056) — the lines about the vote record are logged once a minute at most each:
/// the record is stored every few seconds (each lease renewal), so a disk that fails would
/// otherwise log every time. One key for the process, as for [`NOT_GRANTED_LOGGED`].
///
/// When the failure to store this node's ballot was last logged.
static BALLOT_FAILURE_LOG: Mutex<LogEvery> = Mutex::new(LogEvery(BTreeMap::new()));
/// When the failure to store the member list of a manifest was last logged.
static REGISTRY_FAILURE_LOG: Mutex<LogEvery> = Mutex::new(LogEvery(BTreeMap::new()));
/// When the failure to read this node's vote record was last logged.
static BALLOT_UNREADABLE_LOG: Mutex<LogEvery> = Mutex::new(LogEvery(BTreeMap::new()));

/// Logs that the ballot couldn't be stored, once a minute at most.
fn log_ballot_failure(e: &str) {
    if log_due(&BALLOT_FAILURE_LOG, "", now_ms()) {
        warn!("cluster: can't store this node's ballot: {e}");
    }
}

/// REQ: CLU-001 (ADR-056) — logs that the member list of a manifest couldn't be stored, once a
/// minute at most. The manifest is applied either way and the member list stays as it was; its
/// store now ends with a directory sync, which can fail where the rename never did.
pub fn log_registry_failure(e: &str) {
    if log_due(&REGISTRY_FAILURE_LOG, "", now_ms()) {
        warn!("cluster: can't store the member list from the primary's manifest: {e}");
    }
}

/// REQ: CLU-005 (ADR-056) — logs that the vote record can't be read (`e` names the file and the
/// error), once a minute at most by `gate`; whether it logged. `gate` and `now` (ms on the election
/// clock) are parameters so a test can use its own.
fn log_ballot_unreadable(gate: &Mutex<LogEvery>, now: u64, e: &str) -> bool {
    let due = log_due(gate, "", now);
    if due {
        warn!("cluster: can't read this node's vote record, so it doesn't vote: {e}");
    }
    due
}

/// REQ: CLU-005 (ADR-228, ADR-143) — whether `peer`, the node a vote request came from, may ask
/// this node for votes. True for a node the member list (`registry`) names as an eligible node and
/// not a witness. True also for the node this node joined through (`joined_via`), while this node
/// holds no member list (`has_registry` false: `nodes.json` isn't there) and its own settings make
/// it a voter (`is_voter`: eligible, or a witness): a node's list comes in the first version it applies,
/// and the primary can publish that version only once its voters grant it a lease. Once a member
/// list exists the list decides alone, and a node whose own settings make it neither eligible nor a
/// witness never takes the second case.
fn may_ask_for_votes(
    registry: &[NodeRecord],
    has_registry: bool,
    is_voter: bool,
    joined_via: Option<&str>,
    peer: &str,
) -> bool {
    registry
        .iter()
        .any(|n| n.node_id == peer && n.eligible && !n.witness)
        || (!has_registry && is_voter && joined_via == Some(peer))
}

/// Answers `peer`'s vote request. Without a running election (a witness, or a node in manual
/// mode) the stored ballot answers, with nothing applied.
pub fn answer(cluster: &Cluster, peer: &str, body: &[u8]) -> Result<Vec<u8>, String> {
    answer_at(cluster, peer, body, now_ms())
}

/// [`answer`] with the time on the election clock given, so a test drives both sides of an
/// election on one clock.
fn answer_at(cluster: &Cluster, peer: &str, body: &[u8], now: u64) -> Result<Vec<u8>, String> {
    let ask: Ask = serde_json::from_slice(body).map_err(|e| format!("bad vote request: {e}"))?;
    if ask.candidate != peer {
        return Err("a node can only ask for votes for itself".into());
    }
    // REQ: CLU-005 (T10.7, ADR-228) — only a node the registry lists as eligible may stand (or,
    // for a node that votes and has applied no version, the node it joined through): a resolver
    // pod or a witness asking is refused before the ballot moves (a granted vote would bind
    // this node to it for the epoch, and a high epoch would fence the primary). The registry is
    // read first and its file's presence after, so a version applied in between refuses.
    let id = &cluster.identity;
    let registry = id.registry();
    let has_registry = id.has_registry();
    let is_voter = id.meta.eligible || id.meta.witness;
    if !may_ask_for_votes(
        &registry,
        has_registry,
        is_voter,
        id.meta.joined_via.as_deref(),
        peer,
    ) {
        // REQ: CLU-005 (ADR-228) — a refusal leaves a line, once a minute per asker.
        if log_due(&REFUSALS_LOGGED, peer, now) {
            let why = if has_registry {
                "this node's member list doesn't name it as an eligible node".to_owned()
            } else if !is_voter {
                "this node doesn't vote".to_owned()
            } else if let Some(via) = &id.meta.joined_via {
                format!(
                    "this node has applied no version yet and grants votes only to the node it joined through ({via})"
                )
            } else {
                "this node has applied no version yet and didn't record the node it joined through"
                    .to_owned()
            };
            warn!(
                asker = peer,
                "cluster: refused a vote request from {peer}: {why}"
            );
        }
        return Err(NOT_ELIGIBLE.into());
    }
    let mut guard = cluster
        .election
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // REQ: CLU-005 (ADR-205) — whether this node's vote changed (a new epoch or candidate): a
    // renewal only extends the lease the vote granted, and isn't another vote.
    let vote_of = |b: &Ballot| (b.epoch, b.candidate.clone());
    // REQ: CLU-005 (ADR-056) — whether a vote granted just now still has to be stored: this
    // process hasn't stored it durably yet. That is the case for a new vote, and for the vote
    // whose first write failed: the ballot in memory (or, with no election running, on disk)
    // already holds it, so the ballot didn't change, but it must not be answered before it is
    // stored.
    let unstored = |reply: &Reply, b: &Ballot| {
        reply.granted && !ask.pre && !cluster.identity.vote_is_durable(b)
    };
    let (reply, ballot, voted) = if let Some(el) = guard.as_mut() {
        let before = vote_of(&el.ballot);
        let (reply, outs) = el.on_ask(&ask, now);
        let changed = outs.contains(&Out::Persist) || unstored(&reply, &el.ballot);
        let voted = vote_of(&el.ballot) != before;
        (reply, changed.then(|| el.ballot.clone()), voted)
    } else {
        // REQ: CLU-005 (ADR-056) — with no election running the vote record is read for each
        // ask, so a record that can't be read refuses every ask (a pre-vote too, at any epoch)
        // until it reads again: this node can't tell what it voted before.
        let mut b = match load_ballot(cluster, now) {
            Ok(b) => b,
            Err(e) => {
                return Err(format!(
                    "this node can't read its vote record, so it doesn't vote: {e}"
                ));
            }
        };
        let before = b.clone();
        let reply = b.decide(&ask, now, (0, 0));
        let voted = vote_of(&b) != vote_of(&before);
        let changed = b != before || unstored(&reply, &b);
        (reply, changed.then_some(b), voted)
    };
    if let Some(b) = ballot {
        // Durable before the vote leaves this node. If it can't be stored the vote is not
        // answered (the asker gets the error and asks again). With an election running the vote
        // stays in this node's memory, the safe direction: another candidate in that epoch is
        // still refused, and the same candidate's next ask is answered once the write works,
        // after the vote has been stored again (it isn't known durable until a write succeeds).
        if let Err(e) = cluster.identity.save_ballot(&b) {
            log_ballot_failure(&e);
            return Err(e);
        }
    }
    drop(guard);
    if reply.granted && !ask.pre && voted {
        cluster.note_vote(&ask.candidate, ask.epoch);
    }
    serde_json::to_vec(&reply).map_err(|e| e.to_string())
}

/// REQ: CLU-005 (ADR-154, GitHub issue #3) — why an emergency primary refuses to hand over, on
/// plain facts (`None`: it agrees). `role` is this node's; `peer_can_take_over` is whether the
/// asker is an eligible voter, Git-managed, and up.
fn handover_refusal(
    auto: bool,
    gitops: bool,
    role: Role,
    peer_can_take_over: bool,
) -> Option<&'static str> {
    if !auto {
        Some("automatic failover is off: promote the node instead")
    } else if !gitops {
        Some("the configuration doesn't come from Git: nothing needs taking over")
    } else if role != Role::Emergency {
        Some("this node isn't an emergency primary")
    } else if !peer_can_take_over {
        Some(
            "only an eligible, Git-managed node that is up can ask an emergency primary to hand over",
        )
    } else {
        None
    }
}

/// REQ: CLU-005 (ADR-154, GitHub issue #3) — `peer`, a Git-managed eligible node, asks this
/// emergency primary to hand over. The primary stops renewing its lease; the nodes that aren't
/// Git-managed hold back ([`Cluster::defers_to_git_node`]), so the election picks `peer`. If no
/// one takes over within the give-up time the primary keeps its role (ADR-118). The peer ID
/// comes from the stream's certificate; its Git-managed claim is its Hello's, which only a
/// registry-eligible node (one that already holds the cluster key) could abuse.
pub fn answer_handover(cluster: &Cluster, peer: &str) -> Result<Vec<u8>, String> {
    let id = cluster.identity.reload();
    let now = crate::net::wall_ms();
    let eligible = id
        .registry()
        .iter()
        .any(|n| n.node_id == peer && n.eligible && !n.witness);
    let git_and_up = cluster
        .members()
        .iter()
        .any(|m| m.node_id == peer && m.config_source == "gitops" && m.up(now));
    if let Some(why) = handover_refusal(
        active(&id),
        id.meta.config_authority == "gitops",
        cluster.role().0,
        eligible && git_and_up,
    ) {
        return Err(why.to_owned());
    }
    cluster.start_handover(peer);
    Ok(b"handing over".to_vec())
}

/// REQ: CLU-005 (ADR-154, GitHub issue #3) — asks the emergency primary `primary` to hand over
/// to this (Git-managed) node.
pub async fn ask_handover(cluster: &Cluster, primary: &str) -> Result<(), String> {
    cluster
        .call(primary, HANDOVER_KIND, Vec::new(), ASK_DEADLINE)
        .await
        .map(|_| ())
}

/// The election loop: until `stop`, keeps this node's role in step with the votes.
pub async fn run(cluster: Arc<Cluster>, mut stop: watch::Receiver<bool>) {
    let (tx, mut rx) = mpsc::channel::<(String, Reply)>(64);
    let mut tick = tokio::time::interval(TICK);
    let mut id = cluster.identity.reload();
    let mut reloaded = tokio::time::Instant::now();
    loop {
        let reply = tokio::select! {
            _ = stop.changed() => return,
            _ = tick.tick() => None,
            Some(r) = rx.recv() => Some(r),
        };
        if reloaded.elapsed() >= RELOAD {
            id = cluster.identity.reload();
            reloaded = tokio::time::Instant::now();
        }
        let outs = step(&cluster, &id, reply, now_ms());
        dispatch(&cluster, &id, outs, &tx);
    }
}

/// One turn of the election, under its lock: returns what to send and do.
fn step(cluster: &Cluster, id: &Identity, reply: Option<(String, Reply)>, now: u64) -> Vec<Out> {
    let mut guard = cluster
        .election
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !active(id) {
        // Manual mode: roles change only by `promote` (ADR-051).
        *guard = None;
        drop(guard);
        cluster.set_lease_ok(true);
        return Vec::new();
    }
    let voters = voters(id);
    // Only a node holding the cluster key may stand: a winner must be able to sign.
    let can_lead = id.meta.eligible && !id.meta.witness && id.holds_ca();
    if guard
        .as_ref()
        .is_none_or(|e| e.voters != voters || e.eligible != can_lead)
    {
        // REQ: CLU-005 (ADR-056) — the election starts from the stored ballot. When the vote
        // record can't be read (load_ballot logs it): a running election's ballot is still this
        // node's vote record (every change of it was stored, or kept in memory when the store
        // failed), so a new election for a changed voter list starts from that one; with none
        // running (a restart) this node can't tell what it voted before, so it doesn't stand or
        // vote: no election is built, and a primary doesn't publish. The next turn reads the
        // file again, so it takes the election up by itself once the file reads.
        let ballot = if let Ok(b) = load_ballot(cluster, now) {
            b
        } else if let Some(running) = guard.as_ref() {
            running.ballot.clone()
        } else {
            cluster.set_lease_ok(!cluster.is_primary());
            return Vec::new();
        };
        let mut el = Elector::new(&id.meta.node_id, voters, can_lead, ballot);
        // A primary that restarts resumes its epoch if its own ballot is for it.
        let (role, epoch) = cluster.role();
        if role == Role::Primary
            && el.ballot.epoch == epoch
            && el.ballot.candidate == id.meta.node_id
        {
            el.resume(epoch);
        }
        info!(voters = el.voters.len(), can_lead, "automatic failover on");
        *guard = Some(el);
    }
    let Some(el) = guard.as_mut() else {
        return Vec::new();
    };
    let local = cluster.local_state();
    el.applied = (local.epoch, local.applied_seq);
    // REQ: OPS-010 (ADR-118) — in maintenance this node votes but doesn't stand; a primary
    // handing over stops renewing, unless no one took over within the give-up time.
    // REQ: CLU-005 (ADR-154) — and under the GitOps authority a node that isn't Git-managed
    // leaves the election to one that is, while one is up (it votes either way).
    // "A primary is up" is the election's own evidence, the lease this node granted that is still
    // running: a member's `primary` flag comes from its Hellos, and a peer on an older build sends
    // one only when a stream opens, so the flag stays stale when it is elected on a stream that
    // was already open (CI hit it: the deference clock ran out while an emergency primary held the
    // lease, and a node that isn't Git-managed won the handover).
    let lease_held = el.ballot.lease_held_by_other(&el.id, now);
    el.standing = !cluster.in_maintenance() && !cluster.defers_to_git_node(id, lease_held);
    if el.leading().is_some() {
        cluster.give_up_handover(crate::net::wall_ms());
    }
    el.stepping_down = cluster.stepping_down();
    // ADR-051 — only voters' epochs count (see `Cluster::may_announce_epoch`).
    let seen = cluster
        .members()
        .iter()
        .filter(|m| cluster.may_announce_epoch(&m.node_id))
        .map(|m| m.epoch)
        .fold(cluster.role().1, u64::max);
    let mut outs = el.observe(seen);
    if let Some((from, r)) = reply {
        outs.extend(el.on_reply(&from, &r, now));
    }
    let jitter = rand::random::<u64>() % (LEASE_MS / 2);
    outs.extend(el.tick(now, jitter));
    // A primary writes only while its lease holds.
    cluster.set_lease_ok(!cluster.is_primary() || el.writable(now));
    cluster.set_failover_view(FailoverView {
        active: true,
        voters: el.voters.clone(),
        leading: el.leading(),
        lease_ms_left: match el.phase {
            crate::election::Phase::Leader { lease_until_ms, .. } => {
                lease_until_ms.saturating_sub(now)
            }
            _ => 0,
        },
        ballot_epoch: el.ballot.epoch,
        ballot_for: el.ballot.candidate.clone(),
    });
    // Stored before the requests in `outs` go out. When the store fails this only logs, and the
    // requests still go out, so this node's own new vote isn't known stored at that point.
    if outs.contains(&Out::Persist)
        && let Err(e) = cluster.identity.save_ballot(&el.ballot)
    {
        log_ballot_failure(&e);
    }
    outs
}

/// Sends vote requests (their replies come back on `tx`) and applies role changes.
fn dispatch(
    cluster: &Arc<Cluster>,
    id: &Identity,
    outs: Vec<Out>,
    tx: &mpsc::Sender<(String, Reply)>,
) {
    for o in outs {
        match o {
            Out::Send { to, ask } => {
                let (c, tx) = (Arc::clone(cluster), tx.clone());
                tokio::spawn(async move {
                    let body = serde_json::to_vec(&ask).unwrap_or_default();
                    match c.call(&to, KIND, body, ASK_DEADLINE).await {
                        Ok(b) => {
                            if let Ok(r) = serde_json::from_slice::<Reply>(&b) {
                                let _ = tx.send((to, r)).await;
                            }
                        }
                        // REQ: CLU-005 (ADR-228) — a refusal is logged, once a minute. Other errors
                        // (no stream yet, no answer in time) are normal while peers connect.
                        Err(e)
                            if e == NOT_ELIGIBLE && log_due(&NOT_GRANTED_LOGGED, "", now_ms()) =>
                        {
                            warn!(
                                voter = %to,
                                "cluster: {to} refused a vote request from this node: it doesn't name this node as an eligible node (a voter that has applied no version grants votes only to the node it joined through)"
                            );
                        }
                        Err(_) => {}
                    }
                });
            }
            Out::Elected { epoch } => elected(cluster, id, epoch),
            Out::StepDown { epoch } => {
                cluster.set_lease_ok(false);
                cluster.event(
                    "stepped_down",
                    &id.meta.node_id,
                    if cluster.stepping_down() && cluster.in_maintenance() {
                        format!("handed over for maintenance: a newer epoch than {epoch} exists")
                    } else if cluster.stepping_down() {
                        format!(
                            "handed over to a Git-managed node: a newer epoch than {epoch} exists"
                        )
                    } else {
                        format!("a newer epoch than {epoch} exists")
                    },
                );
                // A handover asked for by a Git-managed node ends with the step-down, so a later
                // election doesn't find this node still refusing to renew.
                cluster.end_handover();
            }
            Out::Persist => {}
        }
    }
}

/// Becomes the primary of `epoch` after winning it.
fn elected(cluster: &Cluster, id: &Identity, epoch: u64) {
    // REQ: CLU-005 (ADR-252) — `step` stands a node only when `holds_ca` was true, but `holds_ca`
    // is a live check of the key file, so it can be false here a moment later (a failing disk).
    // This branch is reachable; the elector stays as it is until the next `step` finds the key
    // missing and builds it again.
    if !id.holds_ca() {
        warn!(
            epoch,
            "cluster: won the election but doesn't hold the cluster key yet; staying a replica"
        );
        return;
    }
    // ADR-048 — a GitOps cluster's node that isn't GitOps-managed coordinates only.
    let gitops = id.meta.config_authority == "gitops";
    let role = if gitops && cluster.config_source() != "gitops" {
        Role::Emergency
    } else {
        Role::Primary
    };
    match cluster.set_role(role, epoch) {
        Ok(()) => {
            if let Some(el) = cluster
                .election
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                el.role_stored();
            }
            info!(epoch, ?role, "cluster: elected primary");
            cluster.event(
                "elected",
                &id.meta.node_id,
                format!("epoch {epoch} by vote"),
            );
        }
        Err(e) => {
            // REQ: CLU-005 (ADR-252) — a node whose role can't be stored isn't the primary: it
            // stops leading and waits before it stands again. Left leading, it renewed a lease
            // that kept every other node from being elected, with nobody publishing.
            let wait = cluster
                .election
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
                .and_then(|el| el.role_not_stored(epoch));
            cluster.set_lease_ok(false);
            let mut view = cluster.failover_view();
            view.leading = None;
            view.lease_ms_left = 0;
            cluster.set_failover_view(view);
            if let Some(ms) = wait {
                warn!(
                    epoch,
                    "cluster: elected but can't store the new role ({e}): stepping down, and not \
                     standing again for {} s",
                    ms / 1000
                );
            } else {
                warn!("cluster: elected but can't store the new role: {e}");
            }
        }
    }
}

/// What the Cluster page shows about the election (ADR-056).
#[derive(Debug, Clone, Default)]
pub struct FailoverView {
    pub active: bool,
    pub voters: Vec<String>,
    /// The epoch this node leads, when it's the elected primary.
    pub leading: Option<u64>,
    /// How long this primary's lease still runs (0 when it isn't leading).
    pub lease_ms_left: u64,
    pub ballot_epoch: u64,
    pub ballot_for: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: CLU-005 (ADR-154, GitHub issue #3) — an emergency primary hands over only under
    /// automatic failover and the `GitOps` authority, only when it is an emergency primary, and
    /// only to an eligible, Git-managed node that is up; every refusal says why.
    #[test]
    fn clu_005_an_emergency_primary_hands_over_only_to_a_node_that_can_publish() {
        let emergency = Role::Emergency;
        assert_eq!(handover_refusal(true, true, emergency, true), None);
        let refusals = [
            handover_refusal(false, true, emergency, true),
            handover_refusal(true, false, emergency, true),
            handover_refusal(true, true, Role::Primary, true),
            handover_refusal(true, true, emergency, false),
        ];
        assert!(handover_refusal(true, true, Role::Replica, true).is_some());
        for (i, r) in refusals.iter().enumerate() {
            assert!(r.is_some(), "case {i} was agreed to");
            for (j, other) in refusals.iter().enumerate() {
                assert!(
                    i == j || r != other,
                    "cases {i} and {j} give the same reason"
                );
            }
        }
        // The reasons name the way out where there is one.
        assert!(refusals[0].is_some_and(|r| r.contains("promote")));
    }

    /// REQ: CLU-005 (ADR-205; GitHub issue #121) — the event log has a vote when this node's vote
    /// changes (a new epoch or candidate), not each time the primary renews the lease that vote
    /// gave it: renewals come every 5 s, and any event in between used to make each one another
    /// "voted" line.
    #[test]
    fn clu_005_a_renewal_is_not_recorded_as_another_vote() {
        let dir = tempfile::tempdir().unwrap();
        let id = Identity::init(
            dir.path(),
            "home",
            vec!["https://127.0.0.1:1".into()],
            "k8s",
        )
        .unwrap();
        let mut nodes = id.registry();
        nodes.push(crate::node::NodeRecord {
            node_id: "node-c".into(),
            site: "pi".into(),
            eligible: true,
            advertise: vec![],
            joined: 1,
            witness: false,
            ephemeral: false,
        });
        id.save_registry(&nodes).unwrap();
        let voter = Cluster::new(id, "0.1.0");
        let ask = |epoch: u64| {
            let body = serde_json::to_vec(&Ask {
                epoch,
                candidate: "node-c".into(),
                round: epoch,
                pre: false,
                applied: (0, 0),
            })
            .unwrap();
            let reply: Reply =
                serde_json::from_slice(&answer(&voter, "node-c", &body).unwrap()).unwrap();
            assert!(reply.granted, "epoch {epoch}: {reply:?}");
        };
        let recorded = || voter.events().iter().filter(|e| e.kind == "voted").count();
        ask(2);
        assert_eq!(recorded(), 1);
        // The primary renews three times, with other events in between: the same vote.
        for _ in 0..3 {
            voter.event("sync_failed", "node-c", "version 7: something in between");
            ask(2);
        }
        assert_eq!(recorded(), 1, "a renewal isn't another vote");
        // A new epoch is a new vote.
        ask(3);
        assert_eq!(recorded(), 2);
    }

    /// REQ: CLU-005 (ADR-056) — a ballot that can't be stored is logged once a minute, not at
    /// each lease renewal (every 5 s) that fails to store it.
    #[test]
    fn clu_005_a_ballot_that_cannot_be_stored_is_logged_once_a_minute() {
        let mut gate = LogEvery::default();
        let t0 = 1_000;
        assert!(gate.due("", t0), "the first failure is logged");
        for secs in [0, 1, 5, 59] {
            assert!(!gate.due("", t0 + secs * 1000), "{secs} s later: not again");
        }
        assert!(gate.due("", t0 + 60_000), "a minute later");
        assert!(!gate.due("", t0 + 61_000));
        assert!(!gate.due("", t0 + 119_000));
        assert!(gate.due("", t0 + 120_000));
    }

    /// REQ: CLU-005 (ADR-056) — a vote record that can't be read is logged once a minute (it is
    /// read at every ask, and at every turn of the election while no election runs).
    #[test]
    fn clu_005_an_unreadable_vote_record_is_logged_once_a_minute() {
        let gate = Mutex::new(LogEvery::default());
        let t0 = 1_000;
        let e = "/data/cluster/ballot.json: Input/output error (os error 5)";
        assert!(
            log_ballot_unreadable(&gate, t0, e),
            "the first one is logged"
        );
        assert!(!log_ballot_unreadable(&gate, t0 + 5_000, e));
        assert!(!log_ballot_unreadable(&gate, t0 + 59_000, e));
        assert!(log_ballot_unreadable(&gate, t0 + 60_000, e));
    }

    /// A node in automatic failover (itself and two eligible nodes are the voters, it holds the
    /// cluster key), as it is after a restart: no election is running yet.
    fn auto_node(dir: &std::path::Path) -> Arc<Cluster> {
        let id = Identity::init(dir, "home", vec!["https://127.0.0.1:1".into()], "k8s").unwrap();
        id.save_registry(&registry_with(&id, &["node-c", "node-d"]))
            .unwrap();
        id.save_failover("auto").unwrap();
        Cluster::new(id.reload(), "0.1.0")
    }

    /// `id`'s registry with `more` eligible nodes added.
    fn registry_with(id: &Identity, more: &[&str]) -> Vec<crate::node::NodeRecord> {
        let mut nodes = id.registry();
        for node_id in more {
            nodes.push(crate::node::NodeRecord {
                node_id: (*node_id).into(),
                site: "pi".into(),
                eligible: true,
                advertise: vec![],
                joined: 1,
                witness: false,
                ephemeral: false,
            });
        }
        nodes
    }

    /// `who` asks `voter` for its vote in `epoch` (from a node as far along as can be).
    fn ask_for(voter: &Cluster, who: &str, epoch: u64) -> Result<Reply, String> {
        let body = serde_json::to_vec(&Ask {
            epoch,
            candidate: who.into(),
            round: epoch,
            pre: false,
            applied: (9, 9),
        })
        .unwrap();
        answer(voter, who, &body).map(|b| serde_json::from_slice(&b).unwrap())
    }

    /// REQ: CLU-005 (ADR-056) — a restarted node whose vote record can't be read builds no
    /// election: it can't tell what it voted before, so it doesn't stand (its own vote isn't
    /// counted) and doesn't answer a vote request, and a primary doesn't publish; the turn
    /// after the file reads again, the election is built.
    #[test]
    fn clu_005_a_restarted_node_with_an_unreadable_vote_record_builds_no_election() {
        let dir = tempfile::tempdir().unwrap();
        let c = auto_node(dir.path());
        let file = c.identity.dir.join("ballot.json");
        assert!(c.is_primary(), "this node holds the cluster key");
        std::fs::write(&file, b"\x00\xffnot a vote record").unwrap();
        let outs = step(&c, &c.identity.reload(), None, crate::clock::now_ms());
        assert_eq!(outs, Vec::<Out>::new(), "nothing to send");
        assert!(c.election.lock().unwrap().is_none(), "no election is built");
        assert!(
            !c.may_publish(),
            "a primary without a vote record doesn't publish"
        );
        let err = ask_for(&c, "node-c", 2).unwrap_err();
        assert!(err.contains("can't read its vote record"), "{err}");
        // The file is put right (here: removed, a node that never voted): the next turn builds
        // the election.
        std::fs::remove_file(&file).unwrap();
        step(&c, &c.identity.reload(), None, crate::clock::now_ms());
        assert!(
            c.election.lock().unwrap().is_some(),
            "the election is built"
        );
    }

    /// REQ: CLU-005 (ADR-056) — a running election's ballot is this node's vote record (every
    /// change of it was stored, or kept in memory when the store failed): when the file turns
    /// unreadable and the voters change, the election is rebuilt for the new voters from that
    /// ballot, not from an empty one, and it keeps answering from it.
    #[test]
    fn clu_005_a_running_election_keeps_its_vote_when_the_record_turns_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let c = auto_node(dir.path());
        step(&c, &c.identity.reload(), None, crate::clock::now_ms());
        assert!(c.election.lock().unwrap().is_some());
        assert!(ask_for(&c, "node-c", 2).unwrap().granted);
        // The file is damaged, and a fourth voter joins.
        let file = c.identity.dir.join("ballot.json");
        std::fs::write(&file, b"\x00\xffnot a vote record").unwrap();
        let id = c.identity.reload();
        id.save_registry(&registry_with(&id, &["node-e"])).unwrap();
        step(&c, &c.identity.reload(), None, crate::clock::now_ms());
        {
            let guard = c.election.lock().unwrap();
            let el = guard.as_ref().unwrap();
            assert_eq!(el.voters.len(), 4, "rebuilt for the new voters");
            assert_eq!(
                (el.ballot.epoch, el.ballot.candidate.as_str()),
                (2, "node-c")
            );
        }
        // It still answers from its ballot: another candidate in epoch 2 is refused.
        assert!(!ask_for(&c, "node-d", 2).unwrap().granted);
    }
}

#[cfg(test)]
#[path = "failover_tests.rs"]
mod vote_tests;
