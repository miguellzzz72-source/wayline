//! Authentication and authorization (REQ: API-003, `spec/08` §6).
//!
//! Local users with Argon2id passwords; UI sessions (cookie + CSRF token); API tokens
//! (`Authorization: Bearer tt_<id>_<secret>`, scoped); opt-in HTTP Basic for scrapers and
//! scripts (refused over plain HTTP unless allowed, verified results cached for 60 s); TOTP
//! with single-use recovery codes; login lockout; roles `viewer` < `operator` < `admin`.
//! First run: no default password, a one-time setup token creates the first admin.

pub mod agent;
pub mod crypto;
pub mod oidc;
pub mod routes;

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use wayline_store::state::{NewAudit, State, StateError, User};
use utoipa::ToSchema;

use crate::problem::{Code, Problem};

/// What a user may do (`spec/08` §6).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Dashboards and the query log (subject to the privacy level).
    Viewer,
    /// Viewer, plus pause, cache flush, and managing lists, clients, and groups.
    Operator,
    /// Everything, including users, upstreams, and cluster.
    Admin,
}

impl Role {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "viewer" => Some(Self::Viewer),
            "operator" => Some(Self::Operator),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }
}

/// An API token's scope; a token never exceeds its owner's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Read-only (acts as `viewer`).
    Read,
    /// Read and change (acts as `operator`).
    Write,
    /// Everything the owner can do (acts as `admin`).
    Admin,
}

impl Scope {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }
    const fn role(self) -> Role {
        match self {
            Self::Read => Role::Viewer,
            Self::Write => Role::Operator,
            Self::Admin => Role::Admin,
        }
    }
}

/// How a request authenticated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Via {
    /// UI session: the session ID's hash, and its CSRF token.
    Session {
        id_hash: Vec<u8>,
        csrf: String,
    },
    Token {
        id: String,
    },
    Basic,
}

/// What an agent token may do (REQ: AGT-004, ADR-064).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGrant {
    pub token_name: String,
    pub scopes: std::collections::BTreeSet<String>,
    /// Restricted to this client group.
    pub group: Option<String>,
    pub rate_per_minute: Option<u32>,
    /// The agent software, from `X-Wayline-Client` (e.g. an MCP client name/version).
    pub client: Option<String>,
}

/// Who is making a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub user_id: i64,
    pub username: String,
    /// The user's role, capped by a token's scope (or an agent token's scopes).
    pub role: Role,
    pub via: Via,
    /// Set for agent tokens: what they may do, checked on every request.
    pub agent: Option<AgentGrant>,
    /// REQ: OBS-035 (T14.13) — a display session: its display token's name. It may only read
    /// what the wall shows ([`display_allows`]).
    pub display: Option<String>,
}

/// REQ: OBS-035 (T14.13) — what a display session may do: read what the wall shows (the
/// statistics, the flow, the service level, the heatmaps, the change markers, the live tail,
/// this node's information and its own sign-in) and sign out. Nothing else.
pub fn display_allows(method: &axum::http::Method, path: &str) -> bool {
    let p = path.trim_end_matches('/');
    if *method == axum::http::Method::POST {
        return p == "/api/v1/auth/logout";
    }
    if *method != axum::http::Method::GET && *method != axum::http::Method::HEAD {
        return false;
    }
    matches!(
        p,
        "/api/v1/auth/me"
            | "/api/v1/system/info"
            // REQ: OBS-035 (T14.15) — the wall's "right now" tile shows the health word.
            | "/api/v1/system/health"
            // REQ: OBS-045 (ADR-225) — the Service health overview, for a health wall.
            | "/api/v1/health/overview"
            | "/api/v1/queries/stream"
            | "/api/v1/annotations"
    ) || p
        .strip_prefix("/api/v1/stats/")
        .is_some_and(|r| !r.is_empty())
}

/// REQ: OBS-035 (T14.13) — display token networks: `192.168.2.0/24`, `10.0.0.5`, or IPv6
/// forms; at most 16.
pub fn parse_networks(items: &[String]) -> Result<Vec<(IpAddr, u8)>, String> {
    if items.len() > 16 {
        return Err("at most 16 networks".into());
    }
    items
        .iter()
        .map(|t| {
            let t = t.trim();
            let (addr, len) = t.split_once('/').map_or((t, None), |(a, l)| (a, Some(l)));
            let ip: IpAddr = addr
                .parse()
                .map_err(|_| format!("`{t}` isn't an address or a network"))?;
            let max = if ip.is_ipv4() { 32 } else { 128 };
            let len = match len {
                None => max,
                Some(l) => l
                    .parse::<u8>()
                    .ok()
                    .filter(|l| *l <= max)
                    .ok_or_else(|| format!("`{t}`: the prefix length must be 0 to {max}"))?,
            };
            Ok((ip, len))
        })
        .collect()
}

/// REQ: OBS-035 (T14.13) — `ip` may use a display token with these networks (space-separated;
/// none: anywhere).
pub fn display_network_ok(ip: Option<IpAddr>, networks: Option<&str>) -> bool {
    let Some(text) = networks.filter(|t| !t.trim().is_empty()) else {
        return true;
    };
    let items: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
    let Ok(nets) = parse_networks(&items) else {
        return false;
    };
    ip.is_some_and(|ip| nets.iter().any(|(n, l)| in_network(ip, *n, *l)))
}

/// REQ: OBS-035 (T14.13) — how long a display session lasts without an expiry on its token.
pub const DISPLAY_SESSION_SECS: u64 = 400 * 86_400;

/// Who did something, for the audit log (REQ: API-006, AGT-005 attribution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    /// A username, `token:<name> (owner: <user>)`, or a system name.
    pub name: String,
    /// `session`, `token`, `basic`, or `system`.
    pub kind: &'static str,
    pub remote: Option<String>,
    /// From the `X-Wayline-Reason` header, when sent.
    pub reason: Option<String>,
}

impl Actor {
    pub fn system(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            kind: "system",
            remote: None,
            reason: None,
        }
    }
}

/// Settings from `[auth]`.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Absolute session lifetime.
    pub session_ttl_secs: u64,
    /// Sessions unused for this long end.
    pub session_idle_secs: u64,
    /// Accept HTTP Basic over plain HTTP (off: Basic only over HTTPS).
    pub allow_insecure_basic: bool,
    /// Roles that must use TOTP to sign in.
    pub totp_required_roles: Vec<Role>,
    /// Where the first-run setup token is kept (`<data_dir>/setup-token`); deleted once
    /// setup is done.
    pub setup_token_file: Option<std::path::PathBuf>,
    /// OIDC only: password sign-in and HTTP Basic just for admins from `admin_networks`
    /// (break-glass, API-004).
    pub disable_local_login: bool,
    /// `(network, prefix length)`.
    pub admin_networks: Vec<(IpAddr, u8)>,
    /// Proxies (ingress, reverse proxy) whose `X-Forwarded-For` names the real client.
    pub trusted_proxies: Vec<(IpAddr, u8)>,
    /// REQ: API-004 (issue #193, ADR-263) — `[auth.oidc] auto_start`: tell a sign-in page to start
    /// the one provider's sign-in itself, for a client that is not offered the password form.
    pub oidc_auto_start: bool,
}

/// REQ: API-004 (issue #63, ADR-175) — every address in `net/prefix` is this machine's: 127.0.0.0/8
/// or a part of it, or `::1`. (An IPv4-mapped form, or a network that only contains loopback among
/// others, is not.) The start-up line and the Settings note both ask this, so they can't disagree.
pub fn is_loopback_network(net: IpAddr, prefix: u8) -> bool {
    match net {
        IpAddr::V4(a) => a.is_loopback() && prefix >= 8,
        IpAddr::V6(a) => a == std::net::Ipv6Addr::LOCALHOST && prefix == 128,
    }
}

/// REQ: API-004 (ADR-175) — `net/prefix` names one address: a /32 IPv4 or a /128 IPv6 host.
pub fn is_single_host(net: IpAddr, prefix: u8) -> bool {
    match net {
        IpAddr::V4(_) => prefix == 32,
        IpAddr::V6(_) => prefix == 128,
    }
}

/// REQ: API-004 (issue #63, ADR-175) — some network in `networks` is neither this machine
/// ([`is_loopback_network`]) nor one named host ([`is_single_host`]): a range of more than one
/// address, so everyone in it is shown the password form, not only the machines the list names.
/// The start-up line and the Settings note both ask this, so they can't disagree.
pub fn covers_whole_networks(networks: &[(IpAddr, u8)]) -> bool {
    networks
        .iter()
        .any(|(n, p)| !is_loopback_network(*n, *p) && !is_single_host(*n, *p))
}

/// REQ: API-004 (ADR-175) — some network in `networks` is this machine ([`is_loopback_network`]).
pub fn includes_loopback(networks: &[(IpAddr, u8)]) -> bool {
    networks.iter().any(|(n, p)| is_loopback_network(*n, *p))
}

/// REQ: API-004 (ADR-175) — a proxy on this machine reaches the API from `127.0.0.1`, and
/// `remote()` believes `X-Forwarded-For` from a peer that is inside a `trusted_proxies` network
/// (the same `in_network` test): so loopback is a trusted proxy exactly when `127.0.0.1` is
/// inside one of `proxies`. (A proxy that connects over `::1` is not looked for.)
pub fn loopback_is_trusted_proxy(proxies: &[(IpAddr, u8)]) -> bool {
    proxies
        .iter()
        .any(|(n, l)| in_network(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), *n, *l))
}

// REQ: API-004 (issue #63, ADR-175)
/// How password sign-in is restricted on this node: what an admin is shown under Settings, Users
/// (`passwordLogin` in `GET /users`). It carries the networks, so it is never in a public answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)] // the answer's shape: independent yes or no facts
pub struct PasswordLogin {
    /// `[auth.oidc] disable_local_login` is on: password sign-in and HTTP Basic work only for
    /// admins from `networks`.
    pub restricted: bool,
    /// While `restricted`: the networks (`address/prefix`, in the order of
    /// `allowed_admin_networks`) admins may use a password from. Empty means nobody can: if the
    /// sign-in provider is down, nobody can sign in with a password. Empty when not restricted.
    pub networks: Vec<String>,
    /// While `restricted`: some network is a range of more than one address that is not this
    /// machine (not a single host such as `192.168.1.10/32`, not loopback), so everyone in it is
    /// shown the password form, not only the machines you name. False for a list of single hosts
    /// and loopback, and when not restricted.
    pub covers_whole_networks: bool,
    /// While `restricted`: some network is this machine (`127.0.0.0/8` or a part of it, or
    /// `::1`). With a proxy on this machine in front of the UI, everyone it serves arrives from
    /// there unless `loopbackIsTrustedProxy` is true. False when not restricted.
    pub includes_loopback: bool,
    /// While `restricted`: `127.0.0.1` is inside a network of `[api] trusted_proxies`, so a proxy
    /// on this machine is believed about its clients' addresses (`X-Forwarded-For`). False
    /// otherwise: a proxy there hides its clients behind its own address. (This node can't tell
    /// whether such a proxy exists; one that connects over `::1` is not looked for.)
    pub loopback_is_trusted_proxy: bool,
}

/// `ip` is inside `net/len` (IPv4-mapped IPv6 addresses match IPv4 networks).
pub fn in_network(ip: IpAddr, net: IpAddr, len: u8) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 @ IpAddr::V4(_) => v4,
    };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let m = u32::MAX
                .checked_shl(32 - u32::from(len.min(32)))
                .unwrap_or(0);
            u32::from(a) & m == u32::from(n) & m
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let m = u128::MAX
                .checked_shl(128 - u32::from(len.min(128)))
                .unwrap_or(0);
            u128::from(a) & m == u128::from(n) & m
        }
        _ => false,
    }
}

impl Settings {
    /// REQ: API-004 (issue #63, ADR-175) — the password sign-in policy in force, for an admin.
    pub fn password_login(&self) -> PasswordLogin {
        let restricted = self.disable_local_login;
        let networks: Vec<String> = if restricted {
            self.admin_networks
                .iter()
                .map(|(a, p)| format!("{a}/{p}"))
                .collect()
        } else {
            Vec::new()
        };
        PasswordLogin {
            restricted,
            networks,
            covers_whole_networks: restricted && covers_whole_networks(&self.admin_networks),
            includes_loopback: restricted && includes_loopback(&self.admin_networks),
            loopback_is_trusted_proxy: restricted
                && loopback_is_trusted_proxy(&self.trusted_proxies),
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            session_ttl_secs: 7 * 86_400,
            session_idle_secs: 86_400,
            allow_insecure_basic: false,
            totp_required_roles: Vec::new(),
            setup_token_file: None,
            disable_local_login: false,
            admin_networks: Vec::new(),
            trusted_proxies: Vec::new(),
            oidc_auto_start: false,
        }
    }
}

/// Login lockout: after this many failures for a username or an address, each further
/// attempt waits `30 s × 2^(n - FREE)`, at most 15 minutes. Counts reset after 15 quiet minutes
/// or a successful login.
const FREE_ATTEMPTS: u32 = 5;
const MAX_LOCK_SECS: u64 = 900;
const BASIC_CACHE_SECS: u64 = 60;
/// REQ: API-003, `02 §8` — password checks run at most this many at a time: each Argon2id
/// verification takes 19 MiB, and the blocking pool would otherwise let hundreds run at once.
const MAX_PASSWORD_CHECKS: u32 = 4;

#[derive(Debug, Default, Clone, Copy)]
struct Failures {
    count: u32,
    last: u64,
    locked_until: u64,
}

/// The authentication service.
#[derive(Debug)]
pub struct Auth {
    state: Arc<State>,
    settings: Settings,
    /// The one-time first-run token, while no user exists.
    setup_token: Mutex<Option<String>>,
    failures: Mutex<HashMap<String, Failures>>,
    /// Verified Basic credentials: hash → (user ID, expiry), so scrapes don't pay Argon2.
    basic_cache: Mutex<HashMap<Vec<u8>, (i64, u64)>>,
    basic_salt: [u8; 16],
    /// OIDC providers, when configured (API-004).
    oidc: std::sync::OnceLock<Arc<oidc::Oidc>>,
    /// `[agents]`: the kill switch and rate limits (AGT-009).
    agents: agent::Policy,
    /// REQ: AGT-007 — agents' change plans on this node.
    plans: crate::plans::Plans,
    /// REQ: CLU-003 (T9.1, ADR-045) — set on a replica: users and tokens come from this
    /// primary (its UI address), so changing them here is refused.
    identity_primary: Mutex<Option<String>>,
    /// REQ: API-006 (review 06 q2) — audit writes that failed since the last good one: how
    /// many, and the latest error ([`Auth::audit_ready`]).
    audit_gap: Mutex<Option<(u64, String)>>,
    /// Password checks in flight (at most [`MAX_PASSWORD_CHECKS`]).
    password_checks: std::sync::atomic::AtomicU32,
    /// REQ: API-004 (issue #63, ADR-175) — when the hint about a same-host proxy was last logged.
    proxy_hint: routes::ProxyHint,
    /// REQ: API-002, AGT-003 (ADR-181) — the key of [`Auth::request_digest`]: random per process
    /// until the server sets this node's ([`Auth::set_request_key`]).
    request_key: Mutex<[u8; 32]>,
    /// REQ: API-002, AGT-003 (ADR-181) — the configuration changes running on this node.
    write_gate: Arc<crate::config_api::WriteGate>,
}

/// A slot for one password check; given back when dropped.
#[derive(Debug)]
struct PasswordCheck<'a>(&'a std::sync::atomic::AtomicU32);

impl Drop for PasswordCheck<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

#[allow(clippy::needless_pass_by_value)] // used as `map_err(db)`
fn db(e: StateError) -> Problem {
    Problem::internal(format!("{e}"))
}

/// Rejects names that are empty, too long, or not printable ASCII-ish.
pub fn valid_username(name: &str) -> Result<(), Problem> {
    let ok = (1..=64).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "._-@".contains(c));
    if ok {
        Ok(())
    } else {
        Err(Problem::invalid(
            "username: 1-64 letters, digits, or . _ - @",
        ))
    }
}

pub fn valid_password(pw: &str) -> Result<(), Problem> {
    let n = pw.chars().count();
    if (crypto::MIN_PASSWORD..=crypto::MAX_PASSWORD).contains(&n) {
        Ok(())
    } else {
        Err(Problem::invalid(format!(
            "password: {}-{} characters",
            crypto::MIN_PASSWORD,
            crypto::MAX_PASSWORD
        ))
        .hint("Use a long passphrase; length matters more than symbols."))
    }
}

/// A new UI session: the cookie value (only the client keeps it) and its CSRF token.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub cookie: String,
    pub csrf: String,
    pub expires: u64,
}

/// Credentials found on a request.
#[derive(Debug, Default)]
pub struct Presented<'a> {
    pub session: Option<&'a str>,
    pub bearer: Option<&'a str>,
    /// Decoded `user:password` from `Authorization: Basic`.
    pub basic: Option<(String, String)>,
    /// The request arrived over HTTPS (directly or via a proxy that said so).
    pub https: bool,
    /// The client's address (break-glass checks and lockouts for HTTP Basic).
    pub remote: Option<IpAddr>,
}

impl Auth {
    pub fn new(state: Arc<State>, settings: Settings) -> Self {
        Self {
            state,
            settings,
            setup_token: Mutex::new(None),
            failures: Mutex::new(HashMap::new()),
            basic_cache: Mutex::new(HashMap::new()),
            basic_salt: rand::random(),
            oidc: std::sync::OnceLock::new(),
            agents: agent::Policy::default(),
            plans: crate::plans::Plans::default(),
            identity_primary: Mutex::new(None),
            password_checks: std::sync::atomic::AtomicU32::new(0),
            audit_gap: Mutex::new(None),
            proxy_hint: routes::ProxyHint::new(),
            request_key: Mutex::new(rand::random()),
            write_gate: Arc::new(crate::config_api::WriteGate::new()),
        }
    }

    /// REQ: API-002, AGT-003 (ADR-181) — the configuration changes running on this node: the
    /// Idempotency-Keys whose first request hasn't finished, and the places for changes at once.
    pub(crate) fn write_gate(&self) -> &Arc<crate::config_api::WriteGate> {
        &self.write_gate
    }

    /// REQ: API-002, AGT-003 (ADR-181) — this node's request key, kept in a file so a retry
    /// after a restart still replays (the server loads or creates it at start-up).
    pub fn set_request_key(&self, key: [u8; 32]) {
        *self
            .request_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = key;
    }

    /// REQ: API-002, AGT-003 (ADR-181) — security F5: `secret` as a keyed BLAKE3 hash (hex), for
    /// a request kept with its Idempotency-Key: the same secret gives the same text on this node,
    /// and without the key the text says nothing about the secret.
    pub fn request_digest(&self, secret: &str) -> String {
        let key = *self
            .request_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        blake3::keyed_hash(&key, secret.as_bytes())
            .to_hex()
            .to_string()
    }

    /// REQ: CLU-003 (T9.1) — the replication sets where identities come from (`None`: here).
    pub fn set_identity_primary(&self, primary: Option<String>) {
        *self
            .identity_primary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = primary;
    }

    /// Where users and tokens are managed when it isn't this node (a replica).
    pub fn identity_primary(&self) -> Option<String> {
        self.identity_primary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// REQ: CLU-003 (T9.1, ADR-045) — refuses identity changes on a replica: they'd be undone
    /// by the next sync from the primary.
    pub fn identity_writable(&self) -> Result<(), Problem> {
        match self.identity_primary() {
            None => Ok(()),
            Some(primary) => Err(Problem::new(
                crate::problem::Code::Conflict,
                "users, passwords, two-factor settings, and tokens are managed on the cluster's primary",
            )
            .hint(if primary.is_empty() {
                "Make this change on the primary node; it reaches this node within seconds.".to_owned()
            } else {
                format!("Make this change on the primary ({primary}); it reaches this node within seconds.")
            })),
        }
    }

    /// REQ: AGT-007 — agents' change plans (MCP `plan_*` tools, `apply_plan`).
    pub fn plans(&self) -> &crate::plans::Plans {
        &self.plans
    }

    /// The agent kill switch and rate limits; the server updates them from `[agents]`.
    pub fn agents(&self) -> &agent::Policy {
        &self.agents
    }

    pub fn state(&self) -> &Arc<State> {
        &self.state
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Attaches OIDC providers (once, at startup).
    pub fn set_oidc(&self, o: oidc::Oidc) {
        let _ = self.oidc.set(Arc::new(o));
    }

    pub fn oidc(&self) -> Option<&Arc<oidc::Oidc>> {
        self.oidc.get()
    }

    /// Password sign-in (and HTTP Basic) may be tried from `ip`: always, unless local
    /// sign-in is off, then only from the break-glass admin networks.
    pub fn local_login_allowed(&self, ip: IpAddr) -> bool {
        !self.settings.disable_local_login
            || self
                .settings
                .admin_networks
                .iter()
                .any(|(n, l)| in_network(ip, *n, *l))
    }

    fn local_login_refused() -> Problem {
        Problem::new(Code::Forbidden, "password sign-in is off on this server")
            .hint("Use your sign-in provider. Admins can still sign in with a password from the break-glass networks.")
    }

    /// True while no user exists (the UI shows the setup screen).
    pub fn setup_required(&self) -> Result<bool, Problem> {
        Ok(self.state.user_count().map_err(db)? == 0)
    }

    /// Creates (once) and returns the first-run setup token, if setup is still required.
    pub fn setup_token(&self) -> Result<Option<String>, Problem> {
        if !self.setup_required()? {
            *self
                .setup_token
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            return Ok(None);
        }
        let mut t = self
            .setup_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(Some(t.get_or_insert_with(crypto::random_secret).clone()))
    }

    /// Uses `token` as the first-run setup token (the server keeps it in a file so that
    /// `wayline auth setup-token` can print it).
    pub fn set_setup_token(&self, token: String) {
        *self
            .setup_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(token);
    }

    /// Creates the first admin from deployment secrets (`spec/08` §6: "the Helm chart can
    /// set a bootstrap admin from a Secret"), with a password or an Argon2id PHC hash. Does
    /// nothing once any user exists. Blocking.
    pub fn bootstrap_admin(
        &self,
        username: &str,
        password: Option<&str>,
        password_hash: Option<&str>,
        now: u64,
    ) -> Result<Option<User>, Problem> {
        if !self.setup_required()? {
            return Ok(None);
        }
        let user = match (password, password_hash) {
            (_, Some(hash)) => {
                valid_username(username)?;
                crypto::check_phc(hash)?;
                self.state
                    .create_user(username, hash.trim(), Role::Admin.as_str(), false, now)
                    .map_err(db)?
            }
            (Some(pw), None) => self.create_user(username, pw, Role::Admin, false, now)?,
            (None, None) => {
                return Err(Problem::invalid(
                    "the bootstrap admin needs a password or a password hash",
                ));
            }
        };
        self.setup_done();
        self.record(
            &Actor::system("bootstrap"),
            "user.create",
            &user.username,
            &serde_json::json!({ "role": "admin", "firstRun": true, "from": "environment" }),
        );
        Ok(Some(user))
    }

    fn setup_done(&self) {
        *self
            .setup_token
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        if let Some(f) = &self.settings.setup_token_file {
            let _ = std::fs::remove_file(f);
        }
    }

    /// Ends expired and idle sessions. Blocking.
    pub fn purge_sessions(&self, now: u64) -> Result<u64, Problem> {
        self.state
            .purge_sessions(now, now.saturating_sub(self.settings.session_idle_secs))
            .map_err(db)
    }

    /// Creates a user (validates, hashes the password). Blocking.
    pub fn create_user(
        &self,
        username: &str,
        password: &str,
        role: Role,
        allow_basic_api: bool,
        now: u64,
    ) -> Result<User, Problem> {
        valid_username(username)?;
        valid_password(password)?;
        let hash = crypto::hash_password(password).map_err(Problem::internal)?;
        self.state
            .create_user(username, &hash, role.as_str(), allow_basic_api, now)
            .map_err(|e| match e {
                StateError::Duplicate(n) => {
                    Problem::new(Code::Conflict, format!("a user named `{n}` already exists"))
                }
                e @ StateError::Db(_) => db(e),
            })
    }

    /// First run: the setup token creates the first admin. Blocking.
    pub fn setup(
        &self,
        token: &str,
        username: &str,
        password: &str,
        now: u64,
    ) -> Result<User, Problem> {
        let expected = self.setup_token()?.ok_or_else(|| {
            Problem::new(Code::Conflict, "setup is already done")
                .hint("Sign in instead; an admin can add users.")
        })?;
        if !crypto::ct_eq(token.trim().as_bytes(), expected.as_bytes()) {
            return Err(Problem::new(Code::Unauthorized, "the setup token is wrong")
                .hint("It's in the server log and in <data_dir>/setup-token."));
        }
        let user = self.create_user(username, password, Role::Admin, false, now)?;
        self.setup_done();
        self.record(
            &Actor::system("setup-token"),
            "user.create",
            &user.username,
            &serde_json::json!({ "role": "admin", "firstRun": true }),
        );
        Ok(user)
    }

    /// REQ: API-003, `02 §8` — a slot for one password check, or "busy" (503 with
    /// Retry-After) when [`MAX_PASSWORD_CHECKS`] are running: a burst of sign-in attempts
    /// costs a bounded amount of memory instead of taking the node (and DNS) with it.
    fn password_check(&self) -> Result<PasswordCheck<'_>, Problem> {
        use std::sync::atomic::Ordering;
        if self.password_checks.fetch_add(1, Ordering::AcqRel) >= MAX_PASSWORD_CHECKS {
            self.password_checks.fetch_sub(1, Ordering::AcqRel);
            return Err(Problem::unavailable(
                "the server is busy checking other sign-ins; try again in a moment",
            )
            .retry_after(1));
        }
        Ok(PasswordCheck(&self.password_checks))
    }

    /// Seconds until `key` may try again, if it's locked.
    fn locked(&self, key: &str, now: u64) -> Option<u64> {
        let f = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        f.get(key)
            .filter(|x| x.locked_until > now)
            .map(|x| x.locked_until - now)
    }

    fn fail(&self, key: &str, now: u64) {
        let locked = {
            let mut map = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
            let f = map.entry(key.to_owned()).or_default();
            if now.saturating_sub(f.last) > MAX_LOCK_SECS {
                *f = Failures::default();
            }
            f.count += 1;
            f.last = now;
            let mut locked = None;
            if f.count > FREE_ATTEMPTS {
                let exp = (f.count - FREE_ATTEMPTS - 1).min(10);
                f.locked_until = now + (30u64 << exp).min(MAX_LOCK_SECS);
                locked = Some((f.count, f.locked_until - now));
            }
            // Bound the map: forget the stalest entries when an address sprays usernames.
            if map.len() > 10_000 {
                map.retain(|_, v| now.saturating_sub(v.last) <= MAX_LOCK_SECS);
            }
            // T10.7 — a burst within the window (one guess per name or display code) would
            // still grow it: single misses go first, then all but the locked.
            if map.len() > 10_000 {
                map.retain(|_, v| v.count > 1 || v.locked_until > now);
            }
            if map.len() > 20_000 {
                map.retain(|_, v| v.locked_until > now);
            }
            locked
        };
        // REQ: API-006 — the first lock of a run is audited (not every failed attempt).
        if let Some((count, secs)) = locked.filter(|(c, _)| *c == FREE_ATTEMPTS + 1) {
            let (field, value) = key.split_once(':').map_or(("key", key), |(k, v)| {
                (if k == "u" { "username" } else { "address" }, v)
            });
            self.record(
                &Actor::system("lockout"),
                "auth.lockout",
                value,
                &serde_json::json!({ field: value, "failures": count, "lockedSeconds": secs }),
            );
        }
    }

    fn succeed(&self, key: &str) {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }

    /// Password (+ second factor) sign-in. Returns the user on success. Blocking.
    pub fn login(
        &self,
        username: &str,
        password: &str,
        totp: Option<&str>,
        recovery: Option<&str>,
        remote: IpAddr,
        now: u64,
    ) -> Result<User, Problem> {
        // REQ: API-004 — with local sign-in off, only break-glass admins get this far.
        if !self.local_login_allowed(remote) {
            return Err(Self::local_login_refused());
        }
        let ukey = format!("u:{}", username.to_lowercase());
        let akey = format!("a:{remote}");
        if let Some(wait) = self.locked(&ukey, now).max(self.locked(&akey, now)) {
            return Err(Problem::new(
                Code::RateLimited,
                format!("too many failed sign-ins; try again in {wait} s"),
            ));
        }
        let user = self.state.user_by_name(username).map_err(db)?;
        let ok = {
            let _slot = self.password_check()?;
            match &user {
                Some(u) if !u.disabled => crypto::verify_password(password, &u.password_hash),
                _ => {
                    crypto::dummy_verify(password);
                    false
                }
            }
        };
        let Some(user) = user.filter(|_| ok) else {
            self.fail(&ukey, now);
            self.fail(&akey, now);
            return Err(Problem::new(
                Code::Unauthorized,
                "wrong username or password",
            ));
        };
        let role = Role::parse(&user.role).unwrap_or(Role::Viewer);
        if self.settings.disable_local_login && role != Role::Admin {
            return Err(Self::local_login_refused());
        }
        let must_totp = user.totp_enabled || self.settings.totp_required_roles.contains(&role);
        if must_totp {
            self.second_factor(&user, totp, recovery, now)
                .inspect_err(|e| {
                    if e.code != Code::TotpRequired {
                        self.fail(&ukey, now);
                        self.fail(&akey, now);
                    }
                })?;
        }
        self.succeed(&ukey);
        self.succeed(&akey);
        Ok(user)
    }

    fn second_factor(
        &self,
        user: &User,
        totp: Option<&str>,
        recovery: Option<&str>,
        now: u64,
    ) -> Result<(), Problem> {
        if !user.totp_enabled {
            return Err(
                Problem::new(Code::Forbidden, "this role must use two-factor sign-in")
                    .hint("Ask an admin to enroll TOTP for this account, or to change the policy."),
            );
        }
        if let Some(code) = recovery.filter(|c| !c.trim().is_empty()) {
            return if self
                .state
                .use_recovery_code(user.id, &crypto::recovery_hash(code))
                .map_err(db)?
            {
                Ok(())
            } else {
                Err(Problem::new(
                    Code::Unauthorized,
                    "wrong or used recovery code",
                ))
            };
        }
        let Some(code) = totp.filter(|c| !c.trim().is_empty()) else {
            return Err(Problem::new(
                Code::TotpRequired,
                "enter the code from your authenticator app",
            )
            .hint(
                "Send `totp` (6 digits) or `recoveryCode` with the same username and password.",
            ));
        };
        let secret = user.totp_secret.as_deref().unwrap_or_default();
        match crypto::totp_step(secret, code, now) {
            // A code is accepted once: its step must be newer than the last one used.
            Some(step) if self.state.advance_totp_step(user.id, step).map_err(db)? => Ok(()),
            _ => Err(Problem::new(Code::Unauthorized, "wrong or reused code")),
        }
    }

    /// REQ: CLU-005, API-003 (`spec/12` §5, review 05-09) — a second confirmation for an
    /// action that changes who publishes the cluster's configuration. A signed-in session
    /// gives its password again, and its TOTP code when the account uses two-factor sign-in;
    /// API tokens are deliberate credentials and pass. A wrong password counts as a failed
    /// sign-in, so a stolen session can't be used to guess it. Answers 403 rather than 401
    /// for a wrong password: the session itself is fine. Blocking (Argon2).
    pub fn confirm(
        &self,
        p: &Principal,
        password: Option<&str>,
        totp: Option<&str>,
        now: u64,
    ) -> Result<(), Problem> {
        if !matches!(p.via, Via::Session { .. }) {
            return Ok(());
        }
        let user = self.active_user(p.user_id)?;
        let ukey = format!("u:{}", user.username.to_lowercase());
        if let Some(wait) = self.locked(&ukey, now) {
            return Err(Problem::new(
                Code::RateLimited,
                format!("too many failed sign-ins; try again in {wait} s"),
            )
            .retry_after(wait));
        }
        let Some(password) = password.filter(|s| !s.is_empty()) else {
            return Err(Problem::invalid("confirm this with your password")
                .hint("Send `password` (and `totp` if you use two-factor sign-in)."));
        };
        let ok = {
            let _slot = self.password_check()?;
            crypto::verify_password(password, &user.password_hash)
        };
        if !ok {
            self.fail(&ukey, now);
            return Err(Problem::new(Code::Forbidden, "the password is wrong"));
        }
        if user.totp_enabled {
            self.second_factor(&user, totp, None, now).map_err(|e| {
                if e.code == Code::TotpRequired {
                    return e;
                }
                self.fail(&ukey, now);
                Problem::new(Code::Forbidden, e.detail)
            })?;
        }
        self.succeed(&ukey);
        Ok(())
    }

    /// REQ: API-003 (T10.7, ADR-142, ADR-254) — changes to accounts (an account's password,
    /// two-factor sign-in and API tokens, and adding, changing or removing a user) come only from
    /// a signed-in session. A token or Basic credential can use the account, but a change to an
    /// account is made from a session.
    pub fn require_session(p: &Principal) -> Result<(), Problem> {
        if matches!(p.via, Via::Session { .. }) {
            return Ok(());
        }
        Err(
            Problem::new(Code::Forbidden, "account changes need a signed-in session")
                .hint("Sign in (the web UI, or POST /api/v1/auth/login) and send the session cookie and X-CSRF-Token; API tokens and Basic credentials can't change the account."),
        )
    }

    /// REQ: API-003, API-007 (T38.7, ADR-256) — downloading a backup comes only from a signed-in
    /// session: a backup holds the user database, so it is handled like the account changes
    /// ([`Self::require_session`]). The answer is the same `403`, with a text that says what to
    /// do for a backup (sign in, or run `wayline backup create` on the node).
    pub fn require_session_for_backup(p: &Principal) -> Result<(), Problem> {
        if matches!(p.via, Via::Session { .. }) {
            return Ok(());
        }
        Err(
            Problem::new(Code::Forbidden, "downloading a backup needs a signed-in session")
                .hint("Sign in (the web UI, or POST /api/v1/auth/login) and download with the session cookie; for scripts and cron, run `wayline backup create` on the node."),
        )
    }

    /// REQ: API-003 (T10.7) — checks the account's own password for a self-service change,
    /// under the same bound on concurrent checks and the same lockout as sign-in: a stolen
    /// session can't be used to guess the password. Blocking (Argon2).
    pub fn check_own_password(&self, user: &User, password: &str, now: u64) -> Result<(), Problem> {
        let ukey = format!("u:{}", user.username.to_lowercase());
        if let Some(wait) = self.locked(&ukey, now) {
            return Err(Problem::new(
                Code::RateLimited,
                format!("too many failed sign-ins; try again in {wait} s"),
            )
            .retry_after(wait));
        }
        let ok = {
            let _slot = self.password_check()?;
            crypto::verify_password(password, &user.password_hash)
        };
        if !ok {
            self.fail(&ukey, now);
            return Err(Problem::new(Code::Unauthorized, "the password is wrong"));
        }
        self.succeed(&ukey);
        Ok(())
    }

    /// Starts a UI session for `user`. Blocking.
    pub fn start_session(
        &self,
        user: &User,
        remote: IpAddr,
        now: u64,
    ) -> Result<NewSession, Problem> {
        let cookie = crypto::random_secret();
        let csrf = crypto::random_secret();
        let expires = now + self.settings.session_ttl_secs;
        self.state
            .create_session(
                &crypto::secret_hash(&cookie),
                user.id,
                &csrf,
                now,
                expires,
                Some(&remote.to_string()),
            )
            .map_err(db)?;
        let _ = self
            .state
            .purge_sessions(now, now.saturating_sub(self.settings.session_idle_secs));
        Ok(NewSession {
            cookie,
            csrf,
            expires,
        })
    }

    pub fn end_session(&self, id_hash: &[u8]) -> Result<(), Problem> {
        self.state.delete_session(id_hash).map_err(db)
    }

    /// Who presented these credentials (`None`: no credentials at all). Bearer and Basic
    /// take precedence over a session cookie. Blocking.
    pub fn authenticate(&self, p: &Presented<'_>, now: u64) -> Result<Option<Principal>, Problem> {
        if let Some(t) = p.bearer {
            return self.by_token(t, now).map(Some);
        }
        if let Some((user, pass)) = &p.basic {
            if self.settings.disable_local_login
                && !p.remote.is_some_and(|ip| self.local_login_allowed(ip))
            {
                return Err(Self::local_login_refused());
            }
            let who = self.by_basic(user, pass, p.https, p.remote, now)?;
            if self.settings.disable_local_login && who.role != Role::Admin {
                return Err(Self::local_login_refused());
            }
            return Ok(Some(who));
        }
        match p.session {
            Some(c) => self.by_session(c, now, p.remote),
            None => Ok(None),
        }
    }

    fn active_user(&self, id: i64) -> Result<User, Problem> {
        self.state
            .user(id)
            .map_err(db)?
            .filter(|u| !u.disabled)
            .ok_or_else(|| Problem::new(Code::Unauthorized, "this account is disabled or gone"))
    }

    fn by_session(
        &self,
        cookie: &str,
        now: u64,
        remote: Option<IpAddr>,
    ) -> Result<Option<Principal>, Problem> {
        let id_hash = crypto::secret_hash(cookie);
        let Some(s) = self.state.session(&id_hash).map_err(db)? else {
            return Ok(None); // a stale cookie is just "not signed in"
        };
        // REQ: OBS-035 (T14.13) — a display session has no idle limit (a wall is unattended).
        let idle = s.display_token.is_none()
            && now.saturating_sub(s.last_seen) > self.settings.session_idle_secs;
        if s.expires <= now || idle {
            let _ = self.state.delete_session(&id_hash);
            return Ok(None);
        }
        if let Some(tid) = &s.display_token {
            return self.by_display_session(&s, tid, id_hash, now, remote);
        }
        let user = self.active_user(s.user_id)?;
        // Touch at most once a minute: reads stay reads.
        if now.saturating_sub(s.last_seen) >= 60 {
            let _ = self.state.touch_session(&id_hash, now);
        }
        Ok(Some(Principal {
            user_id: user.id,
            role: Role::parse(&user.role).unwrap_or(Role::Viewer),
            username: user.username,
            via: Via::Session {
                id_hash,
                csrf: s.csrf,
            },
            agent: None,
            display: None,
        }))
    }

    /// REQ: OBS-035 (T14.13) — a display session lives as long as its token: revoked or
    /// expired, the session ends; from outside the token's networks it's refused.
    fn by_display_session(
        &self,
        s: &wayline_store::state::Session,
        token_id: &str,
        id_hash: Vec<u8>,
        now: u64,
        remote: Option<IpAddr>,
    ) -> Result<Option<Principal>, Problem> {
        let token = self
            .state
            .token(token_id)
            .map_err(db)?
            .filter(|t| t.is_display() && t.expires.is_none_or(|e| e > now));
        let Some(token) = token else {
            let _ = self.state.delete_session(&id_hash);
            return Ok(None);
        };
        if !display_network_ok(remote, token.display_networks.as_deref()) {
            return Err(Problem::new(
                Code::Forbidden,
                "this wall display can't be used from this address",
            )
            .hint(
                "An admin can change the display's networks in Settings → Users → Wall displays.",
            ));
        }
        let user = self.active_user(s.user_id)?;
        if now.saturating_sub(s.last_seen) >= 60 {
            let _ = self.state.touch_session(&id_hash, now);
            let _ = self.state.touch_token(token_id, now);
        }
        Ok(Some(Principal {
            user_id: user.id,
            role: Role::Viewer,
            username: format!("display:{}", token.name),
            via: Via::Session {
                id_hash,
                csrf: s.csrf.clone(),
            },
            agent: None,
            display: Some(token.name),
        }))
    }

    /// REQ: OBS-035 (T14.13) — exchanges a display link's code (`tt_<id>_<secret>`) for a display
    /// session, from an address the token allows. Failures count toward the address's sign-in
    /// lockout. Returns the session and the display's name. Blocking.
    pub fn open_display(
        &self,
        code: &str,
        remote: IpAddr,
        now: u64,
    ) -> Result<(NewSession, String), Problem> {
        let akey = format!("a:{remote}");
        if let Some(wait) = self.locked(&akey, now) {
            return Err(Problem::new(
                Code::RateLimited,
                format!("too many failed attempts; try again in {wait} s"),
            ));
        }
        let bad = |me: &Self| {
            me.fail(&akey, now);
            Problem::new(
                Code::Unauthorized,
                "this display link isn't valid (any more)",
            )
            .hint("An admin can make a new one in Settings → Users → Wall displays.")
        };
        let Some(rest) = code.trim().strip_prefix("tt_") else {
            return Err(bad(self));
        };
        let Some((id, secret)) = rest.split_at_checked(16) else {
            return Err(bad(self));
        };
        let Some(secret) = secret.strip_prefix('_') else {
            return Err(bad(self));
        };
        let token = self.state.token(id).map_err(db)?;
        let Some(token) = token.filter(|t| {
            t.is_display()
                && crypto::ct_eq(&crypto::secret_hash(secret), &t.secret_hash)
                && t.expires.is_none_or(|e| e > now)
        }) else {
            return Err(bad(self));
        };
        if !display_network_ok(Some(remote), token.display_networks.as_deref()) {
            return Err(Problem::new(
                Code::Forbidden,
                "this wall display can't be opened from this address",
            )
            .hint(
                "An admin can change the display's networks in Settings → Users → Wall displays.",
            ));
        }
        let user = self.active_user(token.user_id)?;
        self.succeed(&akey);
        let cookie = crypto::random_secret();
        let csrf = crypto::random_secret();
        let expires = token.expires.unwrap_or(now + DISPLAY_SESSION_SECS);
        let hash = crypto::secret_hash(&cookie);
        self.state
            .create_session(
                &hash,
                user.id,
                &csrf,
                now,
                expires,
                Some(&remote.to_string()),
            )
            .map_err(db)?;
        self.state
            .set_session_display(&hash, &token.id)
            .map_err(db)?;
        let _ = self.state.touch_token(&token.id, now);
        Ok((
            NewSession {
                cookie,
                csrf,
                expires,
            },
            token.name,
        ))
    }

    fn by_token(&self, presented: &str, now: u64) -> Result<Principal, Problem> {
        let bad = || {
            Problem::new(Code::Unauthorized, "invalid or expired API token")
                .hint("Tokens look like tt_<id>_<secret>; create one at POST /api/v1/tokens.")
        };
        let rest = presented.trim().strip_prefix("tt_").ok_or_else(bad)?;
        let (id, secret) = rest.split_at_checked(16).ok_or_else(bad)?;
        let secret = secret.strip_prefix('_').ok_or_else(bad)?;
        let token = self.state.token(id).map_err(db)?.ok_or_else(bad)?;
        if !crypto::ct_eq(&crypto::secret_hash(secret), &token.secret_hash)
            || token.expires.is_some_and(|e| e <= now)
        {
            return Err(bad());
        }
        // REQ: OBS-035 (T14.13) — a display token only opens the wall (its link), never the API.
        if token.is_display() {
            return Err(
                Problem::new(Code::Unauthorized, "a display token isn't an API token")
                    .hint("Open the display's link on the wall's browser instead."),
            );
        }
        let user = self.active_user(token.user_id)?;
        let user_role = Role::parse(&user.role).unwrap_or(Role::Viewer);
        if token.last_used.is_none_or(|t| now.saturating_sub(t) >= 60) {
            let _ = self.state.touch_token(id, now);
        }
        // REQ: AGT-004 — an agent token acts with its scopes, never above its owner.
        let (role, agent) = match &token.agent_scopes {
            Some(list) => {
                let scopes: std::collections::BTreeSet<String> =
                    list.split_whitespace().map(str::to_owned).collect();
                let role = user_role.min(agent::implied_role(&scopes));
                let grant = AgentGrant {
                    token_name: token.name.clone(),
                    scopes,
                    group: token.agent_group.clone(),
                    rate_per_minute: token.agent_rate_per_minute,
                    client: None,
                };
                (role, Some(grant))
            }
            None => (
                user_role.min(Scope::parse(&token.scope).unwrap_or(Scope::Read).role()),
                None,
            ),
        };
        Ok(Principal {
            user_id: user.id,
            username: user.username,
            role,
            via: Via::Token { id: id.to_owned() },
            agent,
            display: None,
        })
    }

    fn by_basic(
        &self,
        username: &str,
        password: &str,
        https: bool,
        remote: Option<IpAddr>,
        now: u64,
    ) -> Result<Principal, Problem> {
        if !https && !self.settings.allow_insecure_basic {
            return Err(
                Problem::new(Code::Unauthorized, "HTTP Basic is refused over plain HTTP")
                    .hint("Use HTTPS, an API token, or set [auth] allow_insecure_basic = true."),
            );
        }
        let mut k = Vec::with_capacity(16 + username.len() + password.len() + 1);
        k.extend_from_slice(&self.basic_salt);
        k.extend_from_slice(username.to_lowercase().as_bytes());
        k.push(0);
        k.extend_from_slice(password.as_bytes());
        let key = blake3::hash(&k).as_bytes().to_vec();
        let cached = {
            let c = self
                .basic_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            c.get(&key).filter(|(_, exp)| *exp > now).map(|(id, _)| *id)
        };
        let user = if let Some(id) = cached {
            self.active_user(id)?
        } else {
            // REQ: API-003 (ADR-029) — as for the sign-in form: the username and the address.
            let ukey = format!("u:{}", username.to_lowercase());
            let akey = remote.map(|ip| format!("a:{ip}"));
            let locked = self
                .locked(&ukey, now)
                .max(akey.as_deref().and_then(|k| self.locked(k, now)));
            if let Some(wait) = locked {
                return Err(Problem::new(
                    Code::RateLimited,
                    format!("too many failed sign-ins; try again in {wait} s"),
                ));
            }
            let u = self.state.user_by_name(username).map_err(db)?;
            let ok = {
                let _slot = self.password_check()?;
                match &u {
                    Some(u) if !u.disabled => crypto::verify_password(password, &u.password_hash),
                    _ => {
                        crypto::dummy_verify(password);
                        false
                    }
                }
            };
            let Some(u) = u.filter(|_| ok) else {
                self.fail(&ukey, now);
                if let Some(k) = &akey {
                    self.fail(k, now);
                }
                return Err(Problem::new(
                    Code::Unauthorized,
                    "wrong username or password",
                ));
            };
            self.succeed(&ukey);
            if let Some(k) = &akey {
                self.succeed(k);
            }
            let mut c = self
                .basic_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if c.len() > 1000 {
                c.retain(|_, (_, exp)| *exp > now);
            }
            c.insert(key, (u.id, now + BASIC_CACHE_SECS));
            u
        };
        if !user.allow_basic_api {
            return Err(
                Problem::new(Code::Forbidden, "HTTP Basic is off for this user")
                    .hint("An admin can turn on allowBasicApi for the user, or use an API token."),
            );
        }
        if user.totp_enabled {
            return Err(Problem::new(
                Code::Forbidden,
                "users with two-factor sign-in can't use HTTP Basic",
            )
            .hint("Use an API token instead."));
        }
        Ok(Principal {
            user_id: user.id,
            role: Role::parse(&user.role).unwrap_or(Role::Viewer),
            username: user.username,
            via: Via::Basic,
            agent: None,
            display: None,
        })
    }

    /// The audit actor for a request (token actors name the token and its owner).
    pub fn actor(&self, p: &Principal, remote: IpAddr, reason: Option<String>) -> Actor {
        let (name, kind) = match (&p.via, &p.agent) {
            // REQ: AGT-005 — `agent:<token> (owner: <user>)`, and the agent software.
            (_, Some(g)) => {
                let via = g
                    .client
                    .as_deref()
                    .map(|c| format!(" via {c}"))
                    .unwrap_or_default();
                (
                    format!("agent:{} (owner: {}){via}", g.token_name, p.username),
                    "agent",
                )
            }
            (Via::Session { .. }, None) => (p.username.clone(), "session"),
            (Via::Basic, None) => (p.username.clone(), "basic"),
            (Via::Token { id }, None) => {
                let token = self
                    .state
                    .token(id)
                    .ok()
                    .flatten()
                    .map_or_else(|| id.clone(), |t| t.name);
                (format!("token:{token} (owner: {})", p.username), "token")
            }
        };
        Actor {
            name,
            kind,
            remote: Some(remote.to_string()),
            reason,
        }
    }

    /// REQ: API-006 (review 06 q2) — whether changes may proceed: yes, unless an audit write
    /// failed since the last good one. Then this first records the gap (`audit.gap`, with
    /// the error and how many changes went unrecorded); if even that can't be written, the
    /// change is refused (503) until the log can be written again. At most one change
    /// goes unrecorded, and the log says so. Blocking.
    pub fn audit_ready(&self) -> Result<(), Problem> {
        let pending = self
            .audit_gap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some((missed, error)) = pending else {
            return Ok(());
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let detail = serde_json::json!({ "unrecorded": missed, "error": error }).to_string();
        let gap = NewAudit {
            ts: now,
            actor: "system",
            actor_kind: "system",
            remote: None,
            action: "audit.gap",
            target: "audit",
            detail: &detail,
            reason: None,
        };
        match self.state.audit_append(&gap) {
            Ok(_) => {
                *self
                    .audit_gap
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
                Ok(())
            }
            Err(e) => Err(Problem::unavailable(format!(
                "the audit log can't be written ({e}): changes are refused until it can"
            ))
            .hint("Check the data directory's disk space and permissions; DNS keeps answering.")),
        }
    }

    /// Appends to the audit log (REQ: API-006). The change has already happened, so a
    /// failure here is logged, and the next change is held until the gap is on record
    /// ([`Self::audit_ready`]). Blocking.
    pub fn record(&self, who: &Actor, action: &str, target: &str, detail: &serde_json::Value) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // REQ: API-002, FLT-004 (ADR-261) — what an upstream, a list or a forwarded domain was before
        // and after, and the address of a pre-save check, are stored without the credentials in
        // them, whichever route made the entry.
        let mut detail = detail.clone();
        let target = crate::secret_fields::hide_audit(action, target, &mut detail);
        let detail = detail.to_string();
        let target = target.as_str();
        let entry = NewAudit {
            ts: now,
            actor: &who.name,
            actor_kind: who.kind,
            remote: who.remote.as_deref(),
            action,
            target,
            detail: &detail,
            reason: who.reason.as_deref(),
        };
        if let Err(e) = self.state.audit_append(&entry) {
            tracing::error!(action, target, "audit log write failed: {e}");
            let mut gap = self
                .audit_gap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let missed = gap.as_ref().map_or(0, |(n, _)| *n) + 1;
            *gap = Some((missed, e.to_string()));
        }
    }

    /// Drops cached Basic results for a user (password, role, or status changed).
    pub fn forget_basic(&self, user_id: i64) {
        self.basic_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, (id, _)| *id != user_id);
    }
}

#[cfg(test)]
mod tests;
