//! REQ: FLT-005, OBS-038 — checking a configuration costs in proportion to its size, whatever its
//! shape. Each test compares one size with eight times that size: a step that is linear takes about
//! eight times as long, one that goes through the whole of it once for each item about sixty-four.

#![allow(clippy::expect_used)]

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use wayline_config::{Config, Loader};

/// The least of three runs.
fn best_of_three(f: impl Fn()) -> Duration {
    (0..3)
        .map(|_| {
            let started = Instant::now();
            f();
            started.elapsed()
        })
        .min()
        .unwrap_or_default()
}

/// `f` timed at both sizes: the larger is eight times the smaller.
fn in_proportion(small: usize, f: impl Fn(usize) -> Duration) {
    let large = small * 8;
    let (a, b) = (f(small), f(large));
    let ratio = b.as_secs_f64() / a.as_secs_f64().max(1e-4);
    assert!(
        ratio < 24.0,
        "{small}: {a:?}, {large}: {b:?} ({ratio:.1} times)"
    );
}

fn load(text: &str) -> Config {
    Loader::new()
        .toml_str("t.toml", text.to_owned())
        .env(Vec::<(String, String)>::new())
        .load()
        .expect("a configuration")
        .config
}

/// One device with `n` addresses, and a mute that names it `n` times.
fn a_mute(n: usize) -> String {
    let keys: Vec<String> = (0..n)
        .map(|i| format!("\"10.0.{}.{}\"", i / 256, i % 256))
        .collect();
    let devices = vec!["\"tv\""; n].join(",");
    format!(
        "[[client]]\nname = \"tv\"\nmatch = [{}]\n[[anomaly_mute]]\nname = \"m\"\ndevices = [{devices}]\nkinds = [\"nxdomain_storm\"]\n",
        keys.join(",")
    )
}

/// REQ: UPS-013, CLU-006 — checking the upstreams a group names, as members and as backups. A
/// forwarded domain is such a group, with an upstream for each of its servers.
#[test]
fn ups_013_checking_a_groups_upstreams_grows_with_their_number() {
    in_proportion(2_000, |n| {
        let mut text = String::new();
        for i in 0..n {
            let _ = writeln!(
                text,
                "[[upstream]]\nname = \"u{i:06}\"\nurl = \"udp://192.0.2.1\""
            );
        }
        let names = |of: std::ops::Range<usize>| {
            of.map(|i| format!("\"u{i:06}\""))
                .collect::<Vec<_>>()
                .join(",")
        };
        let _ = writeln!(
            text,
            "[[upstream_group]]\nname = \"default\"\nmembers = [{}]\nbackup = [{}]",
            names(0..n / 2),
            names(n / 2..n)
        );
        let config = load(&text);
        best_of_three(|| assert!(wayline_config::validate_config(&config).is_ok()))
    });
}

/// REQ: FLT-005 (ADR-220) — checking a group's selectors.
#[test]
fn flt_005_checking_selectors_grows_with_their_number() {
    in_proportion(6_000, |n| {
        let nodes: Vec<String> = (0..n).map(|i| format!("\"site:s{i}\"")).collect();
        let text = format!(
            "[[group]]\nname = \"g\"\nnetworks = [\"10.0.0.0/8\"]\nnodes = [{}]\n",
            nodes.join(",")
        );
        best_of_three(|| drop(load(&text)))
    });
}

/// REQ: OBS-038 (ADR-161) — checking a mute, however often it names one device.
#[test]
fn obs_038_checking_a_mute_grows_with_its_size() {
    in_proportion(500, |n| {
        let text = a_mute(n);
        best_of_three(|| drop(load(&text)))
    });
}

/// REQ: OBS-038 (ADR-161) — turning it into the networks the server matches.
#[test]
fn obs_038_resolving_a_mute_grows_with_its_size() {
    in_proportion(250, |n| {
        let config = load(&a_mute(n));
        best_of_three(|| {
            let mutes = wayline_config::mute::resolve(&config);
            assert_eq!(mutes[0].nets.len(), n);
        })
    });
}
