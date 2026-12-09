//! `OpenID Connect` sign-in (REQ: API-004, `spec/08` §6, ADR-034): Authorization Code + PKCE
//! with discovery, ID-token validation (signature against the provider's JWKS, issuer,
//! audience, expiry, nonce) by `openidconnect`, group/role claims mapped to roles, users
//! created on first sign-in, and RP-initiated sign-out. Sessions are local after sign-in: the
//! provider is only contacted while signing in.
//!
//! The flow state (PKCE verifier, nonce, where to return) lives in memory for 10 minutes,
//! keyed by the `state` parameter and bound to the browser that started it by a short-lived
//! `SameSite=Lax` cookie (Strict cookies aren't sent on the provider's redirect back).

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openidconnect::core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, DiscoveryError, IssuerUrl, Nonce,
    PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope, TokenResponse,
};
use serde_json::Value;
use wayline_store::state::User;

use super::{Actor, Auth, Role, crypto};
use crate::problem::{Code, Problem};

/// What the binary supplies to reach providers (its HTTPS client; no redirects followed).
pub type Fetch = Arc<
    dyn Fn(
            axum::http::Request<Vec<u8>>,
        )
            -> Pin<Box<dyn Future<Output = Result<axum::http::Response<Vec<u8>>, String>> + Send>>
        + Send
        + Sync,
>;

/// How long a started sign-in may take, and how many may be in flight.
const FLOW_TTL: Duration = Duration::from_secs(600);
const MAX_FLOWS: usize = 1000;
/// REQ: API-004 (ADR-258) — how many sign-ins one client may have in flight. A person has one or
/// two (a second tab, a retry); 20 leaves room for several people behind one address (an office
/// NAT, a proxy that isn't listed in `[api] trusted_proxies`); it takes 50 clients to fill the
/// table. A loopback or unspecified address is not counted (see [`Oidc::start`]).
const MAX_FLOWS_PER_CLIENT: usize = 20;
/// Discovery (including the signing keys) is refreshed this often, or when a token's
/// signature doesn't verify (key rotation).
const DISCOVERY_TTL: Duration = Duration::from_secs(3600);
/// REQ: API-004, AGT-008 (ADR-258) — the least time between two fetches of a provider's discovery
/// document and key set, after a fetch that worked. A provider that rotates its keys publishes
/// the new key before it signs with it, so a token signed with a key this node hasn't seen
/// is refused until this long after the last fetch and checked against a fresh key set after it.
/// Within it, a refresh asked for is answered from what is held: 30 s is 3 requests per provider
/// per 30 s at most, however many tokens arrive.
pub const REFRESH_AFTER_SUCCESS: Duration = Duration::from_secs(30);
/// The same after a fetch that failed (the provider is down or answered something unusable) while a
/// document is held: a provider that is down is asked again once a minute, not once per request.
pub const REFRESH_AFTER_FAILURE: Duration = Duration::from_secs(60);
/// The same after a fetch that failed when nothing is held (a cold start with the provider down,
/// or one that came up after this node): shorter, since no sign-in works until it answers.
pub const REFRESH_AFTER_FAILURE_EMPTY: Duration = Duration::from_secs(10);
/// REQ: API-004 (ADR-258) — the longest one fetch of a provider (its three requests together) may
/// take. The fetch runs in a task that holds the provider's gate; this is what lets the gate go.
const FETCH_LIMIT: Duration = Duration::from_secs(60);
/// REQ: API-004 (ADR-258) — how long past [`DISCOVERY_TTL`] a held document is still served when
/// the provider can't be asked. After that the caller gets the error, as it would with nothing held.
const STALE_GRACE: Duration = Duration::from_hours(24);
/// A refused sign-in start is logged at most this often.
const REFUSAL_NOTE_EVERY: Duration = Duration::from_secs(60);
pub const FLOW_COOKIE: &str = "wayline_oidc";

/// One configured provider.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    pub id: String,
    pub name: String,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
    pub username_claim: String,
    pub groups_claim: String,
    /// (group, role), in config order.
    pub roles: Vec<(String, Role)>,
    pub default_role: Option<Role>,
    pub require_verified_email: bool,
}

/// `[auth.oidc]`.
#[derive(Debug, Clone, Default)]
pub struct OidcSettings {
    /// `https://dns.example.com` (no trailing slash).
    pub public_url: String,
    pub providers: Vec<ProviderSettings>,
    /// REQ: AGT-008 (T7.4) — MCP clients sign in through this provider.
    pub mcp: Option<McpOAuth>,
}

/// OAuth for MCP (REQ: AGT-008, T7.4): which provider issues access tokens, and for whom.
#[derive(Debug, Clone)]
pub struct McpOAuth {
    /// A provider's `id`.
    pub provider: String,
    /// The `aud` tokens must carry (the MCP endpoint's URL).
    pub audience: String,
}

#[derive(Debug)]
struct Discovered {
    metadata: CoreProviderMetadata,
    end_session: Option<String>,
    at: Instant,
}

/// When a provider was last fetched, and how that went (guarded by the provider's own async lock,
/// which is what lets one fetch run at a time).
#[derive(Debug, Default)]
struct Refresh {
    last: Option<Attempt>,
}

/// One fetch of a provider: when it ended (or, before it ends, began) and why it failed, if it did.
#[derive(Debug)]
struct Attempt {
    at: Instant,
    failure: Option<FetchFailure>,
}

/// Why a fetch of a provider failed. `class` is what a person is told: short, fixed, no address, no
/// URL, none of the provider's own text (the sign-in page shows it to whoever opens the page).
/// `cause` is the whole chain, for the log only.
#[derive(Debug, Clone)]
struct FetchFailure {
    class: &'static str,
    cause: String,
}

const CLASS_NO_ANSWER: &str = "the provider did not answer";
const CLASS_TOO_SLOW: &str = "the provider did not answer in time";
const CLASS_NOT_UNDERSTOOD: &str = "the provider's answer was not understood";
const CLASS_BAD_ISSUER: &str = "the issuer URL is not valid";
const CLASS_UNFINISHED: &str = "the fetch did not finish";

impl FetchFailure {
    fn unfinished(cause: impl Into<String>) -> Self {
        Self {
            class: CLASS_UNFINISHED,
            cause: cause.into(),
        }
    }
}

/// The time source (a test moves it by hand).
pub(crate) type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Debug)]
struct Flow {
    provider: String,
    verifier: String,
    nonce: String,
    return_to: String,
    browser: Vec<u8>,
    started: Instant,
    /// Who started it ([`client_key`]).
    client: IpAddr,
}

/// What counts as one client in the flow table: an address, and for IPv6 its /64 (one host has
/// many addresses in it).
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let mut prefix = [0_u8; 16];
            prefix[..8].copy_from_slice(&v6.octets()[..8]);
            IpAddr::V6(Ipv6Addr::from(prefix))
        }
    }
}

/// The OIDC service.
pub struct Oidc {
    settings: OidcSettings,
    fetch: Fetch,
    discovered: Arc<Mutex<HashMap<String, Arc<Discovered>>>>,
    /// One per provider: held while the provider is fetched, so there is one fetch at a time.
    refresh: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Refresh>>>>,
    flows: Mutex<HashMap<String, Flow>>,
    /// When a refused start was last logged ([`REFUSAL_NOTE_EVERY`]).
    refusal_noted: Mutex<Option<Instant>>,
    /// The longest one fetch of a provider may take ([`FETCH_LIMIT`]; a test shortens it).
    fetch_limit: Duration,
    now: Clock,
}

impl std::fmt::Debug for Oidc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Oidc")
            .field("providers", &self.settings.providers.len())
            .finish_non_exhaustive()
    }
}

/// A started sign-in: send the browser to `redirect`, and set `browser` as the flow cookie.
#[derive(Debug)]
pub struct Started {
    pub redirect: String,
    pub browser: String,
}

/// Who the provider says signed in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub subject: String,
    pub username: String,
    pub email_verified: Option<bool>,
    pub groups: Vec<String>,
}

#[derive(Debug)]
struct HttpFailure(String);

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpFailure {}

/// The binary's fetch function as an `openidconnect` HTTP client (a concrete type, so the
/// futures are `Send` for any lifetime, which axum handlers need).
struct Client(Fetch);

type ClientFuture<'c> =
    Pin<Box<dyn Future<Output = Result<axum::http::Response<Vec<u8>>, HttpFailure>> + Send + 'c>>;

impl<'c> openidconnect::AsyncHttpClient<'c> for Client {
    type Error = HttpFailure;
    type Future = ClientFuture<'c>;

    fn call(&'c self, request: axum::http::Request<Vec<u8>>) -> Self::Future {
        let fetch = Arc::clone(&self.0);
        Box::pin(async move { fetch(request).await.map_err(HttpFailure) })
    }
}

fn provider_down(id: &str, e: impl std::fmt::Display) -> Problem {
    Problem::unavailable(format!("can't reach the `{id}` sign-in provider: {e}"))
        .hint("Check the issuer URL and that this server can reach it; sign in locally meanwhile if allowed.")
}

/// One fetch of a provider, in a task of its own (see [`Oidc::discover`]): records the start in the
/// gate it holds, asks the provider for at most `limit`, and records the outcome. The gate goes
/// when this returns, on any path (a panic included).
async fn run_fetch(
    mut gate: tokio::sync::OwnedMutexGuard<Refresh>,
    fetch: Fetch,
    now: Clock,
    discovered: Arc<Mutex<HashMap<String, Arc<Discovered>>>>,
    settings: ProviderSettings,
    limit: Duration,
    wait_after_failure: Duration,
) -> Result<Arc<Discovered>, FetchFailure> {
    // The window starts now; the outcome replaces it when the fetch ends.
    gate.last = Some(Attempt {
        at: now(),
        failure: Some(FetchFailure::unfinished("the fetch did not finish")),
    });
    // REQ: API-004 (ADR-258) — the gate is held until the fetch ends: it ends at the limit.
    let outcome = match tokio::time::timeout(limit, fetch_provider(&fetch, &now, &settings)).await {
        Ok(done) => done,
        Err(_) => Err(FetchFailure {
            class: CLASS_TOO_SLOW,
            cause: format!("timed out after {limit:?}"),
        }),
    };
    match outcome {
        Ok(d) => {
            let d = Arc::new(d);
            discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(settings.id, Arc::clone(&d));
            gate.last = Some(Attempt {
                at: now(),
                failure: None,
            });
            Ok(d)
        }
        Err(f) => {
            tracing::warn!("{}", failure_note(&settings.id, &f, wait_after_failure));
            gate.last = Some(Attempt {
                at: now(),
                failure: Some(f.clone()),
            });
            Err(f)
        }
    }
}

/// What a person is told when the provider can't be asked: the class of the failure, when the last
/// try was and when the next is (about 130 characters; the cause is in the log).
fn provider_unreachable(id: &str, class: &str, age: Duration, window: Duration) -> Problem {
    provider_down(
        id,
        format!(
            "{class} (last tried {} s ago); trying again in {} s",
            age.as_secs(),
            window.saturating_sub(age).as_secs().max(1)
        ),
    )
}

/// The log line of a failed fetch: the whole cause, once per try.
fn failure_note(id: &str, f: &FetchFailure, wait: Duration) -> String {
    format!(
        "couldn't fetch the discovery document and keys of sign-in provider `{id}` ({}): {}; \
         it is asked again in {} s at the earliest",
        f.class,
        f.cause,
        wait.as_secs()
    )
}

/// A `returnTo` that stays inside the UI (no open redirects).
pub fn safe_return(r: Option<&str>) -> String {
    match r {
        Some(r) if r.starts_with("/#/") && !r.contains("//") && !r.contains('\\') => r.to_owned(),
        _ => "/#/".to_owned(),
    }
}

/// The error and what caused it, one after the other (the library's own text for a failed request is
/// only "Request failed").
fn with_causes(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut next = e.source();
    while let Some(cause) = next {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        next = cause.source();
    }
    out
}

/// Asks the provider (3 requests); the failure says what to tell a person and what to log.
async fn fetch_provider(
    fetch: &Fetch,
    now: &Clock,
    p: &ProviderSettings,
) -> Result<Discovered, FetchFailure> {
    let http = Client(Arc::clone(fetch));
    let issuer = IssuerUrl::new(p.issuer.clone()).map_err(|e| FetchFailure {
        class: CLASS_BAD_ISSUER,
        cause: e.to_string(),
    })?;
    let metadata = CoreProviderMetadata::discover_async(issuer, &http)
        .await
        .map_err(|e| FetchFailure {
            class: match &e {
                DiscoveryError::Request(_) => CLASS_NO_ANSWER,
                DiscoveryError::UrlParse(_) => CLASS_BAD_ISSUER,
                _ => CLASS_NOT_UNDERSTOOD,
            },
            cause: with_causes(&e),
        })?;
    // `end_session_endpoint` (RP-initiated logout) isn't in the core metadata type.
    let doc_url = format!(
        "{}/.well-known/openid-configuration",
        p.issuer.trim_end_matches('/')
    );
    let end_session = match axum::http::Request::get(&doc_url).body(Vec::new()) {
        Ok(req) => fetch(req)
            .await
            .ok()
            .and_then(|r| serde_json::from_slice::<Value>(r.body()).ok())
            .and_then(|v| v.get("end_session_endpoint")?.as_str().map(str::to_owned)),
        Err(_) => None,
    };
    Ok(Discovered {
        metadata,
        end_session,
        at: now(),
    })
}

impl Oidc {
    pub fn new(settings: OidcSettings, fetch: Fetch) -> Self {
        Self::with_clock(settings, fetch, Arc::new(Instant::now))
    }

    pub(crate) fn with_clock(settings: OidcSettings, fetch: Fetch, now: Clock) -> Self {
        Self {
            settings,
            fetch,
            discovered: Arc::default(),
            refresh: Mutex::new(HashMap::new()),
            flows: Mutex::new(HashMap::new()),
            refusal_noted: Mutex::new(None),
            fetch_limit: FETCH_LIMIT,
            now,
        }
    }

    /// The same service with another limit for one fetch of a provider (a test).
    #[cfg(test)]
    pub(crate) fn with_fetch_limit(mut self, limit: Duration) -> Self {
        self.fetch_limit = limit;
        self
    }

    /// `(id, name)` of each provider, for sign-in buttons.
    pub fn providers(&self) -> Vec<(String, String)> {
        self.settings
            .providers
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect()
    }

    fn provider(&self, id: &str) -> Result<&ProviderSettings, Problem> {
        self.settings
            .providers
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| Problem::not_found(format!("no sign-in provider `{id}`")))
    }

    fn redirect_uri(&self, id: &str) -> String {
        format!(
            "{}/api/v1/auth/oidc/{id}/callback",
            self.settings.public_url.trim_end_matches('/')
        )
    }

    /// The provider's discovery document and key set. Held for [`DISCOVERY_TTL`]; `fresh` asks for
    /// them again now (a token's signature didn't verify: maybe the keys rotated).
    ///
    /// REQ: API-004, AGT-008 (ADR-258) — every fetch goes through one gate per provider: one at a
    /// time, and not within [`REFRESH_AFTER_SUCCESS`] of one that worked, [`REFRESH_AFTER_FAILURE`]
    /// of one that failed with a document held, or [`REFRESH_AFTER_FAILURE_EMPTY`] of one that
    /// failed with none. Inside the window the caller gets what is held (even past its age: a
    /// provider that is down doesn't end sign-ins that need no new keys, until [`STALE_GRACE`]
    /// past its hour), or, with nothing held, the class of the last failure. The fetch runs in a task of its own that records its
    /// outcome in the gate, so a caller that goes away (its connection closed) doesn't leave the
    /// provider without a window.
    async fn discover(
        &self,
        p: &ProviderSettings,
        fresh: bool,
    ) -> Result<Arc<Discovered>, Problem> {
        // What is held and may still be served: past an hour and `STALE_GRACE` it is not.
        let held = |this: &Self| {
            this.discovered
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&p.id)
                .filter(|d| {
                    (this.now)().saturating_duration_since(d.at) < DISCOVERY_TTL + STALE_GRACE
                })
                .cloned()
        };
        if !fresh
            && let Some(d) =
                held(self).filter(|d| (self.now)().saturating_duration_since(d.at) < DISCOVERY_TTL)
        {
            return Ok(d);
        }
        let gate = Arc::clone(
            self.refresh
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(p.id.clone())
                .or_default(),
        );
        let gate = gate.lock_owned().await;
        // Someone ahead of us may have just fetched.
        if let Some(last) = &gate.last {
            let doc = held(self);
            let window = match (&last.failure, &doc) {
                (None, _) => REFRESH_AFTER_SUCCESS,
                (Some(_), Some(_)) => REFRESH_AFTER_FAILURE,
                (Some(_), None) => REFRESH_AFTER_FAILURE_EMPTY,
            };
            let age = (self.now)().saturating_duration_since(last.at);
            if age < window {
                return match (doc, &last.failure) {
                    (Some(d), _) => Ok(d),
                    (None, why) => Err(provider_unreachable(
                        &p.id,
                        why.as_ref().map_or(CLASS_NO_ANSWER, |f| f.class),
                        age,
                        window,
                    )),
                };
            }
        }
        // The wait that follows a failure of this fetch (the gate is ours, so what is held holds).
        let wait_after_failure = if held(self).is_some() {
            REFRESH_AFTER_FAILURE
        } else {
            REFRESH_AFTER_FAILURE_EMPTY
        };
        let (fetch, now, discovered, settings, limit) = (
            Arc::clone(&self.fetch),
            Arc::clone(&self.now),
            Arc::clone(&self.discovered),
            p.clone(),
            self.fetch_limit,
        );
        let task = tokio::spawn(run_fetch(
            gate,
            fetch,
            now,
            discovered,
            settings,
            limit,
            wait_after_failure,
        ));
        let failed = match task.await {
            Ok(Ok(d)) => return Ok(d),
            Ok(Err(f)) => f,
            Err(e) => {
                // The task panicked or was cancelled; its start marker is the window.
                let f = FetchFailure::unfinished(e.to_string());
                tracing::warn!("{}", failure_note(&p.id, &f, wait_after_failure));
                f
            }
        };
        // A document held still serves, as it does inside the window.
        held(self).ok_or_else(|| {
            provider_unreachable(&p.id, failed.class, Duration::ZERO, wait_after_failure)
        })
    }

    /// Whether a refused start should be logged now (once in [`REFUSAL_NOTE_EVERY`]); says yes and
    /// starts the wait when it does.
    fn refusal_due(&self, now: Instant) -> bool {
        let mut last = self
            .refusal_noted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|t| now.saturating_duration_since(t) < REFUSAL_NOTE_EVERY) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// Begins a sign-in with provider `id`; afterwards the browser returns to `return_to`.
    ///
    /// REQ: API-004 (ADR-258) — `who` (the address the API uses for sign-in limits) may have
    /// [`MAX_FLOWS_PER_CLIENT`] sign-ins in progress; beyond that it waits (`Retry-After`) for the
    /// oldest of its own to finish or expire. Other clients' sign-ins are never given up for it.
    /// A loopback or unspecified `who` is not counted (only the table's own bound applies).
    pub async fn start(&self, id: &str, return_to: &str, who: IpAddr) -> Result<Started, Problem> {
        let p = self.provider(id)?;
        let d = self.discover(p, false).await?;
        let client = CoreClient::from_provider_metadata(
            d.metadata.clone(),
            ClientId::new(p.client_id.clone()),
            p.client_secret.clone().map(ClientSecret::new),
        )
        .set_redirect_uri(
            RedirectUrl::new(self.redirect_uri(id))
                .map_err(|e| Problem::internal(e.to_string()))?,
        );
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut req = client.authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        );
        for s in p.scopes.iter().filter(|s| s.as_str() != "openid") {
            req = req.add_scope(Scope::new(s.clone()));
        }
        let (url, state, nonce) = req.set_pkce_challenge(challenge).url();
        let browser = crypto::random_secret();
        let mut flows = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
        let now = (self.now)();
        flows.retain(|_, f| now.saturating_duration_since(f.started) < FLOW_TTL);
        // A loopback or unspecified address is a proxy on this host that isn't listed in
        // `[api] trusted_proxies` (or no address at all): everyone would share it, so the limit
        // for one client would be the limit for the site. The table's own bound still applies.
        let counted = !{
            let canonical = who.to_canonical();
            canonical.is_loopback() || canonical.is_unspecified()
        };
        let who = client_key(who);
        let (mine, oldest) = flows
            .values()
            .filter(|f| f.client == who)
            .fold((0_usize, now), |(n, oldest), f| {
                (n + 1, oldest.min(f.started))
            });
        if counted && mine >= MAX_FLOWS_PER_CLIENT {
            if self.refusal_due(now) {
                tracing::info!(
                    "{who} has {MAX_FLOWS_PER_CLIENT} sign-ins in progress, so a further start from it is \
                     refused for now; if this server is behind a reverse proxy, list the proxy in \
                     `[api] trusted_proxies` so each person counts on their own address (see the Users \
                     and sign-in guide, docs/running/users-and-sign-in.md; logged at most once a minute)"
                );
            }
            let wait = FLOW_TTL
                .saturating_sub(now.saturating_duration_since(oldest))
                .as_secs()
                .max(1);
            return Err(Problem::new(
                Code::RateLimited,
                "you have too many sign-ins in progress; finish one or try again shortly",
            )
            .retry_after(wait));
        }
        if flows.len() >= MAX_FLOWS {
            return Err(Problem::new(
                Code::RateLimited,
                "too many sign-ins in progress; try again shortly",
            ));
        }
        flows.insert(
            state.secret().clone(),
            Flow {
                provider: id.to_owned(),
                verifier: verifier.secret().clone(),
                nonce: nonce.secret().clone(),
                return_to: return_to.to_owned(),
                browser: crypto::secret_hash(&browser),
                started: now,
                client: who,
            },
        );
        Ok(Started {
            redirect: url.to_string(),
            browser,
        })
    }

    /// Completes a sign-in: checks the state and browser binding, exchanges the code, and
    /// validates the ID token. Returns the identity and where to send the browser.
    pub async fn finish(
        &self,
        id: &str,
        code: &str,
        state: &str,
        browser: Option<&str>,
    ) -> Result<(Identity, String), Problem> {
        let flow = self
            .flows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(state)
            .filter(|f| (self.now)().saturating_duration_since(f.started) < FLOW_TTL)
            .ok_or_else(|| {
                Problem::new(
                    Code::Unauthorized,
                    "this sign-in expired or was already used",
                )
                .hint("Start again from the sign-in page.")
            })?;
        let same_browser =
            browser.is_some_and(|b| crypto::ct_eq(&crypto::secret_hash(b), &flow.browser));
        if flow.provider != id || !same_browser {
            return Err(Problem::new(
                Code::Unauthorized,
                "this sign-in was started in another browser or for another provider",
            )
            .hint("Start again from the sign-in page in this browser."));
        }
        let p = self.provider(id)?;
        let http = Client(Arc::clone(&self.fetch));
        let mut d = self.discover(p, false).await?;
        let client = |d: &Discovered| -> Result<_, Problem> {
            Ok(CoreClient::from_provider_metadata(
                d.metadata.clone(),
                ClientId::new(p.client_id.clone()),
                p.client_secret.clone().map(ClientSecret::new),
            )
            .set_redirect_uri(
                RedirectUrl::new(self.redirect_uri(id))
                    .map_err(|e| Problem::internal(e.to_string()))?,
            ))
        };
        let tokens = client(&d)?
            .exchange_code(AuthorizationCode::new(code.to_owned()))
            .map_err(|e| provider_down(id, e))?
            .set_pkce_verifier(PkceCodeVerifier::new(flow.verifier.clone()))
            .request_async(&http)
            .await
            .map_err(|e| {
                Problem::new(
                    Code::Unauthorized,
                    format!("the `{id}` provider refused the sign-in: {e}"),
                )
            })?;
        let id_token = tokens
            .id_token()
            .ok_or_else(|| Problem::new(Code::Unauthorized, "the provider sent no ID token"))?;
        let nonce = Nonce::new(flow.nonce.clone());
        let verified = match id_token.claims(
            &client(&d)?.id_token_verifier().set_allowed_algs(algs()),
            &nonce,
        ) {
            Ok(_) => true,
            Err(openidconnect::ClaimsVerificationError::SignatureVerification(_)) => {
                // Maybe the provider rotated its keys: rediscover once and retry.
                d = self.discover(p, true).await?;
                id_token
                    .claims(
                        &client(&d)?.id_token_verifier().set_allowed_algs(algs()),
                        &nonce,
                    )
                    .is_ok()
            }
            Err(e) => {
                return Err(Problem::new(
                    Code::Unauthorized,
                    format!("the ID token isn't valid: {e}"),
                ));
            }
        };
        if !verified {
            return Err(Problem::new(
                Code::Unauthorized,
                "the ID token's signature doesn't verify",
            ));
        }
        // The token is verified; read every claim (groups etc. aren't standard) from it.
        let raw = id_token.to_string();
        let payload = raw
            .split('.')
            .nth(1)
            .and_then(|p| URL_SAFE_NO_PAD.decode(p.trim_end_matches('=')).ok())
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .ok_or_else(|| Problem::internal("unreadable ID token payload"))?;
        Ok((
            identity(&payload, &p.username_claim, &p.groups_claim),
            flow.return_to,
        ))
    }

    /// REQ: AGT-008 (T7.4) — OAuth for MCP, when configured.
    pub fn mcp(&self) -> Option<&McpOAuth> {
        self.settings.mcp.as_ref()
    }

    /// The RFC 9728 protected-resource metadata for `/mcp`: this resource, its authorization
    /// server (the provider), and the scopes agents can ask for. `None` when not configured.
    pub fn resource_metadata(&self) -> Option<Value> {
        let m = self.mcp()?;
        let p = self.provider(&m.provider).ok()?;
        // REQ: AGT-008 (ADR-182) — never a scope an OAuth token may not carry.
        let scopes: Vec<&str> = super::agent::SCOPES
            .iter()
            .map(|(s, _)| *s)
            .filter(|s| super::agent::oauth_scope(s))
            .collect();
        Some(serde_json::json!({
            "resource": m.audience,
            "authorization_servers": [p.issuer],
            "scopes_supported": scopes,
            "bearer_methods_supported": ["header"],
            "resource_name": "Wayline",
            "resource_documentation": "https://miguellzzz72-source.github.io/wayline/",
        }))
    }

    /// Where the protected-resource metadata is.
    pub fn resource_metadata_url(&self) -> String {
        format!(
            "{}/.well-known/oauth-protected-resource",
            self.settings.public_url.trim_end_matches('/')
        )
    }

    /// REQ: AGT-008 (T7.4) — an MCP access token from the configured provider, verified: a JWT
    /// signed with one of the provider's keys (asymmetric algorithms only), from its issuer,
    /// for this resource's audience, and current. Its claims. Opaque (non-JWT) tokens aren't
    /// accepted: there's no introspection.
    pub async fn verify_access_token(&self, token: &str, now: u64) -> Result<Value, Problem> {
        use openidconnect::JsonWebKey as _;
        let bad = |why: &str| {
            Problem::new(
                Code::Unauthorized,
                format!("the access token isn't valid: {why}"),
            )
            .hint("Sign in again from your MCP client to get a new token.")
        };
        let mcp = self
            .mcp()
            .ok_or_else(|| bad("OAuth for MCP isn't configured"))?;
        let provider = self.provider(&mcp.provider)?;
        let mut parts = token.split('.');
        let (Some(head), Some(body), Some(sig64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad("not a JWT"));
        };
        let decode = |text: &str| URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok();
        let header: Value = decode(head)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| bad("unreadable header"))?;
        let alg: openidconnect::core::CoreJwsSigningAlgorithm = header
            .get("alg")
            .cloned()
            .and_then(|a| serde_json::from_value(a).ok())
            .filter(|a| algs().contains(a))
            .ok_or_else(|| bad("unsupported signing algorithm"))?;
        let kid = header.get("kid").and_then(Value::as_str);
        let signature = decode(sig64).ok_or_else(|| bad("unreadable signature"))?;
        let signed_part = format!("{head}.{body}");
        let signed = |found: &Discovered| {
            found
                .metadata
                .jwks()
                .keys()
                .iter()
                .filter(|key| {
                    kid.is_none_or(|id| key.key_id().is_some_and(|key_id| key_id.as_str() == id))
                })
                .any(|key| {
                    key.verify_signature(&alg, signed_part.as_bytes(), &signature)
                        .is_ok()
                })
        };
        let known = self.discover(provider, false).await?;
        // Maybe the provider rotated its keys: rediscover once.
        if !signed(&known) && !signed(&*self.discover(provider, true).await?) {
            return Err(bad("the signature doesn't verify"));
        }
        let claims: Value = decode(body)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| bad("unreadable claims"))?;
        let issuer = claims
            .get("iss")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if issuer.trim_end_matches('/') != provider.issuer.trim_end_matches('/') {
            return Err(bad("issued by another provider"));
        }
        let for_us = match claims.get("aud") {
            Some(Value::String(aud)) => *aud == mcp.audience,
            Some(Value::Array(auds)) => auds
                .iter()
                .any(|aud| aud.as_str() == Some(mcp.audience.as_str())),
            _ => false,
        };
        if !for_us {
            return Err(bad(&format!("not issued for {}", mcp.audience)));
        }
        let expires = claims
            .get("exp")
            .and_then(Value::as_u64)
            .ok_or_else(|| bad("no expiry"))?;
        if expires.saturating_add(60) < now {
            return Err(bad("expired"));
        }
        if claims
            .get("nbf")
            .and_then(Value::as_u64)
            .is_some_and(|not_before| not_before > now.saturating_add(60))
        {
            return Err(bad("not valid yet"));
        }
        Ok(claims)
    }

    /// Where to send the browser to also sign out at the provider, if it supports that.
    pub fn logout_url(&self, id: &str) -> Option<String> {
        let p = self.provider(id).ok()?;
        let end = self
            .discovered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)?
            .end_session
            .clone()?;
        let back = format!("{}/", self.settings.public_url.trim_end_matches('/'));
        let sep = if end.contains('?') { '&' } else { '?' };
        Some(format!(
            "{end}{sep}client_id={}&post_logout_redirect_uri={}",
            enc(&p.client_id),
            enc(&back)
        ))
    }

    /// The role for `groups`, or why there's none.
    pub fn role(&self, id: &str, who: &Identity) -> Result<Role, Problem> {
        let p = self.provider(id)?;
        if p.require_verified_email && who.email_verified != Some(true) {
            return Err(Problem::new(
                Code::Forbidden,
                "your email address isn't verified at the sign-in provider",
            ));
        }
        role_for(&who.groups, &p.roles, p.default_role).ok_or_else(|| {
            Problem::new(
                Code::Forbidden,
                "your account at the sign-in provider isn't in a group that may use Wayline",
            )
            .hint("Ask an admin to add you to a group mapped in [[auth.oidc.provider.role]].")
        })
    }
}

/// Asymmetric signatures only (keys from the provider's JWKS): every common provider uses
/// one of these, and refusing HMAC keeps the client secret out of token verification.
fn algs() -> Vec<openidconnect::core::CoreJwsSigningAlgorithm> {
    use openidconnect::core::CoreJwsSigningAlgorithm as A;
    vec![
        A::RsaSsaPkcs1V15Sha256,
        A::RsaSsaPkcs1V15Sha384,
        A::RsaSsaPkcs1V15Sha512,
        A::RsaSsaPssSha256,
        A::RsaSsaPssSha384,
        A::RsaSsaPssSha512,
        A::EcdsaP256Sha256,
        A::EcdsaP384Sha384,
        A::EdDsa,
    ]
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// A claim by dotted path (`realm_access.roles`).
fn claim<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |v, k| v.get(k))
}

/// Identity from verified ID-token claims.
pub fn identity(claims: &Value, username_claim: &str, groups_claim: &str) -> Identity {
    let text = |path: &str| {
        claim(claims, path)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let subject = text("sub").unwrap_or_default();
    let username = text(username_claim)
        .or_else(|| text("email"))
        .unwrap_or_else(|| subject.clone());
    let groups = match claim(claims, groups_claim) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(|g| g.trim_start_matches('/').to_owned())
            .collect(),
        Some(Value::String(s)) => s
            .split([',', ' '])
            .filter(|g| !g.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let email_verified = match claim(claims, "email_verified") {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => Some(s == "true"),
        _ => None,
    };
    Identity {
        subject,
        username,
        email_verified,
        groups,
    }
}

/// The highest role any group maps to, else the default.
pub fn role_for(
    groups: &[String],
    rules: &[(String, Role)],
    default: Option<Role>,
) -> Option<Role> {
    rules
        .iter()
        .filter(|(g, _)| groups.iter().any(|x| x == g))
        .map(|(_, r)| *r)
        .max()
        .or(default)
}

/// A username for a new OIDC user: the claim made safe; `name@provider` if a different
/// account already has it (never merged into an existing local account).
fn username_for(auth: &Auth, provider: &str, wanted: &str) -> Result<String, Problem> {
    let clean: String = wanted
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "._-@".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let clean = if clean.is_empty() {
        "user".to_owned()
    } else {
        clean
    };
    for candidate in [clean.clone(), format!("{clean}@{provider}")] {
        if auth
            .state()
            .user_by_name(&candidate)
            .map_err(super::db)?
            .is_none()
        {
            return Ok(candidate);
        }
    }
    Err(Problem::new(
        Code::Conflict,
        format!("the username `{clean}` is taken by another account"),
    )
    .hint("Ask an admin to rename or remove the other account."))
}

impl Auth {
    /// REQ: AGT-008 (T7.4, ADR-071) — the agent an MCP access token stands for: the user who
    /// signed in (they must have signed in to the web UI with the provider before), with the
    /// Wayline scopes they consented to (read-only when it names none), never above their
    /// role. Blocking.
    pub fn oauth_principal(
        &self,
        oidc: &Oidc,
        claims: &Value,
    ) -> Result<super::Principal, Problem> {
        let provider = oidc
            .mcp()
            .map(|m| m.provider.clone())
            .ok_or_else(|| Problem::new(Code::Unauthorized, "OAuth for MCP isn't configured"))?;
        let sub = claims
            .get("sub")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let user = self
            .state()
            .user_by_oidc(&provider, sub)
            .map_err(super::db)?
            .filter(|_| !sub.is_empty())
            .ok_or_else(|| {
                Problem::new(
                    Code::Unauthorized,
                    "this account hasn't used Wayline yet",
                )
                .hint("Sign in to the web UI with the same provider once, then connect the MCP client again.")
            })?;
        if user.disabled {
            return Err(Problem::new(
                Code::Forbidden,
                "this account is disabled in Wayline",
            ));
        }
        // `scope` (space-separated) or `scp` (a list): the Wayline scopes among them.
        let asked: Vec<String> = match (claims.get("scope"), claims.get("scp")) {
            (Some(Value::String(s)), _) => s.split_whitespace().map(str::to_owned).collect(),
            (_, Some(Value::Array(v))) => v
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        // REQ: AGT-008 (ADR-182) — an identity provider can't grant a scope an OAuth token may not
        // carry (`cluster:upgrade`): it is dropped as an unknown one is.
        let known: Vec<String> = asked
            .into_iter()
            .filter(|s| s == "config:write:*" || super::agent::SCOPES.iter().any(|(k, _)| k == s))
            .filter(|s| super::agent::oauth_scope(s))
            .collect();
        let mut scopes = super::agent::parse_scopes(&known).unwrap_or_default();
        if scopes.is_empty() {
            scopes = super::agent::DEFAULT_SCOPES
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
        }
        let user_role = Role::parse(&user.role).unwrap_or(Role::Viewer);
        let role = user_role.min(super::agent::implied_role(&scopes));
        // The MCP client the token was issued to names the agent in the audit log.
        let client = claims
            .get("azp")
            .or_else(|| claims.get("client_id"))
            .and_then(Value::as_str)
            .unwrap_or("mcp")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "-_.:".contains(*c))
            .take(64)
            .collect::<String>();
        Ok(super::Principal {
            user_id: user.id,
            username: user.username,
            role,
            via: super::Via::Token {
                id: format!("oauth:{client}:{sub}"),
            },
            agent: Some(super::AgentGrant {
                token_name: format!("oauth:{client}"),
                scopes,
                group: None,
                rate_per_minute: None,
                client: None,
            }),
            display: None,
        })
    }

    /// Signs in (and on first sign-in creates) the user `who` from provider `id`, updating
    /// their role from their groups. Blocking.
    pub fn oidc_user(
        &self,
        oidc: &Oidc,
        id: &str,
        who: &Identity,
        remote: IpAddr,
        now: u64,
    ) -> Result<User, Problem> {
        if who.subject.is_empty() {
            return Err(Problem::new(
                Code::Unauthorized,
                "the ID token has no subject",
            ));
        }
        let role = oidc.role(id, who)?;
        let actor = |u: &User| Actor {
            name: u.username.clone(),
            kind: "oidc",
            remote: Some(remote.to_string()),
            reason: None,
        };
        let existing = self
            .state()
            .user_by_oidc(id, &who.subject)
            .map_err(super::db)?;
        let user = if let Some(u) = existing {
            {
                if u.disabled {
                    return Err(Problem::new(
                        Code::Forbidden,
                        "this account is disabled in Wayline",
                    ));
                }
                let was = Role::parse(&u.role).unwrap_or(Role::Viewer);
                if was != role {
                    self.state()
                        .update_user(u.id, Some(role.as_str()), None, None)
                        .map_err(super::db)?;
                    self.forget_basic(u.id);
                    self.record(
                        &actor(&u),
                        "user.update",
                        &u.username,
                        &serde_json::json!({ "role": { "from": was.as_str(), "to": role.as_str() }, "via": "oidc", "provider": id }),
                    );
                }
                self.state().user(u.id).map_err(super::db)?.unwrap_or(u)
            }
        } else {
            {
                let name = username_for(self, id, &who.username)?;
                let u = self
                    .state()
                    .create_oidc_user(&name, role.as_str(), id, &who.subject, now)
                    .map_err(super::db)?;
                self.record(
                    &actor(&u),
                    "user.create",
                    &u.username,
                    &serde_json::json!({ "role": role.as_str(), "via": "oidc", "provider": id }),
                );
                u
            }
        };
        self.record(
            &actor(&user),
            "auth.login",
            &user.username,
            &serde_json::json!({ "via": "oidc", "provider": id }),
        );
        Ok(user)
    }
}

#[cfg(test)]
mod flow_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_004_claims_to_identity_and_role() {
        let c = serde_json::json!({
            "sub": "1234",
            "preferred_username": "Ana Maria",
            "email": "ana@example.com",
            "email_verified": true,
            "groups": ["/dns-admins", "family"],
            "realm_access": { "roles": ["dns-operator"] },
        });
        let i = identity(&c, "preferred_username", "groups");
        assert_eq!(i.subject, "1234");
        assert_eq!(i.username, "Ana Maria");
        assert_eq!(i.email_verified, Some(true));
        assert_eq!(
            i.groups,
            ["dns-admins", "family"],
            "Keycloak's leading / is dropped"
        );
        let nested = identity(&c, "missing", "realm_access.roles");
        assert_eq!(nested.username, "ana@example.com", "falls back to email");
        assert_eq!(nested.groups, ["dns-operator"]);
        let rules = vec![
            ("family".to_owned(), Role::Viewer),
            ("dns-admins".to_owned(), Role::Admin),
        ];
        assert_eq!(
            role_for(&i.groups, &rules, None),
            Some(Role::Admin),
            "highest wins"
        );
        assert_eq!(role_for(&["other".into()], &rules, None), None);
        assert_eq!(
            role_for(&["other".into()], &rules, Some(Role::Viewer)),
            Some(Role::Viewer)
        );
    }

    #[test]
    fn api_004_return_paths_stay_inside_the_ui() {
        assert_eq!(
            safe_return(Some("/#/queries?client=1.2.3.4")),
            "/#/queries?client=1.2.3.4"
        );
        for bad in [
            "https://evil.example",
            "//evil.example",
            "/#//evil",
            "/\\evil",
            "javascript:x",
        ] {
            assert_eq!(safe_return(Some(bad)), "/#/", "{bad}");
        }
        assert_eq!(safe_return(None), "/#/");
    }
}
