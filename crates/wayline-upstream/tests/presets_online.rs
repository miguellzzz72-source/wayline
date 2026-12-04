//! T1.6 AC: every preset endpoint resolves example.com (online; nightly; flaky-tolerant).
//!
//! Run: `cargo test -p wayline-upstream --test presets_online -- --ignored --nocapture`
//! Templated presets (NextDNS, Control D custom) need an account and are skipped; IPv6 endpoints
//! are skipped when the host has no IPv6 route. DoQ endpoints are checked like the rest (T7.7).

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use wayline_proto::{NameBuf, rcode, rtype, summarize};
use wayline_upstream::presets::catalog;
use wayline_upstream::{Bootstrap, Host, Question, TlsOptions, Upstream, UpstreamOptions};

const TRIES: usize = 3;

/// Providers whose servers sit in mainland China. How a runner abroad reaches each of their
/// endpoints varies from night to night (a DoT connection closed during the handshake, a timeout),
/// so for these an endpoint that fails is a warning as long as another endpoint of the same provider
/// answers. A provider none of whose endpoints answers still fails, like every other preset.
// REQ: UPS-004
const REGIONAL: &[&str] = &["alidns", "dnspod"];

/// What one endpoint of a preset did: its address and, when it did not answer, why.
type Outcome = (String, Result<(), String>);

/// The failures the test asserts on and the warnings it only prints, for one preset.
// REQ: UPS-004
fn judge(preset: &str, outcomes: &[Outcome]) -> (Vec<String>, Vec<String>) {
    let failed: Vec<String> = outcomes
        .iter()
        .filter_map(|(ep, r)| r.as_ref().err().map(|e| format!("{preset} {ep}: {e}")))
        .collect();
    let any_ok = outcomes.iter().any(|(_, r)| r.is_ok());
    if REGIONAL.contains(&preset) && any_ok {
        (Vec::new(), failed)
    } else {
        (failed, Vec::new())
    }
}

async fn has_ipv6() -> bool {
    let target: SocketAddr = "[2606:4700:4700::1111]:53".parse().unwrap();
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(target)
        )
        .await,
        Ok(Ok(_))
    )
}

/// Asks `up` for `q` up to [`TRIES`] times; the last failure when none of them is an answer.
async fn probe(up: &Upstream, q: &Question) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..TRIES {
        match up.exchange(q, Duration::from_secs(3)).await {
            Ok(resp)
                if summarize(&resp).is_ok_and(|s| s.rcode == rcode::NOERROR && s.answers > 0) =>
            {
                return Ok(());
            }
            Ok(resp) => {
                last = format!("unexpected answer {:?}", summarize(&resp).map(|s| s.rcode));
            }
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Err(last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "online: run nightly or by hand with --ignored"]
async fn ups_004_every_preset_endpoint_resolves_example_com() {
    let v6 = has_ipv6().await;
    println!("IPv6 available: {v6}");
    let q = Question {
        name: NameBuf::from_presentation("example.com").unwrap(),
        qtype: rtype::A,
        qclass: 1,
        dnssec_ok: false,
        checking_disabled: false,
        client_subnet: 0,
    };
    let mut failures = Vec::new();
    let mut tolerated = 0;
    let mut checked = 0;
    for preset in catalog().unwrap() {
        if !preset.params.is_empty() {
            println!(
                "skip  {:<20} (needs an account: {})",
                preset.id,
                preset.params.join(", ")
            );
            continue;
        }
        let bootstrap: Vec<SocketAddr> = {
            let own: Vec<_> = preset
                .endpoint
                .iter()
                .filter_map(|e| wayline_upstream::Endpoint::parse(&e.url).ok())
                .filter_map(|e| e.socket_addr())
                .filter(|a| a.is_ipv4() && a.port() == 53)
                .collect();
            if own.is_empty() {
                vec!["9.9.9.9:53".parse().unwrap()]
            } else {
                own
            }
        };
        let bs = Arc::new(Bootstrap::new(bootstrap));
        let mut outcomes: Vec<Outcome> = Vec::new();
        for (ep, parsed) in preset
            .endpoints(&std::collections::BTreeMap::default())
            .unwrap()
        {
            let Ok(endpoint) = parsed else {
                println!("skip  {:<20} {} (not supported yet)", preset.id, ep.url);
                continue;
            };
            if !v6 && matches!(endpoint.host, Host::Ip(ip) if ip.is_ipv6()) {
                println!("skip  {:<20} {} (no IPv6 route)", preset.id, ep.url);
                continue;
            }
            checked += 1;
            let opts = UpstreamOptions {
                timeout: Duration::from_secs(3),
                tls_server_name: ep.tls_server_name.clone(),
                bootstrap: Some(Arc::clone(&bs)),
                ..UpstreamOptions::default()
            };
            let up = match Upstream::build(1, &preset.id, endpoint, &opts, &TlsOptions::default()) {
                Ok(u) => u,
                Err(e) => {
                    outcomes.push((ep.url.clone(), Err(format!("build: {e}"))));
                    continue;
                }
            };
            let result = probe(&up, &q).await;
            println!(
                "{}  {:<20} {}",
                if result.is_ok() { "ok  " } else { "FAIL" },
                preset.id,
                ep.url
            );
            outcomes.push((ep.url.clone(), result));
        }
        let (hard, soft) = judge(&preset.id, &outcomes);
        failures.extend(hard);
        for warning in soft {
            println!("warn  {warning}");
            tolerated += 1;
        }
    }
    println!(
        "checked {checked} endpoints, {} failed, {tolerated} tolerated",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "preset endpoints failing:\n{}",
        failures.join("\n")
    );
}

// REQ: UPS-004 — the tolerance for providers that sit far from the runner.
#[test]
fn ups_004_a_regional_endpoint_failing_beside_a_working_one_is_a_warning() {
    let outcomes = vec![
        ("udp://119.29.29.29".to_owned(), Ok(())),
        (
            "tls://dot.pub".to_owned(),
            Err("network error: upstream connection closed".to_owned()),
        ),
    ];
    let (hard, soft) = judge("dnspod", &outcomes);
    assert!(hard.is_empty(), "{hard:?}");
    assert_eq!(soft.len(), 1, "{soft:?}");
    assert!(soft[0].starts_with("dnspod tls://dot.pub: "), "{soft:?}");
}

#[test]
fn ups_004_a_regional_provider_with_no_working_endpoint_fails() {
    let outcomes = vec![
        ("udp://223.5.5.5".to_owned(), Err("timed out".to_owned())),
        ("udp://223.6.6.6".to_owned(), Err("timed out".to_owned())),
    ];
    let (hard, soft) = judge("alidns", &outcomes);
    assert_eq!(hard.len(), 2, "{hard:?}");
    assert!(soft.is_empty(), "{soft:?}");
}

#[test]
fn ups_004_any_other_preset_fails_on_one_failing_endpoint() {
    let outcomes = vec![
        ("udp://9.9.9.9".to_owned(), Ok(())),
        (
            "tls://dns.quad9.net".to_owned(),
            Err("timed out".to_owned()),
        ),
    ];
    let (hard, soft) = judge("quad9", &outcomes);
    assert_eq!(
        hard,
        vec!["quad9 tls://dns.quad9.net: timed out".to_owned()]
    );
    assert!(soft.is_empty(), "{soft:?}");
}

#[test]
fn ups_004_a_preset_whose_endpoints_all_answer_has_nothing_to_report() {
    let outcomes = vec![("udp://119.29.29.29".to_owned(), Ok(()))];
    assert_eq!(judge("dnspod", &outcomes), (Vec::new(), Vec::new()));
}

#[test]
fn ups_004_every_regional_id_names_a_preset() {
    let ids: Vec<String> = catalog().unwrap().iter().map(|p| p.id.clone()).collect();
    for id in REGIONAL {
        assert!(ids.iter().any(|i| i == id), "{id} is not a preset");
    }
}
