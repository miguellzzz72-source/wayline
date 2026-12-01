//! CLU-002, FLT-005 (ADR-220) — the site a node announces is read from `cluster.json` alone: the
//! key and the certificates beside it are not opened for it.
#![allow(clippy::unwrap_used, clippy::panic)]

use wayline_cluster::node::{Identity, dir_of, registered_site};

// REQ: CLU-002, FLT-005 (ADR-220) — a node that isn't in a cluster has no registered site; one that
// is has the site in its `cluster.json`, which is read without its key and certificates; a file that
// can't be read is an error that names it (the caller says so, instead of using a site it guessed).
#[test]
fn clu_002_the_registered_site_is_read_from_cluster_json_alone() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(registered_site(dir.path()), Ok(None));
    Identity::init(
        dir.path(),
        "lab",
        vec!["https://127.0.0.1:7443".to_owned()],
        "home1",
    )
    .unwrap();
    assert_eq!(registered_site(dir.path()), Ok(Some("home1".to_owned())));
    // Without the key and the certificates the identity can't be loaded; the site can be read.
    let cluster = dir_of(dir.path());
    for f in ["node.key", "node.crt", "ca.crt"] {
        let _ = std::fs::remove_file(cluster.join(f));
    }
    assert!(Identity::load(dir.path()).is_err());
    assert_eq!(registered_site(dir.path()), Ok(Some("home1".to_owned())));
    // A file that isn't `cluster.json`'s format is an error, and names the file.
    std::fs::write(cluster.join("cluster.json"), "{ not json").unwrap();
    let e = registered_site(dir.path()).unwrap_err();
    assert!(e.contains("cluster.json"), "{e}");
}
