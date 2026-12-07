//! REQ: DNS-002, UPS-001 (ADR-247) — every TLS crypto provider of this program is made by
//! `wayline_net::tls::crypto_provider` (or `process_provider`), the one place that applies
//! `[node] post_quantum_key_exchange`. A listener or client that built its own provider from the
//! library, or took its config from the library's default, would offer the hybrid key exchange
//! whatever the operator set, so this reads the source of every crate and fails on one.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What may not appear in a crate's non-test source: the library's own provider constructor, the
/// config builders that take the library's default provider (`builder()`, and the one that takes
/// only the protocol versions, `builder_with_protocol_versions(`), the library's process default
/// (`CryptoProvider::get_default`, `install_default`), and a call of the helper with a fixed answer
/// (`crypto_provider(true)` and `crypto_provider(false)`: a site that hard-wires the hybrid
/// exchange on or off ignores the setting as surely as one that builds its own provider; a site
/// takes `process_provider()`, or passes the value it was given).
const NEEDLES: [&str; 8] = [
    "aws_lc_rs::default_provider",
    "ClientConfig::builder()",
    "ServerConfig::builder()",
    "builder_with_protocol_versions(",
    "CryptoProvider::get_default",
    "install_default",
    "crypto_provider(true)",
    "crypto_provider(false)",
];

/// The files that may name a needle, with how many times, because the one helper is there or the
/// mention is in a test module that sits in a file of its own crate's source: a unit test builds
/// the library's server, or the library's full group list, to test against, or asks the helper for
/// each of its two providers. A file that is not here must have none. (Files whose name has `test`
/// in it are test code and are not read.)
const ALLOWED: [(&str, &str, usize); 7] = [
    // The helper itself: `crypto_provider`, and the two tests that give it the library's whole list.
    (
        "crates/wayline-net/src/tls.rs",
        "aws_lc_rs::default_provider",
        3,
    ),
    // Its unit test of the two providers' groups, and the upstream test that starts from the one
    // with the hybrid group.
    ("crates/wayline-net/src/tls.rs", "crypto_provider(true)", 1),
    (
        "crates/wayline-net/src/tls.rs",
        "crypto_provider(false)",
        1,
    ),
    (
        "crates/wayline-upstream/src/tls.rs",
        "crypto_provider(true)",
        1,
    ),
    // Unit tests of three crates that need a plain server of the library's own.
    (
        "crates/wayline-filter/src/fetch/http.rs",
        "aws_lc_rs::default_provider",
        1,
    ),
    (
        "crates/wayline-upstream/src/upstream.rs",
        "aws_lc_rs::default_provider",
        1,
    ),
    (
        "crates/wayline/src/routers.rs",
        "aws_lc_rs::default_provider",
        1,
    ),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && !path.file_name().unwrap().to_string_lossy().contains("test")
        {
            out.push(path);
        }
    }
}

#[test]
fn dns_002_every_crypto_provider_comes_from_the_one_helper() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates).unwrap() {
        let src = krate.unwrap().path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(
        files.len() > 100,
        "the source tree was found: {}",
        files.len()
    );
    let mut found: BTreeMap<(String, &str), usize> = BTreeMap::new();
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        let rel = file
            .strip_prefix(&crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        for needle in NEEDLES {
            let n = text.matches(needle).count();
            if n > 0 {
                found.insert((format!("crates/{rel}"), needle), n);
            }
        }
    }
    let allowed: BTreeMap<(String, &str), usize> = ALLOWED
        .iter()
        .map(|(file, needle, n)| (((*file).to_owned(), *needle), *n))
        .collect();
    assert_eq!(
        found, allowed,
        "a TLS provider or config built outside `wayline_net::tls::crypto_provider` / \
         `process_provider` ignores `[node] post_quantum_key_exchange`: take it from the helper"
    );
}
