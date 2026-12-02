//! REQ: CLU-005 — what the vote record (`ballot.json`) and the member registry (`nodes.json`) ask
//! of the disk, and in which order. A power cut can't be staged here, so these tests give the
//! write a disk that records each call (and can fail one) and check the calls: the file is
//! synced, then renamed, then the directory is synced, all before the write returns.

use super::*;
use crate::election::{Ask, Ballot, Elector, Reply};
use crate::net::Cluster;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// A disk that does what the real one does, writes down each call in order, and can fail the next
/// call of one kind (the call is written down, and nothing is done for it). It also checks what
/// the call names can't show: that a file is synced once all its bytes are written, and that the
/// temporary file is renamed within its target's directory.
#[derive(Default)]
struct Recorder {
    calls: RefCell<Vec<String>>,
    fail_next: RefCell<Vec<&'static str>>,
    /// The length of each file when it was synced, in order.
    synced: RefCell<Vec<u64>>,
    /// The length of the file synced last, until it is renamed.
    pending: Cell<Option<u64>>,
    /// How many files were read through the disk (kept apart from `calls`).
    reads: Cell<usize>,
    /// The error every read fails with, while it is set.
    read_fault: RefCell<Option<std::io::ErrorKind>>,
}

/// A temporary file's name without its process and write numbers (`ballot.tmp.12.3` → `ballot.tmp`).
fn plain(p: &Path) -> String {
    let n = p
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match n.find(".tmp.") {
        Some(i) => n[..i + 4].to_owned(),
        None => n,
    }
}

impl Recorder {
    fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// A disk whose next call of `kind` (`sync_file`, `rename` or `sync_dir`) fails.
    fn failing(kind: &'static str) -> Rc<Self> {
        let r = Self::new();
        r.fail_next.borrow_mut().push(kind);
        r
    }

    /// The calls so far, and forgets them.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.borrow_mut())
    }

    /// The length of each file when it was synced, and forgets them.
    fn take_synced(&self) -> Vec<u64> {
        std::mem::take(&mut *self.synced.borrow_mut())
    }

    /// How many files were read since the last time, and forgets them.
    fn take_reads(&self) -> usize {
        self.reads.replace(0)
    }

    /// Makes every read fail with `kind` (`None`: they work again).
    fn fail_reads(&self, kind: Option<std::io::ErrorKind>) {
        *self.read_fault.borrow_mut() = kind;
    }

    /// Writes the call down; whether it is to fail.
    fn call(&self, kind: &'static str, what: String) -> bool {
        self.calls.borrow_mut().push(what);
        let mut fail = self.fail_next.borrow_mut();
        match fail.iter().position(|k| *k == kind) {
            Some(i) => {
                fail.remove(i);
                true
            }
            None => false,
        }
    }
}

fn injected() -> std::io::Error {
    std::io::Error::other("injected failure")
}

impl Disk for Recorder {
    fn sync_file(&self, file: &std::fs::File) -> std::io::Result<()> {
        if self.call("sync_file", "sync_file".into()) {
            return Err(injected());
        }
        // A sync keeps what the file holds when it is made: one made before the bytes are written
        // keeps none of them.
        let len = file.metadata()?.len();
        self.synced.borrow_mut().push(len);
        self.pending.set(Some(len));
        RealDisk.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        if self.call("rename", format!("rename {} {}", plain(from), plain(to))) {
            return Err(injected());
        }
        assert_eq!(
            from.parent(),
            to.parent(),
            "the temporary file must be in its target's directory"
        );
        if let Some(synced) = self.pending.take() {
            assert_eq!(
                std::fs::metadata(from)?.len(),
                synced,
                "the file was synced before all its bytes were written"
            );
        }
        RealDisk.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        if self.call("sync_dir", format!("sync_dir {}", plain(dir))) {
            return Err(injected());
        }
        RealDisk.sync_dir(dir)
    }

    fn read_file(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.reads.set(self.reads.get() + 1);
        if let Some(kind) = *self.read_fault.borrow() {
            return Err(std::io::Error::new(kind, "injected read failure"));
        }
        RealDisk.read_file(path)
    }
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// REQ: CLU-005 — the durable write is the file's sync, the rename, and the directory's sync, in
/// that order, and what it leaves is the one file.
#[test]
fn clu_005_a_durable_write_syncs_the_file_renames_it_and_syncs_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let disk = Recorder::new();
    let target = dir.path().join("f.json");
    write_with(&*disk, &target, b"one", false, Level::Durable).unwrap();
    let dir_name = plain(dir.path());
    assert_eq!(
        disk.take(),
        [
            "sync_file".to_owned(),
            "rename f.tmp f.json".into(),
            format!("sync_dir {dir_name}")
        ]
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"one");
    assert_eq!(names(dir.path()), ["f.json"]);
}

/// REQ: CLU-005 — the file is synced once all its bytes are written (a sync made before them keeps
/// none), and its temporary file is renamed within its target's directory (the double fails the
/// write when either isn't so).
#[test]
fn clu_005_the_synced_file_holds_all_its_bytes_and_is_renamed_in_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    let disk = Recorder::new();
    let data = vec![b'x'; 1500];
    write_with(
        &*disk,
        &dir.path().join("f.json"),
        &data,
        false,
        Level::Durable,
    )
    .unwrap();
    assert_eq!(disk.take_synced(), [1500]);
    write_with(
        &*disk,
        &dir.path().join("g.json"),
        b"{}",
        false,
        Level::File,
    )
    .unwrap();
    assert_eq!(disk.take_synced(), [2]);
    // The ballot and the registry go through the same write.
    let id = Identity::init(dir.path(), "home", vec![], "k8s").unwrap();
    let vote = Ballot {
        epoch: 2,
        candidate: "node-c".into(),
        lease_until_ms: 1_000,
        clock: 7,
    };
    with_disk(disk.clone(), || id.save_ballot(&vote).unwrap());
    let stored = std::fs::metadata(id.dir.join("ballot.json")).unwrap().len();
    assert_eq!(disk.take_synced(), [stored]);
    with_disk(disk.clone(), || id.save_registry(&id.registry()).unwrap());
    let stored = std::fs::metadata(id.dir.join("nodes.json")).unwrap().len();
    assert_eq!(disk.take_synced(), [stored]);
}

/// REQ: CLU-005 — a write at file level syncs the file before the rename and never the directory
/// (what a lease renewal costs), and a plain write makes no sync call at all.
#[test]
fn clu_005_a_file_level_write_never_syncs_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let disk = Recorder::new();
    let target = dir.path().join("f.json");
    write_with(&*disk, &target, b"a", false, Level::File).unwrap();
    assert_eq!(disk.take(), ["sync_file", "rename f.tmp f.json"]);
    write_with(&*disk, &target, b"b", false, Level::Rename).unwrap();
    assert_eq!(disk.take(), ["rename f.tmp f.json"]);
    assert_eq!(std::fs::read(&target).unwrap(), b"b");
}

/// REQ: CLU-005 — a failed sync of the file renames nothing, keeps the old file and leaves no
/// temporary file.
#[test]
fn clu_005_a_failed_file_sync_renames_nothing_and_leaves_no_temporary_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("f.json");
    std::fs::write(&target, b"old").unwrap();
    let disk = Recorder::failing("sync_file");
    assert!(write_with(&*disk, &target, b"new", false, Level::Durable).is_err());
    assert_eq!(disk.take(), ["sync_file"]);
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["f.json"]);
}

/// REQ: CLU-005 — a failed rename syncs no directory, keeps the old file and leaves no temporary
/// file.
#[test]
fn clu_005_a_failed_rename_syncs_no_directory_and_leaves_no_temporary_file() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("f.json");
    std::fs::write(&target, b"old").unwrap();
    let disk = Recorder::failing("rename");
    assert!(write_with(&*disk, &target, b"new", false, Level::Durable).is_err());
    assert_eq!(disk.take(), ["sync_file", "rename f.tmp f.json"]);
    assert_eq!(std::fs::read(&target).unwrap(), b"old");
    assert_eq!(names(dir.path()), ["f.json"]);
}

/// REQ: CLU-005 — a failed sync of the directory is the write's error (the rename is done, but
/// the write isn't durable, and the caller must not take it as stored).
#[test]
fn clu_005_a_failed_directory_sync_is_the_writes_error() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("f.json");
    let disk = Recorder::failing("sync_dir");
    let err = write_with(&*disk, &target, b"new", false, Level::Durable).unwrap_err();
    assert!(err.to_string().contains("injected failure"), "{err}");
    assert_eq!(disk.take().len(), 3);
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
}

/// REQ: CLU-005 — the error of a failed step says which step it was and where: the log line of a
/// ballot that can't be stored is the only thing an operator has, and the system's own text
/// (`Invalid argument (os error 22)`) names neither. The kind of the error and its text stay.
#[test]
fn clu_005_a_failed_sync_names_the_step_and_where() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("f.json");
    let fails = |step: &'static str, level: Level| {
        let disk = Recorder::failing(step);
        write_with(&*disk, &target, b"x", false, level).unwrap_err()
    };
    let e = fails("sync_dir", Level::Durable);
    assert_eq!(
        e.to_string(),
        format!(
            "syncing the directory {}: injected failure",
            dir.path().display()
        )
    );
    assert_eq!(e.kind(), std::io::ErrorKind::Other);
    let e = fails("sync_file", Level::File);
    assert_eq!(
        e.to_string(),
        format!(
            "syncing the file for {}: injected failure",
            target.display()
        )
    );
    let e = fails("rename", Level::Durable);
    assert_eq!(
        e.to_string(),
        format!(
            "renaming the file to {}: injected failure",
            target.display()
        )
    );
    // A plain write (every other file) keeps the system's own error.
    let e = fails("rename", Level::Rename);
    assert_eq!(e.to_string(), "injected failure");
}

// ---- the vote record and the registry, through the failover answer and the identity ----

/// Runs `run` with `disk` as this thread's disk for the ballot and the registry.
fn with_disk<R>(disk: Rc<dyn Disk>, run: impl FnOnce() -> R) -> R {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_DISK.with(|d| *d.borrow_mut() = None);
        }
    }
    TEST_DISK.with(|d| *d.borrow_mut() = Some(disk));
    let _restore = Restore;
    run()
}

fn record(id: &str) -> NodeRecord {
    NodeRecord {
        node_id: id.into(),
        site: "pi".into(),
        eligible: true,
        advertise: vec![],
        joined: 1,
        witness: false,
        ephemeral: false,
    }
}

/// The calls of one durable write of `file` through `tmp`: what the ballot and the registry both
/// must make.
fn durable(tmp: &str, file: &str) -> Vec<String> {
    vec![
        "sync_file".to_owned(),
        format!("rename {tmp} {file}"),
        "sync_dir cluster".to_owned(),
    ]
}

/// A node that has joined a cluster of itself and two eligible candidates, `node-c` and `node-d`,
/// with a ballot already on this process's election clock (reading it rewrites nothing).
fn voter(dir: &Path) -> Arc<Cluster> {
    let id = Identity::init(dir, "home", vec!["https://127.0.0.1:1".into()], "k8s").unwrap();
    let mut nodes = id.registry();
    nodes.push(record("node-c"));
    nodes.push(record("node-d"));
    id.save_registry(&nodes).unwrap();
    id.save_ballot(&Ballot {
        clock: crate::clock::id(),
        ..Ballot::default()
    })
    .unwrap();
    Cluster::new(id, "0.1.0")
}

/// Starts the election on `voter`, as `step` does when automatic failover is on.
fn start_election(voter: &Cluster) {
    let me = voter.identity.meta.node_id.clone();
    let voters = vec![me.clone(), "node-c".to_owned(), "node-d".to_owned()];
    let el = Elector::new(&me, voters, true, voter.identity.ballot());
    *voter.election.lock().unwrap() = Some(el);
}

/// `who` asks `voter` for its vote in `epoch`.
fn ask(voter: &Cluster, who: &str, epoch: u64) -> Result<Reply, String> {
    ask_with(voter, who, epoch, false)
}

/// `who` asks `voter` for its vote in `epoch`, or (`pre`) whether it would give it.
fn ask_with(voter: &Cluster, who: &str, epoch: u64, pre: bool) -> Result<Reply, String> {
    let body = serde_json::to_vec(&Ask {
        epoch,
        candidate: who.into(),
        round: epoch,
        pre,
        applied: (0, 0),
    })
    .unwrap();
    crate::failover::answer(voter, who, &body).map(|b| serde_json::from_slice(&b).unwrap())
}

/// Puts `ballot.json` on `voter`'s disk as it is after a restart of the process that stored it
/// (written directly, so this process hasn't stored it): `who`'s vote in `epoch`, its lease end on
/// the clock `clock`.
fn hold(voter: &Cluster, epoch: u64, who: &str, lease_until_ms: u64, clock: u64) {
    let held = Ballot {
        epoch,
        candidate: who.into(),
        lease_until_ms,
        clock,
    };
    let file = voter.identity.dir.join("ballot.json");
    std::fs::write(file, serde_json::to_vec(&held).unwrap()).unwrap();
}

/// REQ: CLU-005 (ADR-056) — a node stores the vote it gives (the file synced, renamed, the
/// directory synced) before it answers, and the answer is the one it gave before.
#[test]
fn clu_005_a_vote_is_stored_durably_before_it_is_answered() {
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        if election_runs {
            start_election(&c);
        }
        let disk = Recorder::new();
        let reply = with_disk(disk.clone(), || ask(&c, "node-c", 2));
        assert_eq!(
            reply,
            Ok(Reply {
                round: 2,
                granted: true,
                epoch: 2
            }),
            "election running: {election_runs}"
        );
        assert_eq!(
            disk.take(),
            durable("ballot.tmp", "ballot.json"),
            "election running: {election_runs}"
        );
        assert_eq!(c.identity.ballot().candidate, "node-c");
    }
}

/// REQ: CLU-005 (ADR-056) — when the vote can't be stored durably (the directory sync fails),
/// the answer is an error and no vote leaves the node; another candidate in that epoch is
/// refused meanwhile, and the same candidate's retry is granted once the write works, and stored
/// durably then.
#[test]
fn clu_005_a_vote_that_could_not_be_stored_is_not_answered_and_a_retry_is() {
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        if election_runs {
            start_election(&c);
        }
        let disk = Recorder::failing("sync_dir");
        with_disk(disk.clone(), || {
            let err = ask(&c, "node-c", 2).unwrap_err();
            assert!(err.contains("injected"), "{err}");
            assert!(err.starts_with("syncing the directory "), "{err}");
            if election_runs {
                // The vote stays in memory (the safe direction): it isn't taken back.
                let el = c.election.lock().unwrap();
                let ballot = &el.as_ref().unwrap().ballot;
                assert_eq!((ballot.epoch, ballot.candidate.as_str()), (2, "node-c"));
            }
            let other = ask(&c, "node-d", 2).unwrap();
            assert!(!other.granted, "election running: {election_runs}");
            disk.take();
            let retry = ask(&c, "node-c", 2).unwrap();
            assert!(retry.granted, "election running: {election_runs}");
            assert_eq!(
                disk.take(),
                durable("ballot.tmp", "ballot.json"),
                "election running: {election_runs}"
            );
        });
    }
}

/// REQ: CLU-005 (ADR-056) — only a new vote (another epoch or candidate) pays for the directory
/// sync: a lease renewal of the vote already stored is written as it always was (file synced,
/// renamed).
#[test]
fn clu_005_a_renewal_of_a_stored_vote_adds_no_directory_sync() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(dir.path(), "home", vec![], "k8s").unwrap();
    let vote = |epoch, who: &str, lease| Ballot {
        epoch,
        candidate: who.into(),
        lease_until_ms: lease,
        clock: 7,
    };
    let disk = Recorder::new();
    with_disk(disk.clone(), || {
        id.save_ballot(&vote(2, "node-c", 1_000)).unwrap();
        assert_eq!(
            disk.take(),
            durable("ballot.tmp", "ballot.json"),
            "a new vote"
        );
        for lease in [6_000, 11_000, 16_000] {
            id.save_ballot(&vote(2, "node-c", lease)).unwrap();
            assert_eq!(
                disk.take(),
                ["sync_file", "rename ballot.tmp ballot.json"],
                "a renewal"
            );
        }
        id.save_ballot(&vote(3, "node-d", 30_000)).unwrap();
        assert_eq!(
            disk.take(),
            durable("ballot.tmp", "ballot.json"),
            "a new epoch"
        );
    });
}

/// REQ: CLU-001, CLU-005 — the member registry is stored durably on every write: the file synced,
/// renamed, the directory synced (a change that leaves the registry as it is writes nothing).
#[test]
fn clu_005_the_registry_is_stored_durably() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(dir.path(), "home", vec![], "k8s").unwrap();
    let disk = Recorder::new();
    with_disk(disk.clone(), || {
        let mut nodes = id.registry();
        nodes.push(record("node-c"));
        id.save_registry(&nodes).unwrap();
        assert_eq!(disk.take(), durable("nodes.tmp", "nodes.json"));
        id.update_registry(|n| {
            n.push(record("node-d"));
            true
        })
        .unwrap();
        assert_eq!(disk.take(), durable("nodes.tmp", "nodes.json"));
        id.update_registry(|_| false).unwrap();
        assert_eq!(disk.take(), Vec::<String>::new(), "nothing changed");
    });
    assert_eq!(id.registry().len(), 3);
}

/// REQ: CLU-001 — a registry write whose sync fails is reported to the caller as before (an
/// error string), and one that fails before the rename leaves the registry as it was.
#[test]
fn clu_005_a_registry_write_that_cannot_sync_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(dir.path(), "home", vec![], "k8s").unwrap();
    let mut nodes = id.registry();
    nodes.push(record("node-c"));
    let disk = Recorder::failing("sync_dir");
    let err = with_disk(disk, || id.save_registry(&nodes)).unwrap_err();
    assert!(err.contains("injected"), "{err}");
    let named = format!("syncing the directory {}", id.dir.display());
    assert!(err.starts_with(&named), "{err}");
    let disk = Recorder::failing("sync_file");
    nodes.push(record("node-d"));
    let err = with_disk(disk, || id.save_registry(&nodes)).unwrap_err();
    assert!(err.contains("injected"), "{err}");
    assert!(err.starts_with("syncing the file for "), "{err}");
    assert!(err.contains("nodes.json"), "{err}");
    assert_eq!(
        id.registry().len(),
        2,
        "the registry before the failed sync is kept"
    );
}

/// REQ: CLU-005 (ADR-056) — a vote counts as durable only after a write of it that synced the
/// directory: a failed write leaves it not durable (its next write is a full one), a lease
/// renewal that fails to store leaves a durable vote durable, and another vote isn't covered by
/// the one stored.
#[test]
fn clu_005_a_vote_is_durable_only_after_a_write_that_synced_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::init(dir.path(), "home", vec![], "k8s").unwrap();
    let vote = |epoch, who: &str, lease| Ballot {
        epoch,
        candidate: who.into(),
        lease_until_ms: lease,
        clock: 7,
    };
    assert!(!id.vote_is_durable(&vote(2, "node-c", 1_000)), "none yet");
    let disk = Recorder::failing("sync_dir");
    with_disk(disk, || {
        assert!(id.save_ballot(&vote(2, "node-c", 1_000)).is_err());
    });
    assert!(
        !id.vote_is_durable(&vote(2, "node-c", 1_000)),
        "the directory sync failed"
    );
    let disk = Recorder::new();
    with_disk(disk.clone(), || {
        id.save_ballot(&vote(2, "node-c", 1_000)).unwrap();
    });
    assert_eq!(disk.take(), durable("ballot.tmp", "ballot.json"));
    assert!(id.vote_is_durable(&vote(2, "node-c", 99_000)), "any lease");
    assert!(!id.vote_is_durable(&vote(3, "node-c", 99_000)), "an epoch");
    assert!(
        !id.vote_is_durable(&vote(2, "node-d", 99_000)),
        "a candidate"
    );
    // A renewal whose file sync fails doesn't make the stored vote any less durable.
    let disk = Recorder::failing("sync_file");
    with_disk(disk, || {
        assert!(id.save_ballot(&vote(2, "node-c", 6_000)).is_err());
    });
    assert!(id.vote_is_durable(&vote(2, "node-c", 11_000)));
    // A vote after it whose write fails is not durable, and the stored one is no longer the
    // vote of the ballot: the next write of the new vote is a full one.
    let disk = Recorder::failing("sync_dir");
    with_disk(disk, || {
        assert!(id.save_ballot(&vote(3, "node-d", 30_000)).is_err());
    });
    assert!(!id.vote_is_durable(&vote(3, "node-d", 30_000)));
    let disk = Recorder::new();
    with_disk(disk.clone(), || {
        id.save_ballot(&vote(3, "node-d", 30_000)).unwrap();
    });
    assert_eq!(disk.take(), durable("ballot.tmp", "ballot.json"));
}

/// REQ: CLU-005 (ADR-056) — what a voter answers to the primary's renewals of a vote it stored:
/// each one is stored with the file synced and renamed, and no directory sync (a renewal comes
/// every 5 s on every voter).
#[test]
fn clu_005_a_renewal_answered_by_a_voter_adds_no_directory_sync() {
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        if election_runs {
            start_election(&c);
        }
        let disk = Recorder::new();
        with_disk(disk.clone(), || {
            assert!(ask(&c, "node-c", 2).unwrap().granted);
            assert_eq!(
                disk.take(),
                durable("ballot.tmp", "ballot.json"),
                "the vote"
            );
            for _ in 0..3 {
                // The lease end moves with the clock, so the renewal changes the ballot.
                std::thread::sleep(std::time::Duration::from_millis(5));
                assert!(ask(&c, "node-c", 2).unwrap().granted);
                assert_eq!(
                    disk.take(),
                    ["sync_file", "rename ballot.tmp ballot.json"],
                    "a renewal, election running: {election_runs}"
                );
            }
        });
    }
}

/// REQ: CLU-005 (ADR-056) — a vote this process hasn't stored itself (the file already holds it,
/// as after a restart, or after a write that failed) is stored before it is answered, even when
/// answering it changes nothing in the ballot; once it is stored, a renewal that changes nothing
/// writes nothing.
#[test]
fn clu_005_a_vote_this_process_has_not_stored_is_stored_before_it_is_answered() {
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        // The file holds node-c's vote with a lease end far ahead on this process's clock, so
        // renewing it changes nothing in the ballot.
        let held = Ballot {
            epoch: 2,
            candidate: "node-c".into(),
            lease_until_ms: u64::MAX / 2,
            clock: crate::clock::id(),
        };
        let file = c.identity.dir.join("ballot.json");
        std::fs::write(file, serde_json::to_vec(&held).unwrap()).unwrap();
        if election_runs {
            start_election(&c);
        }
        let disk = Recorder::new();
        with_disk(disk.clone(), || {
            assert!(ask(&c, "node-c", 2).unwrap().granted);
            assert_eq!(
                disk.take(),
                durable("ballot.tmp", "ballot.json"),
                "not stored by this process yet, election running: {election_runs}"
            );
            assert!(ask(&c, "node-c", 2).unwrap().granted);
            assert_eq!(
                disk.take(),
                Vec::<String>::new(),
                "stored, and nothing changed, election running: {election_runs}"
            );
        });
        assert_eq!(c.identity.ballot(), held);
    }
}

/// REQ: CLU-005 (ADR-056) — a pre-vote binds nothing, so answering one stores nothing, also from a
/// voter whose vote this process hasn't stored (election running or not): the vote's holder asking
/// again, and a newer candidate asking once the lease is over.
#[test]
fn clu_005_a_pre_vote_stores_nothing() {
    // (lease end, candidate, epoch asked for): both are granted, and neither changes the ballot.
    for (lease, who, epoch) in [(u64::MAX / 2, "node-c", 2), (0, "node-d", 3)] {
        for election_runs in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let c = voter(dir.path());
            hold(&c, 2, "node-c", lease, crate::clock::id());
            if election_runs {
                start_election(&c);
            }
            let disk = Recorder::new();
            let reply = with_disk(disk.clone(), || ask_with(&c, who, epoch, true)).unwrap();
            assert!(
                reply.granted,
                "{who} asks for {epoch}, election running: {election_runs}"
            );
            assert_eq!(
                disk.take(),
                Vec::<String>::new(),
                "a pre-vote from {who} for {epoch}, election running: {election_runs}"
            );
            assert_eq!(c.identity.ballot().epoch, 2, "the ballot didn't move");
        }
    }
}

/// REQ: CLU-005 (ADR-056) — after a restart (the ballot file holds a vote on another process's
/// clock, and this process has stored nothing) the first write is one full sequence, the adopt
/// write, and the next ask makes none: it renews a vote already stored.
#[test]
fn clu_005_the_first_write_after_a_restart_is_one_full_sequence_and_the_next_none() {
    let full = |calls: &[String]| calls.iter().filter(|c| c.starts_with("sync_dir")).count();
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        hold(&c, 2, "node-c", 1, crate::clock::id().wrapping_add(2));
        let disk = Recorder::new();
        with_disk(disk.clone(), || {
            if election_runs {
                // As `step` builds the election on a restarted node: from the adopted ballot.
                let me = c.identity.meta.node_id.clone();
                let voters = vec![me.clone(), "node-c".to_owned(), "node-d".to_owned()];
                let ballot = crate::failover::load_ballot(&c, crate::clock::now_ms()).unwrap();
                *c.election.lock().unwrap() = Some(Elector::new(&me, voters, true, ballot));
            }
            assert!(ask(&c, "node-c", 2).unwrap().granted);
            let first = disk.take();
            assert_eq!(
                full(&first),
                1,
                "the first ask, election running: {election_runs}: {first:?}"
            );
            if !election_runs {
                assert_eq!(first, durable("ballot.tmp", "ballot.json"));
            }
            assert!(ask(&c, "node-c", 2).unwrap().granted);
            let second = disk.take();
            assert_eq!(
                full(&second),
                0,
                "the second ask, election running: {election_runs}: {second:?}"
            );
        });
        assert_eq!(c.identity.ballot().clock, crate::clock::id());
    }
}

/// REQ: CLU-005 (ADR-056) — what a power cut can leave: `ballot.json` holding the vote with the
/// lease end of an earlier renewal (a later renewal's rename lost). A restarted voter doesn't
/// read that lease end: its ballot is on another process's clock, so the lease it granted runs a
/// full term from the restart, whatever the file says.
#[test]
fn clu_005_a_restarted_voter_ignores_the_lease_end_the_file_holds() {
    let dir = tempfile::tempdir().unwrap();
    let c = voter(dir.path());
    c.identity
        .save_ballot(&Ballot {
            epoch: 2,
            candidate: "node-c".into(),
            lease_until_ms: 1,
            clock: crate::clock::id().wrapping_add(2),
        })
        .unwrap();
    let newer = ask(&c, "node-d", 3).unwrap();
    assert!(
        !newer.granted,
        "node-c's lease runs a full term from the restart"
    );
    assert_eq!(newer.epoch, 2);
    assert!(
        ask(&c, "node-c", 2).unwrap().granted,
        "its renewal is granted"
    );
}

// ---- a vote record that can't be read ----

/// The ways `ballot.json` is found damaged.
const DAMAGES: [&str; 4] = ["a directory", "garbage", "cut off", "empty"];

/// Takes `ballot.json` away (a file, or a directory in its place).
fn clear_record(c: &Cluster) {
    let file = c.identity.dir.join("ballot.json");
    if file.is_dir() {
        std::fs::remove_dir(&file).unwrap();
    } else {
        let _ = std::fs::remove_file(&file);
    }
}

/// Puts a damaged vote record where `ballot.json` was.
fn damage_record(c: &Cluster, how: &str) {
    clear_record(c);
    let file = c.identity.dir.join("ballot.json");
    match how {
        "a directory" => std::fs::create_dir(&file).unwrap(),
        "garbage" => std::fs::write(&file, b"\x00\xffnot a vote record").unwrap(),
        "cut off" => {
            let whole = serde_json::to_vec(&Ballot {
                epoch: 2,
                candidate: "node-c".into(),
                lease_until_ms: 1_000,
                clock: 7,
            })
            .unwrap();
            std::fs::write(&file, &whole[..whole.len() - 9]).unwrap();
        }
        "empty" => std::fs::write(&file, b"").unwrap(),
        other => unreachable!("no such damage: {other}"),
    }
}

/// REQ: CLU-005 (ADR-056) — a voter whose vote record can't be read doesn't vote: it refuses a
/// pre-vote and a vote at an epoch it has never seen, and at the epoch it voted in (another
/// candidate, and the one it voted for), whatever the damage; it takes none of these for the
/// answer of a node that never voted, and changes nothing on disk.
#[test]
fn clu_005_a_voter_whose_vote_record_cannot_be_read_does_not_vote() {
    for how in DAMAGES {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        assert!(
            ask(&c, "node-c", 2).unwrap().granted,
            "the vote before the damage"
        );
        damage_record(&c, how);
        let file = c.identity.dir.join("ballot.json");
        let before = std::fs::read(&file).ok();
        // (candidate, epoch, pre-vote): an epoch it has never seen, as a pre-vote and as a vote;
        // the epoch it voted in, by another candidate and by the one it voted for.
        for (who, epoch, pre) in [
            ("node-d", 5, true),
            ("node-d", 5, false),
            ("node-d", 2, false),
            ("node-c", 2, false),
            ("node-c", 2, true),
        ] {
            let err = ask_with(&c, who, epoch, pre).unwrap_err();
            assert!(
                err.contains("can't read its vote record") && err.contains("ballot.json"),
                "{how}: {who} asks for {epoch} (pre-vote {pre}): {err}"
            );
        }
        assert_eq!(
            std::fs::read(&file).ok(),
            before,
            "{how}: nothing was written"
        );
        assert_eq!(file.is_dir(), how == "a directory", "{how}");
    }
}

/// REQ: CLU-005 (ADR-056) — a node with no vote record at all (a new one) votes as it always
/// has, and stores the vote it gives.
#[test]
fn clu_005_a_voter_with_no_vote_record_votes_as_a_new_node_does() {
    let dir = tempfile::tempdir().unwrap();
    let c = voter(dir.path());
    clear_record(&c);
    assert!(ask(&c, "node-c", 2).unwrap().granted);
    assert_eq!(c.identity.ballot().candidate, "node-c");
    let other = ask(&c, "node-d", 2).unwrap();
    assert!(!other.granted, "one vote per epoch");
}

/// REQ: CLU-005 (ADR-056) — a voter takes its vote record up again by itself: once the file
/// reads, it answers, and honours the vote the file holds.
#[test]
fn clu_005_a_voter_answers_again_once_its_vote_record_reads() {
    for how in DAMAGES {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        damage_record(&c, how);
        assert!(ask(&c, "node-c", 2).is_err(), "{how}");
        // The record is put right: it holds node-c's vote in epoch 2 (a lease end far ahead on
        // this process's clock).
        clear_record(&c);
        hold(&c, 2, "node-c", u64::MAX / 2, crate::clock::id());
        let other = ask(&c, "node-d", 2).unwrap();
        assert!(!other.granted, "{how}: node-c's vote is honoured");
        assert_eq!(other.epoch, 2);
        assert!(ask(&c, "node-c", 2).unwrap().granted, "{how}");
    }
}

/// REQ: CLU-005 (ADR-056) — a read that fails for any reason but "no such file" (a permission, an
/// I/O error, a timeout) is a vote record that can't be read, not a node that never voted: the
/// voter refuses every ask while it fails, and answers (and honours its vote) when it works
/// again. One read per ask, as before, and a read that finds no file is a new node.
#[test]
fn clu_005_a_read_error_is_not_a_missing_file() {
    use std::io::ErrorKind::{InvalidData, NotFound, Other, PermissionDenied, TimedOut};
    for kind in [PermissionDenied, Other, InvalidData, TimedOut] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        assert!(ask(&c, "node-c", 2).unwrap().granted, "the vote before");
        let disk = Recorder::new();
        disk.fail_reads(Some(kind));
        with_disk(disk.clone(), || {
            for (who, epoch, pre) in [
                ("node-d", 5, true),
                ("node-d", 5, false),
                ("node-d", 2, false),
            ] {
                let err = ask_with(&c, who, epoch, pre).unwrap_err();
                assert!(
                    err.contains("injected read failure") && err.contains("ballot.json"),
                    "{kind:?}: {err}"
                );
            }
            assert_eq!(
                disk.take_reads(),
                3,
                "{kind:?}: one read per ask, failing or not"
            );
            disk.fail_reads(None);
            assert!(
                !ask(&c, "node-d", 2).unwrap().granted,
                "{kind:?}: the vote is honoured"
            );
            assert!(ask(&c, "node-c", 2).unwrap().granted, "{kind:?}");
        });
    }
    // No such file at all: a node that never voted.
    let dir = tempfile::tempdir().unwrap();
    let c = voter(dir.path());
    let disk = Recorder::new();
    disk.fail_reads(Some(NotFound));
    with_disk(disk, || {
        assert!(ask(&c, "node-c", 2).unwrap().granted);
    });
}

/// REQ: CLU-005 (ADR-056) — the vote record is read as often as it always was: once per ask
/// without an election running, never with one (the election holds the ballot), and once when an
/// election is built; a record that reads costs no read more than before.
#[test]
fn clu_005_the_vote_record_is_read_once_per_ask_without_an_election_and_never_with_one() {
    for election_runs in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let c = voter(dir.path());
        if election_runs {
            start_election(&c);
        }
        let disk = Recorder::new();
        with_disk(disk.clone(), || {
            for epoch in [2, 2, 2] {
                assert!(ask(&c, "node-c", epoch).unwrap().granted);
            }
            assert_eq!(
                disk.take_reads(),
                if election_runs { 0 } else { 3 },
                "three asks, election running: {election_runs}"
            );
            crate::failover::load_ballot(&c, crate::clock::now_ms()).unwrap();
            assert_eq!(
                disk.take_reads(),
                1,
                "building an election reads the record once"
            );
        });
    }
}
