//! Device names from reverse DNS (REQ: API-015; T48.1, ADR-269): a device with no other name (one
//! given to it, its router's DHCP name, its mDNS name, another node's) is named by the PTR record
//! of its address. Off by default (`[reverse_dns]`); only the addresses its `networks` cover.
//!
//! Never on the DNS path. An address is asked for when something that shows devices (the query
//! log, top lists, a device's page) finds no other name for it; one task answers the requests,
//! paced, each the way a client's PTR query is answered (`Pipeline::lookup_ptr`: local names and
//! zones, the routes, then the upstreams), and keeps the name for its TTL (an hour to a day; an
//! hour when there is none, five minutes after a failure). The name only names: it never
//! identifies a device for its groups or rules, since whoever controls the PTR record chose it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use wayline_config::ReverseDnsConfig;
use tokio::sync::mpsc;

/// Lookups per second.
const RATE: u64 = 20;
/// Addresses waiting for a lookup.
const QUEUE: usize = 4096;
/// Addresses remembered.
const MAX_ENTRIES: usize = 10_000;
/// How long a name (or its absence) is kept, whatever the TTL says.
const MIN_KEEP: Duration = Duration::from_hours(1);
const MAX_KEEP: Duration = Duration::from_hours(24);
/// How long after a failed lookup the address is asked again.
const RETRY: Duration = Duration::from_secs(300);

#[derive(Debug)]
struct Entry {
    name: Option<String>,
    until: Instant,
    /// Waiting for a lookup (asked once until it's answered).
    asked: bool,
}

/// The names, and the queue of addresses to look up.
#[derive(Debug)]
pub(crate) struct ReverseNames {
    table: Mutex<HashMap<IpAddr, Entry>>,
    wanted: mpsc::Sender<IpAddr>,
    rx: Mutex<Option<mpsc::Receiver<IpAddr>>>,
}

impl Default for ReverseNames {
    fn default() -> Self {
        let (wanted, rx) = mpsc::channel(QUEUE);
        Self {
            table: Mutex::default(),
            wanted,
            rx: Mutex::new(Some(rx)),
        }
    }
}

impl ReverseNames {
    /// The reverse-DNS name of `ip` when `cfg` covers it. Unknown or expired, it's asked for
    /// (once), and an expired name is still shown until the new answer arrives.
    pub(crate) fn name(&self, ip: IpAddr, cfg: &ReverseDnsConfig) -> Option<String> {
        if !cfg.covers(ip) {
            return None;
        }
        let now = Instant::now();
        let mut t = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = t.get_mut(&ip) {
            if e.until <= now && !e.asked {
                e.asked = self.wanted.try_send(ip).is_ok();
            }
            return e.name.clone();
        }
        if t.len() >= MAX_ENTRIES {
            t.retain(|_, e| e.asked || e.until > now);
            if t.len() >= MAX_ENTRIES {
                return None;
            }
        }
        if self.wanted.try_send(ip).is_ok() {
            t.insert(
                ip,
                Entry {
                    name: None,
                    until: now,
                    asked: true,
                },
            );
        }
        None
    }

    /// Records a lookup's result: `Some((name, ttl))` for an answer (with or without a name),
    /// `None` for a failure, which keeps the last name and asks again after [`RETRY`].
    pub(crate) fn store(&self, ip: IpAddr, result: Option<(Option<String>, u32)>) {
        let now = Instant::now();
        let mut t = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let e = t.entry(ip).or_insert(Entry {
            name: None,
            until: now,
            asked: false,
        });
        e.asked = false;
        match result {
            Some((name, ttl)) => {
                e.name = name;
                e.until = now + Duration::from_secs(u64::from(ttl)).clamp(MIN_KEEP, MAX_KEEP);
            }
            None => e.until = now + RETRY,
        }
    }

    fn forget(&self, ip: IpAddr) {
        self.table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ip);
    }

    fn clear(&self) {
        self.table
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// The lookup task: answers the requests, at most [`RATE`] a second, while `[reverse_dns]` is
/// on (it can be turned on and off without a restart).
pub(crate) async fn run(
    sources: Arc<crate::http::Sources>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let names = &sources.pipeline.reverse_names;
    let Some(mut rx) = names
        .rx
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let mut tick = tokio::time::interval(Duration::from_millis(1000 / RATE));
    loop {
        let ip = tokio::select! {
            _ = stop.changed() => return,
            ip = rx.recv() => match ip {
                Some(ip) => ip,
                None => return,
            },
        };
        let cfg = sources.config.load();
        if !cfg.reverse_dns.covers(ip) {
            // Turned off, or the networks changed since it was asked for.
            if cfg.reverse_dns.enabled {
                names.forget(ip);
            } else {
                names.clear();
            }
            continue;
        }
        drop(cfg);
        tick.tick().await;
        let result = sources.pipeline.lookup_ptr(ip).await;
        names.store(ip, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(networks: &[&str]) -> ReverseDnsConfig {
        ReverseDnsConfig {
            enabled: true,
            networks: networks
                .iter()
                .map(|n| wayline_config::Cidr::parse(n).unwrap())
                .collect(),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// REQ: API-015 — off, or outside `networks`, an address is neither named nor asked for;
    /// empty `networks` covers every address, IPv6 too.
    #[test]
    fn api_015_only_covered_addresses_are_asked_for() {
        let n = ReverseNames::default();
        let mut rx = n.rx.lock().unwrap().take().unwrap();
        assert_eq!(n.name(ip("10.0.0.5"), &ReverseDnsConfig::default()), None);
        assert_eq!(n.name(ip("192.168.1.5"), &on(&["10.0.0.0/8"])), None);
        assert!(rx.try_recv().is_err(), "nothing asked for");
        assert_eq!(n.name(ip("10.1.2.3"), &on(&["10.0.0.0/8"])), None);
        assert_eq!(n.name(ip("fd00::5"), &on(&[])), None);
        assert_eq!(rx.try_recv().ok(), Some(ip("10.1.2.3")));
        assert_eq!(rx.try_recv().ok(), Some(ip("fd00::5")));
    }

    /// REQ: API-015 — an address is asked for once until its answer arrives; the name is then
    /// shown, kept at least an hour, and a failure keeps the last name.
    #[test]
    fn api_015_asked_once_then_named() {
        let n = ReverseNames::default();
        let mut rx = n.rx.lock().unwrap().take().unwrap();
        let cfg = on(&[]);
        let a = ip("10.0.0.7");
        assert_eq!(n.name(a, &cfg), None);
        assert_eq!(n.name(a, &cfg), None);
        assert_eq!(rx.try_recv().ok(), Some(a));
        assert!(rx.try_recv().is_err(), "asked once");
        n.store(a, Some((Some("pc7.corp.example".into()), 60)));
        assert_eq!(n.name(a, &cfg).as_deref(), Some("pc7.corp.example"));
        assert!(rx.try_recv().is_err(), "60 s is kept for an hour");
        n.store(a, None);
        assert_eq!(n.name(a, &cfg).as_deref(), Some("pc7.corp.example"));
        // Turned off: nothing is shown.
        assert_eq!(n.name(a, &ReverseDnsConfig::default()), None);
    }
}
