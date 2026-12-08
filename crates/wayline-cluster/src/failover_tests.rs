//! REQ: CLU-005 (ADR-228; GitHub issue #144) — a node that joined a cluster and has applied no
//! version yet grants votes to the node it joined through, and to nobody else. These tests use the
//! real [`answer_at`], [`step`] and [`elected`] on real identities, with no network: both sides of
//! an election run on one simulated clock.

use std::path::Path;

use super::*;
use crate::node::{JoinRequest, NodeRecord, TokenGrants};
use crate::pki;

/// What a test node joins as.
#[derive(Clone, Copy)]
enum Kind {
    /// An eligible node (a join token that brings one).
    Eligible,
    /// A witness (a join token that brings one, then `mark_witness`, as the CLI does).
    Witness,
    /// A resolver pod: the bootstrap secret, with `ephemeral` set: neither eligible nor a witness in
    /// its own settings.
    Pod,
    /// A plain member: a join token that brings nothing.
    Plain,
}

/// The first node of a cluster, in `dir`.
fn first_node(dir: &Path) -> Identity {
    Identity::init(dir, "home", vec!["https://127.0.0.1:1".into()], "k8s").unwrap()
}

/// A node of `kind` that joined the cluster of `primary`, stored in `dir`, and has applied no
/// version: what a join leaves, as the CLI's join leaves it. `issuer` is what the net layer reads
/// from the answering node's certificate and puts in the response (`net::join`); `None` is a node
/// that joined with a build from before the field.
fn joined(primary: &Identity, dir: &Path, kind: Kind, issuer: Option<&str>) -> Identity {
    let (eligible, witness, ephemeral) = match kind {
        Kind::Eligible => (true, false, false),
        Kind::Witness => (false, true, false),
        Kind::Pod => (false, false, true),
        Kind::Plain => (false, false, false),
    };
    let key = pki::new_node_key().unwrap();
    let token = primary
        .create_token_for(600, None, TokenGrants { eligible, witness })
        .unwrap();
    let req = JoinRequest {
        witness,
        ephemeral,
        secret: if ephemeral {
            "pod-secret".into()
        } else {
            token.secret
        },
        csr_pem: key.csr_pem.clone(),
        advertise: vec![],
        site: "pi".into(),
        eligible,
        version: "0.1.0".into(),
    };
    let mut resp = primary.accept_join(&req, Some("pod-secret")).unwrap();
    resp.issuer = issuer.unwrap_or_default().to_owned();
    let mut id = Identity::save_joined(dir, &key.key_pem, &resp, "pi", eligible, vec![]).unwrap();
    if witness {
        id.mark_witness().unwrap();
    }
    id
}

fn record(node_id: &str, eligible: bool, witness: bool) -> NodeRecord {
    NodeRecord {
        node_id: node_id.into(),
        site: "pi".into(),
        eligible,
        advertise: vec![],
        joined: 1,
        witness,
        ephemeral: false,
    }
}

fn ask_body(candidate: &str, epoch: u64, pre: bool) -> Vec<u8> {
    serde_json::to_vec(&Ask {
        epoch,
        candidate: candidate.into(),
        round: epoch,
        pre,
        applied: (0, 0),
    })
    .unwrap()
}

/// `peer` (the stream's certificate) sends `voter` a vote request for `candidate` at `now`.
fn asks(
    voter: &Cluster,
    peer: &str,
    candidate: &str,
    epoch: u64,
    pre: bool,
    now: u64,
) -> Result<Reply, String> {
    answer_at(voter, peer, &ask_body(candidate, epoch, pre), now)
        .map(|b| serde_json::from_slice(&b).unwrap())
}

fn granted(r: Result<Reply, String>) -> bool {
    r.is_ok_and(|r| r.granted)
}

/// Checks that `r` is the refusal of a node that can't ask for votes, and returns its text.
fn refusal(r: Result<Reply, String>, why: &str) -> String {
    let e = r.expect_err(why);
    assert!(e.contains("eligible"), "{why}: {e}");
    e
}

/// The epoch and candidate a voter's ballot holds on disk.
fn voted_for(voter: &Cluster) -> (u64, String) {
    let b = voter.identity.ballot();
    (b.epoch, b.candidate)
}

/// No vote given: what a ballot that never moved holds.
fn no_vote() -> (u64, String) {
    (0, String::new())
}

// REQ: CLU-005 (ADR-228; issue #144) — a node that joined through the primary and has applied no
// version grants the primary's pre-vote and vote and its renewals; a witness does the same.
#[test]
fn clu_005_a_node_that_has_applied_no_version_grants_the_node_it_joined_through() {
    let (pd, rd, wd) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let primary = first_node(pd.path());
    let p = primary.meta.node_id.clone();
    let r = joined(&primary, rd.path(), Kind::Eligible, Some(&p));
    assert_eq!(r.meta.joined_via.as_deref(), Some(p.as_str()));
    assert!(!r.has_registry(), "it has applied no version");
    let voter = Cluster::new(r, "0.1.0");

    assert!(
        granted(asks(&voter, &p, &p, 2, true, 1_000)),
        "the pre-vote"
    );
    assert_eq!(voted_for(&voter), no_vote(), "a pre-vote changes nothing");
    assert!(granted(asks(&voter, &p, &p, 2, false, 1_000)), "the vote");
    assert_eq!(voted_for(&voter), (2, p.clone()), "stored for the primary");
    assert!(
        granted(asks(&voter, &p, &p, 2, false, 6_000)),
        "a renewal is granted again"
    );
    assert_eq!(voted_for(&voter), (2, p.clone()));

    // A witness that joined through it votes the same way.
    let w = joined(&primary, wd.path(), Kind::Witness, Some(&p));
    let witness = Cluster::new(w, "0.1.0");
    assert!(granted(asks(&witness, &p, &p, 2, false, 1_000)));
    assert_eq!(voted_for(&witness), (2, p));
}

// REQ: CLU-005 (ADR-228; issue #144) — and it still refuses anyone else: another eligible node, a
// pod, a plain member, a witness, a request whose candidate isn't the stream's peer. A node that
// joined through another node, or with an older build (no `joined_via`), refuses the primary. A
// node whose own settings make it neither eligible nor a witness (an ephemeral pod, a plain
// member) refuses even the node it joined through. A refused request moves no ballot.
#[test]
fn clu_005_that_node_still_refuses_anyone_else() {
    let (pd, vd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let primary = first_node(pd.path());
    let p = primary.meta.node_id.clone();
    let voter = Cluster::new(
        joined(&primary, vd.path(), Kind::Eligible, Some(&p)),
        "0.1.0",
    );
    for (who, kind) in [
        ("another eligible node", Kind::Eligible),
        ("a witness", Kind::Witness),
        ("a pod", Kind::Pod),
        ("a plain member", Kind::Plain),
    ] {
        let d = tempfile::tempdir().unwrap();
        let other = joined(&primary, d.path(), kind, Some(&p)).meta.node_id;
        for pre in [true, false] {
            refusal(asks(&voter, &other, &other, 2, pre, 1_000), who);
        }
        // Not its own request: the stream's peer is one node, the candidate another.
        let e = asks(&voter, &other, &p, 2, false, 1_000).unwrap_err();
        assert!(e.contains("for itself"), "{who} for the primary: {e}");
        let e = asks(&voter, &p, &other, 2, false, 1_000).unwrap_err();
        assert!(e.contains("for itself"), "the primary for {who}: {e}");
    }
    assert_eq!(voted_for(&voter), no_vote(), "no ballot moved");

    for (who, via) in [
        (
            "a node that joined through another node",
            Some("0123456789abcdef"),
        ),
        ("a node that joined with an older build", None),
    ] {
        let d = tempfile::tempdir().unwrap();
        let n = Cluster::new(joined(&primary, d.path(), Kind::Eligible, via), "0.1.0");
        refusal(asks(&n, &p, &p, 2, false, 1_000), who);
        assert_eq!(voted_for(&n), no_vote(), "{who}");
    }

    for (who, kind) in [("a pod", Kind::Pod), ("a plain member", Kind::Plain)] {
        let d = tempfile::tempdir().unwrap();
        let n = Cluster::new(joined(&primary, d.path(), kind, Some(&p)), "0.1.0");
        assert_eq!(n.identity.meta.joined_via.as_deref(), Some(p.as_str()));
        refusal(asks(&n, &p, &p, 2, false, 1_000), who);
        assert_eq!(voted_for(&n), no_vote(), "{who}");
    }
}

/// The primary's vote request to a node that joined through it, after `edit` changed what the node
/// holds (`edit` gets the node's identity and the primary's ID): whether the node holds a member
/// list then, and its answer.
fn after(edit: impl Fn(&Identity, &str)) -> (bool, Result<Reply, String>) {
    let (pd, rd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let primary = first_node(pd.path());
    let p = primary.meta.node_id.clone();
    let voter = Cluster::new(
        joined(&primary, rd.path(), Kind::Eligible, Some(&p)),
        "0.1.0",
    );
    edit(&voter.identity, &p);
    (
        voter.identity.has_registry(),
        asks(&voter, &p, &p, 2, false, 1_000),
    )
}

// REQ: CLU-005 (ADR-228; issue #144) — the node it joined through counts only while the node has
// no member list. Once `nodes.json` is there, whatever it holds, the member list decides: a list
// without the primary, or with it as a plain member or a witness, refuses it; one that lists it as
// an eligible node grants it by the member-list rule; a file that is empty, doesn't parse, is a
// directory or can't be read counts as a member list too.
#[test]
fn clu_005_the_node_it_joined_through_counts_only_while_the_node_has_no_registry() {
    let (has, r) = after(|_, _| {});
    assert!(
        !has && granted(r),
        "no member list: the node it joined through"
    );

    let (has, r) = after(|id, _| {
        id.save_registry(&[record(&id.meta.node_id, true, false)])
            .unwrap();
    });
    assert!(has);
    refusal(r, "a list that omits the primary");
    let (has, r) = after(|id, p| {
        id.save_registry(&[
            record(p, false, false),
            record(&id.meta.node_id, true, false),
        ])
        .unwrap();
    });
    assert!(has);
    refusal(r, "a list with the primary as a plain member");
    let (has, r) = after(|id, p| {
        id.save_registry(&[
            record(p, false, true),
            record(&id.meta.node_id, true, false),
        ])
        .unwrap();
    });
    assert!(has);
    refusal(r, "a list with the primary as a witness");
    let (has, r) = after(|id, p| {
        id.save_registry(&[
            record(p, true, false),
            record(&id.meta.node_id, true, false),
        ])
        .unwrap();
    });
    assert!(
        has && granted(r),
        "a list that names the primary as an eligible node: by the list"
    );

    // Files that are there but of no use: the member list rule applies, and it lists nobody.
    let (has, r) = after(|id, _| std::fs::write(id.dir.join("nodes.json"), b"{ not json").unwrap());
    assert!(has, "a file that doesn't parse counts as a member list");
    refusal(r, "a file that doesn't parse");
    let (has, r) = after(|id, _| std::fs::write(id.dir.join("nodes.json"), b"[]").unwrap());
    assert!(has, "an empty list counts as a member list");
    refusal(r, "an empty list");
    let (has, r) = after(|id, _| std::fs::create_dir(id.dir.join("nodes.json")).unwrap());
    assert!(has, "a directory in its place counts as a member list");
    refusal(r, "a directory in its place");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let (has, r) = after(|id, _| {
            let f = id.dir.join("nodes.json");
            std::fs::write(&f, b"[]").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o0)).unwrap();
        });
        assert!(has, "a file that can't be read counts as a member list");
        refusal(r, "a file that can't be read");
    }
}

/// An election's run: when the primary won (`None`: it didn't) and what the voters refused with.
struct Run {
    won_at: Option<u64>,
    refused: Vec<String>,
    /// Each time the election was won (simulated ms), and whether the elector still led right
    /// after `elected` took the win up.
    wins: Vec<(u64, Option<u64>)>,
}

/// Runs `primary`'s election on a simulated clock, 250 ms a tick from `from_ms` to `until_ms`. Each
/// vote request goes to the voter it names, which answers with [`answer_at`] at the same time, and
/// the reply goes back to the elector at once; a win is taken up with [`elected`].
fn run_election(
    primary: &Arc<Cluster>,
    voters: &[&Arc<Cluster>],
    from_ms: u64,
    until_ms: u64,
) -> Run {
    let id = primary.identity.reload();
    let me = id.meta.node_id.clone();
    let mut run = Run {
        won_at: None,
        refused: Vec::new(),
        wins: Vec::new(),
    };
    let mut now = from_ms;
    while now <= until_ms {
        let mut replies = vec![None];
        while let Some(reply) = replies.pop() {
            for out in step(primary, &id, reply, now) {
                match out {
                    Out::Send { to, ask } => {
                        let Some(v) = voters.iter().find(|v| v.identity.meta.node_id == to) else {
                            continue;
                        };
                        match answer_at(v, &me, &serde_json::to_vec(&ask).unwrap(), now) {
                            Ok(b) => replies.push(Some((to, serde_json::from_slice(&b).unwrap()))),
                            Err(e) if !run.refused.contains(&e) => run.refused.push(e),
                            Err(_) => {}
                        }
                    }
                    Out::Elected { epoch } => {
                        elected(primary, &id, epoch);
                        run.won_at.get_or_insert(now);
                        let leads = primary
                            .election
                            .lock()
                            .unwrap()
                            .as_ref()
                            .and_then(Elector::leading);
                        run.wins.push((now, leads));
                    }
                    Out::StepDown { .. } | Out::Persist => {}
                }
            }
        }
        now += 250;
    }
    run
}

/// The cluster of the issue: a first node, and an eligible node and a witness that joined through
/// it (their `joined_via` as asked) and have applied nothing; nothing has been published. Returns
/// the directories, the first node's identity (in manual mode) and the two voters.
fn trio(issuer_known: bool) -> (Vec<tempfile::TempDir>, Identity, Arc<Cluster>, Arc<Cluster>) {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let primary = first_node(dirs[0].path());
    let via = issuer_known.then(|| primary.meta.node_id.clone());
    let r = Cluster::new(
        joined(&primary, dirs[1].path(), Kind::Eligible, via.as_deref()),
        "0.1.0",
    );
    let w = Cluster::new(
        joined(&primary, dirs[2].path(), Kind::Witness, via.as_deref()),
        "0.1.0",
    );
    (dirs, primary, r, w)
}

/// The checks of a primary that won: its role, that it may publish, what the Cluster page shows,
/// and the ballots of the two voters.
fn assert_elected(p: &Arc<Cluster>, run: &Run, voters: [&Arc<Cluster>; 2]) {
    let id = p.identity.meta.node_id.clone();
    assert!(
        run.won_at.is_some(),
        "not elected in 40 simulated seconds; the voters said: {:?}",
        run.refused
    );
    assert_eq!(p.role(), (Role::Primary, 2));
    assert!(p.may_publish(), "it publishes once it holds the lease");
    assert_eq!(p.failover_view().leading, Some(2));
    for v in voters {
        assert_eq!(voted_for(v), (2, id.clone()), "a voter's ballot on disk");
    }
}

// REQ: CLU-005 (ADR-228; issue #144) — voters that joined before the first version, set up in one
// go: the primary, in automatic failover, is elected (its pre-vote, its vote) and may publish; both
// voters' ballots name it. A second eligible node that the voters never heard of is refused by
// them at any time, because they answer only the node they joined through: that is the asker rule,
// and such a request never reaches the lease or the vote of an epoch (see
// `clu_005_a_vote_answer_follows_the_clock_it_is_given`). Their ballots stay as they were.
#[test]
fn clu_005_voters_that_joined_before_the_first_version_elect_the_primary() {
    let (dirs, primary, eligible, witness) = trio(true);
    primary.save_failover("auto").unwrap();
    let pc = Cluster::new(primary.reload(), "0.1.0");
    assert!(
        !pc.may_publish(),
        "ADR-056: nothing is published without a lease"
    );
    let run = run_election(&pc, &[&eligible, &witness], 1_000, 41_000);
    assert_elected(&pc, &run, [&eligible, &witness]);

    let won = run.won_at.unwrap_or_default();
    let first = pc.identity.meta.node_id.clone();
    let dir = tempfile::tempdir().unwrap();
    let second = joined(&primary, dir.path(), Kind::Eligible, Some(&first))
        .meta
        .node_id;
    for (when, at) in [
        ("inside the lease", won + 1_000),
        ("after it", won + 60_000),
    ] {
        for (name, voter) in [("the eligible node", &eligible), ("the witness", &witness)] {
            for pre in [true, false] {
                refusal(
                    asks(voter, &second, &second, 3, pre, at),
                    &format!("{name}, {when}"),
                );
            }
            assert_eq!(
                voted_for(voter),
                (2, first.clone()),
                "{name}, {when}: the ballot didn't move"
            );
        }
    }
    drop(dirs);
}

// REQ: CLU-005 (ADR-228; issue #144) — the same when the primary restarts into automatic failover
// before its voters applied a version: it ran in manual mode with them joined and never started,
// `set-failover auto`, a new process.
#[test]
fn clu_005_the_same_when_the_primary_restarts_into_automatic_failover() {
    let (dirs, primary, r, w) = trio(true);
    let manual = Cluster::new(primary.reload(), "0.1.0");
    assert!(
        manual.may_publish(),
        "manual mode publishes without a lease"
    );
    drop(manual);
    primary.save_failover("auto").unwrap();
    let restarted = Cluster::new(primary.reload(), "0.1.0");
    assert!(
        !restarted.may_publish(),
        "ADR-056: a restarted primary in automatic failover waits for its first lease"
    );
    let run = run_election(&restarted, &[&r, &w], 1_000, 41_000);
    assert_elected(&restarted, &run, [&r, &w]);
    drop(dirs);
}

// REQ: CLU-005 (ADR-228; issue #144) — voters that joined with a build from before the rule (no
// `joined_via`) still wait for a version: the primary isn't elected in 40 simulated seconds and its
// voters say why. This documents the limit.
#[test]
fn clu_005_voters_that_joined_with_an_older_build_still_wait_for_a_version() {
    let (dirs, primary, r, w) = trio(false);
    primary.save_failover("auto").unwrap();
    let pc = Cluster::new(primary.reload(), "0.1.0");
    let run = run_election(&pc, &[&r, &w], 1_000, 41_000);
    assert_eq!(run.won_at, None, "no one can vote for it yet");
    assert_eq!(run.refused, vec![NOT_ELIGIBLE.to_owned()]);
    assert!(!pc.may_publish());
    assert_eq!(voted_for(&r), no_vote());
    assert_eq!(voted_for(&w), no_vote());
    drop(dirs);
}

// REQ: CLU-005 (ADR-228) — the rule for who may ask for votes, on plain facts: the nodes the member
// list names as eligible, and, only for a node whose own settings make it a voter and that holds no
// member list, the one node it joined through. A witness or a plain member on the list is no one
// who may ask, and a node whose own settings make it neither eligible nor a witness never takes
// the second case.
#[test]
fn clu_005_the_rule_names_one_node_and_only_for_a_node_that_votes() {
    let listed = [
        record("a", true, false),
        record("w", false, true),
        record("m", false, false),
    ];
    let ask = |has_registry: bool, votes: bool, via: Option<&str>, peer: &str| {
        may_ask_for_votes(&listed, has_registry, votes, via, peer)
    };
    // The list decides.
    assert!(ask(true, true, None, "a"));
    assert!(!ask(true, true, None, "w"), "a witness");
    assert!(!ask(true, true, None, "m"), "a plain member");
    assert!(!ask(true, true, None, "nobody"));
    // With a list, the node it joined through counts for nothing.
    assert!(!ask(true, true, Some("nobody"), "nobody"));
    // Without one, for a node that votes: that node, and no other.
    assert!(ask(false, true, Some("p"), "p"));
    assert!(!ask(false, true, Some("p"), "q"));
    assert!(!ask(false, true, None, "p"), "joined with an older build");
    assert!(
        !ask(false, false, Some("p"), "p"),
        "a node that doesn't vote"
    );
    assert!(
        ask(false, false, None, "a"),
        "the list still applies when nothing else does"
    );
}

// REQ: CLU-005 (ADR-228) — a refused vote request is logged at most once a minute per asker, and
// the askers kept are bounded: the first refusal of an asker writes a line, the next ones within the
// minute none, another asker has a minute of its own; with every place taken and each in its minute a
// new asker gets no line (and nothing grows), and a minute on the old ones make room.
#[test]
fn clu_005_a_refusal_is_logged_once_a_minute_per_asker() {
    let mut log = LogEvery::default();
    assert!(log.due("a", 1_000), "the first at once");
    assert!(!log.due("a", 1_001));
    assert!(!log.due("a", 60_999), "not a minute yet");
    assert!(log.due("b", 2_000), "another asker has a minute of its own");
    assert!(log.due("a", 61_000), "a minute after its line");
    assert!(!log.due("a", 61_001));

    let mut full = LogEvery::default();
    for i in 0..LogEvery::KEYS {
        assert!(full.due(&format!("k{i}"), 10_000), "place {i}");
    }
    assert!(!full.due("new", 10_001), "every place is in its minute");
    assert_eq!(full.0.len(), LogEvery::KEYS, "nothing grew");
    assert!(
        full.due("new", 70_000),
        "a minute on, the old ones make room"
    );
    assert_eq!(full.0.len(), 1);
}

// REQ: CLU-005 (ADR-228) — a vote answer takes the time it is given (`answer_at`), not the clock of
// the process. A voter whose member list names two eligible nodes grants the first at 1 s; refuses
// the second at 2 s, because the first's lease runs (a reply that isn't granted, with the voter's
// epoch: the second is on the list, so it isn't refused as an asker); and grants it once that lease
// has run out. A voter that read the real clock would have both later asks at about the same
// moment, inside the lease, and refuse the last.
#[test]
fn clu_005_a_vote_answer_follows_the_clock_it_is_given() {
    let (pd, qd, vd) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let founder = first_node(pd.path());
    let first = founder.meta.node_id.clone();
    let second = joined(&founder, qd.path(), Kind::Eligible, Some(&first))
        .meta
        .node_id;
    let voter = joined(&founder, vd.path(), Kind::Eligible, Some(&first));
    voter
        .save_registry(&[
            record(&first, true, false),
            record(&second, true, false),
            record(&voter.meta.node_id, true, false),
        ])
        .unwrap();
    let voter = Cluster::new(voter, "0.1.0");

    let reply = asks(&voter, &first, &first, 2, false, 1_000).unwrap();
    assert!(reply.granted, "the first node's vote: {reply:?}");
    assert_eq!(voted_for(&voter), (2, first.clone()));

    let reply = asks(&voter, &second, &second, 3, false, 2_000)
        .expect("the second node is on the list, so its request is answered");
    assert!(
        !reply.granted && reply.epoch == 2,
        "inside the first node's lease: {reply:?}"
    );
    assert_eq!(voted_for(&voter), (2, first.clone()), "nothing moved");

    let reply = asks(&voter, &second, &second, 3, false, 1_000 + LEASE_MS + 1).unwrap();
    assert!(reply.granted, "the lease has run out: {reply:?}");
    assert_eq!(voted_for(&voter), (3, second));
}

// REQ: CLU-005 (ADR-252) — a node that wins an election but can't store the role it won (its
// `cluster.json` can't be written) steps down instead of renewing a lease it can't use, and doesn't
// stand again at once: the wait before its next try doubles each time, so the other voters can
// elect a node that can. Here the role file is a directory, which no write gets past (not even
// root's). When the disk heals, the node is elected and publishes.
#[test]
fn clu_005_a_winner_that_cannot_store_its_role_steps_down_and_waits_before_standing_again() {
    let (dirs, primary, eligible, witness) = trio(true);
    primary.save_failover("auto").unwrap();
    let pc = Cluster::new(primary.reload(), "0.1.0");
    let role_file = pc.identity.dir.join("cluster.json");
    std::fs::remove_file(&role_file).unwrap();
    std::fs::create_dir(&role_file).unwrap();
    let before = pc.role();

    let run = run_election(&pc, &[&eligible, &witness], 1_000, 121_000);
    assert!(
        (2..=3).contains(&run.wins.len()),
        "it stands again after a wait, but not every few seconds: {:?}",
        run.wins
    );
    for (at, leads) in &run.wins {
        assert_eq!(
            *leads, None,
            "the win at {at} ms: the elector still leads a role it couldn't store"
        );
    }
    let gap = |i: usize| run.wins[i].0 - run.wins[i - 1].0;
    assert!(gap(1) >= 30_000, "the first wait: {} ms", gap(1));
    if run.wins.len() == 3 {
        assert!(gap(2) >= 60_000, "the second wait: {} ms", gap(2));
    }
    assert_eq!(pc.role(), before, "no won epoch was stored");
    assert!(
        pc.failover_view().leading.is_none(),
        "the Cluster page doesn't show a lease it isn't renewing"
    );

    // The disk is writable again: the next try is elected and publishes.
    std::fs::remove_dir(&role_file).unwrap();
    let run = run_election(&pc, &[&eligible, &witness], 121_250, 500_000);
    assert!(run.won_at.is_some(), "not elected after the disk healed");
    assert!(
        pc.role().1 > before.1,
        "the epoch it won is stored: {:?} after {before:?}",
        pc.role()
    );
    assert!(pc.may_publish(), "it publishes once it holds the lease");
    drop(dirs);
}
