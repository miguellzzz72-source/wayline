//! Iterative resolver (REQ: DNS-012, UPS-012; `spec/03` §6; T7.15).
//!
//! Resolves from the root servers down, the way `unbound` does for a Pi-hole, so Wayline
//! needs no forwarder: `url = "recursive://"` makes it an upstream like any other.
//! - **QNAME minimization** (RFC 9156, relaxed): each server sees only one more label than
//!   it needs (`com` for the root, `example.com` for `com`), asked as `A`; a minimized query
//!   that fails (NXDOMAIN, errors) falls back to the full name.
//! - **Spoofing defenses:** a random port and ID per query (RFC 5452), records accepted only
//!   in the answering server's bailiwick, glue only for server names under the referring
//!   zone, and optional 0x20 letter-case randomization (servers that don't echo the case are
//!   remembered and asked without it).
//! - **Server choice** by smoothed RTT; a timeout or lame answer moves to the next server.
//!   A server slower than usual is hedged: the next one is asked too, and the first useful
//!   answer wins (T9.8).
//! - **Root priming** (RFC 8109, T9.8): the root servers' current names and addresses are
//!   asked of the built-in hints once, then cached like any zone cut (and asked again a day
//!   later), so a changed root server address doesn't need a new build.
//! - **Limits:** 16 CNAME/DNAME hops, 32 referrals per lookup, at most 4 nested lookups for
//!   server names, and 96 queries per client question.
//! - **What a failure says** (UPS-006, ADR-265): a failed lookup says whether any server replied
//!   during it (`Error::replied`), and a caller can give it a deadline of its own
//!   (`Recursor::answer_within`) so that a slow lookup still says so. Nothing replying is the
//!   resolver being cut off; replies that led nowhere are the name's own trouble.
//! - **Caches:** zone cuts with their server addresses and server-name addresses (bounded,
//!   TTL-capped); final answers go to the server's answer cache like any upstream's.
//! - **Stub zones** (DNS-022): names at or under a stub zone start at its configured servers
//!   instead of the root (BIND's `static-stub`, Unbound's `stub-zone`), so an internal zone's
//!   own delegations are followed; names outside it are resolved from the root as usual.
//!
//! DNSSEC: with DO set, signatures, DS sets, and NSEC/NSEC3 proofs are passed through, so the
//! validator above (DNS-011) checks the chain from the root's trust anchor.

// REQ: NFR-003 — no unsafe outside wayline-net.
#![forbid(unsafe_code)]

mod cache;
pub mod msg;
mod net;

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::time::{Duration, Instant};

use wayline_proto::{HEADER_LEN, NameBuf, rcode, read_name, rtype};
use tracing::debug;

use crate::cache::Caches;
use crate::msg::{Outcome, Rr};
pub use net::NetError;

/// The root servers (IANA root hints, `named.root`): IPv4, then IPv6.
pub const ROOT_HINTS_V4: [[u8; 4]; 13] = [
    [198, 41, 0, 4],
    [170, 247, 170, 2],
    [192, 33, 4, 12],
    [199, 7, 91, 13],
    [192, 203, 230, 10],
    [192, 5, 5, 241],
    [192, 112, 36, 4],
    [198, 97, 190, 53],
    [192, 36, 148, 17],
    [192, 58, 128, 30],
    [193, 0, 14, 129],
    [199, 7, 83, 42],
    [202, 12, 27, 33],
];
pub const ROOT_HINTS_V6: [&str; 13] = [
    "2001:503:ba3e::2:30",
    "2801:1b8:10::b",
    "2001:500:2::c",
    "2001:500:2d::d",
    "2001:500:a8::e",
    "2001:500:2f::f",
    "2001:500:12::d0d",
    "2001:500:1::53",
    "2001:7fe::53",
    "2001:503:c27::2:30",
    "2001:7fd::1",
    "2001:500:9f::42",
    "2001:dc3::35",
];

const MAX_CNAME: u32 = 16;
const MAX_REFERRALS: u32 = 32;
const MAX_DEPTH: u8 = 4;
const MAX_QUERIES: u32 = 96;
/// Minimized steps before the rest of the name is sent at once (RFC 9156 §2.3).
const MAX_MINIMIZE: usize = 10;
/// Servers tried for one question before giving up.
const MAX_TRIES: usize = 4;

/// Resolver settings (`[[upstream]]` with `url = "recursive://"`).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // independent on/off switches, not a state machine
pub struct Settings {
    /// RFC 9156 QNAME minimization (on by default).
    pub qname_minimization: bool,
    /// 0x20 letter-case randomization (off by default: a few servers don't echo the case).
    pub case_randomization: bool,
    /// Ask servers over IPv6 too (off by default: many home networks have no IPv6 route).
    pub ipv6: bool,
    /// The root servers to start from.
    pub roots: Vec<IpAddr>,
    /// The port servers listen on (53; tests use another).
    pub port: u16,
    /// The most a single server is waited for.
    pub server_timeout: Duration,
    /// REQ: DNS-012 (T9.8) — RFC 8109 root priming (on by default).
    pub prime: bool,
    /// Ask the next server too when one is slower than usual (on by default).
    pub hedge: bool,
    /// REQ: DNS-022 — zones that start at their own servers instead of the root.
    pub stubs: Vec<Stub>,
}

/// REQ: DNS-022 — a stub zone: questions at or under `zone` are asked of `servers`
/// (iteratively, RD=0), and the referrals they give are followed. The servers are used as
/// configured, whatever the public delegation says (split horizon).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stub {
    pub zone: NameBuf,
    pub servers: Vec<IpAddr>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            qname_minimization: true,
            case_randomization: false,
            ipv6: false,
            roots: ROOT_HINTS_V4.iter().map(|a| IpAddr::from(*a)).collect(),
            port: 53,
            server_timeout: Duration::from_millis(1200),
            prime: true,
            hedge: true,
            stubs: Vec::new(),
        }
    }
}

impl Settings {
    /// The default settings, with the IPv6 root addresses added when `ipv6`.
    #[must_use]
    pub fn with_ipv6(mut self, ipv6: bool) -> Self {
        self.ipv6 = ipv6;
        if ipv6 {
            self.roots.extend(
                ROOT_HINTS_V6
                    .iter()
                    .filter_map(|a| a.parse::<IpAddr>().ok()),
            );
        }
        self
    }
}

/// Why a question couldn't be resolved (it becomes SERVFAIL).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// REQ: UPS-006, DNS-012 (ADR-265) — no server replied at all during the whole lookup
    /// (timeouts, socket errors, no route): nothing was heard.
    #[error("no server for {0} replied")]
    NoServer(String),
    /// REQ: UPS-006, DNS-012 (ADR-265) — at least one server replied during the lookup, and it
    /// still found no usable answer: the servers of the zone gave replies that were no use (lame:
    /// an error code, a referral back up, an empty non-authoritative answer), or none at all
    /// after the zone's parent had replied, or the delegation had no server address to ask.
    #[error("servers replied, but none for {0} usefully")]
    Lame(String),
    /// A loop or an over-long chain of referrals, aliases or queries. REQ: UPS-006, DNS-012
    /// (ADR-265) — `replied`: some server had replied by then. A loop is made of replies; a budget
    /// spent on servers that said nothing is not one.
    #[error("too many referrals, CNAMEs, or queries (a loop or a misconfigured zone)")]
    Limit { replied: bool },
    /// REQ: UPS-006, DNS-012 (ADR-265) — the lookup's own deadline ([`Recursor::answer_within`])
    /// passed; `replied`: some server had replied by then.
    #[error("the lookup ran out of time")]
    Deadline { replied: bool },
    #[error("malformed question")]
    Question,
}

impl Error {
    /// REQ: UPS-006, DNS-012 (ADR-265) — whether at least one server replied during the lookup
    /// that failed with this error. A lookup in which none did is the upstream being down; one in
    /// which some did is a lookup that failed for the name's own sake (an answer, as a
    /// forwarder's SERVFAIL is).
    #[must_use]
    pub fn replied(&self) -> bool {
        match self {
            Self::Lame(_) => true,
            Self::Limit { replied } | Self::Deadline { replied } => *replied,
            Self::NoServer(_) | Self::Question => false,
        }
    }
}

/// The work one client question may cause.
#[derive(Debug, Default)]
struct Work {
    queries: u32,
    /// REQ: UPS-006, DNS-012 (ADR-265) — whether any server has replied to this question's
    /// lookups so far (a useful reply or a lame one, not a timeout). Only read when the lookup
    /// fails; set where a reply is already in hand.
    replied: bool,
    /// REQ: UPS-006, DNS-012 (ADR-265) — the zone cut the client's lookup began at, while nothing
    /// had replied yet: a cut learned earlier (not the root, not a stub zone's own), whose servers
    /// may be silent. Only read when the lookup runs out of time: its parent is then asked once,
    /// unless the lookup had already begun to ask it (the field is cleared before it does).
    cut: Option<NameBuf>,
}

/// REQ: UPS-006, DNS-012 (ADR-265) — a failed lookup, said as it was: `NoServer` is for a lookup in
/// which nothing replied; one in which something did is `Lame`, however it ended.
fn settle(e: Error, work: &Work) -> Error {
    match e {
        Error::NoServer(zone) if work.replied => Error::Lame(zone),
        e => e,
    }
}

impl Work {
    fn spend(&mut self) -> Result<(), Error> {
        self.queries += 1;
        if self.queries > MAX_QUERIES {
            Err(self.limit())
        } else {
            Ok(())
        }
    }

    /// The limit was reached: whether it was by replies is what has been heard so far.
    fn limit(&self) -> Error {
        Error::Limit {
            replied: self.replied,
        }
    }
}

/// REQ: UPS-006, DNS-012 (ADR-265) — the time kept back from a lookup's deadline for asking the
/// parent of the cut it began at (a tenth of the deadline, at most this much).
const PARENT_GRACE_MAX: Duration = Duration::from_millis(250);

/// The time to ask a cut's parent in, out of a lookup's `within`: a tenth of it, at most
/// [`PARENT_GRACE_MAX`].
fn parent_grace(within: Duration) -> Duration {
    (within / 10).min(PARENT_GRACE_MAX)
}

/// The question of a client query: the name, the type, and whether DNSSEC records were asked for.
fn question_of(query: &[u8]) -> Result<(NameBuf, u16, bool), Error> {
    let mut name = NameBuf::default();
    let end = wayline_proto::read_name_uncompressed(query, HEADER_LEN, &mut name)
        .map_err(|_| Error::Question)?;
    let qtype = query
        .get(end..end + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or(Error::Question)?;
    let header = wayline_proto::Header::parse(query).ok_or(Error::Question)?;
    let opt_at = end + 4;
    let dnssec_ok = header.arcount > 0 && query.get(opt_at + 7).is_some_and(|b| b & 0x80 != 0);
    Ok((name, qtype, dnssec_ok))
}

/// A resolution's result: RCODE, the answer section, the authority section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub rcode: u16,
    pub answer: Vec<Rr>,
    pub authority: Vec<Rr>,
}

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The resolver. Share one per upstream (it holds the caches).
#[derive(Debug)]
pub struct Recursor {
    settings: Settings,
    caches: Caches,
    /// When priming was last tried (it's not tried again for a minute after a failure).
    primed_at: parking_lot::Mutex<Option<Instant>>,
}

/// `name` cut to its last `n` labels.
fn suffix(name: &NameBuf, n: usize) -> NameBuf {
    let total = name.label_count();
    let wire = name.as_wire();
    let mut pos = 0usize;
    for _ in 0..total.saturating_sub(n) {
        pos += 1 + usize::from(wire[pos]);
    }
    let mut out = NameBuf::default();
    let _ = read_name(wire, pos, &mut out);
    out
}

impl Recursor {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            caches: Caches::default(),
            primed_at: parking_lot::Mutex::new(None),
        }
    }

    /// REQ: DNS-012 (T9.8) — RFC 8109: asks the hints for the root's NS set and its
    /// addresses (the glue in the same answer, else a lookup of the names), and caches it as
    /// the root zone cut. Quiet on failure: the hints keep working.
    async fn prime(&self, work: &mut Work) {
        let root = NameBuf::default();
        if !self.settings.prime || self.caches.closest(&root, false).is_some() {
            return;
        }
        {
            let mut at = self.primed_at.lock();
            if at.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
                return;
            }
            *at = Some(Instant::now());
        }
        for (ip, _, _) in self
            .caches
            .order(&self.settings.roots)
            .into_iter()
            .take(MAX_TRIES)
        {
            if work.spend().is_err() {
                return;
            }
            let addr = SocketAddr::new(ip, self.settings.port);
            let Ok(resp) = net::ask(
                addr,
                &root,
                rtype::NS,
                false,
                false,
                self.settings.server_timeout,
            )
            .await
            else {
                continue;
            };
            work.replied = true;
            let Some(p) = msg::parse(&resp) else { continue };
            let ns: Vec<&Rr> = p
                .answer
                .iter()
                .filter(|r| r.rtype == rtype::NS && r.name.is_root())
                .collect();
            if ns.is_empty() {
                continue;
            }
            let ttl = ns.iter().map(|r| r.ttl).min().unwrap_or(86_400);
            let names: Vec<NameBuf> = ns.iter().filter_map(|r| r.target()).collect();
            let glue: Vec<(NameBuf, IpAddr)> = p
                .additional
                .iter()
                .filter(|r| names.contains(&r.name))
                .filter_map(|r| r.addr().map(|a| (r.name, a)))
                .collect();
            let addrs = self.delegation(&root, &names, &glue, work, 0).await;
            if addrs.is_empty() {
                continue;
            }
            debug!(servers = addrs.len(), "root priming");
            self.caches.put_zone(root, names, addrs, ttl);
            return;
        }
    }

    /// Zone cuts cached (metrics, tests).
    pub fn cached_zones(&self) -> usize {
        self.caches.zones()
    }

    /// REQ: DNS-022 — the first stub zone, if any (health checks ask for its SOA rather than
    /// the root's NS, which authoritative-only servers refuse).
    pub fn stub_zone(&self) -> Option<&NameBuf> {
        self.settings.stubs.first().map(|s| &s.zone)
    }

    /// REQ: UPS-006, DNS-022 — a stub zone's liveness, for health checks: whether one of its
    /// servers answers the zone's SOA question. A refusal counts: an authoritative server that
    /// serves only zones below the apex refuses it, and is up. SERVFAIL does not: a server
    /// that says it is failing for its own zone (the zone didn't load, or it expired) isn't up
    /// for it. This is the one rule behind both the active check and the draft check. `None`
    /// without a stub zone.
    pub async fn probe_stub(&self) -> Option<bool> {
        let s = self.settings.stubs.first()?;
        for (ip, _, _) in self.caches.order(&s.servers).into_iter().take(MAX_TRIES) {
            let addr = SocketAddr::new(ip, self.settings.port);
            let t0 = Instant::now();
            let timeout = self.settings.server_timeout;
            let r = net::ask(addr, &s.zone, rtype::SOA, false, false, timeout).await;
            self.caches
                .record(ip, r.is_ok().then(|| t0.elapsed()), timeout);
            if r.is_ok_and(|reply| {
                msg::parse(&reply).is_some_and(|p| p.rcode != wayline_proto::rcode::SERVFAIL)
            }) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// REQ: DNS-022 — the deepest stub zone at or above `name` (strictly above with
    /// `parent_only`: a zone's DS lives in its parent).
    fn stub_for(&self, name: &NameBuf, parent_only: bool) -> Option<&Stub> {
        self.settings
            .stubs
            .iter()
            .filter(|s| name.is_subdomain_of(&s.zone) && !(parent_only && *name == s.zone))
            .max_by_key(|s| s.zone.label_count())
    }

    /// Answers the client `query` (wire format: one question, maybe OPT): the full response,
    /// with the query's ID and question, RA set.
    pub async fn answer(&self, query: &[u8]) -> Result<Vec<u8>, Error> {
        self.answer_with(query, &mut Work::default()).await
    }

    /// REQ: UPS-006, DNS-012 (ADR-265) — [`Self::answer`] with a deadline of its own: when `within`
    /// has passed, the lookup is dropped and the error is [`Error::Deadline`], which says whether
    /// any server had replied by then. The caller passes the time it will wait itself, and there
    /// is no timer of the caller's around this one: a slow lookup ends here, as a failure that says
    /// what was heard, and not as the caller's own timeout, which can't.
    ///
    /// A lookup that begins at a cached zone cut (not the root, not a stub zone's) hears nothing
    /// from the cut's servers when they are silent. It keeps a tenth of `within`, at most 250 ms,
    /// to ask the cut's parent once if its own time runs out with nothing heard, so that a zone
    /// whose servers are down is told from a network that is gone; a reply from the parent is a
    /// reply. A lookup that begins at the root has no parent to ask and has all of `within`. On a
    /// warm resolver nearly every lookup begins at a cached cut (a TLD's at least), so nearly every
    /// lookup has its own servers' time shortened by that tenth: a lookup that would have finished
    /// in the last tenth fails (and, with something heard, counts as an answer). The whole is
    /// never longer than `within`.
    pub async fn answer_within(&self, query: &[u8], within: Duration) -> Result<Vec<u8>, Error> {
        let grace = if self.begins_at_a_cut(query) {
            parent_grace(within)
        } else {
            Duration::ZERO
        };
        let mut work = Work::default();
        let r = tokio::time::timeout(
            within.saturating_sub(grace),
            self.answer_with(query, &mut work),
        )
        .await;
        if let Ok(r) = r {
            return r;
        }
        if !work.replied
            && !grace.is_zero()
            && let Some(cut) = work.cut
        {
            // The result, a reply or the lack of one, is noted in `work`.
            let _ = tokio::time::timeout(grace, self.confirm_parent(&cut, &mut work, 0)).await;
        }
        Err(Error::Deadline {
            replied: work.replied,
        })
    }

    /// REQ: UPS-006, DNS-012 (ADR-265) — whether the lookup for `query` begins at a zone cut it
    /// has cached that is not the root and not a stub zone's own: the cut where it keeps time for
    /// asking the parent (see [`Self::answer_within`]). The same cut [`Self::start`] takes first.
    fn begins_at_a_cut(&self, query: &[u8]) -> bool {
        let Ok((name, qtype, _)) = question_of(query) else {
            return false;
        };
        let parent_only = qtype == rtype::DS;
        let stub = self.stub_for(&name, parent_only);
        // The cut's name only: no delegation is cloned for a question asked on every attempt.
        self.caches
            .closest_zone(&name, parent_only)
            .is_some_and(|zone| {
                stub.is_none_or(|s| zone.label_count() > s.zone.label_count())
                    && self.is_probed_cut(&zone)
            })
    }

    /// A cut whose parent is worth asking when its servers say nothing: not the root, and not a
    /// stub zone, whose servers are the ones the operator chose (their silence is the upstream
    /// being down).
    fn is_probed_cut(&self, zone: &NameBuf) -> bool {
        !zone.is_root() && !self.settings.stubs.iter().any(|s| s.zone == *zone)
    }

    async fn answer_with(&self, query: &[u8], work: &mut Work) -> Result<Vec<u8>, Error> {
        let (name, qtype, dnssec_ok) = question_of(query)?;
        // REQ: DNS-022 — a stub zone's names never need the root (a network with no route to
        // it doesn't wait on priming).
        if self.stub_for(&name, false).is_none() {
            self.prime(work).await;
        }
        let r = self
            .lookup(name, qtype, dnssec_ok, work, 0)
            .await
            .map_err(|e| settle(e, work))?;
        msg::encode(query, r.rcode, &r.answer, &r.authority).ok_or(Error::Question)
    }

    /// Resolves `name`/`qtype` from the closest known zone cut.
    pub async fn resolve(
        &self,
        name: NameBuf,
        qtype: u16,
        dnssec_ok: bool,
    ) -> Result<Resolved, Error> {
        let mut work = Work::default();
        if self.stub_for(&name, false).is_none() {
            self.prime(&mut work).await;
        }
        self.lookup(name, qtype, dnssec_ok, &mut work, 0)
            .await
            .map_err(|e| settle(e, &work))
    }

    #[allow(clippy::too_many_lines)] // one state machine: referrals, minimization, chasing
    fn lookup<'a>(
        &'a self,
        name: NameBuf,
        qtype: u16,
        dnssec_ok: bool,
        work: &'a mut Work,
        depth: u8,
    ) -> Boxed<'a, Result<Resolved, Error>> {
        Box::pin(async move {
            let mut answer: Vec<Rr> = Vec::new();
            let mut current = name;
            let mut hops = 0u32;
            'chase: loop {
                let (mut zone, mut servers) = self
                    .start(&current, qtype == rtype::DS, work, depth)
                    .await?;
                // REQ: UPS-006, DNS-012 (ADR-265) — where the client's lookup began, if nothing
                // has replied yet and it is a cut worth asking the parent of.
                if depth == 0 && !work.replied && self.is_probed_cut(&zone) {
                    work.cut = Some(zone);
                }
                let mut minimize = self.settings.qname_minimization;
                let mut labels = zone.label_count() + 1;
                let mut steps = 0usize;
                let mut referrals = 0u32;
                loop {
                    let full = !minimize || labels >= current.label_count();
                    let (qn, qt) = if full {
                        (current, qtype)
                    } else {
                        (suffix(&current, labels), rtype::A)
                    };
                    let outcome = match self
                        .ask(&servers, &qn, qt, dnssec_ok && full, &zone, work)
                        .await
                    {
                        Ok((o, _)) => o,
                        Err(e @ Error::Limit { .. }) => return Err(e),
                        // Relaxed mode: servers that fail a minimized question get the full one.
                        Err(_) if !full => {
                            minimize = false;
                            continue;
                        }
                        Err(e) => {
                            // REQ: UPS-006, DNS-012 (ADR-265) — the lookup ends here, with
                            // nothing heard so far. The parent is asked here, and only here:
                            // if the lookup's time runs out while that question is out,
                            // `answer_within` has no cut left to ask it for again.
                            if !work.replied && depth == 0 {
                                work.cut = None;
                                self.confirm_parent(&zone, work, depth).await;
                            }
                            return Err(e);
                        }
                    };
                    match outcome {
                        Outcome::Referral {
                            child,
                            ns,
                            glue,
                            ttl,
                            ds,
                        } => {
                            referrals += 1;
                            if referrals > MAX_REFERRALS {
                                return Err(work.limit());
                            }
                            if qtype == rtype::DS && full && child == current {
                                // The parent answered with a delegation to the very name: it
                                // has no DS for it (an unsigned delegation, or one it omits).
                                if !ds.is_empty() {
                                    answer.extend(ds);
                                    return Ok(Resolved {
                                        rcode: rcode::NOERROR,
                                        answer,
                                        authority: Vec::new(),
                                    });
                                }
                            }
                            let addrs = self.delegation(&child, &ns, &glue, work, depth).await;
                            self.caches.put_zone(child, ns, addrs.clone(), ttl);
                            if addrs.is_empty() {
                                return Err(Error::NoServer(child.display().to_string()));
                            }
                            debug!(zone = %child.display(), servers = addrs.len(), "referral");
                            zone = child;
                            servers = addrs;
                            labels = zone.label_count() + 1;
                        }
                        // REQ: DNS-012 — RFC 9156: a minimized query only finds the next cut.
                        _ if !full => {
                            match outcome {
                                Outcome::NoData { .. } | Outcome::Answer { .. } => {
                                    steps += 1;
                                    labels = if steps >= MAX_MINIMIZE {
                                        current.label_count()
                                    } else {
                                        labels + 1
                                    };
                                }
                                // Relaxed mode: NXDOMAIN or anything odd → ask the full name.
                                _ => minimize = false,
                            }
                        }
                        Outcome::Answer { records, next } => {
                            answer.extend(records);
                            match next {
                                Some(t) => {
                                    hops += 1;
                                    if hops > MAX_CNAME || answer.len() > 64 {
                                        return Err(work.limit());
                                    }
                                    current = t;
                                    continue 'chase;
                                }
                                None => {
                                    return Ok(Resolved {
                                        rcode: rcode::NOERROR,
                                        answer,
                                        authority: Vec::new(),
                                    });
                                }
                            }
                        }
                        Outcome::NoData { chain, authority } => {
                            answer.extend(chain);
                            return Ok(Resolved {
                                rcode: rcode::NOERROR,
                                answer,
                                authority,
                            });
                        }
                        Outcome::NxDomain { chain, authority } => {
                            answer.extend(chain);
                            return Ok(Resolved {
                                rcode: rcode::NXDOMAIN,
                                answer,
                                authority,
                            });
                        }
                        // Not reached: `ask` takes a lame reply for no usable one.
                        Outcome::Lame => return Err(Error::NoServer(zone.display().to_string())),
                    }
                }
            }
        })
    }

    /// Where to start for `name`: the deepest cached zone cut with addresses (resolving its
    /// server names when it has none), else the stub zone containing it (DNS-022), else the
    /// root.
    async fn start(
        &self,
        name: &NameBuf,
        parent_only: bool,
        work: &mut Work,
        depth: u8,
    ) -> Result<(NameBuf, Vec<IpAddr>), Error> {
        let stub = self.stub_for(name, parent_only);
        let mut at = *name;
        let mut skip = parent_only;
        loop {
            match self.caches.closest(&at, skip) {
                // REQ: DNS-022 — a cut at or above the stub zone is the outside view of it:
                // only the stub's servers (and the cuts they referred to) count.
                Some((zone, _))
                    if stub.is_some_and(|s| zone.label_count() <= s.zone.label_count()) =>
                {
                    break;
                }
                Some((zone, d)) if !d.addrs.is_empty() => return Ok((zone, self.usable(&d.addrs))),
                Some((zone, d)) => {
                    let addrs = self.delegation(&zone, &d.ns, &[], work, depth).await;
                    if !addrs.is_empty() {
                        self.caches.add_zone_addrs(&zone, &addrs);
                        return Ok((zone, addrs));
                    }
                    if zone.is_root() {
                        break;
                    }
                    // Try the next cut up.
                    at = zone;
                    skip = true;
                }
                None => break,
            }
        }
        // The configured addresses as given (IPv6 too): the operator chose them.
        if let Some(s) = stub {
            return Ok((s.zone, s.servers.clone()));
        }
        Ok((NameBuf::default(), self.settings.roots.clone()))
    }

    /// REQ: UPS-006, DNS-012 (ADR-265) — a lookup that began at a cached zone cut and found its
    /// servers silent has heard nothing yet: the cut came from a reply, some time ago, and this
    /// lookup asked nothing above it. Asks the cut's parent for it, once, so that a network that
    /// is up and a zone whose servers are not can be told from a network that is gone (the
    /// parent says nothing either). Only on this failure path, only for a lookup of the client's
    /// question, and not for a stub zone, whose servers are the ones the operator chose: their
    /// silence is the upstream being down.
    async fn confirm_parent(&self, zone: &NameBuf, work: &mut Work, depth: u8) {
        if !self.is_probed_cut(zone) {
            return;
        }
        let Ok((parent, servers)) = self.start(zone, true, work, depth).await else {
            return;
        };
        // The reply, or its absence, is noted in `work`; what it says is of no use here.
        let _ = self
            .ask(&servers, zone, rtype::NS, false, &parent, work)
            .await;
    }

    fn usable(&self, addrs: &[IpAddr]) -> Vec<IpAddr> {
        addrs
            .iter()
            .copied()
            .filter(|a| self.settings.ipv6 || a.is_ipv4())
            .collect()
    }

    /// Addresses for a zone's servers: glue first, then cached addresses, then (if neither)
    /// a lookup of the server names, stopping at the first that resolves.
    async fn delegation(
        &self,
        child: &NameBuf,
        ns: &[NameBuf],
        glue: &[(NameBuf, IpAddr)],
        work: &mut Work,
        depth: u8,
    ) -> Vec<IpAddr> {
        let mut addrs: Vec<IpAddr> = glue
            .iter()
            .map(|(_, a)| *a)
            .filter(|a| self.settings.ipv6 || a.is_ipv4())
            .collect();
        for n in ns {
            if let Some(a) = self.caches.addrs(n) {
                addrs.extend(self.usable(&a));
            }
        }
        addrs.sort_unstable();
        addrs.dedup();
        if !addrs.is_empty() || depth >= MAX_DEPTH {
            return addrs;
        }
        for n in ns {
            // A server inside the zone it serves needs glue; without it, it's unreachable.
            if n.is_subdomain_of(child) {
                continue;
            }
            let mut found = Vec::new();
            let types: &[u16] = if self.settings.ipv6 {
                &[rtype::A, rtype::AAAA]
            } else {
                &[rtype::A]
            };
            for &t in types {
                if let Ok(r) = self.lookup(*n, t, false, work, depth + 1).await {
                    let ttl = r.answer.iter().map(|x| x.ttl).min().unwrap_or(300);
                    let a: Vec<IpAddr> = r.answer.iter().filter_map(Rr::addr).collect();
                    if !a.is_empty() {
                        self.caches.put_addrs(*n, a.clone(), ttl);
                        found.extend(a);
                    }
                }
            }
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// Asks `servers` (fastest first) until one gives a usable answer for `zone`. A server
    /// slower than its usual (1.5 × its smoothed RTT, at least 150 ms) is hedged: the next one
    /// is asked as well, and the first usable answer wins (T9.8).
    ///
    /// REQ: UPS-006, DNS-012 (ADR-265) — a reply from any server, useful or not, is noted in
    /// `work` (a flag set where the reply is already in hand): it decides, when the lookup fails,
    /// whether it failed with nothing heard. This fails with `NoServer` when none gave a usable
    /// one; `lookup` and its callers say what was heard.
    async fn ask(
        &self,
        servers: &[IpAddr],
        qn: &NameBuf,
        qt: u16,
        dnssec_ok: bool,
        zone: &NameBuf,
        work: &mut Work,
    ) -> Result<(Outcome, IpAddr), Error> {
        let order: Vec<_> = self
            .caches
            .order(servers)
            .into_iter()
            .take(MAX_TRIES)
            .collect();
        let mut i = 0;
        while i < order.len() {
            let (ip, srtt_us, no_case) = order[i];
            work.spend()?;
            let first = self.try_server(ip, srtt_us, no_case, qn, qt, dnssec_ok, zone);
            tokio::pin!(first);
            let next = order.get(i + 1).copied().filter(|_| self.settings.hedge);
            let Some((ip2, srtt2, no_case2)) = next else {
                if let Some(o) = usable(first.await, &mut work.replied) {
                    return Ok(o);
                }
                i += 1;
                continue;
            };
            let hedge_after = srtt_us.map_or(Duration::from_millis(400), |s| {
                (Duration::from_micros(u64::from(s)) * 3 / 2).max(Duration::from_millis(150))
            });
            tokio::select! {
                r = &mut first => {
                    if let Some(o) = usable(r, &mut work.replied) {
                        return Ok(o);
                    }
                    // Failed quickly: the next server, hedged in turn.
                    i += 1;
                    continue;
                }
                () = tokio::time::sleep(hedge_after) => {}
            }
            // REQ: DNS-012 (T9.8) — slower than usual: ask the next server as well.
            work.spend()?;
            let second = self.try_server(ip2, srtt2, no_case2, qn, qt, dnssec_ok, zone);
            tokio::pin!(second);
            let won = tokio::select! {
                r = &mut first => match usable(r, &mut work.replied) {
                    Some(o) => Some(o),
                    None => usable(second.await, &mut work.replied),
                },
                r = &mut second => match usable(r, &mut work.replied) {
                    Some(o) => Some(o),
                    None => usable(first.await, &mut work.replied),
                },
            };
            if let Some(o) = won {
                return Ok(o);
            }
            i += 2;
        }
        Err(Error::NoServer(zone.display().to_string()))
    }

    /// One server, once (twice when it breaks 0x20): its usable outcome, or why it gave none
    /// (a reply that was no use, or no reply). Records the server's RTT or timeout.
    #[allow(clippy::too_many_arguments)]
    async fn try_server(
        &self,
        ip: IpAddr,
        srtt_us: Option<u32>,
        no_case: bool,
        qn: &NameBuf,
        qt: u16,
        dnssec_ok: bool,
        zone: &NameBuf,
    ) -> Result<(Outcome, IpAddr), Unusable> {
        let timeout = match srtt_us {
            None => self.settings.server_timeout,
            Some(s) => (Duration::from_micros(u64::from(s)) * 3 + Duration::from_millis(100))
                .clamp(Duration::from_millis(250), self.settings.server_timeout),
        };
        let addr = SocketAddr::new(ip, self.settings.port);
        let mix = self.settings.case_randomization && !no_case;
        let t0 = Instant::now();
        let mut res = net::ask(addr, qn, qt, dnssec_ok, mix, timeout).await;
        if res == Err(NetError::CaseMismatch) {
            // REQ: DNS-012 — 0x20: nothing with the case intact came in time, only replies
            // with it changed: this server doesn't echo the case; ask it plainly.
            self.caches.no_case(ip);
            res = net::ask(addr, qn, qt, dnssec_ok, false, timeout).await;
        }
        let Ok(resp) = res else {
            self.caches.record(ip, None, timeout);
            return Err(Unusable::Silent);
        };
        self.caches.record(ip, Some(t0.elapsed()), timeout);
        // REQ: UPS-006, DNS-012 (ADR-265) — a reply whose records don't parse is a reply that
        // was no use, like a lame one.
        let Some(p) = msg::parse(&resp) else {
            return Err(Unusable::Lame);
        };
        match msg::classify(&p, qn, qt, zone) {
            Outcome::Lame => Err(Unusable::Lame),
            o => Ok((o, ip)),
        }
    }
}

/// REQ: UPS-006, DNS-012 (ADR-265) — why asking one server gave no usable outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unusable {
    /// A reply came, and it was no use (lame).
    Lame,
    /// No reply: a timeout or a socket error.
    Silent,
}

/// The usable outcome of asking one server, if any. Whatever the server said, a reply is noted in
/// `replied`: only silence is not.
fn usable(
    tried: Result<(Outcome, IpAddr), Unusable>,
    replied: &mut bool,
) -> Option<(Outcome, IpAddr)> {
    match tried {
        Ok(o) => {
            *replied = true;
            Some(o)
        }
        Err(Unusable::Lame) => {
            *replied = true;
            None
        }
        Err(Unusable::Silent) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dns_012_suffix() {
        let n = NameBuf::from_presentation("a.b.example.com").unwrap();
        assert_eq!(
            suffix(&n, 2),
            NameBuf::from_presentation("example.com").unwrap()
        );
        assert_eq!(suffix(&n, 0), NameBuf::default());
        assert_eq!(suffix(&n, 9), n);
    }

    /// REQ: UPS-006, DNS-012 (ADR-265) — a lookup that spends its whole query budget with nothing
    /// replying is a lookup in which nothing replied: a cut learned earlier whose hundred server
    /// names have no address sends the lookup after them one by one against a root that has
    /// nothing listening, and the 97th question is over the limit.
    #[tokio::test]
    async fn dns_012_the_query_budget_spent_with_nothing_replying_is_not_a_reply() {
        // A port nothing listens on.
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let r = Recursor::new(Settings {
            roots: vec![IpAddr::from([127, 0, 0, 1])],
            port,
            prime: false,
            server_timeout: Duration::from_millis(300),
            ..Settings::default()
        });
        let ns: Vec<NameBuf> = (0..100)
            .map(|i| NameBuf::from_presentation(&format!("ns{i}.gone.test")).unwrap())
            .collect();
        r.caches.put_zone(
            NameBuf::from_presentation("many.test").unwrap(),
            ns,
            Vec::new(),
            3600,
        );
        let name = NameBuf::from_presentation("www.many.test").unwrap();
        let e = r.resolve(name, rtype::A, false).await.unwrap_err();
        assert_eq!(e, Error::Limit { replied: false }, "{e:?}");
        assert!(!e.replied(), "nothing replied: {e:?}");
    }
}
