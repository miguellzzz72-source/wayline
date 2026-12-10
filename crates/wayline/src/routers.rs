//! Router integrations (REQ: API-010 naming sources, M8 "router integrations"; T8.2): device
//! names and addresses read from the router's DHCP, so devices show up by name without
//! Wayline running DHCP itself.
//! - **UniFi** (UniFi OS consoles: UDM, UCG, Cloud Key Gen2+; and the classic Network
//!   application): the active clients (`stat/sta`), then the offline clients it still knows
//!   (v2 `clients/history`, `rest/user`), named by their UniFi alias, else their host name.
//!   An API key (`X-API-KEY`), or a local username and password.
//! - **OPNsense**: the DHCP leases (Dnsmasq, Kea, or ISC, whichever the box runs), with an
//!   API key and secret.
//! - **MikroTik** (RouterOS v7, ADR-224): the DHCP server's leases over the REST API
//!   (`/rest/ip/dhcp-server/lease`), with a (read-only) RouterOS user. The bound leases are the
//!   connected devices; a static lease that isn't bound now is an offline one, named by its
//!   comment, else the host name the device last sent.
//! - **FRITZ!Box**: the TR-064 Hosts entries in `client_subnets`. Signed in (a user and its
//!   password, HTTP Digest; ADR-208), the whole host list at once; without a sign-in (config
//!   file only), one request a host. Read by full cluster members, not resolver pods.
//!
//! Polled every `interval_secs`; the result replaces that router's part of the lease view
//! the naming falls back to (after configured device names and Wayline's own DHCP).
//! Never on the DNS path; a router that's down keeps its last answer and is logged.

mod fritzbox;
mod lease_file;
mod lease_reader;

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use serde_json::Value;
use wayline_config::{RouterConfig, RouterKind};
use tracing::{debug, info, warn};

use crate::devices::{Lease, Leases};
use fritzbox::Failed;

/// How often the routers in effect are compared with the ones last read (ADR-181).
const CHANGE_CHECK: Duration = Duration::from_secs(5);

/// Most bytes one answer may have.
const MAX_ANSWER: u64 = 16 << 20;

/// What a router reported, one entry per device.
pub(crate) type Seen = Vec<Device>;

/// One device a router reported: (MAC, IPv4 address, name).
pub(crate) type Device = (String, Ipv4Addr, Option<String>);

pub(crate) mod pushed;
pub(crate) use lease_reader::{LeaseFileStatus, run as run_lease_files};
pub(crate) use pushed::{PushedLeases, Refused, check as check_push};

/// REQ: T8.2, FLT-006 (ADR-248) — a pushed set as [`rebuild`] reads it: its part, and whether it
/// went stale (not pushed again within [`STALE_AFTER_S`]: it still names, it identifies nothing).
#[derive(Debug)]
pub(crate) struct PushedPart {
    polled: Polled,
    stale: bool,
}

/// What [`fold_pushed`] last folded: the sets' generation and the sources `[clients]
/// dhcp_push_sources` listed.
struct PushedSeen {
    generation: u64,
    trusted: Vec<String>,
}

impl PushedSeen {
    fn new() -> Self {
        Self {
            generation: u64::MAX,
            trusted: Vec::new(),
        }
    }
}

/// REQ: T8.2, FLT-006 (ADR-248) — the pushed sets as parts of the view. A source listed in `[clients]
/// dhcp_push_sources` gives connected rows (names, and MACs that may identify a device); any other
/// source's rows are carried as a router's offline clients: they name an address no connected row
/// names, they are not "seen", they take part in no MAC rule and withhold nothing, and their MAC is
/// dropped. A lease that has ended at `now` is left out.
///
/// REQ: FLT-006 (ADR-267) — a set read from a lease file on this host (`file:<name>`) is not listed
/// anywhere: it carries its own decision (`identify` asked for, and a file that is trusted), which
/// the reader stored with it.
fn pushed_parts(
    snapshot: &[pushed::Snapshot],
    trusted: &[String],
    now: std::time::Instant,
) -> HashMap<String, PushedPart> {
    snapshot
        .iter()
        .map(|set| {
            let (source, rows, stale) = (&set.source, &set.rows, &set.stale);
            let live = rows.iter().filter(|r| r.until.is_none_or(|u| u > now));
            let identifies = set
                .identify
                .unwrap_or_else(|| trusted.iter().any(|t| t == source));
            let polled = if identifies {
                Polled::now(live.map(|r| r.device.clone()).collect())
            } else {
                Polled {
                    now: Seen::new(),
                    offline: live
                        .filter(|r| r.device.2.is_some())
                        .map(|r| (String::new(), r.device.1, r.device.2.clone()))
                        .collect(),
                    not_current: HashSet::new(),
                }
            };
            (
                source.clone(),
                PushedPart {
                    polled,
                    stale: *stale,
                },
            )
        })
        .collect()
}

/// REQ: T8.2 (issue 150), FLT-006 (ADR-248) — the pushed sets, when they or the listed sources
/// changed since `seen`; `None` when nothing did. Under the lock it only brings the sets up to date
/// and shares their rows (no copy); the parts are made outside it.
fn fold_pushed(
    sources: &crate::http::Sources,
    seen: &mut PushedSeen,
) -> Option<HashMap<String, PushedPart>> {
    let now = std::time::Instant::now();
    let trusted = sources.config.load().clients.dhcp_push_sources.clone();
    let snapshot = {
        let mut p = sources
            .pipeline
            .pushed_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        p.tick(now);
        if p.generation == seen.generation && trusted == seen.trusted {
            return None;
        }
        seen.generation = p.generation;
        p.snapshot()
    };
    let parts = pushed_parts(&snapshot, &trusted, now);
    seen.trusted = trusted;
    Some(parts)
}

/// [`rebuild`], and tells the pushed sets which addresses of the view are theirs (the cluster
/// exchange keeps the routers' rows ahead of those).
fn rebuild_view(
    sources: &crate::http::Sources,
    parts: &HashMap<String, Polled>,
    pushed: &HashMap<String, PushedPart>,
    view: &ArcSwap<Leases>,
    stale: &HashSet<String>,
) {
    let won = rebuild(parts, pushed, view, stale);
    sources
        .pipeline
        .pushed_leases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_won(won);
}

/// REQ: T8.2 (ADR-166) — most offline clients one UniFi poll keeps (most recently seen first),
/// whatever `offline_days` says: they ride in every node's answer to `devices.names` (about
/// 130 bytes each, against the cluster channel's 1 MiB frame) and sit in memory on every node.
pub(crate) const OFFLINE_MAX: usize = 1024;

/// What one poll of a router found: the devices it reports now, and (UniFi, MikroTik) the offline clients
/// it remembers, kept apart because only the first are "seen" (ADR-166).
#[derive(Debug)]
pub(crate) struct Polled {
    pub(crate) now: Seen,
    pub(crate) offline: Seen,
    /// REQ: FLT-006 (ADR-183) — UniFi: the MACs of connected clients whose address isn't
    /// `ip` (UniFi gave `last_ip` or `fixed_ip`): the client is connected, but where it is now
    /// isn't known, so that address can't identify a device. MikroTik (ADR-224): the MACs of bound
    /// leases reported without their `active-address` or `active-mac-address`. Empty for other
    /// routers.
    pub(crate) not_current: HashSet<String>,
}

impl Polled {
    /// A router that only reports what it has now (OPNsense).
    fn now(now: Seen) -> Self {
        Self {
            now,
            offline: Seen::new(),
            not_current: HashSet::new(),
        }
    }
}

/// REQ: FLT-006 (ADR-183) — a router that hasn't answered for more than this many seconds
/// (on the node's monotonic clock) has its bindings marked `unsure`: its last answer may no
/// longer say who holds an address.
pub(crate) const STALE_AFTER_S: u64 = 900;

/// REQ: FLT-006 (ADR-183) — the longest a router that feeds identification waits between reads,
/// in seconds: 10 minutes, so what an answer says is never more than about that old when the next
/// one replaces it (silence alone doesn't bound the age of an answer from a router read once an
/// hour), and a read that fails (asked again every 15 s, or after the backoff of a FRITZ!Box or a
/// MikroTik router: [`read_in_round`]) has the rest of the 15 minutes of
/// [`STALE_AFTER_S`] to succeed before the router counts as silent and every address it gave is
/// withheld on this node and on the members.
pub(crate) const IDENTIFY_POLL_MAX_S: u32 = 600;

/// REQ: FLT-006 (ADR-183) — how long to wait before reading the routers again: `interval` (the
/// shortest `interval_secs`, at least 30), or 15 s while one is failing, and, while the routers
/// feed identification (`identifies`: a device is named by its MAC and `router_macs` is on), at
/// most [`IDENTIFY_POLL_MAX_S`].
pub(crate) fn next_poll_secs(failing: bool, interval: u32, identifies: bool) -> u32 {
    let base = if failing { interval.min(15) } else { interval };
    if identifies {
        base.min(IDENTIFY_POLL_MAX_S)
    } else {
        base
    }
}

/// REQ: T8.2, FLT-006 (ADR-207, ADR-224) — the kinds that keep their own `interval_secs` and come
/// last in a round ([`read_in_round`], [`round_order`]): a FRITZ!Box (one request per host) and a
/// MikroTik router (every read sends the password, and RouterOS logs each one it refuses). UniFi
/// and OPNsense are read in every round.
fn own_schedule(kind: RouterKind) -> bool {
    matches!(kind, RouterKind::Fritzbox | RouterKind::Mikrotik)
}

/// REQ: T8.2, FLT-006 (ADR-207) — whether a router is read in this round. The rounds come every
/// `interval` (the shortest `interval_secs`), or every 15 s while a router is failing, and a UniFi
/// console or an OPNsense box is read in every round, as before. A FRITZ!Box answers one request
/// per host (signed in, ADR-208, the whole list at once, on the same schedule), and every read of a
/// MikroTik router sends the password (ADR-224), so they keep their
/// own `interval_secs` (at most [`IDENTIFY_POLL_MAX_S`] while the routers feed identification, as
/// [`next_poll_secs`] has it): one is read when it hasn't been read
/// on this node yet (`last_read`: the monotonic second its last read started), or when the next
/// round, `pace` seconds away, would come after it is due. So another router's failure or shorter
/// interval doesn't make it read more often, and it is never read later than its own interval
/// allows (plus the time a round takes). A box whose last read failed is due again: in every round
/// (every 15 s) while no read since its last answer failed in the host entries (its reads failed
/// before them, at the description or the count); after [`entry_backoff_secs`] (at most its own
/// interval, except after a failed sign-in: ADR-208) once `backoff.failures` reads since its last
/// answer failed in them, each of which was a full read. A MikroTik router whose reads fail backs
/// off the same way (ADR-224): every read sends the password, so one the router answered with
/// anything but its leases counts as a failed sign-in.
pub(crate) fn read_in_round(
    r: &RouterConfig,
    failing: bool,
    backoff: Backoff,
    last_read: Option<u64>,
    now: u64,
    pace: u32,
    identifies: bool,
) -> bool {
    if !own_schedule(r.kind) || (failing && backoff.failures == 0) {
        return true;
    }
    let Some(last) = last_read else {
        return true;
    };
    let own = u64::from(next_poll_secs(false, r.interval_secs.max(30), identifies));
    let due = if failing {
        let wait = entry_backoff_secs(backoff.failures);
        // REQ: T8.2, FLT-006 (ADR-208) — after a failed sign-in, the whole wait whatever the box's
        // own interval: a wrong password is retried after 15, 30, 60 and 120 s, then every 240 s.
        if backoff.sign_in { wait } else { wait.min(own) }
    } else {
        own
    };
    now.saturating_add(u64::from(pace)) > last.saturating_add(due)
}

/// REQ: T8.2, FLT-006 (ADR-207, ADR-208) — a FRITZ!Box's backoff: how many reads since its last
/// answer failed in its host entries (each a full read; signed in, the host list, or anything after
/// the box was sent the credentials), and whether the last of them failed at the sign-in (then the
/// wait isn't cut to the box's own interval: [`read_in_round`]). A MikroTik router's, alike
/// (ADR-224: every read of it fails "in the entries", and at the sign-in once the router answered).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Backoff {
    pub(crate) failures: u32,
    pub(crate) sign_in: bool,
}

/// REQ: T8.2, FLT-006 (ADR-183, ADR-207, ADR-224) — how long a FRITZ!Box (or a MikroTik router)
/// waits before it is asked again
/// once `failures` reads since its last answer have failed in its host entries: 15, 30, 60, 120,
/// then 240 seconds, until a read succeeds. A box read every 600 s while it identifies devices gets five tries (the read that
/// failed, then four) before its last answer is 900 s old ([`STALE_AFTER_S`]).
pub(crate) fn entry_backoff_secs(failures: u32) -> u64 {
    15 << failures.saturating_sub(1).min(4)
}

/// REQ: T8.2, FLT-006 (ADR-207, ADR-224) — the order of a round: the other routers, in the file's
/// order; then the FRITZ!Boxes and MikroTik routers ([`own_schedule`]) whose last read failed; then
/// the other ones. When one of them that
/// isn't failing decides whether to wait ([`read_in_round`]), every router whose read could still
/// lengthen the next wait (one that recovers) has been read in this round: a router after it can
/// only start failing, which shortens the wait. So it is never read later than its interval allows.
pub(crate) fn round_order<'a>(
    routers: &'a [RouterConfig],
    failing: &HashMap<String, bool>,
) -> Vec<&'a RouterConfig> {
    let failed = |r: &RouterConfig| failing.get(r.name.as_str()).copied().unwrap_or(false);
    let mut order: Vec<&RouterConfig> = routers.iter().filter(|r| !own_schedule(r.kind)).collect();
    let own = || routers.iter().filter(|r| own_schedule(r.kind));
    order.extend(own().filter(|r| failed(r)));
    order.extend(own().filter(|r| !failed(r)));
    order
}

/// REQ: FLT-006 (ADR-183) — whether this node's routers feed identification now: a device is
/// named by its MAC and `[clients] router_macs` is on.
fn feeds_identification(sources: &crate::http::Sources) -> bool {
    let state = sources.pipeline.current();
    state.policy.clients.router_macs() && state.policy.clients.uses_macs()
}

/// REQ: FLT-006 (ADR-183) — the routers silent for more than [`STALE_AFTER_S`] seconds at `now`,
/// given when each last answered (both on the monotonic clock, in seconds). Saturating: a
/// `last` after `now` is not stale, and never panics.
pub(crate) fn stale_routers(last_ok: &HashMap<String, u64>, now: u64) -> HashSet<String> {
    last_ok
        .iter()
        .filter(|(_, last)| now.saturating_sub(**last) > STALE_AFTER_S)
        .map(|(name, _)| name.clone())
        .collect()
}

fn secret(path: Option<&wayline_config::SafeString>) -> Result<Option<String>, String> {
    path.map(|p| {
        std::fs::read_to_string(p.as_str())
            .map(|s| s.trim().to_owned())
            .map_err(|e| {
                // REQ: T8.2 (ADR-181) — after a restore elsewhere or a failover the key isn't
                // on this node: say so, and what puts it back for either kind of router.
                if e.kind() == std::io::ErrorKind::NotFound {
                    format!(
                        "{}: the key file isn't on this node (put the file there; for a router made in the UI, enter the key again on the node that takes configuration changes)",
                        p.as_str()
                    )
                } else {
                    format!("{}: {e}", p.as_str())
                }
            })
    })
    .transpose()
}

/// REQ: API-002, T8.2 (ADR-181) — the routers this node holds back (a key file it won't send for
/// them), by name, with why: each is logged when it is first held or its reason changes, not at
/// every round. Returns the ones to log.
fn held_now(
    held: &mut HashMap<String, String>,
    now: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let fresh: Vec<(String, String)> = now
        .iter()
        .filter(|(n, why)| held.get(n) != Some(why))
        .cloned()
        .collect();
    *held = now.into_iter().collect();
    fresh
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(
                    T[usize::try_from((n >> (18 - 6 * i)) & 63).unwrap_or(0)],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// One HTTP exchange; the JSON body and the response headers.
async fn call(
    client: &wayline_filter::fetch::Client,
    req: http::Request<Vec<u8>>,
) -> Result<(http::StatusCode, http::HeaderMap, Value), String> {
    let url = req.uri().to_string();
    let resp = tokio::time::timeout(Duration::from_secs(15), client.request(req, MAX_ANSWER))
        .await
        .map_err(|_| format!("{url}: timed out"))?
        .map_err(|e| format!("{url}: {}", e.message))?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body();
    let v = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Ok((status, headers, v))
}

/// The `name=value` pairs of every `Set-Cookie`.
fn cookies(h: &http::HeaderMap) -> String {
    h.get_all(http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|c| c.split(';').next())
        .collect::<Vec<_>>()
        .join("; ")
}

/// The client objects of a UniFi answer: `data` in the classic API, a bare array in v2.
fn unifi_rows(v: &Value) -> &[Value] {
    v.get("data")
        .and_then(Value::as_array)
        .or_else(|| v.as_array())
        .map_or(&[], Vec::as_slice)
}

/// One UniFi client object: its MAC, IPv4 address (current, else last, else reserved), and
/// name (the UniFi alias, else the host name).
fn unifi_client(c: &Value) -> Option<Device> {
    let mac = c.get("mac")?.as_str()?.to_ascii_lowercase();
    // A `fixed_ip` counts only while the reservation is on (`use_fixedip`); UniFi keeps the
    // field after it's turned off.
    let fixed = c
        .get("use_fixedip")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ip: Ipv4Addr = ["ip", "last_ip", "fixed_ip"]
        .iter()
        .filter(|k| **k != "fixed_ip" || fixed)
        .filter_map(|k| c.get(*k).and_then(Value::as_str))
        .find_map(|s| s.parse().ok())?;
    let name = ["name", "hostname"]
        .iter()
        .filter_map(|k| c.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned);
    Some((mac, ip, name))
}

/// UniFi clients in a `stat/sta` (or `rest/user`) answer.
pub(crate) fn unifi_clients(v: &Value) -> Seen {
    unifi_rows(v).iter().filter_map(unifi_client).collect()
}

/// UniFi's known clients that aren't connected now (v2 `clients/history`, `rest/user`): only
/// those with a name, the most recently seen first, at most [`OFFLINE_MAX`]. REQ: T8.2
/// (ADR-166): a row last seen before `not_before` (Unix seconds) is dropped; one with no date
/// can't be judged and stays (the cap bounds those).
pub(crate) fn unifi_known(v: &Value, not_before: u64) -> Seen {
    let mut rows: Vec<(u64, Device)> = unifi_rows(v)
        .iter()
        .filter_map(|c| {
            let seen = c.get("last_seen").and_then(Value::as_u64);
            if seen.is_some_and(|t| t < not_before) {
                return None;
            }
            let client = unifi_client(c)?;
            client.2.is_some().then_some((seen.unwrap_or(0), client))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    rows.truncate(OFFLINE_MAX);
    rows.into_iter().map(|(_, c)| c).collect()
}

/// REQ: T8.2 — the connected clients, then the known ones the router has names for (UniFi,
/// MikroTik), so an offline
/// device's queries still show its name. A connected client keeps its address; a known one
/// only names it when it has none, and adds a device only for an address no one else holds
/// (an offline device's last address may since have gone to another one), and for at most
/// [`OFFLINE_MAX`] devices.
pub(crate) fn merge_known(mut active: Seen, known: Seen) -> Seen {
    let mut macs: HashMap<String, usize> = active
        .iter()
        .enumerate()
        .map(|(i, c)| (c.0.clone(), i))
        .collect();
    let mut ips: std::collections::HashSet<Ipv4Addr> = active.iter().map(|c| c.1).collect();
    let mut added = 0;
    for (mac, ip, name) in known {
        if let Some(&i) = macs.get(&mac) {
            if let Some(c) = active.get_mut(i)
                && c.2.is_none()
            {
                c.2 = name;
            }
            continue;
        }
        if added >= OFFLINE_MAX || !ips.insert(ip) {
            continue;
        }
        macs.insert(mac.clone(), active.len());
        active.push((mac, ip, name));
        added += 1;
    }
    active
}

/// REQ: T8.2 (ADR-166) — [`merge_known`], with the offline devices it appended (after the
/// connected ones, which keep their order) set apart.
pub(crate) fn split_known(active: Seen, known: Seen) -> Polled {
    let connected = active.len();
    let mut now = merge_known(active, known);
    let offline = now.split_off(connected);
    Polled {
        now,
        offline,
        not_current: HashSet::new(),
    }
}

/// REQ: FLT-006 (ADR-183) — the MACs (lower case) of the clients in a `stat/sta` answer that have
/// no current IPv4 address: a row with a `mac` whose `ip` is missing or isn't an IPv4 address.
/// [`unifi_client`] still gives such a client the address from `last_ip` (or a reservation), which
/// is where it was, not necessarily where it is, so it can name that address but not identify
/// a device there.
pub(crate) fn unifi_not_current(v: &Value) -> HashSet<String> {
    unifi_rows(v)
        .iter()
        .filter_map(|c| {
            let mac = c.get("mac")?.as_str()?.to_ascii_lowercase();
            let current = c
                .get("ip")
                .and_then(Value::as_str)
                .is_some_and(|s| s.parse::<Ipv4Addr>().is_ok());
            (!current).then_some(mac)
        })
        .collect()
}

/// OPNsense leases in a search answer (Dnsmasq, Kea, or ISC field names).
pub(crate) fn opnsense_leases(v: &Value) -> Seen {
    let Some(rows) = v.get("rows").and_then(Value::as_array) else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|r| {
            let ip: Ipv4Addr = r.get("address")?.as_str()?.parse().ok()?;
            let mac = r
                .get("mac")
                .or_else(|| r.get("hwaddr"))?
                .as_str()?
                .to_ascii_lowercase();
            let name = ["hostname", "client_hostname", "descr"]
                .iter()
                .filter_map(|k| r.get(*k).and_then(Value::as_str))
                .map(str::trim)
                .find(|s| !s.is_empty() && *s != "*")
                .map(str::to_owned);
            Some((mac, ip, name))
        })
        .collect()
}

/// `s` as one path segment: every byte but the unreserved ones (letters, digits, `-._~`)
/// percent-encoded.
fn path_segment(s: &str) -> String {
    s.bytes().fold(String::new(), |mut out, b| {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
        out
    })
}

/// How to reach a UniFi Network API once signed in: the path prefix (`/proxy/network` on
/// UniFi OS consoles) and the header that authenticates (`x-api-key`, or the login cookie).
struct UnifiSession<'a> {
    base: &'a str,
    site: &'a str,
    prefix: &'static str,
    auth: (&'static str, String),
    /// `offline_days` of the router's settings (0: connected clients only).
    offline_days: u32,
}

impl UnifiSession<'_> {
    /// `GET` one path under the site; the JSON answer, or why not.
    async fn get(
        &self,
        client: &wayline_filter::fetch::Client,
        path: &str,
    ) -> Result<Value, String> {
        // REQ: T8.2 (ADR-181) — security F6: the site goes into the path template only, as one
        // percent-encoded segment, never into the address.
        let url = format!(
            "{}{}{}",
            self.base,
            self.prefix,
            path.replace("{site}", &path_segment(self.site))
        );
        let req = http::Request::get(url.as_str())
            .header(self.auth.0, self.auth.1.as_str())
            .header("accept", "application/json")
            .body(Vec::new())
            .map_err(|e| e.to_string())?;
        let (status, _, v) = call(client, req).await?;
        if status.is_success() {
            Ok(v)
        } else {
            Err(format!("{url}: HTTP {status}"))
        }
    }

    /// The connected clients (`stat/sta`), then the known clients that are offline and were seen
    /// within `offline_days`, so their names still show (none when it's 0). The known clients
    /// are best effort: a console that can't list them (an older Network application has no v2
    /// API) gives just the connected ones.
    async fn clients(&self, client: &wayline_filter::fetch::Client) -> Result<Polled, String> {
        let sta = self.get(client, "/api/s/{site}/stat/sta").await?;
        let active = unifi_clients(&sta);
        // REQ: FLT-006 (ADR-183) — which of them have no current address.
        let not_current = unifi_not_current(&sta);
        if self.offline_days == 0 {
            return Ok(Polled {
                not_current,
                ..Polled::now(active)
            });
        }
        // REQ: T8.2 (ADR-166) — the window goes to the console (it filters the history before
        // answering) and is applied to every row that has a date.
        let days = u64::from(self.offline_days);
        let not_before = crate::pipeline::unix_now().saturating_sub(days * 86_400);
        let mut known = Seen::new();
        for path in [
            // The clients the console remembers within the window, with their last address
            // (Network 7+).
            format!(
                "/v2/api/site/{{site}}/clients/history?onlyNonBlocked=true&includeUnifiDevices=false&withinHours={}",
                days * 24
            ),
            // The configured clients: aliases and fixed addresses.
            "/api/s/{site}/rest/user".to_owned(),
        ] {
            match self.get(client, &path).await {
                Ok(v) => known.extend(unifi_known(&v, not_before)),
                Err(e) => debug!(error = %e, "router integration: UniFi known clients"),
            }
        }
        Ok(Polled {
            not_current,
            ..split_known(active, known)
        })
    }
}

/// One poll of a UniFi console or Network application.
async fn poll_unifi(
    client: &wayline_filter::fetch::Client,
    c: &RouterConfig,
) -> Result<Polled, String> {
    let base = c.url.trim_end_matches('/');
    let site = c.site.as_deref().unwrap_or("default");
    if let Some(key) = secret(c.api_key_file.as_ref())? {
        let s = UnifiSession {
            base,
            site,
            prefix: "/proxy/network",
            auth: ("x-api-key", key),
            offline_days: c.offline_days,
        };
        return s.clients(client).await;
    }
    let user = c
        .username
        .as_deref()
        .ok_or("set api_key_file, or username and password_file")?;
    let pass = secret(c.password_file.as_ref())?.ok_or("set password_file")?;
    let body =
        serde_json::json!({"username": user, "password": pass, "remember": false}).to_string();
    // UniFi OS consoles first, then the classic Network application.
    for (login, prefix) in [("/api/auth/login", "/proxy/network"), ("/api/login", "")] {
        let req = http::Request::post(format!("{base}{login}"))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(body.clone().into_bytes())
            .map_err(|e| e.to_string())?;
        let (status, headers, _) = call(client, req).await?;
        if status == http::StatusCode::NOT_FOUND {
            continue;
        }
        if !status.is_success() {
            return Err(format!(
                "{base}{login}: HTTP {status} (check the username and password)"
            ));
        }
        let s = UnifiSession {
            base,
            site,
            prefix,
            auth: ("cookie", cookies(&headers)),
            offline_days: c.offline_days,
        };
        return s.clients(client).await;
    }
    Err(format!(
        "{base}: neither a UniFi OS console nor a Network application"
    ))
}

/// One poll of an OPNsense box.
async fn poll_opnsense(
    client: &wayline_filter::fetch::Client,
    c: &RouterConfig,
) -> Result<Polled, String> {
    let base = c.url.trim_end_matches('/');
    let key = secret(c.api_key_file.as_ref())?.ok_or("set api_key_file")?;
    let sec = secret(c.api_secret_file.as_ref())?.ok_or("set api_secret_file")?;
    let auth = format!("Basic {}", base64(format!("{key}:{sec}").as_bytes()));
    let mut last = String::new();
    for path in [
        "/api/dnsmasq/leases/search",
        "/api/kea/leases4/search",
        "/api/dhcpv4/leases/searchLease",
    ] {
        let req = http::Request::get(format!("{base}{path}"))
            .header("authorization", auth.as_str())
            .header("accept", "application/json")
            .body(Vec::new())
            .map_err(|e| e.to_string())?;
        let (status, _, v) = call(client, req).await?;
        if status.is_success() && v.get("rows").is_some() {
            return Ok(Polled::now(opnsense_leases(&v)));
        }
        if status == http::StatusCode::UNAUTHORIZED || status == http::StatusCode::FORBIDDEN {
            return Err(format!(
                "{base}: HTTP {status} (check the API key and its privileges)"
            ));
        }
        last = format!("{base}{path}: HTTP {status}");
    }
    Err(format!("no DHCP lease API answered ({last})"))
}

/// A RouterOS duration (`1w2d3h4m5s`, with `ms` parts ignored; or the older `hh:mm:ss`) in
/// seconds; `None` for `never` or anything else.
pub(crate) fn routeros_secs(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.contains(':') {
        let mut total = 0_u64;
        for part in s.split(':') {
            total = total
                .checked_mul(60)?
                .checked_add(part.parse::<u64>().ok()?)?;
        }
        return Some(total);
    }
    let (mut total, mut n, mut any) = (0_u64, None::<u64>, false);
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(d) = c.to_digit(10) {
            n = Some(n.unwrap_or(0).checked_mul(10)?.checked_add(u64::from(d))?);
            continue;
        }
        let v = n.take()?;
        let unit = match c {
            'w' => 604_800,
            'd' => 86_400,
            'h' => 3_600,
            's' => 1,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0
            }
            'm' => 60,
            _ => return None,
        };
        total = total.checked_add(v.checked_mul(unit)?)?;
        any = true;
    }
    (any && n.is_none()).then_some(total)
}

/// REQ: T8.2, FLT-006 (ADR-224) — the most bytes of a MikroTik lease answer, as of a FRITZ!Box's
/// host list (a lease row with every field `.proplist` asks for is about 320 bytes).
const MIKROTIK_ANSWER_MAX: u64 = 4 << 20;
/// The most lease rows, of any status, one answer may have: the next fails the read before it is
/// built (they are counted while they are parsed).
const MIKROTIK_ROWS_MAX: usize = 4_096;
/// The most bound leases one read takes, ADR-207's budget for a FRITZ!Box's hosts: the rows ride
/// in every full member's answer to `devices.names`, against the cluster channel's 1 MiB frame.
/// More fails the read.
const MIKROTIK_BOUND_MAX: usize = 1_024;
/// The longest name kept, a DNS name's (as a FRITZ!Box's host names): a longer comment line falls
/// back to the host name, a longer host name to no name.
const MIKROTIK_NAME_MAX: usize = 253;

/// REQ: T8.2, FLT-006 (ADR-224) — one row of a lease answer: the fields `.proplist` asks for, as
/// text ([`lenient`]: RouterOS sends every value as a string, and another kind of value affects only
/// its own row). Any other field is skipped unread.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub(crate) struct LeaseRow {
    #[serde(deserialize_with = "lenient")]
    address: Option<String>,
    #[serde(deserialize_with = "lenient")]
    active_address: Option<String>,
    #[serde(deserialize_with = "lenient")]
    mac_address: Option<String>,
    #[serde(deserialize_with = "lenient")]
    active_mac_address: Option<String>,
    #[serde(deserialize_with = "lenient")]
    host_name: Option<String>,
    #[serde(deserialize_with = "lenient")]
    comment: Option<String>,
    #[serde(deserialize_with = "lenient")]
    status: Option<String>,
    #[serde(deserialize_with = "lenient")]
    dynamic: Option<String>,
    #[serde(deserialize_with = "lenient")]
    disabled: Option<String>,
    #[serde(deserialize_with = "lenient")]
    last_seen: Option<String>,
}

/// REQ: T8.2, FLT-006 (ADR-224) — one field of a lease row as text: a string as it is, a boolean or
/// a number as its text, and `null`, a list or an object as nothing (read past, unbuilt).
fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    struct Text;

    impl<'de> serde::de::Visitor<'de> for Text {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a lease field")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.to_owned()))
        }

        fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }
    }

    d.deserialize_any(Text)
}

/// REQ: T8.2, FLT-006 (ADR-224) — a lease answer's rows, parsed one at a time into [`LeaseRow`]s
/// and counted: past [`MIKROTIK_ROWS_MAX`] the parse stops before the next row is built, and sets
/// `over`.
struct LeaseRows<'a> {
    over: &'a std::cell::Cell<bool>,
}

impl<'de> serde::de::DeserializeSeed<'de> for LeaseRows<'_> {
    type Value = Vec<LeaseRow>;

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for LeaseRows<'_> {
    type Value = Vec<LeaseRow>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a list of leases")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut rows = Vec::new();
        loop {
            if rows.len() == MIKROTIK_ROWS_MAX {
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    self.over.set(true);
                    return Err(serde::de::Error::custom("too many leases"));
                }
                return Ok(rows);
            }
            match seq.next_element()? {
                Some(row) => rows.push(row),
                None => return Ok(rows),
            }
        }
    }
}

/// REQ: T8.2, FLT-006 (ADR-224) — the rows of a lease answer (a JSON array of objects), or why not:
/// more than [`MIKROTIK_ROWS_MAX`] of them, or not a lease list (an error object, a page). Bytes
/// that aren't UTF-8 are read as U+FFFD, as in a FRITZ!Box's host list, so such a byte in one
/// lease's host name affects only that name.
pub(crate) fn mikrotik_rows(body: &[u8]) -> Result<Vec<LeaseRow>, String> {
    let over = std::cell::Cell::new(false);
    let text = String::from_utf8_lossy(body);
    let mut de = serde_json::Deserializer::from_str(&text);
    serde::de::DeserializeSeed::deserialize(LeaseRows { over: &over }, &mut de)
        .and_then(|rows| de.end().map(|()| rows))
        .map_err(|_| {
            if over.get() {
                format!("more than {MIKROTIK_ROWS_MAX} leases")
            } else {
                "the answer isn't a lease list".to_owned()
            }
        })
}

/// REQ: T8.2 (ADR-224) — MikroTik's DHCP leases (`GET /rest/ip/dhcp-server/lease`, a bare array):
/// the bound ones are connected; the static ones that aren't bound, with a name, last seen within
/// `max_age` seconds (`None`: none of them), are the offline devices it knows, most recently seen
/// first, at most [`OFFLINE_MAX`]. Disabled leases are skipped. A lease is named by its comment
/// (its first line), else the host name the device sent, each without control characters and at
/// most [`MIKROTIK_NAME_MAX`] bytes, and the router's names together within
/// [`MIKROTIK_NAMES_BUDGET`] ([`fit_names`]). More than [`MIKROTIK_BOUND_MAX`] bound leases fail
/// the read. A bound lease without its
/// `active-address` or `active-mac-address` names its address but can't identify a device there
/// (`not_current`).
pub(crate) fn mikrotik_leases(rows: &[LeaseRow], max_age: Option<u64>) -> Result<Polled, String> {
    fn text(field: Option<&str>) -> Option<&str> {
        field.map(str::trim).filter(|s| !s.is_empty())
    }
    let mut now = Seen::new();
    let mut not_current = HashSet::new();
    let mut known: Vec<(u64, Device)> = Vec::new();
    for l in rows {
        if l.disabled.as_deref() == Some("true") {
            continue;
        }
        let bound = l.status.as_deref() == Some("bound");
        // A bound lease's `active-*` fields are what the device has now; `address` may be a
        // pool's name on a dynamic lease.
        let (ip, mac) = if bound {
            (
                text(l.active_address.as_deref()).or_else(|| text(l.address.as_deref())),
                text(l.active_mac_address.as_deref()).or_else(|| text(l.mac_address.as_deref())),
            )
        } else {
            (text(l.address.as_deref()), text(l.mac_address.as_deref()))
        };
        let Some(ip) = ip.and_then(|s| s.parse::<Ipv4Addr>().ok()) else {
            continue;
        };
        let Some(mac) = mac.filter(|m| m.len() == 17) else {
            continue;
        };
        if ip.is_unspecified() {
            continue;
        }
        // REQ: T8.2 (ADR-207, ADR-224) — control characters are dropped from a name, and a name
        // over 253 bytes isn't used.
        let name = [
            l.comment.as_deref().and_then(|c| c.lines().next()),
            l.host_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(|s| s.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|s| s.trim().to_owned())
        .find(|s| !s.is_empty() && s.len() <= MIKROTIK_NAME_MAX);
        let dev = (mac.to_ascii_lowercase(), ip, name);
        if bound {
            // REQ: T8.2, FLT-006 (ADR-207, ADR-224) — the frame budget.
            if now.len() == MIKROTIK_BOUND_MAX {
                return Err(format!("more than {MIKROTIK_BOUND_MAX} bound leases"));
            }
            // REQ: FLT-006 (ADR-183, ADR-224) — `address` and `mac-address` are where the lease
            // was given, not necessarily where the device is now (as UniFi's last-known address).
            if text(l.active_address.as_deref()).is_none()
                || text(l.active_mac_address.as_deref()).is_none()
            {
                not_current.insert(dev.0.clone());
            }
            now.push(dev);
            continue;
        }
        let Some(max_age) = max_age else { continue };
        if l.dynamic.as_deref() == Some("true") || dev.2.is_none() {
            continue;
        }
        // Never seen (`never`): it can't be judged and stays, last (the cap bounds those).
        let ago = l.last_seen.as_deref().and_then(routeros_secs);
        if ago.is_some_and(|a| a > max_age) {
            continue;
        }
        known.push((ago.unwrap_or(u64::MAX), dev));
    }
    known.sort_by_key(|k| k.0);
    known.truncate(OFFLINE_MAX);
    let mut polled = Polled {
        not_current,
        ..split_known(now, known.into_iter().map(|(_, d)| d).collect())
    };
    fit_names(&mut polled);
    Ok(polled)
}

/// REQ: T8.2, FLT-006, CLU-002 (ADR-224) — the most bytes a MikroTik router's rows (bound and
/// offline, names included) may take in this node's answer to `devices.names`, as `devices::own`
/// writes it (JSON): two routers at it, with the answer's own fields, still fit the cluster
/// channel's answer limit (1 MiB less 1 KiB).
const MIKROTIK_NAMES_BUDGET: usize = 500 << 10;

/// The most bytes of `s` as the content of a JSON string, as `serde_json` writes it: `"` and `\`
/// take two bytes, a control character below U+0020 at most six (`\u0001`), any other character
/// its UTF-8 bytes.
fn json_len(s: &str) -> usize {
    s.chars()
        .map(|c| match c {
            '"' | '\\' => 2,
            c if u32::from(c) < 0x20 => 6,
            c => c.len_utf8(),
        })
        .sum()
}

/// REQ: T8.2, FLT-006, CLU-002 (ADR-224) — keeps a router's rows within
/// [`MIKROTIK_NAMES_BUDGET`] of the `devices.names` answer. Each row is counted at most as it can
/// be written without a name: `"<ip>":{"mac":"<mac>","ip":"<ip>","expires":0}` with every flag
/// (`offline`, `unsure`, `stale`) and a comma, 76 bytes plus its address twice and its MAC; a
/// MikroTik row is at most 208 bytes so, 2,048 of them at most 425,984. Then the names, at
/// `,"hostname":"<name>"` (14 bytes plus the name), connected leases first (in the answer's order),
/// then offline ones (most recently seen first), while they fit; the rest are left out, and their
/// rows stay (named by nothing; a MAC still identifies as before).
fn fit_names(polled: &mut Polled) {
    const ROW: usize = 76;
    const NAME: usize = 14;
    let mut used: usize = polled
        .now
        .iter()
        .chain(&polled.offline)
        .map(|d| ROW + 2 * d.1.to_string().len() + json_len(&d.0))
        .sum();
    for d in polled.now.iter_mut().chain(polled.offline.iter_mut()) {
        let Some(cost) = d.2.as_deref().map(|name| NAME + json_len(name)) else {
            continue;
        };
        if used + cost <= MIKROTIK_NAMES_BUDGET {
            used += cost;
        } else {
            d.2 = None;
        }
    }
}

/// REQ: T8.2, FLT-006 (ADR-224) — the time one MikroTik read has: its request, the answer's head
/// and its body.
const MIKROTIK_TIMEOUT: Duration = Duration::from_secs(15);

/// REQ: T8.2, FLT-006 (ADR-224) — a MikroTik router's answer to `req` (its status and at most
/// `max` bytes of body), within [`MIKROTIK_TIMEOUT`]. Every request sends the password (HTTP
/// Basic); RouterOS logs a sign-in when it opens a session (about every 10 minutes while the
/// password works) and each one it refuses. So a failure once the router answered (it checked the
/// password) is a failed sign-in, which backs off whatever the router's interval
/// ([`Failed::after_sign_in`]); a read that got no answer (no address, no connection, TLS, nothing
/// in time) backs off up to the router's interval ([`Failed::in_entries`]). Which of the two is
/// told by whether an answer came, never by an error's text. `url` names the request in errors.
async fn mikrotik_answer(
    client: &wayline_filter::fetch::Client,
    req: http::Request<Vec<u8>>,
    url: &str,
    max: u64,
) -> Result<(http::StatusCode, Vec<u8>), Failed> {
    let deadline = tokio::time::Instant::now() + MIKROTIK_TIMEOUT;
    let (head, mut body) = tokio::time::timeout_at(deadline, client.request_stream(req))
        .await
        .map_err(|_| Failed::in_entries(format!("{url}: timed out")))?
        .map_err(|e| Failed::in_entries(format!("{url}: {}", e.message)))?;
    let mut data = Vec::new();
    loop {
        let chunk = match tokio::time::timeout_at(deadline, body.next_chunk()).await {
            Err(_) => return Err(Failed::after_sign_in(format!("{url}: timed out"))),
            Ok(None) => return Ok((head.status, data)),
            Ok(Some(Err(e))) => return Err(Failed::after_sign_in(format!("{url}: {}", e.message))),
            Ok(Some(Ok(chunk))) => chunk,
        };
        if data.len() as u64 + chunk.len() as u64 > max {
            return Err(Failed::after_sign_in(format!(
                "{url}: the answer is larger than {max} bytes"
            )));
        }
        data.extend_from_slice(&chunk);
    }
}

/// One poll of a MikroTik router (RouterOS v7.1+, the `www-ssl` or `www` service). REQ: T8.2,
/// FLT-006 (ADR-224) — a failure before any request (no password file) is asked again in every
/// round; how a failed request backs off: [`mikrotik_answer`].
async fn poll_mikrotik(
    client: &wayline_filter::fetch::Client,
    c: &RouterConfig,
) -> Result<Polled, Failed> {
    let base = c.url.trim_end_matches('/');
    let user = c
        .username
        .as_deref()
        .ok_or_else(|| Failed::before("set username and password_file".to_owned()))?;
    let pass = secret(c.password_file.as_ref())
        .map_err(Failed::before)?
        .ok_or_else(|| Failed::before("set password_file".to_owned()))?;
    let auth = format!("Basic {}", base64(format!("{user}:{pass}").as_bytes()));
    let leases = format!("{base}/rest/ip/dhcp-server/lease");
    // Only the fields used, so a router with thousands of leases answers less.
    let req = http::Request::get(format!(
        "{leases}?.proplist=address,active-address,mac-address,active-mac-address,host-name,comment,status,dynamic,disabled,last-seen"
    ))
    .header("authorization", auth.as_str())
    .header("accept", "application/json")
    .body(Vec::new())
    .map_err(|e| Failed::before(e.to_string()))?;
    let (status, body) = mikrotik_answer(client, req, &leases, MIKROTIK_ANSWER_MAX).await?;
    // REQ: T8.2, FLT-006 (ADR-224) — the router answered: every failure from here backs off. What
    // to check, by the REST API's status (RouterOS's manual); never the username or the password.
    let check = match status {
        http::StatusCode::UNAUTHORIZED => Some(
            "check the username, the password, the group's rest-api and api policies, or the user's address",
        ),
        http::StatusCode::FORBIDDEN => Some("the REST API is turned off for this service"),
        http::StatusCode::INTERNAL_SERVER_ERROR => {
            Some("the user's group needs the api and read policies")
        }
        _ => None,
    };
    if let Some(check) = check {
        return Err(Failed::after_sign_in(format!(
            "{base}: HTTP {status} ({check})"
        )));
    }
    if status == http::StatusCode::NOT_FOUND {
        return Err(Failed::after_sign_in(format!(
            "{base}/rest: HTTP 404 (the REST API needs RouterOS v7.1 or later)"
        )));
    }
    if !status.is_success() {
        return Err(Failed::after_sign_in(format!("{leases}: HTTP {status}")));
    }
    // REQ: T8.2, FLT-006 (ADR-224) — typed rows, counted while parsed, and the caps.
    let max_age = (c.offline_days > 0).then(|| u64::from(c.offline_days) * 86_400);
    mikrotik_rows(&body)
        .and_then(|rows| mikrotik_leases(&rows, max_age))
        .map_err(|e| Failed::after_sign_in(format!("{leases}: {e}")))
}

/// REQ: FLT-006 (ADR-183) — the addresses whose binding to a MAC can't be trusted to identify a
/// device, from the fresh routers' connected clients, MACs compared as parsed bytes:
/// - an address that more than one MAC is reported at (by two routers, or two rows of one);
/// - every address of a MAC that is reported at two or more addresses (a range extender or a
///   bridge that shares its MAC);
/// - an address UniFi gave a connected client from its last-known address, or MikroTik a bound
///   lease from the lease's own address (`not_current`).
///
/// A stale router's data marks nothing (it is no longer trusted at all: see `rebuild`).
fn unsure_addresses(order: &[Ranked<'_>]) -> HashSet<Ipv4Addr> {
    use crate::identify::oui::parse_mac;
    let fresh = || order.iter().filter(|e| !e.stale);
    // Per address: the first MAC reported (one that doesn't parse counts as its own text, so it
    // still disagrees with another MAC) and whether a different one was reported too. Per MAC: its
    // first address and whether it was reported at another. One small entry each, not a set.
    let mut at: HashMap<Ipv4Addr, (Result<[u8; 6], String>, bool)> = HashMap::new();
    let mut of: HashMap<[u8; 6], (Ipv4Addr, bool)> = HashMap::new();
    let mut unsure = HashSet::new();
    for e in fresh() {
        let p = e.part;
        let not_current: HashSet<[u8; 6]> =
            p.not_current.iter().filter_map(|m| parse_mac(m)).collect();
        for d in &p.now {
            let parsed = parse_mac(&d.0);
            let key = parsed.ok_or_else(|| d.0.trim().to_ascii_lowercase());
            match at.entry(d.1) {
                Entry::Occupied(mut e) => {
                    if e.get().0 != key {
                        e.get_mut().1 = true;
                    }
                }
                Entry::Vacant(e) => {
                    e.insert((key, false));
                }
            }
            if let Some(mac) = parsed {
                match of.entry(mac) {
                    Entry::Occupied(mut e) => {
                        if e.get().0 != d.1 {
                            e.get_mut().1 = true;
                        }
                    }
                    Entry::Vacant(e) => {
                        e.insert((d.1, false));
                    }
                }
                if not_current.contains(&mac) {
                    unsure.insert(d.1);
                }
            }
        }
    }
    unsure.extend(
        at.iter()
            .filter(|(_, (_, differs))| *differs)
            .map(|(ip, _)| *ip),
    );
    for e in fresh() {
        for d in &e.part.now {
            if parse_mac(&d.0).is_some_and(|mac| of.get(&mac).is_some_and(|(_, many)| *many)) {
                unsure.insert(d.1);
            }
        }
    }
    unsure
}

/// REQ: FLT-006 (ADR-183) — how many of a router's rows carry a MAC that can't identify a device
/// (empty, all zero, multicast, or in a form that isn't read): such an address is withheld from
/// identification, and the device falls back to its address, by design.
pub(crate) fn unusable_macs(seen: &[Device]) -> usize {
    seen.iter()
        .filter(|d| crate::devices::usable_mac(&d.0).is_none())
        .count()
}

/// One part of the view, as [`rebuild`] ranks it.
struct Ranked<'a> {
    name: &'a str,
    part: &'a Polled,
    /// Silent (a router) or not pushed again (a pushed set) for more than [`STALE_AFTER_S`].
    stale: bool,
    pushed: bool,
}

/// The leases view from every router's last answer and every pushed set. REQ: T8.2 (ADR-166) — an
/// offline client only names an address no router reports as connected, and is marked, so it isn't
/// "seen".
///
/// REQ: FLT-006 (ADR-183, ADR-248) — the order between the parts is fixed, not the `HashMap`'s, and
/// does not depend on how a router is named. From the lowest to the highest: pushed sets that went
/// stale, routers silent for more than [`STALE_AFTER_S`], fresh pushed sets, fresh routers; within
/// each group by name. A later part names an address over an earlier one (within one router a later
/// row still does for a connected client, and the first for an offline one, the most recently
/// seen), so a fresh router's row wins an address from a pushed one, whatever the router is called.
/// A binding is marked `unsure` when [`unsure_addresses`] says so, and every connected lease a
/// stale part gives is (and is marked `stale` too): it still names the address, but a device there
/// is not identified by it, and the MAC it names is not counted at that address by anything fresh.
///
/// Returns the addresses whose row is a pushed one.
fn rebuild(
    parts: &HashMap<String, Polled>,
    pushed: &HashMap<String, PushedPart>,
    view: &ArcSwap<Leases>,
    stale: &HashSet<String>,
) -> HashSet<Ipv4Addr> {
    let lease = |d: &Device, offline: bool| Lease {
        mac: d.0.clone(),
        ip: d.1,
        hostname: d.2.clone(),
        expires: 0,
        offline,
        unsure: false,
        stale: false,
    };
    let mut order: Vec<Ranked<'_>> = parts
        .iter()
        .map(|(name, part)| Ranked {
            name,
            part,
            stale: stale.contains(name),
            pushed: false,
        })
        .chain(pushed.iter().map(|(name, p)| Ranked {
            name,
            part: &p.polled,
            stale: p.stale,
            pushed: true,
        }))
        .collect();
    order.sort_by(|a, b| (!a.stale, !a.pushed, a.name).cmp(&(!b.stale, !b.pushed, b.name)));
    let mut m = Leases::new();
    // Addresses whose winning (last) connected row is a stale part's, and a pushed set's.
    let mut from_stale: HashSet<Ipv4Addr> = HashSet::new();
    let mut won: HashSet<Ipv4Addr> = HashSet::new();
    for e in &order {
        for d in &e.part.now {
            m.insert(d.1, lease(d, false));
            if e.stale {
                from_stale.insert(d.1);
            } else {
                from_stale.remove(&d.1);
            }
            if e.pushed {
                won.insert(d.1);
            } else {
                won.remove(&d.1);
            }
        }
    }
    let unsure = unsure_addresses(&order);
    for (ip, l) in &mut m {
        // A stale part's row is `stale` as well as `unsure`: still withheld on this node, but a
        // MAC seen only there is not "a MAC at another address" for anything fresh (D5).
        l.stale = from_stale.contains(ip);
        l.unsure = unsure.contains(ip) || l.stale;
    }
    // Offline clients name only an address no part has connected; the part that comes last in
    // `order` wins, as for connected ones, and within one part the first row does.
    for e in order.iter().rev() {
        for d in &e.part.offline {
            if let Entry::Vacant(v) = m.entry(d.1) {
                v.insert(lease(d, true));
                if e.pushed {
                    won.insert(d.1);
                }
            }
        }
    }
    view.store(Arc::new(m));
    won
}

/// REQ: T8.2 (ADR-181), FLT-006 (ADR-207) — whether a router still points at the device it was
/// last read from: the same name, type, address and site, and the same client networks (a
/// FRITZ!Box's rows of a network it no longer lists don't wait for its next answer). When not, its
/// answer is dropped; other changes (credentials, TLS, timing) keep it until the next answer
/// replaces it.
fn same_device(a: &RouterConfig, b: &RouterConfig) -> bool {
    a.name == b.name
        && a.kind == b.kind
        && a.url == b.url
        && a.site == b.site
        && a.client_subnets == b.client_subnets
}

/// REQ: T8.2, CLU-009 (ADR-207, ADR-224) — whether this node reads a router of `kind`: a Helm
/// resolver pod doesn't read a FRITZ!Box (one box isn't polled by every resolver pod) or a MikroTik
/// router (every read sends the password, which would have to be in every pod); the
/// names they give come from a full member over `devices.names`. Every node reads UniFi and
/// OPNsense, as before.
pub(crate) fn read_here(resolver_pod: bool, kind: RouterKind) -> bool {
    !(resolver_pod && matches!(kind, RouterKind::Fritzbox | RouterKind::Mikrotik))
}

/// REQ: T8.2, FLT-006 (ADR-208) — a router whose `username` or `password_file` changed since the
/// routers were last read (a password pasted again is saved as a new file) forgets its backoff and
/// its last read, so a corrected password is tried in the next round rather than after the wait.
/// A password file edited in place keeps the wait (at most 240 s).
fn new_sign_in(
    read_with: &[RouterConfig],
    routers: &[RouterConfig],
    backoff: &mut HashMap<String, Backoff>,
    read_at: &mut HashMap<String, u64>,
) {
    for r in routers {
        let changed = read_with.iter().any(|w| {
            w.name == r.name && (w.username != r.username || w.password_file != r.password_file)
        });
        if changed {
            backoff.remove(r.name.as_str());
            read_at.remove(r.name.as_str());
        }
    }
}

/// Why this router's answers aren't authenticated, and the fix; `None` when they are.
fn unauthenticated(r: &RouterConfig) -> Option<(&'static str, &'static str)> {
    if r.url.starts_with("http://") {
        Some((
            "this router is read over plain http://",
            "use an https:// url with tls_ca, keep the route to it private",
        ))
    } else if r.tls_insecure_skip_verify {
        Some((
            "this router's certificate isn't checked (tls_insecure_skip_verify)",
            "set tls_ca (and tls_server_name)",
        ))
    } else {
        None
    }
}

/// REQ: T8.2 — the client a router is read with: its certificate unchecked
/// (`tls_insecure_skip_verify`), or checked against the built-in roots and `tls_ca`, where an
/// exact copy of a certificate in `tls_ca` is the console's own (ADR-208: a FRITZ!Box's is marked
/// as a CA); and against `tls_server_name` when the console's certificate names something other
/// than `url`'s host.
fn client_for(
    r: &RouterConfig,
    resolver: Arc<dyn wayline_filter::fetch::Resolve>,
) -> Result<wayline_filter::fetch::Client, String> {
    let client = if r.tls_insecure_skip_verify {
        wayline_filter::fetch::Client::insecure(resolver)
    } else if let Some(p) = &r.tls_ca {
        wayline_filter::fetch::Client::with_pinned_ca_file(resolver, p.as_str())
    } else {
        wayline_filter::fetch::Client::new(resolver, &[])
    }?;
    Ok(client.with_server_name(
        r.tls_server_name
            .as_ref()
            .map(wayline_config::SafeString::as_str),
    ))
}

/// Polls every `[[router]]` until `stop`. `resolver_pod`: a Helm resolver pod, which has the
/// routers' settings but not their key files (ADR-120), logs its failures as info; the
/// controller, which serves the names in the UI, warns.
#[allow(clippy::too_many_lines)] // one round: which routers to hold back, the polls, the wait
pub(crate) async fn run(
    sources: Arc<crate::http::Sources>,
    view: Arc<ArcSwap<Leases>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    resolver_pod: bool,
) {
    let routers_now = || sources.config.load().router.clone();
    let resolver: Arc<dyn wayline_filter::fetch::Resolve> =
        Arc::new(wayline_filter::fetch::SystemResolver);
    let mut parts: HashMap<String, Polled> = HashMap::new();
    // REQ: T8.2, FLT-006 (ADR-248) — what DHCP servers on other hosts pushed: kept apart from the
    // routers' parts, so no router's name can collide with a source's.
    let mut pushed: HashMap<String, PushedPart> = HashMap::new();
    let mut pushed_seen = PushedSeen::new();
    // REQ: FLT-006 (ADR-183) — when each router last answered, in seconds on this task's
    // monotonic clock (never the wall clock, which can step), and how stale that makes it.
    let started = std::time::Instant::now();
    let mono = || started.elapsed().as_secs();
    let mut last_ok: HashMap<String, u64> = HashMap::new();
    let mut failing: HashMap<String, bool> = HashMap::new();
    // REQ: T8.2, FLT-006 (ADR-207, ADR-224) — when each router's last read started (monotonic
    // seconds), for a FRITZ!Box's or a MikroTik router's own interval (`read_in_round`).
    let mut read_at: HashMap<String, u64> = HashMap::new();
    // REQ: T8.2, FLT-006 (ADR-207, ADR-208, ADR-224) — how many of a FRITZ!Box's (or a MikroTik
    // router's) reads since its last answer
    // failed in its host entries, and whether the last failed at the sign-in, for its backoff
    // (`entry_backoff_secs`); only an answer clears it.
    let mut entry_failures: HashMap<String, Backoff> = HashMap::new();
    let mut held: HashMap<String, String> = HashMap::new();
    let mut warned_tls: HashSet<String> = HashSet::new();
    let mut warned_junk: HashSet<String> = HashSet::new();
    let mut warned_left_out: HashSet<String> = HashSet::new();
    // REQ: API-002, T8.2 (ADR-181) — F5: the routers the last sweep of key files saw.
    let mut swept_for: Option<Vec<RouterConfig>> = None;
    // The routers last read: one removed, or now pointing at another device (type, address,
    // site, client networks: `same_device`), drops its answer, so no names linger from a router
    // that's gone (ADR-181). Other
    // changes (credentials, TLS, timing) keep it until the next answer replaces it.
    let mut read_with: Vec<RouterConfig> = Vec::new();
    loop {
        let routers = routers_now();
        // REQ: API-002, T8.2 (ADR-181) — F5: at start, and after each change of the routers in
        // effect (a write, a reload, a replicated version, a failover), the key files this node
        // wrote that nothing names any more are removed; one that couldn't run yet (the state
        // database not open) is tried again at the next check (correctness F3).
        if swept_for.as_ref() != Some(&routers) && crate::router_secrets::sweep(&sources).await {
            swept_for = Some(routers.clone());
        }
        let kept = |n: &str| {
            routers
                .iter()
                .any(|r| r.name.as_str() == n && read_with.iter().any(|w| same_device(w, r)))
        };
        parts.retain(|n, _| kept(n));
        last_ok.retain(|n, _| kept(n));
        failing.retain(|n, _| kept(n));
        read_at.retain(|n, _| kept(n));
        entry_failures.retain(|n, _| kept(n));
        // REQ: T8.2, FLT-006 (ADR-208) — a new username or password file ends the wait.
        new_sign_in(&read_with, &routers, &mut entry_failures, &mut read_at);
        read_with.clone_from(&routers);
        let interval = routers
            .iter()
            .map(|r| r.interval_secs.max(30))
            .min()
            .unwrap_or(300);
        // REQ: API-002, T8.2 (ADR-181) — the use-time rule, worked out for this round: a router
        // whose key file this node won't send for it isn't polled, and keeps no names. If the
        // check can't run, none with a key file is polled (fails closed).
        let check = {
            let s = Arc::clone(&sources);
            tokio::task::spawn_blocking(move || crate::router_secrets::UseCheck::load(&s))
                .await
                .unwrap_or_default()
        };
        let refused: Vec<(String, String)> = routers
            .iter()
            .filter_map(|r| check.refused(r).map(|why| (r.name.to_string(), why)))
            .collect();
        // Review round 2, R1: a warning on a replica too (once per router and reason): its
        // Routers page shows the primary's status, so the log is where it says what it does. A
        // Helm resolver pod has no keys by design (ADR-120): information there.
        for (name, why) in held_now(&mut held, refused) {
            if resolver_pod {
                info!(router = %name, reason = %why, "router integration: not read on this node");
            } else {
                warn!(router = %name, reason = %why, "router integration: not read on this node");
            }
        }
        // REQ: T8.2, FLT-006 (ADR-207, ADR-224) — the FRITZ!Boxes and MikroTik routers come after
        // the other routers, the failing ones first (`round_order`).
        for r in round_order(&routers, &failing) {
            if held.contains_key(r.name.as_str()) {
                parts.remove(r.name.as_str());
                last_ok.remove(r.name.as_str());
                failing.remove(r.name.as_str());
                continue;
            }
            // REQ: T8.2, CLU-009 (ADR-207, ADR-224) — a FRITZ!Box or a MikroTik router isn't polled
            // by every resolver pod; the names it gives come from a full member (`devices.names`).
            if !read_here(resolver_pod, r.kind) {
                continue;
            }
            // REQ: T8.2, FLT-006 (ADR-207, ADR-224) — a FRITZ!Box or a MikroTik router keeps its own
            // `interval_secs`.
            let identifies = feeds_identification(&sources);
            let pace = next_poll_secs(failing.values().any(|f| *f), interval, identifies);
            if !read_in_round(
                r,
                failing.get(r.name.as_str()).copied().unwrap_or(false),
                entry_failures
                    .get(r.name.as_str())
                    .copied()
                    .unwrap_or_default(),
                read_at.get(r.name.as_str()).copied(),
                mono(),
                pace,
                identifies,
            ) {
                continue;
            }
            read_at.insert(r.name.to_string(), mono());
            // Like a failed poll, a TLS setting that can't load (a node without the CA file, ADR-120)
            // is logged once until it works.
            let client = match client_for(r, Arc::clone(&resolver)) {
                Ok(c) => c,
                Err(e) => {
                    if !failing.get(r.name.as_str()).copied().unwrap_or(false) {
                        if resolver_pod {
                            info!(router = %r.name, error = %e, "router integration: TLS settings (not on this resolver pod; the controller reads the router)");
                        } else {
                            warn!(router = %r.name, error = %e, "router integration: TLS settings");
                        }
                    }
                    failing.insert(r.name.to_string(), true);
                    continue;
                }
            };
            // REQ: T8.2, FLT-006 (ADR-207, ADR-224) — a FRITZ!Box read that failed in its host
            // entries (a MikroTik read: any request that failed), and how many host entries a read
            // left out (over the size limits).
            let mut in_entries = false;
            let mut sign_in = false;
            let mut left_out = 0;
            let result = match r.kind {
                RouterKind::Unifi => poll_unifi(&client, r).await,
                RouterKind::Opnsense => poll_opnsense(&client, r).await,
                // REQ: T8.2, FLT-006 (ADR-224) — a failed read backs off as a FRITZ!Box's does.
                RouterKind::Mikrotik => poll_mikrotik(&client, r).await.map_err(|failed| {
                    in_entries = failed.in_entries;
                    sign_in = failed.sign_in;
                    failed.message
                }),
                RouterKind::Fritzbox => fritzbox::poll(&client, r)
                    .await
                    .map(|(polled, n)| {
                        left_out = n;
                        polled
                    })
                    .map_err(|failed| {
                        in_entries = failed.in_entries;
                        sign_in = failed.sign_in;
                        failed.message
                    }),
            };
            // REQ: T8.2, FLT-006 (ADR-207, ADR-208) — only an answer ends the backoff.
            if result.is_ok() {
                entry_failures.remove(r.name.as_str());
            } else if in_entries {
                let b = entry_failures.entry(r.name.to_string()).or_default();
                b.failures = b.failures.saturating_add(1);
                b.sign_in = sign_in;
            }
            let was_failing = failing.get(r.name.as_str()).copied().unwrap_or(false);
            match result {
                Ok(seen) => {
                    if was_failing || !parts.contains_key(r.name.as_str()) {
                        info!(router = %r.name, devices = seen.now.len(), offline = seen.offline.len(), "router integration: devices read");
                    }
                    // REQ: T8.2, FLT-006 (ADR-207) — said once per router.
                    if left_out > 0 && warned_left_out.insert(r.name.to_string()) {
                        info!(router = %r.name, entries = left_out, "router integration: some host entries were left out: over the size limits, or their answer can't be read");
                    }
                    // REQ: FLT-006 (ADR-183, ADR-207) — a router whose answer can't be trusted
                    // (plain HTTP, or a certificate that isn't checked) now decides which
                    // named device an address is: said once per router.
                    if let Some((why, fix)) = unauthenticated(r)
                        && feeds_identification(&sources)
                        && warned_tls.insert(r.name.to_string())
                    {
                        warn!(router = %r.name, "router integration: {why}, and its client list now decides which named device an address is, so anything posing as it could give a device another's rules; {fix}, or `[clients] router_macs = false`");
                    }
                    // REQ: FLT-006 (ADR-183) — rows whose MAC can't identify a device withhold
                    // their address: said once per router, so the fallback can be explained.
                    if feeds_identification(&sources) && !warned_junk.contains(r.name.as_str()) {
                        let unusable = unusable_macs(&seen.now);
                        if unusable > 0 {
                            warned_junk.insert(r.name.to_string());
                            info!(router = %r.name, rows = unusable, of = seen.now.len(), "router integration: some devices have a MAC address that can't identify a device (empty, all zero, multicast, or in a form Wayline doesn't read); those addresses are not recognized by MAC, by design: a device there is recognized by its address or network instead");
                        }
                    }
                    parts.insert(r.name.to_string(), seen);
                    last_ok.insert(r.name.to_string(), mono());
                    failing.insert(r.name.to_string(), false);
                }
                Err(e) => {
                    if !was_failing {
                        if resolver_pod {
                            info!(router = %r.name, error = %e, "router integration failed on this resolver pod (the controller reads the router)");
                        } else {
                            warn!(router = %r.name, error = %e, "router integration failed (keeping its last answer)");
                        }
                    }
                    failing.insert(r.name.to_string(), true);
                }
            }
        }
        if let Some(p) = fold_pushed(&sources, &mut pushed_seen) {
            pushed = p;
        }
        rebuild_view(
            &sources,
            &parts,
            &pushed,
            &view,
            &stale_routers(&last_ok, mono()),
        );
        // A router that failed (it may still be booting) is asked again soon.
        let any_failing = failing.values().any(|f| *f);
        // REQ: T8.2 (ADR-181) — until the next read, or sooner when the routers change.
        // REQ: FLT-006 (ADR-183) — and, while this node's routers feed identification, within 15
        // minutes whatever `interval_secs` says (also when a device named by its MAC appears
        // during a long wait): an answer older than that doesn't say who holds an address.
        let waited_from = tokio::time::Instant::now();
        loop {
            let wait = Duration::from_secs(u64::from(next_poll_secs(
                any_failing,
                interval,
                feeds_identification(&sources),
            )));
            let left = (waited_from + wait).saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::select! {
                _ = stop.changed() => return,
                () = tokio::time::sleep(CHANGE_CHECK.min(left)) => {}
            }
            // A sweep that couldn't run yet is tried again at each check, without a new round of
            // polls (correctness F3; cheap while the state database isn't open).
            if swept_for.as_ref() != Some(&read_with)
                && crate::router_secrets::sweep(&sources).await
            {
                swept_for = Some(read_with.clone());
            }
            if routers_now() != read_with {
                break;
            }
            // REQ: T8.2 (issue 150) — a push (or a pushed set or lease running out, or a change of
            // the listed sources) shows within a check; nothing is copied while nothing changed.
            if let Some(p) = fold_pushed(&sources, &mut pushed_seen) {
                pushed = p;
                rebuild_view(
                    &sources,
                    &parts,
                    &pushed,
                    &view,
                    &stale_routers(&last_ok, mono()),
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "routers/mikrotik_tests.rs"]
mod mikrotik_tests;

#[cfg(test)]
#[path = "routers/pushed_tests.rs"]
mod pushed_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: T8.2 — UniFi's client list: the alias wins over the host name; clients without
    /// an IPv4 address are skipped.
    #[test]
    fn unifi_clients_named() {
        let v = serde_json::json!({"meta": {"rc": "ok"}, "data": [
            {"mac": "AA:BB:CC:00:00:01", "ip": "192.168.1.20", "hostname": "android-123", "name": "Kitchen tablet"},
            {"mac": "aa:bb:cc:00:00:02", "ip": "192.168.1.21", "hostname": "roku"},
            {"mac": "aa:bb:cc:00:00:03", "hostname": "no-ip"},
            {"mac": "aa:bb:cc:00:00:04", "last_ip": "192.168.1.22", "name": ""}
        ]});
        assert_eq!(
            unifi_clients(&v),
            vec![
                (
                    "aa:bb:cc:00:00:01".into(),
                    Ipv4Addr::new(192, 168, 1, 20),
                    Some("Kitchen tablet".into())
                ),
                (
                    "aa:bb:cc:00:00:02".into(),
                    Ipv4Addr::new(192, 168, 1, 21),
                    Some("roku".into())
                ),
                (
                    "aa:bb:cc:00:00:04".into(),
                    Ipv4Addr::new(192, 168, 1, 22),
                    None
                ),
            ]
        );
    }

    /// REQ: T8.2 — UniFi's offline known clients keep their names: v2 history (a bare array)
    /// and `rest/user` give the named ones, most recently seen first; a connected client keeps
    /// its address and only takes a name it lacks; an offline client never takes an address a
    /// connected one holds.
    #[test]
    fn unifi_offline_clients_named() {
        let active = unifi_clients(&serde_json::json!({"data": [
            {"mac": "aa:bb:cc:00:00:01", "ip": "192.168.1.20", "name": "Kitchen tablet"},
            {"mac": "aa:bb:cc:00:00:02", "ip": "192.168.1.21"}
        ]}));
        let history = serde_json::json!([
            {"mac": "aa:bb:cc:00:00:10", "last_ip": "192.168.1.30", "hostname": "old-laptop", "last_seen": 100},
            {"mac": "AA:BB:CC:00:00:11", "last_ip": "192.168.1.30", "name": "Work laptop", "last_seen": 200},
            {"mac": "aa:bb:cc:00:00:12", "last_ip": "192.168.1.20", "name": "Old phone", "last_seen": 300},
            {"mac": "aa:bb:cc:00:00:13", "last_ip": "192.168.1.31", "last_seen": 400},
            {"mac": "aa:bb:cc:00:00:02", "last_ip": "192.168.1.21", "name": "Living room TV"},
            {"hostname": "phone", "fixed_ip": "192.168.1.62", "use_fixedip": false, "last_ip": "192.168.1.63",
             "mac": "aa:bb:cc:00:00:17", "display_name": "Spare phone", "name": "Spare phone",
             "last_seen": 150, "status": "offline", "type": "WIRELESS", "fingerprint": {"has_override": false}}
        ]);
        let users = serde_json::json!({"meta": {"rc": "ok"}, "data": [
            {"mac": "aa:bb:cc:00:00:14", "fixed_ip": "192.168.1.40", "use_fixedip": true, "name": "Printer"},
            {"mac": "aa:bb:cc:00:00:15", "name": "No address"},
            {"mac": "aa:bb:cc:00:00:16", "fixed_ip": "192.168.1.41", "use_fixedip": false, "name": "Reservation off"}
        ]});
        let mut known = unifi_known(&history, 0);
        known.extend(unifi_known(&users, 0));
        assert_eq!(
            merge_known(active, known),
            vec![
                (
                    "aa:bb:cc:00:00:01".into(),
                    Ipv4Addr::new(192, 168, 1, 20),
                    Some("Kitchen tablet".into())
                ),
                (
                    "aa:bb:cc:00:00:02".into(),
                    Ipv4Addr::new(192, 168, 1, 21),
                    Some("Living room TV".into())
                ),
                (
                    "aa:bb:cc:00:00:11".into(),
                    Ipv4Addr::new(192, 168, 1, 30),
                    Some("Work laptop".into())
                ),
                (
                    "aa:bb:cc:00:00:17".into(),
                    Ipv4Addr::new(192, 168, 1, 63),
                    Some("Spare phone".into())
                ),
                (
                    "aa:bb:cc:00:00:14".into(),
                    Ipv4Addr::new(192, 168, 1, 40),
                    Some("Printer".into())
                ),
            ]
        );
    }

    /// REQ: T8.2 (ADR-166) — `offline_days`: a row last seen before the window is dropped, one with
    /// no date stays, the most recently seen come first, and no more than `OFFLINE_MAX` are kept.
    #[test]
    fn unifi_known_window_and_cap() {
        let rows = serde_json::json!([
            {"mac": "aa:bb:cc:00:01:01", "last_ip": "10.0.1.1", "name": "recent", "last_seen": 2_000_000},
            {"mac": "aa:bb:cc:00:01:02", "last_ip": "10.0.1.2", "name": "old", "last_seen": 1_000_000},
            {"mac": "aa:bb:cc:00:01:03", "last_ip": "10.0.1.3", "name": "undated"},
            {"mac": "aa:bb:cc:00:01:04", "last_ip": "10.0.1.4", "name": "newest", "last_seen": 2_500_000},
        ]);
        let names = |s: Seen| s.into_iter().filter_map(|d| d.2).collect::<Vec<_>>();
        assert_eq!(
            names(unifi_known(&rows, 0)),
            ["newest", "recent", "old", "undated"]
        );
        assert_eq!(
            names(unifi_known(&rows, 1_500_000)),
            ["newest", "recent", "undated"]
        );
        // A site that remembers thousands: the most recent ones.
        let many: Vec<Value> = (0..2 * OFFLINE_MAX)
            .map(|i| {
                serde_json::json!({
                    "mac": format!("02:00:00:00:{:02x}:{:02x}", i / 256, i % 256),
                    "last_ip": format!("10.1.{}.{}", i / 250, i % 250 + 1),
                    "name": format!("c{i}"),
                    "last_seen": 1_000 + i,
                })
            })
            .collect();
        let known = unifi_known(&Value::Array(many), 0);
        assert_eq!(known.len(), OFFLINE_MAX);
        let newest = format!("c{}", 2 * OFFLINE_MAX - 1);
        assert_eq!(known[0].2.as_deref(), Some(newest.as_str()));
    }

    /// REQ: T8.2 (ADR-166) — a poll's connected clients (named from the history when they lack a
    /// name) stay apart from the offline ones, and the offline ones are capped.
    #[test]
    fn split_known_keeps_offline_apart_and_capped() {
        let ip = |n: u32| Ipv4Addr::from(0x0a00_0000 + n);
        let active: Seen = vec![("aa:aa:aa:00:00:01".into(), ip(1), None)];
        let mut known: Seen = vec![("aa:aa:aa:00:00:01".into(), ip(1), Some("TV".into()))];
        known.extend((2..3000_u32).map(|n| {
            (
                format!("bb:00:00:00:{:02x}:{:02x}", n / 256, n % 256),
                ip(n),
                Some(format!("off{n}")),
            )
        }));
        let polled = split_known(active, known);
        assert_eq!(
            polled.now,
            vec![("aa:aa:aa:00:00:01".to_owned(), ip(1), Some("TV".to_owned()))]
        );
        assert_eq!(polled.offline.len(), OFFLINE_MAX);
        assert_eq!(polled.offline[0].2.as_deref(), Some("off2"));
    }

    /// REQ: T8.2 (ADR-166) — an offline client names an address, marked as offline, only where no
    /// router reports a connected device; connected ones are not marked.
    #[test]
    fn offline_clients_never_replace_a_connected_device() {
        let dev = |mac: &str, ip: [u8; 4], name: &str| -> Device {
            (mac.to_owned(), Ipv4Addr::from(ip), Some(name.to_owned()))
        };
        let mut parts = HashMap::new();
        parts.insert(
            "udm".to_owned(),
            Polled {
                now: vec![dev("aa:00:00:00:00:01", [10, 0, 0, 5], "Desk")],
                offline: vec![dev("aa:00:00:00:00:02", [10, 0, 0, 9], "Old phone")],
                not_current: HashSet::new(),
            },
        );
        parts.insert(
            "other".to_owned(),
            Polled {
                now: Seen::new(),
                offline: vec![dev("aa:00:00:00:00:03", [10, 0, 0, 5], "Gone laptop")],
                not_current: HashSet::new(),
            },
        );
        let view = ArcSwap::from_pointee(Leases::new());
        rebuild(&parts, &HashMap::new(), &view, &HashSet::new());
        let leases = view.load_full();
        let desk = &leases[&Ipv4Addr::new(10, 0, 0, 5)];
        assert_eq!(
            (desk.hostname.as_deref(), desk.offline),
            (Some("Desk"), false)
        );
        let phone = &leases[&Ipv4Addr::new(10, 0, 0, 9)];
        assert_eq!(
            (phone.hostname.as_deref(), phone.offline),
            (Some("Old phone"), true)
        );
    }

    /// REQ: API-002, T8.2 (ADR-181) — a router held back is logged when it is first held and when
    /// its reason changes, not at every round; one no longer held is forgotten, so it is logged
    /// again if it is held again.
    #[test]
    fn api_002_a_held_router_is_logged_once_per_reason() {
        let mut held = HashMap::new();
        let v = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
                .collect()
        };
        assert_eq!(
            held_now(&mut held, v(&[("evil", "a")])),
            v(&[("evil", "a")])
        );
        assert_eq!(held_now(&mut held, v(&[("evil", "a")])), v(&[]));
        assert_eq!(
            held_now(&mut held, v(&[("evil", "b")])),
            v(&[("evil", "b")])
        );
        assert_eq!(held_now(&mut held, v(&[])), v(&[]));
        assert_eq!(
            held_now(&mut held, v(&[("evil", "b")])),
            v(&[("evil", "b")])
        );
    }

    /// REQ: T8.2 (ADR-224) — RouterOS durations, both spellings; `never`, and anything else that
    /// isn't a time, is no date.
    #[test]
    fn t8_2_routeros_durations() {
        assert_eq!(
            routeros_secs("1w2d3h4m5s"),
            Some(604_800 + 2 * 86_400 + 3 * 3_600 + 245)
        );
        assert_eq!(routeros_secs("5m33s"), Some(333));
        assert_eq!(routeros_secs("2s340ms"), Some(2));
        assert_eq!(routeros_secs("01:02:03"), Some(3_723));
        assert_eq!(routeros_secs("never"), None);
        assert_eq!(routeros_secs(""), None);
        assert_eq!(routeros_secs("5"), None);
        // A documented value that isn't a time, an overflow, a sign, a mixed spelling: no date.
        assert_eq!(routeros_secs("sometime"), None);
        assert_eq!(routeros_secs("99999999999999999999w"), None);
        assert_eq!(routeros_secs("40000000000000w"), None);
        assert_eq!(routeros_secs("-1s"), None);
        assert_eq!(routeros_secs("1d02:03:04"), None);
    }

    /// REQ: T8.2 (ADR-224) — MikroTik leases: bound ones are connected (their active address and
    /// MAC), named by the comment over the host name; a static lease not bound now is offline,
    /// kept when named and seen within the window (or never seen), never over a connected
    /// device's address; dynamic leases that aren't bound, and disabled ones, are skipped.
    #[test]
    fn t8_2_mikrotik_leases_bound_and_static() {
        let v = serde_json::json!([
            {".id": "*1", "address": "192.168.88.10", "active-address": "192.168.88.10",
             "mac-address": "AA:BB:CC:00:00:01", "active-mac-address": "AA:BB:CC:00:00:01",
             "host-name": "android-1", "comment": "Kitchen tablet\nsecond line", "status": "bound",
             "dynamic": "false", "disabled": "false", "last-seen": "12s"},
            {".id": "*2", "address": "pool1", "active-address": "192.168.88.200",
             "mac-address": "aa:bb:cc:00:00:02", "active-mac-address": "aa:bb:cc:00:00:02",
             "host-name": "roku", "status": "bound", "dynamic": "true", "disabled": "false"},
            {".id": "*3", "address": "192.168.88.20", "mac-address": "aa:bb:cc:00:00:03",
             "comment": "Printer", "status": "waiting", "dynamic": "false", "disabled": "false",
             "last-seen": "2d4h"},
            {".id": "*4", "address": "192.168.88.21", "mac-address": "aa:bb:cc:00:00:04",
             "host-name": "old-laptop", "status": "waiting", "dynamic": "false",
             "disabled": "false", "last-seen": "9w"},
            {".id": "*5", "address": "192.168.88.22", "mac-address": "aa:bb:cc:00:00:05",
             "status": "waiting", "dynamic": "false", "disabled": "false", "last-seen": "1h"},
            {".id": "*6", "address": "192.168.88.23", "mac-address": "aa:bb:cc:00:00:06",
             "comment": "Spare phone", "status": "waiting", "dynamic": "false",
             "disabled": "false", "last-seen": "never"},
            {".id": "*7", "address": "192.168.88.10", "mac-address": "aa:bb:cc:00:00:07",
             "comment": "Moved away", "status": "waiting", "dynamic": "false",
             "disabled": "false", "last-seen": "1d"},
            {".id": "*8", "address": "192.168.88.24", "mac-address": "aa:bb:cc:00:00:08",
             "comment": "Turned off", "status": "waiting", "dynamic": "false",
             "disabled": "true", "last-seen": "1h"},
            {".id": "*9", "address": "192.168.88.25", "mac-address": "aa:bb:cc:00:00:09",
             "host-name": "expired", "status": "waiting", "dynamic": "true",
             "disabled": "false", "last-seen": "1h"}
        ]);
        let dev = |m: &str, ip: [u8; 4], n: &str| -> Device {
            (m.to_owned(), Ipv4Addr::from(ip), Some(n.to_owned()))
        };
        let rows = mikrotik_rows(&serde_json::to_vec(&v).unwrap()).unwrap();
        let p = mikrotik_leases(&rows, Some(30 * 86_400)).unwrap();
        assert_eq!(
            p.now,
            vec![
                dev("aa:bb:cc:00:00:01", [192, 168, 88, 10], "Kitchen tablet"),
                dev("aa:bb:cc:00:00:02", [192, 168, 88, 200], "roku"),
            ]
        );
        assert_eq!(
            p.offline,
            vec![
                dev("aa:bb:cc:00:00:03", [192, 168, 88, 20], "Printer"),
                dev("aa:bb:cc:00:00:06", [192, 168, 88, 23], "Spare phone"),
            ]
        );
        // `offline_days = 0`: only the connected devices.
        let p = mikrotik_leases(&rows, None).unwrap();
        assert_eq!((p.now.len(), p.offline.len()), (2, 0));
        // Not a lease list (an error object): the read fails (ADR-224), and keeps the last list.
        assert!(mikrotik_rows(br#"{"error": 401}"#).is_err());
    }

    /// REQ: T8.2 — OPNsense leases, whichever DHCP server answered.
    #[test]
    fn opnsense_leases_any_backend() {
        let isc = serde_json::json!({"rows": [{"address": "10.0.0.5", "mac": "00:11:22:33:44:55", "hostname": "nas"}]});
        let kea = serde_json::json!({"rows": [{"address": "10.0.0.6", "hwaddr": "00:11:22:33:44:66", "hostname": "*"}]});
        assert_eq!(
            opnsense_leases(&isc),
            vec![(
                "00:11:22:33:44:55".into(),
                Ipv4Addr::new(10, 0, 0, 5),
                Some("nas".into())
            )]
        );
        assert_eq!(
            opnsense_leases(&kea),
            vec![("00:11:22:33:44:66".into(), Ipv4Addr::new(10, 0, 0, 6), None)]
        );
        assert_eq!(base64(b"key:secret"), "a2V5OnNlY3JldA==");
    }

    fn dev(mac: &str, ip: [u8; 4], name: &str) -> Device {
        (mac.to_owned(), Ipv4Addr::from(ip), Some(name.to_owned()))
    }

    fn polled(now: Vec<Device>) -> Polled {
        Polled {
            now,
            offline: Seen::new(),
            not_current: HashSet::new(),
        }
    }

    /// (Also used by the MikroTik tests.)
    pub(super) fn parts(routers: Vec<(&str, Polled)>) -> HashMap<String, Polled> {
        routers
            .into_iter()
            .map(|(name, p)| (name.to_owned(), p))
            .collect()
    }

    /// The view `rebuild` makes of `parts`, with `stale` routers.
    pub(super) fn view_of(parts: &HashMap<String, Polled>, stale: &[&str]) -> Leases {
        let view = ArcSwap::from_pointee(Leases::new());
        let stale: HashSet<String> = stale.iter().map(|s| (*s).to_owned()).collect();
        rebuild(parts, &HashMap::new(), &view, &stale);
        (**view.load()).clone()
    }

    /// The lease at `ip` and whether it can identify a device.
    pub(super) fn at(v: &Leases, ip: [u8; 4]) -> (Option<String>, bool, bool) {
        let l = &v[&Ipv4Addr::from(ip)];
        (
            l.hostname.clone(),
            l.unsure,
            crate::devices::eligible(l).is_some(),
        )
    }

    /// REQ: FLT-006 (ADR-183) — routers that give one address different MACs (or two rows of one
    /// router that do) leave it `unsure`: it still names the address, and identifies nothing.
    /// The same MAC written two ways (`:` and `-`, any case) is the same MAC.
    #[test]
    fn flt_006_routers_disagreeing_on_an_address_mark_it_unsure() {
        let p = parts(vec![
            (
                "udm",
                polled(vec![
                    dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Desk"),
                    dev("aa:bb:cc:00:00:02", [10, 0, 0, 6], "Phone"),
                    dev("aa:bb:cc:00:00:03", [10, 0, 0, 7], "TV"),
                    dev("aa:bb:cc:00:00:04", [10, 0, 0, 8], "Old"),
                    dev("aa:bb:cc:00:00:05", [10, 0, 0, 8], "New"),
                ]),
            ),
            (
                "opn",
                polled(vec![
                    dev("aa:bb:cc:00:00:09", [10, 0, 0, 5], "Other"),
                    dev("aa-bb-cc-00-00-03", [10, 0, 0, 7], "TV"),
                ]),
            ),
        ]);
        let v = view_of(&p, &[]);
        // Two routers, two MACs.
        assert!(at(&v, [10, 0, 0, 5]).1);
        assert!(!at(&v, [10, 0, 0, 5]).2);
        // One MAC, one address: sure.
        assert_eq!(at(&v, [10, 0, 0, 6]), (Some("Phone".into()), false, true));
        // The same MAC in two spellings is not a disagreement.
        assert_eq!(at(&v, [10, 0, 0, 7]), (Some("TV".into()), false, true));
        // Two rows of one router.
        assert!(at(&v, [10, 0, 0, 8]).1);
        assert!(!at(&v, [10, 0, 0, 8]).2);
    }

    /// REQ: FLT-006 (ADR-183) — UniFi gives a connected client without a current `ip` the address
    /// it had (`last_ip`): that names the address, but a device there can't be identified by it.
    #[test]
    fn flt_006_unifi_client_without_a_current_address_is_unsure() {
        let sta = serde_json::json!({"data": [
            {"mac": "AA:BB:CC:00:00:01", "ip": "192.168.1.20", "name": "Desk"},
            {"mac": "AA:BB:CC:00:00:02", "last_ip": "192.168.1.21", "name": "Phone"},
            {"mac": "aa:bb:cc:00:00:03", "ip": "", "last_ip": "192.168.1.22", "name": "TV"},
            {"mac": "aa:bb:cc:00:00:04", "ip": "fe80::1", "fixed_ip": "192.168.1.23",
             "use_fixedip": true, "name": "NAS"}
        ]});
        let not_current = unifi_not_current(&sta);
        let mut listed: Vec<&str> = not_current.iter().map(String::as_str).collect();
        listed.sort_unstable();
        assert_eq!(
            listed,
            [
                "aa:bb:cc:00:00:02",
                "aa:bb:cc:00:00:03",
                "aa:bb:cc:00:00:04"
            ]
        );
        let p = parts(vec![(
            "udm",
            Polled {
                now: unifi_clients(&sta),
                offline: Seen::new(),
                not_current,
            },
        )]);
        let v = view_of(&p, &[]);
        assert_eq!(
            at(&v, [192, 168, 1, 20]),
            (Some("Desk".into()), false, true),
            "a client with a current address"
        );
        for (ip, name) in [(21, "Phone"), (22, "TV"), (23, "NAS")] {
            assert_eq!(
                at(&v, [192, 168, 1, ip]),
                (Some(name.into()), true, false),
                "{name} names its address, and identifies nothing there"
            );
        }
    }

    /// REQ: FLT-006, CLU-002 (ADR-183) — the rows a silent router still lists say so, on this node
    /// and, in the answer a member gives, on the others: `stale` (written only when true, so an
    /// earlier node reads the old form plus a field it ignores) next to `unsure`. A node that
    /// reads it counts them toward nothing and withholds nothing for them; the node that owns the
    /// router keeps the address withheld.
    #[test]
    fn flt_006_a_stale_routers_rows_say_so_on_the_wire() {
        let p = parts(vec![
            (
                "udm",
                polled(vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Desk")]),
            ),
            (
                "opn",
                polled(vec![dev("aa:bb:cc:00:00:02", [10, 0, 0, 6], "Phone")]),
            ),
        ]);
        let v = view_of(&p, &["udm"]);
        let wire = |ip: [u8; 4]| serde_json::to_value(&v[&Ipv4Addr::from(ip)]).unwrap();
        let stale = wire([10, 0, 0, 5]);
        assert_eq!(stale["unsure"], true, "{stale}");
        assert_eq!(stale["stale"], true, "{stale}");
        let fresh = wire([10, 0, 0, 6]);
        assert!(
            fresh.get("stale").is_none() && fresh.get("unsure").is_none(),
            "{fresh}"
        );
    }

    /// REQ: FLT-006 (ADR-183) — a router silent for more than 900 seconds is stale: its bindings
    /// are `unsure`, and an address another (fresh) router reports is the fresh one's.
    #[test]
    fn flt_006_a_router_silent_for_15_minutes_is_unsure() {
        let last_ok: HashMap<String, u64> =
            [("udm".to_owned(), 100), ("opn".to_owned(), 900)].into();
        assert!(stale_routers(&last_ok, 100 + STALE_AFTER_S).is_empty());
        assert_eq!(
            stale_routers(&last_ok, 100 + STALE_AFTER_S + 1),
            HashSet::from(["udm".to_owned()])
        );
        assert_eq!(
            stale_routers(&last_ok, 900 + STALE_AFTER_S + 1).len(),
            2,
            "both, later"
        );

        let p = parts(vec![
            (
                "udm",
                polled(vec![
                    dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Desk (stale)"),
                    dev("aa:bb:cc:00:00:02", [10, 0, 0, 6], "Phone"),
                ]),
            ),
            (
                "opn",
                polled(vec![dev(
                    "aa:bb:cc:00:00:07",
                    [10, 0, 0, 5],
                    "Desk (fresh)",
                )]),
            ),
        ]);
        // Both fresh: .6 is sure (the two routers disagree about .5, which is not this test's).
        let fresh = view_of(&p, &[]);
        assert_eq!(
            at(&fresh, [10, 0, 0, 6]),
            (Some("Phone".into()), false, true)
        );
        assert!(at(&fresh, [10, 0, 0, 5]).1);
        // udm silent: its lease at .6 is unsure; .5 is the fresh router's, and sure.
        let stale = view_of(&p, &["udm"]);
        assert_eq!(
            at(&stale, [10, 0, 0, 6]),
            (Some("Phone".into()), true, false)
        );
        assert_eq!(
            at(&stale, [10, 0, 0, 5]),
            (Some("Desk (fresh)".into()), false, true),
            "a fresh router's binding for the same address is the one shown, and sure"
        );
        // The stale router's other MAC at .5 is no disagreement: stale data marks nothing.
        let alone = parts(vec![(
            "udm",
            polled(vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Desk")]),
        )]);
        assert!(at(&view_of(&alone, &["udm"]), [10, 0, 0, 5]).1);
        assert!(!at(&view_of(&alone, &[]), [10, 0, 0, 5]).1);
    }

    /// REQ: FLT-006 (ADR-183) — silence is counted on a monotonic clock with saturating
    /// arithmetic: a "last answer" after "now" (a clock that stepped) neither panics nor makes a
    /// router stale.
    #[test]
    fn flt_006_silence_survives_a_clock_step() {
        let last_ok: HashMap<String, u64> = [
            ("a".to_owned(), 5_000),
            ("b".to_owned(), u64::MAX),
            ("c".to_owned(), 0),
        ]
        .into();
        let at_1000 = stale_routers(&last_ok, 1_000);
        assert!(at_1000.contains("c"), "silent since 0");
        assert!(!at_1000.contains("a"), "a last answered after now");
        assert!(!at_1000.contains("b"), "b last answered far after now");
        assert!(stale_routers(&last_ok, 0).is_empty());
        assert_eq!(
            stale_routers(&last_ok, u64::MAX),
            HashSet::from(["a".to_owned(), "c".to_owned()]),
            "only the routers that really are silent"
        );
    }

    /// REQ: FLT-006 (ADR-183) — what the view says doesn't depend on the order a `HashMap` of
    /// routers happens to iterate in: stale routers by name, then fresh ones by name, a later
    /// router naming an address over an earlier one (and, within one router, a later row for a
    /// connected client, the first for an offline one, as before).
    #[test]
    fn flt_006_rebuild_is_deterministic() {
        for round in 0..32 {
            // A fresh map each time, with its own random hasher; the insertion order varies too.
            let mut routers = vec![
                (
                    "a-fresh",
                    Polled {
                        now: vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "from a")],
                        offline: vec![
                            dev("aa:bb:cc:00:00:11", [10, 0, 0, 9], "a first"),
                            dev("aa:bb:cc:00:00:12", [10, 0, 0, 9], "a second"),
                        ],
                        not_current: HashSet::new(),
                    },
                ),
                (
                    "b-fresh",
                    Polled {
                        now: vec![
                            dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "from b first"),
                            dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "from b last"),
                        ],
                        offline: vec![dev("aa:bb:cc:00:00:13", [10, 0, 0, 9], "b offline")],
                        not_current: HashSet::new(),
                    },
                ),
                (
                    "z-stale",
                    polled(vec![dev(
                        "aa:bb:cc:00:00:01",
                        [10, 0, 0, 5],
                        "from z (stale)",
                    )]),
                ),
            ];
            if round % 2 == 1 {
                routers.reverse();
            }
            let p: HashMap<String, Polled> = parts(routers);
            let v = view_of(&p, &["z-stale"]);
            assert_eq!(
                v[&Ipv4Addr::new(10, 0, 0, 5)].hostname.as_deref(),
                Some("from b last"),
                "round {round}: a fresh router beats a stale one, the later name the earlier, the last row the first"
            );
            let off = &v[&Ipv4Addr::new(10, 0, 0, 9)];
            assert_eq!(
                (off.hostname.as_deref(), off.offline),
                (Some("b offline"), true),
                "round {round}"
            );
        }
        // Within one router the first offline row (the most recently seen) names the address.
        let one = parts(vec![(
            "a",
            Polled {
                now: Seen::new(),
                offline: vec![
                    dev("aa:bb:cc:00:00:11", [10, 0, 0, 9], "newest"),
                    dev("aa:bb:cc:00:00:12", [10, 0, 0, 9], "older"),
                ],
                not_current: HashSet::new(),
            },
        )]);
        assert_eq!(
            view_of(&one, &[])[&Ipv4Addr::new(10, 0, 0, 9)]
                .hostname
                .as_deref(),
            Some("newest")
        );
    }

    /// REQ: FLT-006 (ADR-183) — one MAC at two or more addresses (a range extender or a bridge
    /// shares its MAC) identifies a device at none of them: every one of its addresses is
    /// `unsure`, across rows and across fresh routers; another device's address is not.
    #[test]
    fn flt_006_one_mac_at_two_addresses_does_not_identify() {
        let p = parts(vec![
            (
                "udm",
                polled(vec![
                    dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Extender"),
                    dev("AA:BB:CC:00:00:01", [10, 0, 0, 6], "Behind it"),
                    dev("aa:bb:cc:00:00:02", [10, 0, 0, 7], "Phone"),
                    dev("aa:bb:cc:00:00:03", [10, 0, 0, 8], "Moved"),
                ]),
            ),
            (
                "opn",
                polled(vec![dev("aa-bb-cc-00-00-03", [10, 0, 0, 9], "Moved (opn)")]),
            ),
        ]);
        let v = view_of(&p, &[]);
        for ip in [5, 6, 8, 9] {
            let (_, unsure, can) = at(&v, [10, 0, 0, ip]);
            assert!(unsure && !can, "10.0.0.{ip}");
        }
        assert_eq!(at(&v, [10, 0, 0, 7]), (Some("Phone".into()), false, true));
        // A stale router's second address for a MAC isn't counted against a fresh router.
        let mixed = parts(vec![
            (
                "udm",
                polled(vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "old address")]),
            ),
            (
                "opn",
                polled(vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 6], "new address")]),
            ),
        ]);
        let v = view_of(&mixed, &["udm"]);
        assert_eq!(
            at(&v, [10, 0, 0, 6]),
            (Some("new address".into()), false, true)
        );
        assert!(
            at(&v, [10, 0, 0, 5]).1,
            "and the stale one is unsure by itself"
        );
    }

    /// REQ: FLT-006 (ADR-183) — silence isn't age: a router read once an hour is never silent, yet
    /// what it says can be an hour old. So while the routers feed identification they are read at
    /// least every 10 minutes (600 s), whatever `interval_secs` is (and only then: a node that
    /// identifies no device by MAC reads at the configured pace), so that a read that fails is asked
    /// again, every 15 s, well inside the 15 minutes (900 s) after which an answer is stale.
    #[test]
    fn flt_006_a_router_read_less_often_than_15_minutes_does_not_identify() {
        // `interval_secs = 3600`: the effective pace is 600 s while they identify, 3600 s otherwise.
        assert_eq!(next_poll_secs(false, 3600, true), 600);
        assert_eq!(next_poll_secs(false, 3600, false), 3600);
        // A shorter interval is kept; a failing router is still asked again at once.
        assert_eq!(next_poll_secs(false, 300, true), 300);
        assert_eq!(next_poll_secs(false, 900, true), 600);
        assert_eq!(next_poll_secs(true, 3600, true), 15);
        assert_eq!(next_poll_secs(true, 3600, false), 15);
        assert_eq!(u64::from(IDENTIFY_POLL_MAX_S), 600);
        assert_eq!(STALE_AFTER_S, 900, "the staleness bound is unchanged");
        assert!(
            u64::from(IDENTIFY_POLL_MAX_S) + 15 * 5 <= STALE_AFTER_S,
            "at least five retries fit between the longest wait and the bound"
        );
        // And a binding older than that is unsure: the router that gave it is stale at 901 s.
        let last_ok: HashMap<String, u64> = [("udm".to_owned(), 0)].into();
        assert!(stale_routers(&last_ok, STALE_AFTER_S).is_empty());
        assert!(stale_routers(&last_ok, STALE_AFTER_S + 1).contains("udm"));
        let p = parts(vec![(
            "udm",
            polled(vec![dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "Desk")]),
        )]);
        assert_eq!(
            at(&view_of(&p, &[]), [10, 0, 0, 5]),
            (Some("Desk".into()), false, true)
        );
        assert_eq!(
            at(&view_of(&p, &["udm"]), [10, 0, 0, 5]),
            (Some("Desk".into()), true, false)
        );
    }

    /// REQ: FLT-006 (ADR-183) — a router's rows whose MAC can't identify a device (empty, all zero,
    /// multicast, a form that isn't read) are counted, for the log line that says once per router
    /// why those addresses fall back.
    #[test]
    fn flt_006_rows_whose_mac_cannot_identify_are_counted() {
        let rows = vec![
            dev("aa:bb:cc:00:00:01", [10, 0, 0, 5], "ok"),
            dev("AA-BB-CC-00-00-02", [10, 0, 0, 6], "ok too"),
            dev("", [10, 0, 0, 7], "empty"),
            dev("00:00:00:00:00:00", [10, 0, 0, 8], "zero"),
            dev("01:00:5e:00:00:01", [10, 0, 0, 9], "multicast"),
            dev("aabb.ccdd.eeff", [10, 0, 0, 10], "dotted"),
        ];
        assert_eq!(unusable_macs(&rows), 4);
        assert_eq!(unusable_macs(&rows[..2]), 0);
        assert_eq!(unusable_macs(&Seen::new()), 0);
    }

    /// A router of `kind` at `url`, as the config file gives it (only what the tests read).
    fn router(kind: &str, url: &str) -> RouterConfig {
        let mut v = serde_json::json!({"name": "r", "type": kind, "url": url});
        if kind == "fritzbox" {
            v["client_subnets"] = serde_json::json!(["192.168.40.0/24"]);
        }
        serde_json::from_value(v).unwrap()
    }

    /// REQ: T8.2, FLT-006 (ADR-207) — a FRITZ!Box keeps its own `interval_secs` while the rounds
    /// come faster (another router failing: every 15 s; another router's shorter interval), is
    /// never read later than that interval allows, is asked again in every round while its own read
    /// fails, and is read at least every 600 s while the routers feed identification. A UniFi
    /// console is read in every round, as before.
    #[test]
    fn t8_2_fritzbox_keeps_its_interval_while_another_router_fails() {
        // The seconds within an hour at which `r` is read, with a round every `pace` seconds.
        let reads = |r: &RouterConfig, pace: u32, failing: bool, identifies: bool| -> Vec<u64> {
            let mut last = None;
            let mut at = Vec::new();
            for now in (0..=3_600_u64).step_by(usize::try_from(pace).unwrap()) {
                if read_in_round(r, failing, Backoff::default(), last, now, pace, identifies) {
                    last = Some(now);
                    at.push(now);
                }
            }
            at
        };
        let gaps = |at: &[u64]| at.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
        let mut fritz = router("fritzbox", "http://192.168.40.1:49000");
        fritz.interval_secs = 300;
        // Another router failing: a round every 15 s; the box is read every 300 s.
        let at = reads(&fritz, 15, false, false);
        assert_eq!(at.first(), Some(&0), "read when it hasn't been yet");
        assert_eq!(gaps(&at), vec![300; 12], "{at:?}");
        // Another router at `interval_secs = 30`: the same.
        assert_eq!(gaps(&reads(&fritz, 30, false, false)), vec![300; 12]);
        // Rounds every 200 s: read in each one, so never later than its interval.
        assert!(
            gaps(&reads(&fritz, 200, false, false))
                .iter()
                .all(|g| *g <= 300)
        );
        // Its own read failing: asked again in every round, as before.
        assert_eq!(reads(&fritz, 15, true, false).len(), 241);
        // Feeding identification: at least every 600 s, whatever its interval says.
        fritz.interval_secs = 3_600;
        assert_eq!(gaps(&reads(&fritz, 15, false, true)), vec![600; 6]);
        assert_eq!(gaps(&reads(&fritz, 15, false, false)), vec![3_600]);
        // Every other kind: every round.
        let unifi = router("unifi", "https://192.168.1.1");
        assert_eq!(reads(&unifi, 15, false, false).len(), 241);
        assert_eq!(reads(&unifi, 15, false, true).len(), 241);
    }

    /// How a simulated read ends: it succeeds, fails before the host entries, fails in them, or
    /// fails after the box was sent the credentials (ADR-208).
    /// (Also used by the FRITZ!Box tests, to put a real read's outcome on this schedule.)
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Read {
        Ok,
        FailsBefore,
        FailsInEntries,
        FailsSignIn,
    }

    /// The rounds of `run` for `secs` seconds, as its decisions go (`round_order`,
    /// `read_in_round`, `next_poll_secs`, the entry failures), with no time spent reading: the
    /// seconds each router is read at. `read(name, now)` says how that read ends.
    pub(super) fn simulate(
        routers: &[RouterConfig],
        identifies: bool,
        secs: u64,
        read: &dyn Fn(&str, u64) -> Read,
    ) -> HashMap<String, Vec<u64>> {
        let interval = routers
            .iter()
            .map(|r| r.interval_secs.max(30))
            .min()
            .unwrap_or(300);
        let mut failing: HashMap<String, bool> = HashMap::new();
        let mut entry_failures: HashMap<String, Backoff> = HashMap::new();
        let mut read_at: HashMap<String, u64> = HashMap::new();
        let mut reads: HashMap<String, Vec<u64>> = HashMap::new();
        let mut now = 0;
        while now <= secs {
            for r in round_order(routers, &failing) {
                let name = r.name.to_string();
                let pace = next_poll_secs(failing.values().any(|f| *f), interval, identifies);
                if !read_in_round(
                    r,
                    failing.get(&name).copied().unwrap_or(false),
                    entry_failures.get(&name).copied().unwrap_or_default(),
                    read_at.get(&name).copied(),
                    now,
                    pace,
                    identifies,
                ) {
                    continue;
                }
                read_at.insert(name.clone(), now);
                reads.entry(name.clone()).or_default().push(now);
                let ended = read(&name, now);
                failing.insert(name.clone(), ended != Read::Ok);
                if ended == Read::Ok {
                    entry_failures.remove(&name);
                } else if matches!(ended, Read::FailsInEntries | Read::FailsSignIn) {
                    let b = entry_failures.entry(name).or_default();
                    b.failures += 1;
                    b.sign_in = ended == Read::FailsSignIn;
                }
            }
            now += u64::from(next_poll_secs(
                failing.values().any(|f| *f),
                interval,
                identifies,
            ));
        }
        reads
    }

    /// A FRITZ!Box named `name`, read every `interval_secs`.
    pub(super) fn fritz(name: &'static str, interval_secs: u32) -> RouterConfig {
        let mut r = router("fritzbox", "http://192.168.40.1:49000");
        r.name = name.into();
        r.interval_secs = interval_secs;
        r
    }

    /// REQ: T8.2, FLT-006 (ADR-183, ADR-207) — with two FRITZ!Boxes, one that recovers doesn't make
    /// the other late: a round reads the other routers, then the failing boxes, then the rest, so a
    /// box decides to wait knowing the next round's pace, and is read at least every 600 s while
    /// the routers feed identification.
    #[test]
    fn t8_2_a_fritzbox_is_not_read_late_when_another_recovers() {
        let mut udm = router("unifi", "https://192.168.1.1");
        udm.name = "udm".into();
        let names = |order: Vec<&RouterConfig>| {
            order.iter().map(|r| r.name.to_string()).collect::<Vec<_>>()
        };
        let file = vec![fritz("a", 600), udm, fritz("b", 600), fritz("c", 600)];
        let failing: HashMap<String, bool> =
            [("c".to_owned(), true), ("a".to_owned(), false)].into();
        assert_eq!(names(round_order(&file, &failing)), ["udm", "c", "a", "b"]);
        assert_eq!(
            names(round_order(&file, &HashMap::new())),
            ["udm", "a", "b", "c"]
        );
        // `a` then `b` in the file; `b` fails until 570 s, then reads fine.
        let reads = simulate(
            &[fritz("a", 600), fritz("b", 600)],
            true,
            3_600,
            &|name, now| {
                if name != "b" || now >= 570 {
                    Read::Ok
                } else {
                    Read::FailsBefore
                }
            },
        );
        let a = &reads["a"];
        assert!(
            a.contains(&570),
            "read in the round where b recovers: {a:?}"
        );
        assert!(a.windows(2).all(|w| w[1] - w[0] <= 600), "{a:?}");
        let b = &reads["b"];
        assert_eq!(b.iter().filter(|t| **t <= 570).count(), 39, "{b:?}");
    }

    /// REQ: T8.2, FLT-006 (ADR-183, ADR-207) — a FRITZ!Box whose read fails in its host entries (a
    /// full read each time) is asked again after 15, 30, 60, 120, then every 240 s, never later
    /// than its own interval: five tries before its last answer is 900 s old. One whose reads fail
    /// only before them (the description or the count) is asked again every 15 s, as before; only
    /// an answer ends the backoff. Other router kinds are read in every round, failing or not.
    #[test]
    fn t8_2_fritzbox_backs_off_after_a_failure_in_its_entries() {
        assert_eq!(
            (1..=7).map(entry_backoff_secs).collect::<Vec<_>>(),
            [15, 30, 60, 120, 240, 240, 240]
        );
        assert_eq!(entry_backoff_secs(u32::MAX), 240);
        let gaps = |at: &[u64]| at.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
        let from_600 =
            |fails: Read| move |_: &str, now: u64| if now < 600 { Read::Ok } else { fails };
        // Read at 0; from 600 s on, every read fails in the entries.
        let entries = simulate(
            &[fritz("box", 600)],
            true,
            1_800,
            &from_600(Read::FailsInEntries),
        );
        let at = &entries["box"];
        assert_eq!(
            gaps(at),
            [600, 15, 30, 60, 120, 240, 240, 240, 240],
            "{at:?}"
        );
        assert_eq!(
            at.iter().filter(|t| (600..900).contains(*t)).count(),
            5,
            "five tries before the answer read at 0 is 900 s old: {at:?}"
        );
        // Failing before the entries: every round, 15 s apart.
        let before = simulate(
            &[fritz("box", 600)],
            true,
            1_800,
            &from_600(Read::FailsBefore),
        );
        assert!(gaps(&before["box"])[1..].iter().all(|g| *g == 15));
        assert_eq!(before["box"].len(), 82);
        // An answer ends the backoff: back to its own interval.
        let recovers = simulate(&[fritz("box", 600)], true, 1_800, &|_, now| {
            if (600..630).contains(&now) {
                Read::FailsInEntries
            } else {
                Read::Ok
            }
        });
        assert_eq!(gaps(&recovers["box"]), [600, 15, 30, 600]);
        // A read that fails in the entries, then one that fails before them, and so on: only an
        // answer ends the backoff, so a failure before the entries leaves the wait where it is.
        let nth = std::cell::Cell::new(0_u32);
        let alternating = simulate(&[fritz("box", 600)], true, 1_800, &|_, now| {
            if now < 600 {
                return Read::Ok;
            }
            let i = nth.get();
            nth.set(i + 1);
            if i.is_multiple_of(2) {
                Read::FailsInEntries
            } else {
                Read::FailsBefore
            }
        });
        assert_eq!(
            gaps(&alternating["box"]),
            [600, 15, 15, 30, 30, 60, 60, 120, 120, 240, 240, 240]
        );
        // Never longer than its own interval.
        let short = simulate(&[fritz("box", 60)], false, 1_200, &|_, now| {
            if now < 60 {
                Read::Ok
            } else {
                Read::FailsInEntries
            }
        });
        assert!(gaps(&short["box"]).iter().all(|g| *g <= 60), "{short:?}");
        // Other kinds, failing: every round.
        let mut udm = router("unifi", "https://192.168.1.1");
        udm.name = "udm".into();
        let three = Backoff {
            failures: 3,
            sign_in: false,
        };
        assert!(read_in_round(&udm, true, three, Some(0), 15, 15, true));
    }

    /// REQ: T8.2, FLT-006 (ADR-208) — a FRITZ!Box whose reads fail after it was sent the
    /// credentials (a wrong password, a user without the right, a box that stops answering) is
    /// asked again after 15, 30, 60, 120, then every 240 s whatever its own interval, even the
    /// shortest (30 s): a wrong password is never sent every 30 s. A failure in the host list
    /// itself still waits no longer than the box's interval, as before (ADR-207).
    #[test]
    fn t8_2_fritzbox_a_failed_sign_in_waits_up_to_240_s_whatever_its_interval() {
        let gaps = |at: &[u64]| at.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
        // Read every 30 s; from 60 s on, every read fails.
        let from_60 =
            |fails: Read| move |_: &str, now: u64| if now < 60 { Read::Ok } else { fails };
        for identifies in [false, true] {
            let signed = simulate(
                &[fritz("box", 30)],
                identifies,
                1_200,
                &from_60(Read::FailsSignIn),
            );
            assert_eq!(
                gaps(&signed["box"]),
                [30, 30, 15, 30, 60, 120, 240, 240, 240],
                "identifies {identifies}: {signed:?}"
            );
            let list = simulate(
                &[fritz("box", 30)],
                identifies,
                1_200,
                &from_60(Read::FailsInEntries),
            );
            assert!(
                gaps(&list["box"]).iter().all(|g| *g <= 30),
                "identifies {identifies}: {list:?}"
            );
        }
    }

    /// REQ: FLT-006 (ADR-207) — a FRITZ!Box whose `client_subnets` change no longer points at the
    /// device it was read from, so its answer is dropped at once (the rows of a network it no
    /// longer lists don't wait for its next read); a change of its timing keeps the answer.
    #[test]
    fn flt_006_fritzbox_subnet_change_drops_its_answer() {
        let mut both = router("fritzbox", "http://192.168.40.1:49000");
        both.client_subnets = vec!["192.168.40.0/24".into(), "192.168.41.0/24".into()];
        let mut narrowed = both.clone();
        narrowed.client_subnets.truncate(1);
        assert!(!same_device(&both, &narrowed));
        let mut slower = both.clone();
        slower.interval_secs = 900;
        assert!(same_device(&both, &slower));
        assert!(same_device(&both, &both.clone()));
    }

    /// REQ: T8.2, CLU-009 (ADR-207) — a Helm resolver pod doesn't read a FRITZ!Box (a full member
    /// does, and the pods get its names over `devices.names`); it reads UniFi and OPNsense as
    /// before, and a full member reads every kind.
    #[test]
    fn clu_009_resolver_pod_does_not_read_a_fritzbox() {
        assert!(!read_here(true, RouterKind::Fritzbox));
        assert!(read_here(false, RouterKind::Fritzbox));
        for kind in [RouterKind::Unifi, RouterKind::Opnsense] {
            assert!(read_here(true, kind), "{kind:?} on a resolver pod");
            assert!(read_here(false, kind), "{kind:?} on a full member");
        }
    }

    /// REQ: T8.2, CLU-009 (ADR-224) — a Helm resolver pod doesn't read a MikroTik router, as it
    /// doesn't read a FRITZ!Box: every read sends the password, which would have to be in every pod.
    /// A full member reads it, and the pods get its names over `devices.names`.
    #[test]
    fn clu_009_resolver_pod_does_not_read_a_mikrotik() {
        assert!(!read_here(true, RouterKind::Mikrotik));
        assert!(read_here(false, RouterKind::Mikrotik));
    }

    /// REQ: FLT-006 (ADR-183, ADR-207) — a router read over plain `http://`, of any kind, counts as
    /// unauthenticated (for the run-time warning while its list identifies devices), as one whose
    /// certificate isn't checked does; `https://` with a checked certificate doesn't.
    #[test]
    fn flt_006_plain_http_router_counts_as_unauthenticated() {
        for kind in ["unifi", "opnsense", "fritzbox"] {
            let plain = unauthenticated(&router(kind, "http://192.168.1.1")).unwrap();
            assert!(plain.0.contains("plain http://"), "{kind}: {plain:?}");
            assert!(plain.1.contains("https://"), "{kind}: {plain:?}");
            let mut unchecked = router(kind, "https://192.168.1.1");
            unchecked.tls_insecure_skip_verify = true;
            let why = unauthenticated(&unchecked).unwrap();
            assert!(
                why.0.contains("tls_insecure_skip_verify"),
                "{kind}: {why:?}"
            );
            assert_eq!(
                unauthenticated(&router(kind, "https://192.168.1.1")),
                None,
                "{kind}"
            );
        }
    }

    /// A self-signed certificate marked as a CA, naming `fritz.box` (a FRITZ!Box's kind), as PEM,
    /// and a TLS acceptor that presents it.
    fn ca_marked_certificate() -> (String, tokio_rustls::TlsAcceptor) {
        let mut params = rcgen::CertificateParams::new(vec!["fritz.box".to_owned()]).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .unwrap();
        (cert.pem(), tokio_rustls::TlsAcceptor::from(Arc::new(tls)))
    }

    /// REQ: T8.2 (ADR-208) — a router's client accepts a server certificate that is an exact
    /// copy of the one in its `tls_ca` file even where the chain check refuses it (a CA as the
    /// server's own, as a FRITZ!Box sends), and refuses another certificate; every other client
    /// built from a CA file (`Client::with_ca_file`: the Kubernetes API, `wayline ctl`) keeps the
    /// chain check alone and refuses it. Loopback only.
    #[tokio::test]
    async fn t8_2_only_router_clients_accept_a_pinned_copy() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (pem, acceptor) = ca_marked_certificate();
        let (other_pem, _) = ca_marked_certificate();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // A handshake the client refuses ends here.
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut request = [0u8; 1024];
                    let _ = tls.read(&mut request).await;
                    let _ = tls
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let (ca, other) = (dir.path().join("box.pem"), dir.path().join("other.pem"));
        std::fs::write(&ca, &pem).unwrap();
        std::fs::write(&other, &other_pem).unwrap();
        let with_ca = |file: &std::path::Path| -> RouterConfig {
            serde_json::from_value(serde_json::json!({
                "name": "box",
                "type": "fritzbox",
                "url": format!("https://{addr}"),
                "client_subnets": ["192.168.40.0/24"],
                "tls_ca": file.to_str().unwrap(),
                "tls_server_name": "fritz.box",
            }))
            .unwrap()
        };
        let resolver: Arc<dyn wayline_filter::fetch::Resolve> =
            Arc::new(wayline_filter::fetch::SystemResolver);
        let get = || {
            http::Request::get(format!("https://{addr}/"))
                .body(Vec::new())
                .unwrap()
        };
        let router_client = client_for(&with_ca(&ca), Arc::clone(&resolver)).unwrap();
        let answer = router_client.request(get(), 1024).await.unwrap();
        assert_eq!(answer.body(), b"hello");
        let elsewhere = client_for(&with_ca(&other), Arc::clone(&resolver)).unwrap();
        let e = elsewhere.request(get(), 1024).await.unwrap_err();
        assert!(e.message.contains("TLS"), "{}", e.message);
        let chain_only = wayline_filter::fetch::Client::with_ca_file(
            Arc::clone(&resolver),
            ca.to_str().unwrap(),
        )
        .unwrap()
        .with_server_name(Some("fritz.box"));
        let e = chain_only.request(get(), 1024).await.unwrap_err();
        assert!(e.message.contains("TLS"), "{}", e.message);
        server.abort();
    }

    /// REQ: T8.2, FLT-006 (ADR-208) — a FRITZ!Box whose `username` or `password_file` changed (a
    /// password pasted again is a new file) forgets its backoff and its last read, so it is read
    /// in the next round, not after the wait; another change, or none, keeps the wait.
    #[test]
    fn t8_2_a_new_fritzbox_password_is_tried_at_once() {
        let signed = |user: &str, file: &str, interval: u32| -> RouterConfig {
            serde_json::from_value(serde_json::json!({
                "name": "box",
                "type": "fritzbox",
                "url": "https://192.168.40.1:49443",
                "client_subnets": ["192.168.40.0/24"],
                "username": user,
                "password_file": file,
                "interval_secs": interval,
            }))
            .unwrap()
        };
        let before = [signed(
            "wayline",
            "/data/secrets/router-box.password.0a",
            300,
        )];
        for (now, forgets) in [
            (
                signed("wayline", "/data/secrets/router-box.password.1b", 300),
                true,
            ),
            (
                signed("admin", "/data/secrets/router-box.password.0a", 300),
                true,
            ),
            (
                signed("wayline", "/data/secrets/router-box.password.0a", 600),
                false,
            ),
            (before[0].clone(), false),
        ] {
            // Five failed sign-ins: the next read was due 240 s after the last, at 600 s.
            let mut backoff = HashMap::from([(
                "box".to_owned(),
                Backoff {
                    failures: 5,
                    sign_in: true,
                },
            )]);
            let mut read_at = HashMap::from([("box".to_owned(), 600_u64)]);
            new_sign_in(
                &before,
                std::slice::from_ref(&now),
                &mut backoff,
                &mut read_at,
            );
            assert_eq!(
                (backoff.is_empty(), read_at.is_empty()),
                (forgets, forgets),
                "{now:?}"
            );
            // The round at 615 s reads it only when it forgot the wait.
            let b = backoff.get("box").copied().unwrap_or_default();
            let last = read_at.get("box").copied();
            assert_eq!(
                read_in_round(&now, true, b, last, 615, 15, false),
                forgets,
                "{now:?}"
            );
        }
    }
}
