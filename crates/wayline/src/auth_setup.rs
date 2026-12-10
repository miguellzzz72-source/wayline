//! Sign-in plumbing for the server and CLI (REQ: API-003, `spec/08` §6): opens
//! `<data_dir>/state.db`, creates the bootstrap admin from deployment secrets, keeps the
//! first-run setup token in `<data_dir>/setup-token`, and ends stale sessions.

use std::io::{self, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use wayline_api::auth::{
    Auth, Role, Settings, covers_whole_networks, crypto, includes_loopback, is_loopback_network,
    loopback_is_trusted_proxy,
};
use wayline_config::{Cidr, Config, OidcConfig, UserRole};
use wayline_store::state::State;
use tracing::{error, info, warn};

const SETUP_TOKEN_FILE: &str = "setup-token";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn data_dir(cfg: &Config) -> PathBuf {
    PathBuf::from(cfg.node.data_dir.as_str())
}

fn settings(cfg: &Config) -> Settings {
    let a = &cfg.auth;
    Settings {
        session_ttl_secs: u64::from(a.session_ttl_hours) * 3600,
        session_idle_secs: u64::from(a.session_idle_hours) * 3600,
        allow_insecure_basic: a.allow_insecure_basic,
        totp_required_roles: a.totp_required_roles.iter().map(|r| role(*r)).collect(),
        setup_token_file: Some(data_dir(cfg).join(SETUP_TOKEN_FILE)),
        disable_local_login: a.oidc.disable_local_login,
        admin_networks: a
            .oidc
            .allowed_admin_networks
            .iter()
            .map(|c| (c.addr, c.prefix))
            .collect(),
        trusted_proxies: cfg
            .api
            .trusted_proxies
            .iter()
            .map(|c| (c.addr, c.prefix))
            .collect(),
        oidc_auto_start: a.oidc.auto_start,
    }
}

/// REQ: API-004 (issue #63) — what start-up says when `disable_local_login` is on, and how loudly.
/// A list that covers whole networks (the default does: private networks and loopback) leaves
/// password sign-in open to every admin there, and the form is still shown: that is a warning,
/// because the flag's name says otherwise. A list of this machine and single hosts (`/32`,
/// `/128`: the machines you manage from, as the guide recommends) is information. A list that
/// names this machine gets a pointer to `trusted_proxies` unless loopback is already a trusted
/// proxy (a proxy on this host makes every browser look like loopback). An empty list means
/// nobody can use a password: a warning. Returns whether it is a warning, and the line.
///
/// REQ: API-004 (ADR-175) — "covers whole networks", "names this machine" and "loopback is a
/// trusted proxy" are `wayline_api::auth::{covers_whole_networks, includes_loopback,
/// loopback_is_trusted_proxy}`, the rules the Settings note (`GET /users`, `passwordLogin`) is
/// built from too, so the log line and the page can't disagree.
fn break_glass_notice(networks: &[Cidr], trusted_proxies: &[Cidr]) -> (bool, String) {
    if networks.is_empty() {
        return (
            true,
            "disable_local_login is on and allowed_admin_networks is empty, so password sign-in is off for everyone: if the sign-in provider is down, nobody can sign in with a password".to_owned(),
        );
    }
    let list = networks
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let pairs: Vec<(IpAddr, u8)> = networks.iter().map(|n| (n.addr, n.prefix)).collect();
    if !covers_whole_networks(&pairs) {
        let proxies: Vec<(IpAddr, u8)> =
            trusted_proxies.iter().map(|n| (n.addr, n.prefix)).collect();
        let proxy = if includes_loopback(&pairs) && !loopback_is_trusted_proxy(&proxies) {
            "; if a reverse proxy on this machine serves the UI, list it in [api] trusted_proxies (127.0.0.1/32): otherwise every browser it serves looks like loopback and may use a password"
        } else {
            ""
        };
        let only = if pairs.iter().all(|(n, p)| is_loopback_network(*n, *p)) {
            "loopback".to_owned()
        } else {
            let n = pairs.len();
            format!("{n} host{}", if n == 1 { "" } else { "s" })
        };
        return (
            false,
            format!(
                "disable_local_login is on: password sign-in is restricted to {only} ({list}){proxy}"
            ),
        );
    }
    let which = if networks == OidcConfig::default().allowed_admin_networks {
        "the default allowed_admin_networks"
    } else {
        "allowed_admin_networks"
    };
    (
        true,
        format!(
            "disable_local_login is on, but password sign-in is still open to admins from {list} ({which}), and the sign-in form is still shown there: narrow allowed_admin_networks to the machines you manage from (one address each, such as 192.168.1.10/32), or set it to [] to turn password sign-in off"
        ),
    )
}

/// REQ: API-004 (issue #63) — says the break-glass state at start-up, whether or not a provider
/// could be set up (that is exactly when it matters). A resolver pod of a Helm cluster has no way
/// to sign in (its API has no Service port), so it only gets information.
fn log_break_glass(cfg: &Config) {
    let o = &cfg.auth.oidc;
    if !o.disable_local_login {
        return;
    }
    let (is_warning, line) =
        break_glass_notice(&o.allowed_admin_networks, &cfg.api.trusted_proxies);
    if is_warning && !cfg.cluster.ephemeral {
        warn!("{line}");
    } else {
        info!("{line}");
    }
    // REQ: API-004 (issue #193, ADR-263) — and who `auto_start` reaches, the same way (a pod only informs).
    if let Some((is_warning, line)) = auto_start_notice(o) {
        if is_warning && !cfg.cluster.ephemeral {
            warn!("{line}");
        } else {
            info!("{line}");
        }
    }
}

/// REQ: API-004 (issue #193, ADR-263) — what start-up says about `auto_start` when it takes effect (one
/// provider, the password form restricted; `wayline config check` says why it has none otherwise):
/// who is sent to the provider without a click, and, as a warning, that a list covering whole
/// networks keeps the page with the button for everyone on them (the lesson of issue #63, said up
/// front). Returns whether it is a warning, and the line.
fn auto_start_notice(o: &OidcConfig) -> Option<(bool, String)> {
    let [p] = o.provider.as_slice() else {
        return None;
    };
    if !o.auto_start || !o.disable_local_login {
        return None;
    }
    let name = if p.name.is_empty() {
        p.id.as_str()
    } else {
        p.name.as_str()
    };
    let networks = &o.allowed_admin_networks;
    if networks.is_empty() {
        return Some((
            false,
            format!(
                "auto_start is on: a visitor who is not signed in is sent to {name} without a click"
            ),
        ));
    }
    let list = networks
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let pairs: Vec<(IpAddr, u8)> = networks.iter().map(|n| (n.addr, n.prefix)).collect();
    if covers_whole_networks(&pairs) {
        return Some((
            true,
            format!(
                "auto_start is on, but the password form is still shown to everyone in {list}, so a visitor there gets the sign-in page with the button, not the redirect: narrow allowed_admin_networks to the machines you manage from (one address each, such as 192.168.1.10/32), or set it to [] to turn password sign-in off"
            ),
        ));
    }
    Some((
        false,
        format!(
            "auto_start is on: a visitor who is not signed in is sent to {name} without a click, except from {list}, where the password form is still offered"
        ),
    ))
}

fn role(r: UserRole) -> Role {
    match r {
        UserRole::Viewer => Role::Viewer,
        UserRole::Operator => Role::Operator,
        UserRole::Admin => Role::Admin,
    }
}

/// REQ: API-004 — OIDC providers from `[auth.oidc]`, reaching them with the same HTTPS client
/// as list downloads (system resolver, Mozilla roots, no redirects, 1 MiB, 15 s).
fn oidc(cfg: &Config) -> io::Result<Option<wayline_api::auth::oidc::Oidc>> {
    use wayline_api::auth::oidc::{Fetch, Oidc, OidcSettings, ProviderSettings};
    let o = &cfg.auth.oidc;
    if o.provider.is_empty() {
        return Ok(None);
    }
    let mut providers = Vec::new();
    for p in &o.provider {
        let client_secret = match (&p.client_secret, &p.client_secret_file) {
            (Some(s), _) => Some(s.to_string()),
            (None, Some(f)) => Some(
                std::fs::read_to_string(f.as_str())
                    .map_err(|e| io::Error::other(format!("{}: {e}", f.as_str())))?
                    .trim()
                    .to_owned(),
            ),
            (None, None) => None,
        };
        providers.push(ProviderSettings {
            id: p.id.to_string(),
            name: if p.name.is_empty() {
                p.id.to_string()
            } else {
                p.name.to_string()
            },
            issuer: p.issuer.to_string(),
            client_id: p.client_id.to_string(),
            client_secret,
            scopes: p.scopes.iter().map(ToString::to_string).collect(),
            username_claim: p.username_claim.to_string(),
            groups_claim: p.groups_claim.to_string(),
            roles: p
                .role
                .iter()
                .map(|r| (r.group.to_string(), role(r.role)))
                .collect(),
            default_role: p.default_role.map(role),
            require_verified_email: p.require_verified_email,
        });
    }
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .map_err(io::Error::other)?;
    let fetch: Fetch = Arc::new(move |req| {
        let client = client.clone();
        Box::pin(async move {
            match tokio::time::timeout(Duration::from_secs(15), client.request(req, 1 << 20)).await
            {
                Ok(Ok(r)) => Ok(r),
                Ok(Err(e)) => Err(e.message),
                Err(_) => Err("timed out".to_owned()),
            }
        })
    });
    info!(providers = providers.len(), "OIDC sign-in enabled");
    // REQ: AGT-008 (T7.4) — MCP clients sign in through one provider.
    let mcp = (!o.mcp_provider.is_empty()).then(|| wayline_api::auth::oidc::McpOAuth {
        provider: o.mcp_provider.to_string(),
        audience: if o.mcp_audience.is_empty() {
            format!("{}/mcp", o.public_url.as_str().trim_end_matches('/'))
        } else {
            o.mcp_audience.to_string()
        },
    });
    Ok(Some(Oidc::new(
        OidcSettings {
            public_url: o.public_url.to_string(),
            providers,
            mcp,
        },
        fetch,
    )))
}

fn open_state(cfg: &Config) -> io::Result<State> {
    let dir = data_dir(cfg);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("state.db");
    State::open(&path).map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
}

/// Writes `token` readable by the owner only.
fn write_secret(path: &Path, token: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(token.as_bytes())?;
    f.write_all(b"\n")
}

/// REQ: API-002, AGT-003 (ADR-181) — where this node's request key is (`Auth::request_digest`):
/// in the data directory's `secrets/` folder, so it is neither in state.db nor in a backup.
const REQUEST_KEY_FILE: &str = "secrets/.request-key";

/// This node's request key: read from `<data_dir>/secrets/.request-key` (64 hex digits), or
/// made there on the first start (random, readable by this user only, the folder by this user
/// only). A file that isn't a key is an error: it is left as it is. Review round 2 (security
/// N6): the key appears whole or not at all: it is written to a temporary file of a random
/// name (created exclusively, synced), linked into place without replacing a key that is there
/// already, and the folder synced; a start racing another reads the one that won.
fn request_key(dir: &Path) -> io::Result<[u8; 32]> {
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let file = dir.join(REQUEST_KEY_FILE);
    let parse = |t: &str| -> Option<[u8; 32]> {
        let t = t.trim();
        let mut k = [0u8; 32];
        if t.len() != 64 {
            return None;
        }
        for (i, b) in k.iter_mut().enumerate() {
            *b = u8::from_str_radix(t.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(k)
    };
    let read = |file: &Path| -> io::Result<[u8; 32]> {
        let t = std::fs::read_to_string(file)?;
        parse(&t).ok_or_else(|| {
            io::Error::other(format!(
                "{}: not a request key (64 hex digits); remove it and restart to make a new one",
                file.display()
            ))
        })
    };
    match read(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        other => return other,
    }
    if let Some(parent) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let mut key = [0u8; 32];
    let mut tag = [0u8; 8];
    let random = aws_lc_rs::rand::SystemRandom::new();
    aws_lc_rs::rand::SecureRandom::fill(&random, &mut key)
        .and_then(|()| aws_lc_rs::rand::SecureRandom::fill(&random, &mut tag))
        .map_err(|_| io::Error::other("the system's random source failed"))?;
    let tmp = file.with_file_name(format!(".request-key.{}.tmp", crypto::hex(&tag)));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let wrote = f
        .write_all(crypto::hex(&key).as_bytes())
        .and_then(|()| f.sync_all());
    drop(f);
    // `link` never replaces a file that is there: a start that lost the race reads the winner's.
    // A crash between the link and the removal below leaves the temporary name as a second name
    // for the key in use (the folder is 0700); the sweep removes it once it is ten minutes old.
    let placed = wrote.and_then(|()| std::fs::hard_link(&tmp, &file));
    let _ = std::fs::remove_file(&tmp);
    match placed {
        Ok(()) => {
            if let Some(parent) = file.parent() {
                std::fs::File::open(parent)?.sync_all()?;
            }
            Ok(key)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read(&file),
        Err(e) => Err(e),
    }
}

/// Opens the auth service for the server. Blocking (Argon2 for a bootstrap password).
pub(crate) fn open(cfg: &Config) -> io::Result<Arc<Auth>> {
    let auth = Arc::new(Auth::new(Arc::new(open_state(cfg)?), settings(cfg)));
    match request_key(&data_dir(cfg)) {
        Ok(k) => auth.set_request_key(k),
        Err(e) => warn!(
            "the request key couldn't be read or made ({e}): a router change with a pasted key, retried with its Idempotency-Key after a restart, is refused rather than replayed"
        ),
    }
    // REQ: API-004 (issue #63) — before the providers, so it is said even when they fail.
    log_break_glass(cfg);
    // A broken provider setup (say, a missing secret file) changes nothing about password
    // sign-in: with `disable_local_login` on, the break-glass networks still decide who may use
    // one (`settings` above already applied them).
    match oidc(cfg) {
        Ok(Some(o)) => auth.set_oidc(o),
        Ok(None) => {}
        // REQ: CLU-009 (ADR-120) — a Helm resolver pod has the chart's whole configuration but
        // not its secrets, by design: nobody signs in there (its API has no Service port), so
        // a missing secret isn't an error on it (2026-10-14 review: an error per pod start).
        Err(e) if cfg.cluster.ephemeral => {
            info!("OIDC sign-in isn't set up on this resolver pod (people sign in elsewhere): {e}");
        }
        Err(e) => error!("OIDC sign-in disabled: {e}"),
    }
    bootstrap_from_env(&auth);
    let setup = auth
        .setup_required()
        .map_err(|p| io::Error::other(p.detail))?;
    // REQ: API-003, CLU-003 (review 06 q1) — a cluster member that isn't the primary takes its
    // users from the primary (T9.1) and refuses identity changes, so it has no setup to do
    // (resolver pods used to log a working setup token each).
    let member_not_primary = wayline_cluster::node::Identity::load(&data_dir(cfg))
        .ok()
        .flatten()
        .is_some_and(|id| !id.is_primary());
    if setup && member_not_primary {
        info!("no users yet: they come from the cluster's primary once this node syncs");
    } else if setup {
        // Reuse a token from an earlier start so the one already copied keeps working.
        let file = data_dir(cfg).join(SETUP_TOKEN_FILE);
        let token = std::fs::read_to_string(&file)
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| t.len() >= 32)
            .unwrap_or_else(crypto::random_secret);
        if let Err(e) = write_secret(&file, &token) {
            warn!(file = %file.display(), "could not save the setup token: {e}");
        }
        auth.set_setup_token(token.clone());
        // REQ: API-003 (review 06 q1) — the token itself stays out of the log: on Kubernetes
        // logs go wherever the cluster's collector sends them.
        warn!(
            file = %file.display(),
            "no users yet: create the first admin in the web UI with the setup token; `wayline auth setup-token` prints it (or read the file)"
        );
    }
    Ok(auth)
}

/// `WAYLINE_BOOTSTRAP_ADMIN_USER` + `..._PASSWORD` or `..._PASSWORD_HASH`: the first admin
/// from a Kubernetes Secret. Ignored once any user exists.
fn bootstrap_from_env(auth: &Auth) {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let Some(user) = var("WAYLINE_BOOTSTRAP_ADMIN_USER") else {
        return;
    };
    let password = var("WAYLINE_BOOTSTRAP_ADMIN_PASSWORD");
    let hash = var("WAYLINE_BOOTSTRAP_ADMIN_PASSWORD_HASH");
    match auth.bootstrap_admin(user.trim(), password.as_deref(), hash.as_deref(), now()) {
        Ok(Some(u)) => info!(user = %u.username, "created the bootstrap admin"),
        Ok(None) => {}
        Err(p) => error!("bootstrap admin `{user}` not created: {}", p.detail),
    }
}

/// Removes audit entries older than `days`, and records the trim with its checkpoint.
fn trim_audit(auth: &Auth, days: u32) {
    let before = now().saturating_sub(u64::from(days) * 86_400);
    match auth.state().audit_trim(before) {
        Ok((0, _)) => {}
        Ok((removed, checkpoint)) => {
            let (seq, hash) = checkpoint.unwrap_or_default();
            let hex = crypto::hex(&hash);
            auth.record(
                &wayline_api::auth::Actor::system("audit retention"),
                "audit.trim",
                "audit",
                &serde_json::json!({ "removed": removed, "days": days, "checkpointSeq": seq, "checkpointHash": hex }),
            );
            info!(removed, days, "audit log: removed entries past retention");
        }
        Err(e) => warn!("audit log retention: {e}"),
    }
}

/// Ends expired and idle sessions every hour.
pub(crate) fn spawn_purge(auth: Arc<Auth>, audit_days: u32) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tick.tick().await;
            let a = Arc::clone(&auth);
            if let Ok(Err(p)) = tokio::task::spawn_blocking(move || a.purge_sessions(now())).await {
                warn!("purging sessions: {}", p.detail);
            }
            // REQ: API-006 (review 06 q2) — audit retention.
            if audit_days > 0 {
                let a = Arc::clone(&auth);
                let _ = tokio::task::spawn_blocking(move || trim_audit(&a, audit_days)).await;
            }
        }
    })
}

/// `wayline auth setup-token`: prints the first-run token, or says setup is done.
pub(crate) fn print_setup_token(cfg: &Config) -> io::Result<bool> {
    let state = open_state(cfg)?;
    if state
        .user_count()
        .map_err(|e| io::Error::other(e.to_string()))?
        > 0
    {
        eprintln!("setup is done: sign in with an admin account");
        return Ok(false);
    }
    let file = data_dir(cfg).join(SETUP_TOKEN_FILE);
    match std::fs::read_to_string(&file) {
        Ok(t) => {
            writeln!(io::stdout().lock(), "{}", t.trim())?;
            Ok(true)
        }
        Err(e) => {
            eprintln!(
                "no setup token yet ({}: {e}); start the server first",
                file.display()
            );
            Ok(false)
        }
    }
}

/// `wayline audit verify`: checks the hash chain (REQ: API-006). `Ok(false)` if broken.
pub(crate) fn verify_audit(cfg: &Config) -> io::Result<bool> {
    let v = open_state(cfg)?
        .audit_verify()
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = io::stdout().lock();
    match v.first_bad {
        None => writeln!(
            out,
            "ok: {} entries, head {}",
            v.entries,
            crypto::hex(&v.head)
        )?,
        Some(seq) => writeln!(
            out,
            "BROKEN at entry {seq} of {}: the audit log was changed outside Wayline",
            v.entries
        )?,
    }
    Ok(v.first_bad.is_none())
}

/// `wayline audit list`: newest first.
pub(crate) fn list_audit(cfg: &Config, limit: usize, action: Option<&str>) -> io::Result<bool> {
    let rows = open_state(cfg)?
        .audit_page(None, limit, action, None)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = io::stdout().lock();
    for e in rows {
        let when = wayline_api::time::format_us(e.ts.saturating_mul(1_000_000));
        let reason = e
            .reason
            .map(|r| format!("  reason: {r}"))
            .unwrap_or_default();
        // REQ: API-002, FLT-004 (ADR-261) — an entry's credentials are left out here as in the API
        // (the output is pasted into bug reports).
        let (target, detail) = match serde_json::from_str::<serde_json::Value>(&e.detail) {
            Ok(mut d) => {
                let t = wayline_api::secret_fields::hide_audit(&e.action, &e.target, &mut d);
                (t, d.to_string())
            }
            Err(_) => (e.target.clone(), e.detail.clone()),
        };
        writeln!(
            out,
            "{:>6}  {when}  {} ({})  {}  {target}  {detail}{reason}",
            e.seq, e.actor, e.actor_kind, e.action
        )?;
    }
    Ok(true)
}
/// `wayline auth hash-password`: reads a password from stdin, prints an Argon2id PHC hash
/// for `WAYLINE_BOOTSTRAP_ADMIN_PASSWORD_HASH`.
pub(crate) fn hash_password() -> io::Result<bool> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let pw = line.trim_end_matches(['\r', '\n']);
    if let Err(p) = wayline_api::auth::valid_password(pw) {
        eprintln!("error: {}", p.detail);
        return Ok(false);
    }
    match crypto::hash_password(pw) {
        Ok(h) => {
            writeln!(io::stdout().lock(), "{h}")?;
            Ok(true)
        }
        Err(e) => {
            eprintln!("error: {e}");
            Ok(false)
        }
    }
}

#[cfg(test)]
#[path = "auth_setup_tests.rs"]
mod tests;
