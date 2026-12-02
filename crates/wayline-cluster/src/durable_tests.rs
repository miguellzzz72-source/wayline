//! REQ: CLU-005 — what the vote record (`ballot.json`) and the member registry (`nodes.json`) ask
//! of the disk, and in which order. A power cut can't be staged here, so these tests give the
//! write a disk that records each call (and can fail one) and check the calls: the file is
//! synced, then renamed, then the directory is synced, all before the write returns.

use super::*;
use std::cell::RefCell;
use std::rc::Rc;

/// A disk that does what the real one does, writes down each call in order, and can fail the next
/// call of one kind (the call is written down, and nothing is done for it).
#[derive(Default)]
struct Recorder {
    calls: RefCell<Vec<String>>,
    fail_next: RefCell<Vec<&'static str>>,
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
        RealDisk.sync_file(file)
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        if self.call("rename", format!("rename {} {}", plain(from), plain(to))) {
            return Err(injected());
        }
        RealDisk.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        if self.call("sync_dir", format!("sync_dir {}", plain(dir))) {
            return Err(injected());
        }
        RealDisk.sync_dir(dir)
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
    assert_eq!(err.to_string(), "injected failure");
    assert_eq!(disk.take().len(), 3);
    assert_eq!(std::fs::read(&target).unwrap(), b"new");
}
