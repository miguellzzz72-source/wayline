//! REQ: API-004 — the whole sign-in flow against an in-process fake identity provider:
//! discovery, JWKS, the token endpoint, RS256-signed ID tokens with a nonce and groups.

// Short names (h, r, v) keep the request/response story readable.
#![allow(clippy::many_single_char_names)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::Json;
use axum::routing::{get, post};
use openidconnect::core::{
    CoreGenderClaim, CoreJsonWebKey, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm,
    CoreProviderMetadata, CoreResponseType, CoreRsaPrivateSigningKey, CoreSubjectIdentifierType,
};
use openidconnect::{
    AdditionalClaims, Audience, AuthUrl, EmptyAdditionalProviderMetadata, IdToken, IdTokenClaims,
    IssuerUrl, JsonWebKeyId, JsonWebKeySetUrl, Nonce, PrivateSigningKey, ResponseTypes,
    StandardClaims, SubjectIdentifier, TokenUrl,
};
use serde::{Deserialize, Serialize};
use tower::ServiceExt;

use super::{Fetch, McpOAuth, Oidc, OidcSettings, ProviderSettings};
use crate::auth::{Auth, Role, Settings};

const ISSUER: &str = "https://idp.test";
const PEM: &str = include_str!("test-key.pem");

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Groups {
    groups: Vec<String>,
}
impl AdditionalClaims for Groups {}

/// What the fake identity provider issues for a code: (subject, username, groups).
type Codes = Arc<Mutex<HashMap<String, (String, String, Vec<String>, String)>>>;

#[derive(Clone)]
struct Idp {
    codes: Codes,
    key: Arc<CoreRsaPrivateSigningKey>,
    /// Whether the key set lists the signing key (off: a provider that has not yet published it).
    jwks_open: Arc<AtomicBool>,
}

fn key() -> CoreRsaPrivateSigningKey {
    CoreRsaPrivateSigningKey::from_pem(PEM, Some(JsonWebKeyId::new("k1".into()))).unwrap()
}

fn idp(codes: Codes, jwks_open: Arc<AtomicBool>) -> Router {
    let state = Idp {
        codes,
        key: Arc::new(key()),
        jwks_open,
    };
    Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/token", post(token))
        .with_state(state)
}

async fn discovery() -> Json<serde_json::Value> {
    let m = CoreProviderMetadata::new(
        IssuerUrl::new(ISSUER.into()).unwrap(),
        AuthUrl::new(format!("{ISSUER}/authorize")).unwrap(),
        JsonWebKeySetUrl::new(format!("{ISSUER}/jwks")).unwrap(),
        vec![ResponseTypes::new(vec![CoreResponseType::Code])],
        vec![CoreSubjectIdentifierType::Public],
        vec![CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256],
        EmptyAdditionalProviderMetadata {},
    )
    .set_token_endpoint(Some(TokenUrl::new(format!("{ISSUER}/token")).unwrap()));
    let mut v = serde_json::to_value(&m).unwrap();
    v["end_session_endpoint"] = format!("{ISSUER}/logout").into();
    Json(v)
}

async fn jwks(State(s): State<Idp>) -> Json<serde_json::Value> {
    let k: CoreJsonWebKey = s.key.as_verification_key();
    if !s.jwks_open.load(Ordering::SeqCst) {
        return Json(serde_json::json!({ "keys": [] }));
    }
    Json(serde_json::json!({ "keys": [k] }))
}

async fn token(State(s): State<Idp>, body: String) -> Result<Json<serde_json::Value>, StatusCode> {
    let f: HashMap<String, String> = body
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let code = f.get("code").ok_or(StatusCode::BAD_REQUEST)?;
    assert!(f.contains_key("code_verifier"), "PKCE verifier sent");
    let (sub, name, groups, nonce) = s
        .codes
        .lock()
        .unwrap()
        .remove(code)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let now = chrono::Utc::now();
    let claims = IdTokenClaims::new(
        IssuerUrl::new(ISSUER.into()).unwrap(),
        vec![Audience::new("wayline".into())],
        now + chrono::Duration::minutes(5),
        now,
        StandardClaims::new(SubjectIdentifier::new(sub))
            .set_preferred_username(Some(openidconnect::EndUserUsername::new(name))),
        Groups { groups },
    )
    .set_nonce(Some(Nonce::new(nonce)));
    let id: IdToken<
        Groups,
        CoreGenderClaim,
        CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    > = IdToken::new(
        claims,
        s.key.as_ref(),
        CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
        None,
        None,
    )
    .unwrap();
    Ok(Json(serde_json::json!({
        "access_token": "at", "token_type": "Bearer", "expires_in": 300, "id_token": id.to_string()
    })))
}

/// Fetch that hands requests to the fake identity provider router instead of the network.
fn fetch(idp: Router) -> Fetch {
    Arc::new(move |req: Request<Vec<u8>>| {
        let idp = idp.clone();
        Box::pin(async move {
            let (parts, body) = req.into_parts();
            let path = parts
                .uri
                .path_and_query()
                .map_or("/", |p| p.as_str())
                .to_owned();
            let mut b = Request::builder().method(parts.method).uri(path);
            for (k, v) in &parts.headers {
                b = b.header(k, v);
            }
            let resp = idp
                .oneshot(b.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            let (parts, body) = resp.into_parts();
            let bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap().to_vec();
            Ok(axum::http::Response::from_parts(parts, bytes))
        })
    })
}

/// `inner`, counting each request that reaches the provider (and letting other tasks run in between).
fn counting(inner: Fetch, count: Arc<AtomicUsize>) -> Fetch {
    Arc::new(move |req: Request<Vec<u8>>| {
        count.fetch_add(1, Ordering::SeqCst);
        let inner = Arc::clone(&inner);
        Box::pin(async move {
            tokio::task::yield_now().await;
            inner(req).await
        })
    })
}

/// A backend with no data (these tests only use the auth routes).
struct NoData;
impl crate::Backend for NoData {
    fn system_info(&self) -> crate::model::SystemInfo {
        unimplemented!()
    }
    fn timeseries(&self, _: crate::model::Step, _: u64, _: u64) -> Vec<crate::model::TimeBucket> {
        Vec::new()
    }
    fn top(
        &self,
        _: crate::model::TopKind,
        _: crate::model::Hour,
        _: usize,
        _: Option<std::net::IpAddr>,
    ) -> Vec<crate::model::TopItem> {
        Vec::new()
    }
    fn latency(
        &self,
        _: crate::model::LatencyBy,
        _: crate::model::Hour,
    ) -> Vec<crate::model::LatencyRow> {
        Vec::new()
    }
    fn queries(
        &self,
        _: &crate::model::QueryParams,
        _: u64,
        _: u64,
        _: usize,
    ) -> Result<crate::model::QueryPage, crate::problem::Problem> {
        unimplemented!()
    }
    fn explain(
        &self,
        _: &crate::model::ExplainParams,
    ) -> Result<crate::model::Explanation, crate::problem::Problem> {
        unimplemented!()
    }
    fn lists(&self) -> Vec<crate::model::ListInfo> {
        Vec::new()
    }
    fn groups(&self) -> Vec<crate::model::GroupInfo> {
        Vec::new()
    }
    fn clients(&self) -> Vec<crate::model::ClientInfo> {
        Vec::new()
    }
    fn upstreams(&self) -> Vec<crate::model::UpstreamInfo> {
        Vec::new()
    }
}

struct Harness {
    app: Router,
    codes: Codes,
    auth: Arc<Auth>,
    /// Requests that reached the identity provider so far.
    fetches: Arc<AtomicUsize>,
    /// Whether the provider's key set lists the signing key.
    jwks_open: Arc<AtomicBool>,
    /// Seconds the service's clock is ahead of its start.
    elapsed: Arc<AtomicU64>,
}

impl Harness {
    /// Moves the service's clock forward.
    fn advance(&self, secs: u64) {
        self.elapsed.fetch_add(secs, Ordering::SeqCst);
    }
}

fn harness(settings: Settings) -> Harness {
    let codes: Codes = Arc::default();
    let fetches = Arc::new(AtomicUsize::new(0));
    let jwks_open = Arc::new(AtomicBool::new(true));
    let elapsed = Arc::new(AtomicU64::new(0));
    let (start, ahead) = (std::time::Instant::now(), Arc::clone(&elapsed));
    let state = Arc::new(wayline_store::state::State::in_memory().unwrap());
    let auth = Arc::new(Auth::new(state, settings));
    auth.set_oidc(Oidc::with_clock(
        OidcSettings {
            public_url: "https://dns.test".into(),
            providers: vec![ProviderSettings {
                id: "fake".into(),
                name: "Fake IdP".into(),
                issuer: ISSUER.into(),
                client_id: "wayline".into(),
                client_secret: Some("s3cret".into()),
                scopes: vec!["openid".into(), "profile".into()],
                username_claim: "preferred_username".into(),
                groups_claim: "groups".into(),
                roles: vec![
                    ("dns-admins".into(), Role::Admin),
                    ("family".into(), Role::Viewer),
                ],
                default_role: None,
                require_verified_email: false,
            }],
            mcp: Some(McpOAuth {
                provider: "fake".into(),
                audience: "https://dns.test/mcp".into(),
            }),
        },
        counting(
            fetch(idp(Arc::clone(&codes), Arc::clone(&jwks_open))),
            Arc::clone(&fetches),
        ),
        Arc::new(move || start + std::time::Duration::from_secs(ahead.load(Ordering::SeqCst))),
    ));
    // Someone must exist so the UI isn't in first-run setup.
    auth.create_user("root", "correct horse battery", Role::Admin, false, 1)
        .unwrap();
    let app = crate::router(Arc::new(NoData), Arc::clone(&auth));
    Harness {
        app,
        codes,
        auth,
        fetches,
        jwks_open,
        elapsed,
    }
}

fn query_param(url: &str, k: &str) -> String {
    url.split(['?', '&'])
        .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
        .map(|v| v.replace("%2F", "/").replace("%3A", ":"))
        .unwrap_or_default()
}

fn set_cookie(r: &axum::http::Response<Body>, name: &str) -> Option<String> {
    r.headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with(&format!("{name}=")))
        .map(|c| c.split(';').next().unwrap_or_default().to_owned())
}

/// Start → (identity provider: issue code for these claims) → callback. Returns the callback response.
async fn sign_in(
    h: &Harness,
    sub: &str,
    name: &str,
    groups: &[&str],
    tamper_cookie: bool,
) -> axum::http::Response<Body> {
    let start = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/oidc/fake/start?returnTo=/%23/queries")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::FOUND);
    let to = start.headers()["location"].to_str().unwrap().to_owned();
    assert!(to.starts_with("https://idp.test/authorize?"), "{to}");
    assert!(to.contains("code_challenge_method=S256"), "PKCE");
    assert!(
        to.contains(
            "redirect_uri=https%3A%2F%2Fdns.test%2Fapi%2Fv1%2Fauth%2Foidc%2Ffake%2Fcallback"
        ),
        "{to}"
    );
    let flow = set_cookie(&start, "wayline_oidc").unwrap();
    assert!(
        start.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("SameSite=Lax")
    );
    let (state, nonce) = (query_param(&to, "state"), query_param(&to, "nonce"));
    h.codes.lock().unwrap().insert(
        "code1".into(),
        (
            sub.into(),
            name.into(),
            groups.iter().map(|g| (*g).to_owned()).collect(),
            nonce,
        ),
    );
    let cookie = if tamper_cookie {
        "wayline_oidc=someone-else".to_owned()
    } else {
        flow
    };
    h.app
        .clone()
        .oneshot(
            Request::get(format!(
                "/api/v1/auth/oidc/fake/callback?code=code1&state={state}"
            ))
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap()
}

async fn me(h: &Harness, session: &str) -> serde_json::Value {
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/me")
                .header("cookie", session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap()).unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one story through the flow
async fn api_004_oidc_sign_in_end_to_end() {
    let h = harness(Settings::default());

    // Status lists the provider; local sign-in is still on.
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
            .unwrap();
    assert_eq!(
        v["oidc"][0],
        serde_json::json!({"id": "fake", "name": "Fake IdP"})
    );
    assert_eq!(v["localLogin"], true);

    // First sign-in creates the user with the role from their groups.
    let r = sign_in(&h, "sub-1", "ana", &["dns-admins", "family"], false).await;
    assert_eq!(r.status(), StatusCode::FOUND);
    assert_eq!(
        r.headers()["location"],
        "/#/queries",
        "returns where it started"
    );
    let session = set_cookie(&r, "wayline_session").expect("signed in");
    let m = me(&h, &session).await;
    assert_eq!(
        (m["username"].as_str(), m["role"].as_str()),
        (Some("ana"), Some("admin"))
    );
    let u = h.auth.state().user_by_name("ana").unwrap().unwrap();
    assert_eq!(u.oidc_provider.as_deref(), Some("fake"));
    assert!(
        !crate::auth::crypto::verify_password("anything", &u.password_hash),
        "no local password"
    );

    // Next sign-in with fewer groups lowers the role, and it's audited.
    let r = sign_in(&h, "sub-1", "ana", &["family"], false).await;
    let session = set_cookie(&r, "wayline_session").unwrap();
    assert_eq!(me(&h, &session).await["role"], "viewer");
    let updates = h
        .auth
        .state()
        .audit_page(None, 10, Some("user.update"), None)
        .unwrap();
    assert!(
        updates[0]
            .detail
            .contains("\"from\":\"admin\",\"to\":\"viewer\""),
        "{}",
        updates[0].detail
    );
    let logins = h
        .auth
        .state()
        .audit_page(None, 10, Some("auth.login"), None)
        .unwrap();
    assert!(
        logins
            .iter()
            .all(|e| e.actor_kind == "oidc" && e.detail.contains("\"provider\":\"fake\""))
    );

    // A local account with the same name is never taken over: the new user gets name@provider.
    let r = sign_in(&h, "sub-2", "root", &["family"], false).await;
    let session = set_cookie(&r, "wayline_session").unwrap();
    assert_eq!(me(&h, &session).await["username"], "root@fake");

    // No mapped group: refused, back to sign-in with the reason.
    let r = sign_in(&h, "sub-3", "eve", &["strangers"], false).await;
    let to = r.headers()["location"].to_str().unwrap();
    assert!(
        to.starts_with("/#/?loginError=") && to.contains("group"),
        "{to}"
    );
    assert!(set_cookie(&r, "wayline_session").is_none());

    // A callback from a different browser (no matching flow cookie) is refused.
    let r = sign_in(&h, "sub-1", "ana", &["family"], true).await;
    assert!(
        r.headers()["location"]
            .to_str()
            .unwrap()
            .contains("another%20browser")
    );
    assert!(set_cookie(&r, "wayline_session").is_none());

    // Signing out of an OIDC session points at the provider's logout.
    let r = sign_in(&h, "sub-1", "ana", &["family"], false).await;
    let session = set_cookie(&r, "wayline_session").unwrap();
    let csrf = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/status")
                .header("cookie", &session)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(csrf.into_body(), 1 << 16)
            .await
            .unwrap(),
    )
    .unwrap();
    let out = h
        .app
        .clone()
        .oneshot(
            Request::post("/api/v1/auth/logout")
                .header("cookie", &session)
                .header("x-csrf-token", v["csrfToken"].as_str().unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(out.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(out.into_body(), 1 << 16)
            .await
            .unwrap(),
    )
    .unwrap();
    let url = v["logoutUrl"].as_str().unwrap();
    assert!(url.starts_with("https://idp.test/logout?client_id=wayline&post_logout_redirect_uri=https%3A%2F%2Fdns.test%2F"), "{url}");
}

#[tokio::test]
async fn api_004_states_are_single_use_and_unknown_providers_404() {
    let h = harness(Settings::default());
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/oidc/fake/callback?code=x&state=never-issued")
                .header("cookie", "wayline_oidc=x")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        r.headers()["location"]
            .to_str()
            .unwrap()
            .contains("expired")
    );
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/oidc/nope/start")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        r.headers()["location"]
            .to_str()
            .unwrap()
            .contains("no%20sign-in%20provider")
    );
    let r = h.app.clone().oneshot(Request::get("/api/v1/auth/oidc/fake/callback?error=access_denied&error_description=User%20cancelled").body(Body::empty()).unwrap()).await.unwrap();
    assert!(
        r.headers()["location"]
            .to_str()
            .unwrap()
            .contains("loginError=")
    );
}

/// Break-glass: with local sign-in off, passwords work only for admins from admin networks.
#[tokio::test]
async fn api_004_disable_local_login_keeps_a_break_glass_admin() {
    let lan = Settings {
        disable_local_login: true,
        admin_networks: vec![("0.0.0.0".parse().unwrap(), 0)],
        ..Settings::default()
    };
    let h = harness(lan);
    h.auth
        .create_user("kid", "another long password", Role::Viewer, false, 1)
        .unwrap();
    let ip = "192.168.1.5".parse().unwrap();
    assert!(
        h.auth
            .login("root", "correct horse battery", None, None, ip, 10)
            .is_ok(),
        "admin from an admin network"
    );
    let e = h
        .auth
        .login("kid", "another long password", None, None, ip, 10)
        .unwrap_err();
    assert_eq!(
        e.code,
        crate::problem::Code::Forbidden,
        "non-admins must use the provider"
    );

    let closed = Settings {
        disable_local_login: true,
        admin_networks: vec![("10.0.0.0".parse().unwrap(), 8)],
        ..Settings::default()
    };
    let h = harness(closed);
    let e = h
        .auth
        .login("root", "correct horse battery", None, None, ip, 10)
        .unwrap_err();
    assert_eq!(
        e.code,
        crate::problem::Code::Forbidden,
        "not from an admin network"
    );
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/api/v1/auth/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
            .unwrap();
    assert_eq!(v["localLogin"], false, "the UI hides the password form");
    assert!(crate::auth::in_network(
        "10.1.2.3".parse().unwrap(),
        "10.0.0.0".parse().unwrap(),
        8
    ));
    assert!(crate::auth::in_network(
        "::ffff:10.1.2.3".parse().unwrap(),
        "10.0.0.0".parse().unwrap(),
        8
    ));
    assert!(!crate::auth::in_network(
        "11.1.2.3".parse().unwrap(),
        "10.0.0.0".parse().unwrap(),
        8
    ));
}

// ---- the break-glass gate (issue #63). These tests pin what the code does today, so a change to
// it (the owner's decisions on the default list and on `X-Forwarded-For`) shows up here.

/// `req` as if it arrived from `peer` (the listener puts the connection's address there).
fn from_peer(peer: &str, mut req: Request<Body>) -> Request<Body> {
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            peer.parse().unwrap(),
            40_000,
        )));
    req
}

async fn answer(app: &Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    let bytes = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

/// The sign-in form's request: `root`, with the right password.
fn form_login(peer: &str, forwarded_for: Option<&str>) -> Request<Body> {
    let mut b = Request::post("/api/v1/auth/login").header("content-type", "application/json");
    if let Some(f) = forwarded_for {
        b = b.header("x-forwarded-for", f);
    }
    from_peer(
        peer,
        b.body(Body::from(
            serde_json::json!({"username": "root", "password": "correct horse battery"})
                .to_string(),
        ))
        .unwrap(),
    )
}

/// What the sign-in page is told: `localLogin` from `GET /auth/status`.
async fn form_offered(app: &Router, peer: &str, forwarded_for: Option<&str>) -> bool {
    let mut b = Request::get("/api/v1/auth/status");
    if let Some(f) = forwarded_for {
        b = b.header("x-forwarded-for", f);
    }
    let (s, v) = answer(app, from_peer(peer, b.body(Body::empty()).unwrap())).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["localLogin"].as_bool().unwrap()
}

fn net(s: &str, prefix: u8) -> (std::net::IpAddr, u8) {
    (s.parse().unwrap(), prefix)
}

fn refused(v: &serde_json::Value) -> bool {
    v.to_string()
        .contains("password sign-in is off on this server")
}

/// REQ: API-004 (issue #63) — HTTP Basic obeys the same flag and list as the form, and the check
/// comes before the one-minute cache of verified credentials: an admin from inside the list gets
/// in, and the same credentials from outside it, right after, do not; a non-admin never does.
#[tokio::test]
async fn api_004_basic_is_gated_like_the_form() {
    use base64::Engine as _;
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: vec![net("192.168.1.0", 24)],
        ..Settings::default()
    });
    h.auth
        .create_user("ops", "correct horse battery", Role::Admin, true, 1)
        .unwrap();
    h.auth
        .create_user("kid", "another long password", Role::Viewer, true, 1)
        .unwrap();
    let basic = |u: &str, p: &str| {
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))
        )
    };
    let me = |peer: &str, credentials: &str| {
        let mut r = from_peer(
            peer,
            Request::get("/api/v1/auth/me")
                .header("authorization", credentials)
                .body(Body::empty())
                .unwrap(),
        );
        // Over the listener's own TLS, so that Basic is allowed at all.
        r.extensions_mut()
            .insert(crate::auth::routes::TlsConnection);
        r
    };
    let ops = basic("ops", "correct horse battery");
    let kid = basic("kid", "another long password");

    let (s, v) = answer(&h.app, me("192.168.1.5", &ops)).await;
    assert_eq!(s, StatusCode::OK, "an admin from inside the list: {v}");
    let (s, v) = answer(&h.app, me("192.168.1.5", &kid)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer from inside: {v}");
    assert!(refused(&v), "it says why: {v}");
    let (s, v) = answer(&h.app, me("10.9.9.9", &ops)).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "the same admin from outside, with the credentials cached: {v}"
    );
    assert!(refused(&v), "{v}");
    let (s, v) = answer(&h.app, me("10.9.9.9", &kid)).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer from outside: {v}");
    // The page agrees: the form is offered inside the list only.
    assert!(form_offered(&h.app, "192.168.1.5", None).await);
    assert!(!form_offered(&h.app, "10.9.9.9", None).await);
}

/// REQ: API-004 (issue #63) — `allowed_admin_networks = []` leaves no address that may use a
/// password: not loopback, not the LAN, for the form or for Basic, and the page hides the form.
#[tokio::test]
async fn api_004_empty_break_glass_list_refuses_everyone() {
    use base64::Engine as _;
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: Vec::new(),
        ..Settings::default()
    });
    h.auth
        .create_user("ops", "correct horse battery", Role::Admin, true, 1)
        .unwrap();
    for peer in ["127.0.0.1", "::1", "192.168.1.5", "203.0.113.9"] {
        let (s, v) = answer(&h.app, form_login(peer, None)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "form from {peer}: {v}");
        assert!(refused(&v), "{peer}: {v}");
        assert!(!form_offered(&h.app, peer, None).await, "{peer}");
        let mut r = from_peer(
            peer,
            Request::get("/api/v1/auth/me")
                .header(
                    "authorization",
                    format!(
                        "Basic {}",
                        base64::engine::general_purpose::STANDARD
                            .encode("ops:correct horse battery")
                    ),
                )
                .body(Body::empty())
                .unwrap(),
        );
        r.extensions_mut()
            .insert(crate::auth::routes::TlsConnection);
        let (s, v) = answer(&h.app, r).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "Basic from {peer}: {v}");
    }
}

/// REQ: API-004 (issue #63) — `X-Forwarded-For` is read only from `[api] trusted_proxies`: a
/// client that is not a proxy can't claim to be loopback, and from a proxy it is the rightmost
/// entry that counts (the one the proxy added), not a forged one on the left.
#[tokio::test]
async fn api_004_forwarded_for_from_a_non_proxy_is_ignored_for_break_glass() {
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: vec![net("127.0.0.0", 8), net("::1", 128)],
        trusted_proxies: vec![net("10.0.0.1", 32)],
        ..Settings::default()
    });
    // A LAN host sending the header itself.
    let (s, v) = answer(&h.app, form_login("192.168.1.50", Some("127.0.0.1"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(!form_offered(&h.app, "192.168.1.50", Some("127.0.0.1")).await);
    // Through the proxy: a forged `127.0.0.1` on the left, the real client added on the right.
    let (s, v) = answer(
        &h.app,
        form_login("10.0.0.1", Some("127.0.0.1, 192.168.1.50")),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    assert!(!form_offered(&h.app, "10.0.0.1", Some("127.0.0.1, 192.168.1.50")).await);
    // The machine itself, with no proxy in between, is still let in.
    let (s, v) = answer(&h.app, form_login("127.0.0.1", None)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(form_offered(&h.app, "127.0.0.1", None).await);
}

/// REQ: API-004 (issue #63) — the reason the docs say a proxy on the same host needs
/// `trusted_proxies = ["127.0.0.1/32"]`: loopback is not trusted for `X-Forwarded-For` by itself,
/// so with the list unset every browser the proxy serves looks like loopback and a loopback-only
/// break-glass list is open to all of them; once the proxy is listed, the real client decides.
#[tokio::test]
async fn api_004_a_same_host_proxy_looks_like_loopback_until_it_is_listed() {
    let loopback = || vec![net("127.0.0.0", 8), net("::1", 128)];
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: loopback(),
        trusted_proxies: Vec::new(),
        ..Settings::default()
    });
    let (s, v) = answer(&h.app, form_login("127.0.0.1", Some("203.0.113.9"))).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "unset: the proxy's address is the client's, a stranger gets the form's answer: {v}"
    );
    assert!(form_offered(&h.app, "127.0.0.1", Some("203.0.113.9")).await);

    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: loopback(),
        trusted_proxies: vec![net("127.0.0.1", 32)],
        ..Settings::default()
    });
    let (s, v) = answer(&h.app, form_login("127.0.0.1", Some("203.0.113.9"))).await;
    assert_eq!(
        s,
        StatusCode::FORBIDDEN,
        "listed: the stranger is refused: {v}"
    );
    assert!(!form_offered(&h.app, "127.0.0.1", Some("203.0.113.9")).await);
}

/// REQ: API-004 (issue #63) — the reason the docs say `trusted_proxies` lists only the proxies,
/// never the LAN: a machine inside a listed range can send `X-Forwarded-For: 127.0.0.1` itself and
/// be believed. This is a misconfiguration, pinned here as what happens today (a hardening that
/// ignores a forwarded loopback address from a non-loopback peer is the owner's decision).
#[tokio::test]
async fn api_004_a_trusted_range_that_covers_the_lan_believes_a_forged_loopback() {
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: vec![net("127.0.0.0", 8), net("::1", 128)],
        trusted_proxies: vec![net("10.0.0.0", 8)],
        ..Settings::default()
    });
    let (s, v) = answer(&h.app, form_login("10.1.2.3", Some("127.0.0.1"))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(form_offered(&h.app, "10.1.2.3", Some("127.0.0.1")).await);
}

// ---- the policy is visible (issue #63, ADR-175)

/// The whole `GET /auth/status` answer for a client at `peer`.
async fn status_for(app: &Router, peer: &str) -> serde_json::Value {
    let (s, v) = answer(
        app,
        from_peer(
            peer,
            Request::get("/api/v1/auth/status")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

/// REQ: API-004, API-005 (issue #63, ADR-175) — the public sign-in status says whether password
/// sign-in is restricted (`disable_local_login`): the same for every client, whatever
/// `localLogin` says for it, and without the networks (those are for admins).
#[tokio::test]
async fn api_004_status_says_when_password_sign_in_is_restricted() {
    // The flag off: not restricted, offered to everyone.
    let h = harness(Settings::default());
    for peer in ["192.168.1.5", "203.0.113.9"] {
        let v = status_for(&h.app, peer).await;
        assert_eq!(v["passwordLoginRestricted"], false, "{peer}: {v}");
        assert_eq!(v["localLogin"], true, "{peer}: {v}");
    }

    // The flag on, with a network: restricted for an allowed client and for one outside the list;
    // `localLogin` keeps saying whether the form is offered to this client.
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: vec![net("192.168.1.0", 24)],
        ..Settings::default()
    });
    let inside = status_for(&h.app, "192.168.1.5").await;
    assert_eq!(inside["passwordLoginRestricted"], true, "{inside}");
    assert_eq!(inside["localLogin"], true, "{inside}");
    let outside = status_for(&h.app, "10.9.9.9").await;
    assert_eq!(outside["passwordLoginRestricted"], true, "{outside}");
    assert_eq!(outside["localLogin"], false, "{outside}");

    // The flag on and no network at all: still restricted, offered to nobody.
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: Vec::new(),
        ..Settings::default()
    });
    let v = status_for(&h.app, "127.0.0.1").await;
    assert_eq!(v["passwordLoginRestricted"], true, "{v}");
    assert_eq!(v["localLogin"], false, "{v}");

    // Public: one boolean, and no network list anywhere in the answer.
    let mut keys: Vec<&str> = inside
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "authenticated",
            "localLogin",
            "oidc",
            "passwordLoginRestricted",
            "setupRequired"
        ],
        "{inside}"
    );
    assert!(
        !inside.to_string().contains("192.168.1.0"),
        "a network must not appear in a public answer: {inside}"
    );
}

// ---- the sign-in page may start the provider's sign-in itself (issue #193, ADR-263)

/// A service with `providers` sign-in providers (ids `fake`, `second`) and these settings. Nothing
/// contacts a provider before someone signs in, so `GET /auth/status` needs no identity provider.
fn status_app(settings: Settings, providers: usize) -> Router {
    let state = Arc::new(wayline_store::state::State::in_memory().unwrap());
    let auth = Arc::new(Auth::new(state, settings));
    let second = ProviderSettings {
        id: "second".into(),
        name: "Second IdP".into(),
        ..fake_provider()
    };
    auth.set_oidc(Oidc::new(
        OidcSettings {
            public_url: "https://dns.test".into(),
            providers: [fake_provider(), second]
                .into_iter()
                .take(providers)
                .collect(),
            mcp: None,
        },
        fetch(idp(Codes::default(), Arc::new(AtomicBool::new(true)))),
    ));
    // Someone must exist so the UI isn't in first-run setup.
    auth.create_user("root", "correct horse battery", Role::Admin, false, 1)
        .unwrap();
    crate::router(Arc::new(NoData), auth)
}

/// What the status answer says about the button at `index`: the `autoStart` field (`None`: absent).
fn auto_start_of(status: &serde_json::Value, index: usize) -> Option<bool> {
    status["oidc"][index]
        .get("autoStart")
        .map(|v| v.as_bool().unwrap())
}

/// The settings of a server that hides the password form from the Internet and offers it on one LAN.
fn sso_only(auto_start: bool) -> Settings {
    Settings {
        disable_local_login: true,
        admin_networks: vec![net("192.168.1.0", 24)],
        oidc_auto_start: auto_start,
        ..Settings::default()
    }
}

/// REQ: API-004 (issue #193, ADR-263) — with `auto_start` on, one provider and no password form
/// offered to this client, the status answer tells the page it may start the sign-in itself: the
/// button carries `autoStart: true`. A client in the break-glass networks is offered the form and is
/// not told, and neither is a client of a list that is empty (`localLogin` says false for all of
/// them, so the hint is true for all of them).
#[tokio::test]
async fn api_004_status_offers_auto_start_for_one_provider_when_no_password_form_is_offered() {
    let app = status_app(sso_only(true), 1);
    let outside = status_for(&app, "10.9.9.9").await;
    assert_eq!(outside["localLogin"], false, "{outside}");
    assert_eq!(auto_start_of(&outside, 0), Some(true), "{outside}");
    assert_eq!(outside["oidc"][0]["id"], "fake", "{outside}");
    let inside = status_for(&app, "192.168.1.5").await;
    assert_eq!(inside["localLogin"], true, "{inside}");
    assert_eq!(
        auto_start_of(&inside, 0),
        None,
        "a client that is offered the form is not told: {inside}"
    );

    // No network at all: nobody is offered the form, so everyone is told.
    let app = status_app(
        Settings {
            disable_local_login: true,
            admin_networks: Vec::new(),
            oidc_auto_start: true,
            ..Settings::default()
        },
        1,
    );
    let v = status_for(&app, "127.0.0.1").await;
    assert_eq!(v["localLogin"], false, "{v}");
    assert_eq!(auto_start_of(&v, 0), Some(true), "{v}");
}

/// REQ: API-004 (issue #193, ADR-263) — off by default: neither a server that never heard of the
/// option, nor one that restricts the password form without turning it on, ever sends `autoStart`
/// (the key is absent, not false), so today's sign-in page is unchanged.
#[tokio::test]
async fn api_004_auto_start_is_off_by_default() {
    assert!(!Settings::default().oidc_auto_start);
    for (what, settings) in [
        ("defaults", Settings::default()),
        ("restricted, option off", sso_only(false)),
    ] {
        let app = status_app(settings, 1);
        for peer in ["10.9.9.9", "192.168.1.5", "127.0.0.1"] {
            let v = status_for(&app, peer).await;
            assert_eq!(auto_start_of(&v, 0), None, "{what}, {peer}: {v}");
            assert!(!v.to_string().contains("autoStart"), "{what}, {peer}: {v}");
        }
    }
}

/// REQ: API-004 (issue #193, ADR-263) — it never takes a password form away: with
/// `disable_local_login` off the form is offered to every client, so the option on changes nothing,
/// from inside the networks or from outside them.
#[tokio::test]
async fn api_004_auto_start_is_not_offered_where_the_password_form_is() {
    let app = status_app(
        Settings {
            disable_local_login: false,
            admin_networks: vec![net("192.168.1.0", 24)],
            oidc_auto_start: true,
            ..Settings::default()
        },
        1,
    );
    for peer in ["10.9.9.9", "192.168.1.5", "203.0.113.9"] {
        let v = status_for(&app, peer).await;
        assert_eq!(v["localLogin"], true, "{peer}: {v}");
        assert_eq!(auto_start_of(&v, 0), None, "{peer}: {v}");
    }
}

/// REQ: API-004 (issue #193, ADR-263) — with two providers the page has to ask which one, so no
/// button carries the hint; no provider means no button.
#[tokio::test]
async fn api_004_auto_start_needs_exactly_one_provider() {
    let app = status_app(sso_only(true), 2);
    let v = status_for(&app, "10.9.9.9").await;
    assert_eq!(v["localLogin"], false, "{v}");
    assert_eq!(v["oidc"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(auto_start_of(&v, 0), None, "{v}");
    assert_eq!(auto_start_of(&v, 1), None, "{v}");

    let app = status_app(sso_only(true), 0);
    let v = status_for(&app, "10.9.9.9").await;
    assert_eq!(v["oidc"], serde_json::json!([]), "{v}");
}

/// REQ: API-004 (issue #193, ADR-263) — the hint is decided for the same client address as
/// `localLogin`: behind a trusted proxy it follows `X-Forwarded-For`, and a forged header from a
/// peer that is not a proxy is ignored for both.
#[tokio::test]
async fn api_004_auto_start_follows_the_same_client_address_as_the_form() {
    let app = status_app(
        Settings {
            trusted_proxies: vec![net("10.0.0.1", 32)],
            ..sso_only(true)
        },
        1,
    );
    let via = |peer: &str, forwarded: &str| {
        from_peer(
            peer,
            Request::get("/api/v1/auth/status")
                .header("x-forwarded-for", forwarded)
                .body(Body::empty())
                .unwrap(),
        )
    };
    for (what, peer, forwarded, form) in [
        (
            "through the proxy, from the Internet",
            "10.0.0.1",
            "203.0.113.9",
            false,
        ),
        (
            "through the proxy, from the LAN",
            "10.0.0.1",
            "192.168.1.50",
            true,
        ),
        (
            "a forged header, from the Internet",
            "203.0.113.9",
            "192.168.1.50",
            false,
        ),
        (
            "a forged header, from the LAN",
            "192.168.1.5",
            "203.0.113.9",
            true,
        ),
    ] {
        let (s, v) = answer(&app, via(peer, forwarded)).await;
        assert_eq!(s, StatusCode::OK, "{what}: {v}");
        assert_eq!(v["localLogin"], form, "{what}: {v}");
        assert_eq!(
            auto_start_of(&v, 0),
            (!form).then_some(true),
            "{what}: the hint is the opposite of the form: {v}"
        );
    }
}

/// REQ: API-004 (issue #193, ADR-263) — the answer differs per client address and changes with the
/// configuration, so nothing may keep it: `Cache-Control: no-store`.
#[tokio::test]
async fn api_004_the_sign_in_status_is_never_cached() {
    let app = status_app(sso_only(true), 1);
    let r = app
        .clone()
        .oneshot(from_peer(
            "10.9.9.9",
            Request::get("/api/v1/auth/status")
                .body(Body::empty())
                .unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["cache-control"], "no-store");
}

/// REQ: API-004 (issue #193, ADR-263) — a client of the API never gets a redirect to the provider:
/// without a session, a call is a 401 problem document, with the option on as without it.
#[tokio::test]
async fn api_004_an_unauthenticated_api_call_is_401_not_a_redirect_with_auto_start_on() {
    for on in [true, false] {
        let app = status_app(sso_only(on), 1);
        let r = app
            .clone()
            .oneshot(from_peer(
                "10.9.9.9",
                Request::get("/api/v1/system/info")
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "option {on}");
        assert!(r.headers().get("location").is_none(), "option {on}");
        assert_eq!(
            r.headers()["content-type"],
            "application/problem+json",
            "option {on}"
        );
    }
}

/// REQ: API-004 (issue #193, ADR-263) — every way a sign-in can end without one returns to the
/// sign-in page with a reason in the address (`/#/?loginError=`), never to the start address: the
/// provider's refusal, a state nobody issued, a provider that is not configured. That is what stops
/// the page from starting again.
#[tokio::test]
async fn api_004_a_refused_or_failed_callback_returns_with_a_reason_and_never_to_start() {
    let app = status_app(sso_only(true), 1);
    let location =
        |r: &axum::http::Response<Body>| r.headers()["location"].to_str().unwrap().to_owned();
    for (what, uri, cookie) in [
        (
            "the provider refused",
            "/api/v1/auth/oidc/fake/callback?error=access_denied&error_description=User%20cancelled",
            None,
        ),
        (
            "a state that was never issued",
            "/api/v1/auth/oidc/fake/callback?code=x&state=never-issued",
            Some("wayline_oidc=x"),
        ),
        (
            "no sign-in cookie",
            "/api/v1/auth/oidc/fake/callback?code=x&state=y",
            None,
        ),
        ("an unknown provider", "/api/v1/auth/oidc/nope/start", None),
    ] {
        let mut req = Request::get(uri);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let r = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FOUND, "{what}");
        let to = location(&r);
        assert!(to.starts_with("/#/?loginError="), "{what}: {to}");
        assert!(!to.contains("/auth/oidc/"), "{what}: {to}");
    }
}

/// A signed-in session's cookie for `username`, on the real clock.
fn cookie_for(h: &Harness, username: &str) -> String {
    let user = h.auth.state().user_by_name(username).unwrap().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let s = h
        .auth
        .start_session(&user, "127.0.0.1".parse().unwrap(), now)
        .unwrap();
    format!("{}={}", crate::auth::routes::COOKIE, s.cookie)
}

/// `GET /users` as `cookie` (none: anonymous).
async fn users_as(app: &Router, cookie: Option<&str>) -> (StatusCode, serde_json::Value) {
    let mut b = Request::get("/api/v1/users");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    answer(app, b.body(Body::empty()).unwrap()).await
}

/// REQ: API-004, AGT-004 (issue #63, ADR-175) — the networks password sign-in is limited to are
/// told to admins only, in the admin-only user list: an anonymous caller, a viewer, an operator,
/// and a read token of an admin get a refusal that says nothing about them. An admin gets the
/// block for the default-shaped list, a loopback-only list, and an empty one.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: who is refused, then what an admin is told
async fn api_004_the_policy_detail_is_admin_only() {
    let reach = vec![
        net("10.0.0.0", 8),
        net("192.168.0.0", 16),
        net("127.0.0.0", 8),
        net("fc00::", 7),
        net("::1", 128),
    ];
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: reach,
        ..Settings::default()
    });
    h.auth
        .create_user("vic", "a viewer password", Role::Viewer, false, 1)
        .unwrap();
    h.auth
        .create_user("opal", "an operator password", Role::Operator, false, 1)
        .unwrap();

    // Who is refused, and that the refusal carries no network.
    let (id, secret) = (
        crate::auth::crypto::random_id(),
        crate::auth::crypto::random_secret(),
    );
    let root = h.auth.state().user_by_name("root").unwrap().unwrap();
    h.auth
        .state()
        .create_token(
            &id,
            root.id,
            "reader",
            &crate::auth::crypto::secret_hash(&secret),
            "read",
            None,
            1,
        )
        .unwrap();
    let read_token = Request::get("/api/v1/users")
        .header("authorization", format!("Bearer tt_{id}_{secret}"))
        .body(Body::empty())
        .unwrap();
    for (who, (status, body)) in [
        ("anonymous", users_as(&h.app, None).await),
        (
            "a viewer",
            users_as(&h.app, Some(&cookie_for(&h, "vic"))).await,
        ),
        (
            "an operator",
            users_as(&h.app, Some(&cookie_for(&h, "opal"))).await,
        ),
        ("a read token of an admin", answer(&h.app, read_token).await),
    ] {
        let expected = if who == "anonymous" {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(status, expected, "{who}: {body}");
        assert!(
            !body.to_string().contains("10.0.0.0") && body.get("passwordLogin").is_none(),
            "{who} must not be told the policy: {body}"
        );
    }

    // An admin is told: the list as configured, in order, as `address/prefix`.
    let admin = cookie_for(&h, "root");
    let (s, v) = users_as(&h.app, Some(&admin)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["items"].as_array().map(Vec::len), Some(3), "{v}");
    assert_eq!(
        v["passwordLogin"],
        serde_json::json!({
            "restricted": true,
            "networks": ["10.0.0.0/8", "192.168.0.0/16", "127.0.0.0/8", "fc00::/7", "::1/128"],
            "coversWholeNetworks": true,
            "includesLoopback": true,
            "loopbackIsTrustedProxy": false
        })
    );

    // Loopback only, with a proxy listed.
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: vec![net("127.0.0.0", 8), net("::1", 128)],
        trusted_proxies: vec![net("127.0.0.1", 32)],
        ..Settings::default()
    });
    let (s, v) = users_as(&h.app, Some(&cookie_for(&h, "root"))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["passwordLogin"],
        serde_json::json!({
            "restricted": true,
            "networks": ["127.0.0.0/8", "::1/128"],
            "coversWholeNetworks": false,
            "includesLoopback": true,
            "loopbackIsTrustedProxy": true
        })
    );

    // An empty list: restricted, and nobody may use a password.
    let h = harness(Settings {
        disable_local_login: true,
        admin_networks: Vec::new(),
        ..Settings::default()
    });
    let (_, v) = users_as(&h.app, Some(&cookie_for(&h, "root"))).await;
    assert_eq!(
        v["passwordLogin"],
        serde_json::json!({
            "restricted": true,
            "networks": [],
            "coversWholeNetworks": false,
            "includesLoopback": false,
            "loopbackIsTrustedProxy": false
        })
    );

    // The flag off: not restricted, and the list in the settings (unused) is not reported.
    let h = harness(Settings {
        disable_local_login: false,
        admin_networks: vec![net("10.0.0.0", 8)],
        ..Settings::default()
    });
    let (_, v) = users_as(&h.app, Some(&cookie_for(&h, "root"))).await;
    assert_eq!(
        v["passwordLogin"],
        serde_json::json!({
            "restricted": false,
            "networks": [],
            "coversWholeNetworks": false,
            "includesLoopback": false,
            "loopbackIsTrustedProxy": false
        })
    );
}

/// REQ: API-004 (ADR-175) — what the admin's block says about a list of single hosts and about
/// the proxy list. A host (`/32`, `/128`) is not a whole network, so `coversWholeNetworks` stays
/// false for a list of hosts, and for hosts beside loopback; a `/31` (two hosts), a `/24`, or any
/// range is one. `loopbackIsTrustedProxy` is true exactly when `127.0.0.1` is inside a listed
/// proxy network, the test `remote()` applies to the peer (a proxy on this machine arrives from
/// it): a pod network does not count, a `/32` of it or a `/8` around it does.
#[tokio::test]
async fn api_004_the_policy_reports_single_hosts_and_the_loopback_proxy() {
    let case = |networks: Vec<(std::net::IpAddr, u8)>, proxies: Vec<(std::net::IpAddr, u8)>| {
        harness(Settings {
            disable_local_login: true,
            admin_networks: networks,
            trusted_proxies: proxies,
            ..Settings::default()
        })
    };
    let block = |h: &Harness| {
        let cookie = cookie_for(h, "root");
        let app = h.app.clone();
        async move { users_as(&app, Some(&cookie)).await.1["passwordLogin"].clone() }
    };
    let flags = |v: &serde_json::Value| {
        (
            v["coversWholeNetworks"].as_bool(),
            v["includesLoopback"].as_bool(),
            v["loopbackIsTrustedProxy"].as_bool(),
        )
    };

    // Hosts only: not whole networks. The LAN host is not loopback.
    let v = block(&case(vec![net("192.168.1.10", 32)], Vec::new())).await;
    assert_eq!(v["networks"], serde_json::json!(["192.168.1.10/32"]), "{v}");
    assert_eq!(flags(&v), (Some(false), Some(false), Some(false)), "{v}");
    let v = block(&case(
        vec![net("fd00::5", 128), net("10.0.0.7", 32)],
        Vec::new(),
    ))
    .await;
    assert_eq!(flags(&v), (Some(false), Some(false), Some(false)), "{v}");

    // Hosts beside loopback: still hosts, and loopback is listed.
    let v = block(&case(
        vec![net("127.0.0.1", 32), net("192.168.1.10", 32)],
        Vec::new(),
    ))
    .await;
    assert_eq!(flags(&v), (Some(false), Some(true), Some(false)), "{v}");
    let v = block(&case(
        vec![
            net("127.0.0.0", 8),
            net("::1", 128),
            net("192.168.1.10", 32),
        ],
        Vec::new(),
    ))
    .await;
    assert_eq!(flags(&v), (Some(false), Some(true), Some(false)), "{v}");

    // A range is a whole network, however small: a /31, a /24, a v6 /127 and /64.
    for wide in [
        net("192.168.1.10", 31),
        net("192.168.1.0", 24),
        net("fd00::4", 127),
        net("fd00::", 64),
        net("0.0.0.0", 0),
    ] {
        let v = block(&case(vec![net("192.168.1.10", 32), wide], Vec::new())).await;
        assert_eq!(v["coversWholeNetworks"], true, "{wide:?}: {v}");
    }
    // Loopback ranges are this machine, not whole networks; a /7 around 127.0.0.0 is a network.
    let v = block(&case(
        vec![net("127.0.0.0", 8), net("127.1.2.3", 32)],
        Vec::new(),
    ))
    .await;
    assert_eq!(flags(&v), (Some(false), Some(true), Some(false)), "{v}");
    let v = block(&case(vec![net("127.0.0.0", 7)], Vec::new())).await;
    assert_eq!(v["coversWholeNetworks"], true, "{v}");
    assert_eq!(v["includesLoopback"], false, "{v}");

    // Is loopback a trusted proxy? Only when 127.0.0.1 is inside a listed network.
    for (proxies, trusted) in [
        (Vec::new(), false),
        (vec![net("10.42.0.0", 16)], false),
        (vec![net("10.42.0.5", 32)], false),
        (vec![net("::1", 128)], false),
        (vec![net("127.0.0.2", 32)], false),
        (vec![net("127.0.0.1", 32)], true),
        (vec![net("127.0.0.0", 8)], true),
        (vec![net("10.42.0.0", 16), net("127.0.0.1", 32)], true),
        (vec![net("0.0.0.0", 0)], true),
    ] {
        let v = block(&case(vec![net("127.0.0.1", 32)], proxies.clone())).await;
        assert_eq!(v["loopbackIsTrustedProxy"], trusted, "{proxies:?}: {v}");
    }
}

/// An access token from the fake provider, signed with its key.
fn access_token(claims: &serde_json::Value) -> String {
    use base64::Engine as _;
    let b64 = |v: &serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
    };
    let msg = format!(
        "{}.{}",
        b64(&serde_json::json!({"alg": "RS256", "kid": "k1", "typ": "at+jwt"})),
        b64(claims)
    );
    let sig = key()
        .sign(
            &CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            msg.as_bytes(),
        )
        .unwrap();
    format!(
        "{msg}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig)
    )
}

async fn mcp_call(
    app: &Router,
    bearer: &str,
    body: serde_json::Value,
) -> axum::http::Response<Body> {
    app.clone()
        .oneshot(
            Request::post("/mcp")
                .header("authorization", format!("Bearer {bearer}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// REQ: OPS-014, AGT-008 (ADR-182) — `cluster:upgrade` (a root service installs a build on the
/// native nodes) is for an agent API token an admin made, never for an OAuth access token: the
/// metadata doesn't offer it, and an identity provider's token that names it (an admin's, even)
/// doesn't get it, so the update route answers 403.
#[tokio::test]
async fn ops_014_an_oauth_token_never_carries_cluster_upgrade() {
    let h = harness(Settings::default());
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let meta: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
            .unwrap();
    let offered = meta["scopes_supported"].as_array().unwrap();
    assert!(offered.contains(&"cluster:admin".into()), "{meta}");
    assert!(!offered.contains(&"cluster:upgrade".into()), "{meta}");
    // REQ: T8.2, API-010 (ADR-248) — nor the credential of a DHCP host.
    assert!(!offered.contains(&"dhcp:push".into()), "{meta}");
    h.auth
        .state()
        .create_oidc_user("carol", "admin", "fake", "sub-carol", 1)
        .unwrap();
    let now = chrono::Utc::now().timestamp().unsigned_abs();
    let token = access_token(
        &serde_json::json!({"iss": ISSUER, "aud": "https://dns.test/mcp",
        "exp": now + 300, "iat": now, "sub": "sub-carol", "azp": "claude-desktop",
        "scope": "openid analytics:read cluster:upgrade"}),
    );
    let r = h
        .app
        .clone()
        .oneshot(
            Request::post("/api/v1/nodes/dns-02/update")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .header("x-wayline-reason", "release day")
                .body(Body::from(r#"{"to":"0.8.0"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}

/// REQ: AGT-008 (T7.4) — OAuth for MCP: the metadata names the provider; a 401 says where
/// to sign in; a valid access token acts as an agent with the consented scopes (never above
/// the user's role); wrong audience, expiry, and unknown users are refused.
#[tokio::test]
async fn agt_008_mcp_oauth_access_tokens() {
    let h = harness(Settings::default());
    let r = h
        .app
        .clone()
        .oneshot(
            Request::get("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let meta: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap())
            .unwrap();
    assert_eq!(meta["resource"], "https://dns.test/mcp");
    assert_eq!(meta["authorization_servers"][0], ISSUER);
    assert!(
        meta["scopes_supported"]
            .as_array()
            .unwrap()
            .contains(&"config:write:rules".into())
    );

    // No credentials: a challenge pointing at the metadata.
    let r = h
        .app
        .clone()
        .oneshot(Request::post("/mcp").body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let www = r.headers()["www-authenticate"].to_str().unwrap().to_owned();
    assert!(
        www.contains("resource_metadata=\"https://dns.test/.well-known/oauth-protected-resource\""),
        "{www}"
    );

    let now = chrono::Utc::now().timestamp().unsigned_abs();
    let claims = |aud: &str, exp: u64, sub: &str, scope: &str| serde_json::json!({"iss": ISSUER, "aud": aud, "exp": exp, "iat": now, "sub": sub, "azp": "claude-desktop", "scope": scope});
    // A user who has signed in to the UI with the provider before (an operator).
    h.auth
        .state()
        .create_oidc_user("alice", "operator", "fake", "sub-alice", 1)
        .unwrap();
    let list = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    let ok = access_token(&claims(
        "https://dns.test/mcp",
        now + 300,
        "sub-alice",
        "openid analytics:read",
    ));
    assert_eq!(
        mcp_call(&h.app, &ok, list.clone()).await.status(),
        StatusCode::OK
    );
    // Read-only consent: a write tool is refused inside the tool.
    let plan = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "plan_block_domain", "arguments": {"domain": "x.example", "reason": "test"}}});
    let r = mcp_call(&h.app, &ok, plan).await;
    let v: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap())
            .unwrap();
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert!(v.to_string().contains("config:write:rules"), "{v}");
    // Refused: another audience, expired, a stranger, a forged signature.
    for (token, why) in [
        (
            access_token(&claims(
                "https://other.test/mcp",
                now + 300,
                "sub-alice",
                "",
            )),
            "not issued for",
        ),
        (
            access_token(&claims("https://dns.test/mcp", now - 3600, "sub-alice", "")),
            "expired",
        ),
        (
            access_token(&claims("https://dns.test/mcp", now + 300, "sub-bob", "")),
            "hasn't used Wayline",
        ),
        (format!("{}x", &ok[..ok.len() - 4]), "signature"),
    ] {
        let r = mcp_call(&h.app, &token, list.clone()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{why}");
        assert!(
            r.headers()["www-authenticate"]
                .to_str()
                .unwrap()
                .contains("invalid_token"),
            "{why}"
        );
        let body = String::from_utf8(
            axum::body::to_bytes(r.into_body(), 1 << 16)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains(why), "{why}: {body}");
    }
}

/// An access token that names the provider's own key but isn't signed by it: `valid` with one
/// character of its signature changed, differently for each `n`.
fn bad_token(valid: &str, n: usize) -> String {
    let at = valid.len() - 20 - n;
    let was = valid.as_bytes()[at];
    let now = if was == b'A' { b'B' } else { b'A' };
    let mut t = valid.as_bytes().to_vec();
    t[at] = now;
    String::from_utf8(t).unwrap()
}

fn mcp_claims(sub: &str) -> serde_json::Value {
    let now = chrono::Utc::now().timestamp().unsigned_abs();
    serde_json::json!({"iss": ISSUER, "aud": "https://dns.test/mcp", "exp": now + 300,
        "iat": now, "sub": sub, "azp": "claude-desktop", "scope": "openid analytics:read"})
}

fn list_tools() -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
}

/// REQ: API-004, AGT-008 (ADR-258) — however many bearer tokens with a bad signature arrive, the
/// provider is asked for its discovery document and key set at most once in the refresh window,
/// one at a time, whether the tokens come one after another or all at once.
#[tokio::test]
async fn agt_008_bad_bearer_tokens_refresh_discovery_at_most_once_per_window() {
    let h = harness(Settings::default());
    h.auth
        .state()
        .create_oidc_user("alice", "operator", "fake", "sub-alice", 1)
        .unwrap();
    let valid = access_token(&mcp_claims("sub-alice"));
    assert_eq!(
        mcp_call(&h.app, &valid, list_tools()).await.status(),
        StatusCode::OK
    );
    let after_first = h.fetches.load(Ordering::SeqCst);
    assert!(after_first >= 1, "the first token fetched the provider");
    // One after another, inside the window of the first fetch: nothing is asked of the provider.
    for n in 0..10 {
        let r = mcp_call(&h.app, &bad_token(&valid, n), list_tools()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        h.fetches.load(Ordering::SeqCst),
        after_first,
        "no fetch inside the window"
    );
    // All at once, the moment the window has passed: ten tokens want a refresh, and the one fetch
    // that runs (the others wait for it and are answered from it) is the only one.
    h.advance(super::REFRESH_AFTER_SUCCESS.as_secs() + 1);
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..10 {
        let (app, token) = (h.app.clone(), bad_token(&valid, n));
        tasks.spawn(async move { mcp_call(&app, &token, list_tools()).await.status() });
    }
    while let Some(done) = tasks.join_next().await {
        assert_eq!(done.unwrap(), StatusCode::UNAUTHORIZED);
    }
    // Discovery, the key set, and the logout endpoint's own document: one refresh is 3 requests.
    let extra = h.fetches.load(Ordering::SeqCst) - after_first;
    assert!(
        (1..=3).contains(&extra),
        "20 bad tokens made {extra} provider requests, not one refresh"
    );
}

/// The service with `fetch` as its only way to reach the provider (id `fake`, no MCP); the
/// returned counter is the seconds its clock is ahead.
fn app_with(fetch: Fetch) -> (Router, Arc<Auth>, Arc<AtomicU64>) {
    app_with_limit(fetch, None)
}

fn fake_provider() -> ProviderSettings {
    ProviderSettings {
        id: "fake".into(),
        name: "Fake IdP".into(),
        issuer: ISSUER.into(),
        client_id: "wayline".into(),
        client_secret: None,
        scopes: vec!["openid".into()],
        username_claim: "preferred_username".into(),
        groups_claim: "groups".into(),
        roles: vec![],
        default_role: Some(Role::Viewer),
        require_verified_email: false,
    }
}

/// [`app_with`], with another limit for the time one fetch of the provider may take.
fn app_with_limit(
    fetch: Fetch,
    limit: Option<std::time::Duration>,
) -> (Router, Arc<Auth>, Arc<AtomicU64>) {
    let elapsed = Arc::new(AtomicU64::new(0));
    let (start, ahead) = (std::time::Instant::now(), Arc::clone(&elapsed));
    let state = Arc::new(wayline_store::state::State::in_memory().unwrap());
    let auth = Arc::new(Auth::new(state, Settings::default()));
    let oidc = Oidc::with_clock(
        OidcSettings {
            public_url: "https://dns.test".into(),
            providers: vec![fake_provider()],
            mcp: None,
        },
        fetch,
        Arc::new(move || start + std::time::Duration::from_secs(ahead.load(Ordering::SeqCst))),
    );
    auth.set_oidc(match limit {
        Some(limit) => oidc.with_fetch_limit(limit),
        None => oidc,
    });
    auth.create_user("root", "correct horse battery", Role::Admin, false, 1)
        .unwrap();
    let app = crate::router(Arc::new(NoData), Arc::clone(&auth));
    (app, auth, elapsed)
}

/// A provider that answers like the fake one until the returned flag is set, then refuses every
/// request; the counter is the requests that reached it.
fn flaky_provider() -> (Fetch, Arc<AtomicUsize>, Arc<AtomicBool>) {
    let seen = Arc::new(AtomicUsize::new(0));
    let down = Arc::new(AtomicBool::new(false));
    let inner = fetch(idp(Codes::default(), Arc::new(AtomicBool::new(true))));
    let flaky: Fetch = {
        let (seen, down) = (Arc::clone(&seen), Arc::clone(&down));
        Arc::new(move |req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            let (inner, down) = (Arc::clone(&inner), Arc::clone(&down));
            Box::pin(async move {
                if down.load(Ordering::SeqCst) {
                    return Err("connection refused".to_owned());
                }
                inner(req).await
            })
        })
    };
    (flaky, seen, down)
}

/// Where the browser is sent: the provider's page when it worked, the sign-in page's message when not.
fn sent_to(r: &axum::http::Response<Body>) -> String {
    r.headers()["location"].to_str().unwrap().to_owned()
}

/// REQ: API-004, AGT-008 (ADR-258) — a request that goes away while the provider is being fetched
/// (its connection closed) still leaves the provider its window: the fetch ends on its own, the
/// next request is answered from what it got, and the provider is not asked again inside the window.
#[tokio::test]
async fn agt_008_a_dropped_request_still_leaves_the_provider_its_window() {
    let seen = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(tokio::sync::Semaphore::new(0));
    let inner = fetch(idp(Codes::default(), Arc::new(AtomicBool::new(true))));
    let slow: Fetch = {
        let (seen, open) = (Arc::clone(&seen), Arc::clone(&open));
        Arc::new(move |req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            let (inner, open) = (Arc::clone(&inner), Arc::clone(&open));
            Box::pin(async move {
                // The provider answers only when the test lets it.
                let _turn = open.acquire().await.map_err(|e| e.to_string())?;
                inner(req).await
            })
        })
    };
    let (app, _auth, _elapsed) = app_with(slow);
    let first = {
        let app = app.clone();
        tokio::spawn(async move { start_from(&app, "192.168.1.10", None).await.status() })
    };
    while seen.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // The browser gives up while the provider is being asked.
    first.abort();
    let _ = first.await;
    open.add_permits(100);
    let second = start_from(&app, "192.168.1.11", None).await;
    assert!(
        !sent_to(&second).contains("loginError="),
        "the next request is answered from the fetch that went on: {}",
        sent_to(&second)
    );
    let after = seen.load(Ordering::SeqCst);
    assert!(after <= 3, "one refresh is 3 requests, saw {after}");
    for _ in 0..3 {
        let _ = start_from(&app, "192.168.1.12", None).await;
    }
    assert_eq!(
        seen.load(Ordering::SeqCst),
        after,
        "no second fetch inside the window"
    );
}

/// REQ: API-004 (ADR-258) — with a document held, a provider that stops answering is asked again
/// after a minute and the held document serves meanwhile; the sign-in goes on.
#[tokio::test]
async fn api_004_a_held_document_serves_while_the_provider_is_down() {
    let seen = Arc::new(AtomicUsize::new(0));
    let down = Arc::new(AtomicBool::new(false));
    let inner = fetch(idp(Codes::default(), Arc::new(AtomicBool::new(true))));
    let flaky: Fetch = {
        let (seen, down) = (Arc::clone(&seen), Arc::clone(&down));
        Arc::new(move |req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            let (inner, down) = (Arc::clone(&inner), Arc::clone(&down));
            Box::pin(async move {
                if down.load(Ordering::SeqCst) {
                    return Err("connection refused".to_owned());
                }
                inner(req).await
            })
        })
    };
    let (app, _auth, elapsed) = app_with(flaky);
    assert!(!sent_to(&start_from(&app, "192.168.1.10", None).await).contains("loginError="));
    // The hour is over, the provider is gone: the document held is used.
    elapsed.fetch_add(3601, Ordering::SeqCst);
    down.store(true, Ordering::SeqCst);
    let before = seen.load(Ordering::SeqCst);
    assert!(!sent_to(&start_from(&app, "192.168.1.10", None).await).contains("loginError="));
    assert_eq!(seen.load(Ordering::SeqCst), before + 1, "one try");
    // Not again for a minute (the short wait is for when nothing is held).
    elapsed.fetch_add(59, Ordering::SeqCst);
    assert!(!sent_to(&start_from(&app, "192.168.1.10", None).await).contains("loginError="));
    assert_eq!(seen.load(Ordering::SeqCst), before + 1, "no try at 59 s");
    elapsed.fetch_add(2, Ordering::SeqCst);
    let _ = start_from(&app, "192.168.1.10", None).await;
    assert_eq!(seen.load(Ordering::SeqCst), before + 2, "a try at 61 s");
}

async fn start_from(
    app: &Router,
    peer: &str,
    forwarded_for: Option<&str>,
) -> axum::http::Response<Body> {
    let mut req = Request::get("/api/v1/auth/oidc/fake/start");
    if let Some(f) = forwarded_for {
        req = req.header("x-forwarded-for", f);
    }
    app.clone()
        .oneshot(from_peer(peer, req.body(Body::empty()).unwrap()))
        .await
        .unwrap()
}

/// REQ: API-004 (ADR-258) — one client address can have only so many sign-ins in progress; past
/// that its `/start` is answered 429 with `Retry-After`, while another address still gets one, and
/// what the first started stays valid.
#[tokio::test]
async fn api_004_one_client_cannot_fill_the_flow_table() {
    let h = harness(Settings::default());
    let mut states = Vec::new();
    for _ in 0..20 {
        let r = start_from(&h.app, "192.168.1.10", None).await;
        assert_eq!(r.status(), StatusCode::FOUND);
        states.push(r);
    }
    let r = start_from(&h.app, "192.168.1.10", None).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=600).contains(&wait), "Retry-After {wait}");
    // Somebody else is unaffected, and the first client's earlier flows were not evicted.
    let other = start_from(&h.app, "192.168.1.11", None).await;
    assert_eq!(other.status(), StatusCode::FOUND);
    let to = states[0].headers()["location"].to_str().unwrap().to_owned();
    let (state, nonce) = (query_param(&to, "state"), query_param(&to, "nonce"));
    let cookie = set_cookie(&states[0], "wayline_oidc").unwrap();
    h.codes.lock().unwrap().insert(
        "c1".into(),
        (
            "sub-x".into(),
            "xavier".into(),
            vec!["family".into()],
            nonce,
        ),
    );
    let done = h
        .app
        .clone()
        .oneshot(from_peer(
            "192.168.1.10",
            Request::get(format!(
                "/api/v1/auth/oidc/fake/callback?code=c1&state={state}"
            ))
            .header("cookie", cookie)
            .body(Body::empty())
            .unwrap(),
        ))
        .await
        .unwrap();
    assert!(
        done.headers()["location"]
            .to_str()
            .unwrap()
            .starts_with("/#/"),
        "a flow started before the cap still completes"
    );
    // Finishing one makes room for one more.
    let again = start_from(&h.app, "192.168.1.10", None).await;
    assert_eq!(again.status(), StatusCode::FOUND);
}

/// REQ: API-004 (ADR-258) — the client is the address the API uses elsewhere: behind a trusted
/// proxy the forwarded client, and a forwarded header from anyone else is not believed.
#[tokio::test]
async fn api_004_the_flow_cap_follows_the_client_behind_a_trusted_proxy() {
    let h = harness(Settings {
        trusted_proxies: vec![net("10.0.0.1", 32)],
        ..Settings::default()
    });
    for _ in 0..20 {
        let r = start_from(&h.app, "10.0.0.1", Some("203.0.113.5")).await;
        assert_eq!(r.status(), StatusCode::FOUND);
    }
    assert_eq!(
        start_from(&h.app, "10.0.0.1", Some("203.0.113.5"))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another client behind the same proxy has its own room.
    assert_eq!(
        start_from(&h.app, "10.0.0.1", Some("203.0.113.6"))
            .await
            .status(),
        StatusCode::FOUND
    );
    // A peer that is not a proxy can't choose its address with a header.
    for n in 0..20 {
        let who = format!("198.51.100.{n}");
        assert_eq!(
            start_from(&h.app, "192.168.1.50", Some(&who))
                .await
                .status(),
            StatusCode::FOUND
        );
    }
    assert_eq!(
        start_from(&h.app, "192.168.1.50", Some("198.51.100.99"))
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

/// REQ: API-004 (ADR-258) — addresses in one IPv6 /64 share a client's room (a host has many).
#[tokio::test]
async fn api_004_the_flow_cap_counts_an_ipv6_prefix_as_one_client() {
    let h = harness(Settings::default());
    for n in 0..20 {
        let peer = format!("2001:db8:1:2::{n:x}");
        assert_eq!(
            start_from(&h.app, &peer, None).await.status(),
            StatusCode::FOUND
        );
    }
    assert_eq!(
        start_from(&h.app, "2001:db8:1:2:ffff::1", None)
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        start_from(&h.app, "2001:db8:1:3::1", None).await.status(),
        StatusCode::FOUND
    );
}

/// REQ: API-004 (ADR-258) — the table as a whole is still bounded, and a full table doesn't evict.
#[tokio::test]
async fn api_004_the_whole_flow_table_is_still_bounded() {
    let h = harness(Settings::default());
    // 50 clients with 20 flows each: 1000.
    for c in 0..50 {
        let peer = format!("172.16.{}.{}", c / 200, c % 200 + 1);
        for _ in 0..20 {
            assert_eq!(
                start_from(&h.app, &peer, None).await.status(),
                StatusCode::FOUND
            );
        }
    }
    let r = start_from(&h.app, "172.17.0.1", None).await;
    assert_eq!(r.status(), StatusCode::FOUND);
    assert!(
        r.headers()["location"]
            .to_str()
            .unwrap()
            .contains("loginError="),
        "a full table sends the browser back with a message"
    );
}

/// REQ: API-004, AGT-008 (ADR-258) — a provider that rotates its keys is followed: a token signed
/// with a key the node hasn't seen is refused until the refresh window has passed, and the first
/// one after it fetches the new key set; the window holds for a failed fetch too.
#[tokio::test]
async fn agt_008_a_rotated_key_is_picked_up_after_the_refresh_window() {
    let h = harness(Settings::default());
    h.auth
        .state()
        .create_oidc_user("alice", "operator", "fake", "sub-alice", 1)
        .unwrap();
    let token = access_token(&mcp_claims("sub-alice"));
    // The provider hasn't published the key yet.
    h.jwks_open.store(false, Ordering::SeqCst);
    assert_eq!(
        mcp_call(&h.app, &token, list_tools()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let first = h.fetches.load(Ordering::SeqCst);
    // It does, and a client retries: inside the window nothing is asked of the provider.
    h.jwks_open.store(true, Ordering::SeqCst);
    h.advance(super::REFRESH_AFTER_SUCCESS.as_secs() - 1);
    assert_eq!(
        mcp_call(&h.app, &token, list_tools()).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.fetches.load(Ordering::SeqCst),
        first,
        "no fetch inside the window"
    );
    // After it, the new key set is fetched and the token is good.
    h.advance(2);
    assert_eq!(
        mcp_call(&h.app, &token, list_tools()).await.status(),
        StatusCode::OK
    );
    assert!(h.fetches.load(Ordering::SeqCst) > first);
}

/// REQ: API-004 (ADR-258) — a provider that doesn't answer, with nothing held, is asked again once
/// in ten seconds, not on each request, and what the people who wait are told is why it failed.
#[tokio::test]
async fn api_004_a_provider_that_is_down_is_not_asked_on_every_request() {
    let fetches = Arc::new(AtomicUsize::new(0));
    let down: Fetch = {
        let seen = Arc::clone(&fetches);
        Arc::new(move |_req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("connection refused".to_owned()) })
        })
    };
    let (app, auth, elapsed) = app_with(down);
    for _ in 0..5 {
        let r = start_from(&app, "192.168.1.10", None).await;
        assert!(sent_to(&r).contains("loginError="));
    }
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        1,
        "one try inside the window"
    );
    // The reason is kept for the others, with when it will be tried again.
    let who: std::net::IpAddr = "192.168.1.10".parse().unwrap();
    let oidc = auth.oidc().unwrap();
    let told = oidc.start("fake", "/#/", who).await.unwrap_err().detail;
    assert!(told.contains("the provider did not answer"), "{told}");
    assert!(!told.contains("connection refused"), "{told}");
    assert!(told.contains("trying again in"), "{told}");
    elapsed.fetch_add(9, Ordering::SeqCst);
    let _ = start_from(&app, "192.168.1.10", None).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 1, "not at 9 s");
    elapsed.fetch_add(1, Ordering::SeqCst);
    let _ = start_from(&app, "192.168.1.10", None).await;
    assert_eq!(fetches.load(Ordering::SeqCst), 2, "another at 10 s");
}

/// REQ: API-004 (ADR-258) — a sign-in that was not finished stops counting after ten minutes.
#[tokio::test]
async fn api_004_an_unfinished_sign_in_stops_counting_after_ten_minutes() {
    let h = harness(Settings::default());
    for _ in 0..20 {
        assert_eq!(
            start_from(&h.app, "192.168.1.10", None).await.status(),
            StatusCode::FOUND
        );
    }
    let r = start_from(&h.app, "192.168.1.10", None).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    h.advance(599);
    let r = start_from(&h.app, "192.168.1.10", None).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(wait, 1, "the oldest one has a second left");
    h.advance(2);
    assert_eq!(
        start_from(&h.app, "192.168.1.10", None).await.status(),
        StatusCode::FOUND
    );
}

/// REQ: API-004 (ADR-258) — a loopback or unspecified address is not counted for the per-client
/// limit (a proxy on this host that isn't listed would make everyone one client); the table's
/// own bound of 1,000 still applies.
#[tokio::test]
async fn api_004_the_flow_cap_does_not_count_a_loopback_address() {
    let h = harness(Settings::default());
    for peer in ["127.0.0.1", "::1", "::ffff:127.0.0.1", "0.0.0.0"] {
        for _ in 0..25 {
            let r = start_from(&h.app, peer, None).await;
            assert_eq!(r.status(), StatusCode::FOUND, "{peer}");
            assert!(!sent_to(&r).contains("loginError="), "{peer}");
        }
    }
    // 100 are in progress; fill the rest of the table from loopback and see the bound.
    for _ in 0..900 {
        assert!(!sent_to(&start_from(&h.app, "127.0.0.1", None).await).contains("loginError="));
    }
    let full = start_from(&h.app, "127.0.0.1", None).await;
    assert!(sent_to(&full).contains("loginError="), "the table is full");
}

/// REQ: API-004 (ADR-258) — a refused start is logged once a minute (the line names the proxy
/// setting), and nothing is logged for a start that was not refused.
#[tokio::test]
async fn api_004_a_refused_start_is_noted_once_a_minute() {
    let h = harness(Settings::default());
    let oidc = Arc::clone(h.auth.oidc().unwrap());
    for _ in 0..20 {
        let _ = start_from(&h.app, "192.168.1.10", None).await;
    }
    // Nobody was refused, so the slot is free (this call takes it; the next harness starts clean).
    assert!(oidc.refusal_due((oidc.now)()));
    let h = harness(Settings::default());
    let oidc = Arc::clone(h.auth.oidc().unwrap());
    for _ in 0..20 {
        let _ = start_from(&h.app, "192.168.1.10", None).await;
    }
    assert_eq!(
        start_from(&h.app, "192.168.1.10", None).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(
        !oidc.refusal_due((oidc.now)()),
        "the refusal was noted just now"
    );
    h.advance(59);
    assert!(!oidc.refusal_due((oidc.now)()));
    h.advance(2);
    assert!(
        oidc.refusal_due((oidc.now)()),
        "a minute later it may be noted again"
    );
}

/// A failure text as a provider's HTTP client can make it: an address, a URL, and a lot of it.
fn long_failure() -> String {
    format!(
        "connect 10.0.0.5:8443: Connection refused (os error 111); GET \
         https://idp.internal.example/.well-known/openid-configuration?token=abc failed: {}",
        "x".repeat(5000)
    )
}

/// REQ: API-004 (ADR-258) — what the sign-in page says of a provider that did not answer is a short
/// class and when the next try is: no address, no URL, no raw error text, and a bounded length.
/// The whole cause goes to the log (see the next test).
#[tokio::test]
async fn api_004_the_sign_in_page_says_why_in_a_few_words() {
    let long = long_failure();
    let down: Fetch = Arc::new(move |_req: Request<Vec<u8>>| {
        let why = long.clone();
        Box::pin(async move { Err(why) })
    });
    let (app, auth, _elapsed) = app_with(down);
    let first = sent_to(&start_from(&app, "192.168.1.10", None).await);
    let who: std::net::IpAddr = "192.168.1.10".parse().unwrap();
    let again = auth
        .oidc()
        .unwrap()
        .start("fake", "/#/", who)
        .await
        .unwrap_err()
        .detail;
    assert!(first.contains("loginError="), "{first}");
    assert!(first.len() < 600, "the redirect is {} bytes", first.len());
    for told in [&first, &again] {
        for leaked in [
            "10.0.0.5",
            "8443",
            "http",
            "internal.example",
            "os%20error",
            "os error",
            "xxxx",
        ] {
            assert!(!told.contains(leaked), "{leaked} on the page: {told}");
        }
    }
    assert!(
        again.chars().count() <= 160,
        "{} chars: {again}",
        again.chars().count()
    );
    assert!(again.contains("the provider did not answer"), "{again}");
    assert!(again.contains("trying again in"), "{again}");
}

/// REQ: API-004 (ADR-258) — a fetch that never answers ends at the limit and counts as a failed
/// one: the gate is let go, the window starts, the page says it was too slow, and the cause for the
/// log says it timed out.
#[tokio::test]
async fn api_004_a_fetch_that_never_answers_ends_and_counts_as_a_failed_one() {
    let seen = Arc::new(AtomicUsize::new(0));
    let stuck: Fetch = {
        let seen = Arc::clone(&seen);
        Arc::new(move |_req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::pending())
        })
    };
    let (app, auth, elapsed) = app_with_limit(stuck, Some(std::time::Duration::from_millis(50)));
    let waiting = std::time::Duration::from_secs(10);
    let r = tokio::time::timeout(waiting, start_from(&app, "192.168.1.10", None))
        .await
        .expect("the request ends; the provider's silence does not hold it");
    assert!(sent_to(&r).contains("loginError="));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    // The window began: the next callers are told, and the provider is not asked again.
    let who: std::net::IpAddr = "192.168.1.10".parse().unwrap();
    let oidc = auth.oidc().unwrap();
    let told = tokio::time::timeout(waiting, oidc.start("fake", "/#/", who))
        .await
        .expect("the gate was let go")
        .unwrap_err()
        .detail;
    assert!(told.contains("did not answer in time"), "{told}");
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "no second try inside the window"
    );
    elapsed.fetch_add(10, Ordering::SeqCst);
    let r = tokio::time::timeout(waiting, start_from(&app, "192.168.1.10", None))
        .await
        .expect("and the next try ends too");
    assert!(sent_to(&r).contains("loginError="));
    assert_eq!(seen.load(Ordering::SeqCst), 2, "a try after the window");
}

/// REQ: API-004 (ADR-258) — a fetch that panics does not hang its callers and leaves its window
/// (the one that began when the fetch did): the provider is not asked again at once, and is asked
/// again when the window is over.
#[tokio::test]
async fn api_004_a_fetch_that_panics_leaves_its_window() {
    let seen = Arc::new(AtomicUsize::new(0));
    let broken: Fetch = {
        let seen = Arc::clone(&seen);
        Arc::new(move |_req: Request<Vec<u8>>| {
            seen.fetch_add(1, Ordering::SeqCst);
            Box::pin(
                async move { std::panic::resume_unwind(Box::new("the stub provider panicked")) },
            )
        })
    };
    let (app, auth, elapsed) = app_with(broken);
    let waiting = std::time::Duration::from_secs(10);
    let r = tokio::time::timeout(waiting, start_from(&app, "192.168.1.10", None))
        .await
        .expect("a panic in the fetch does not hang the request");
    assert!(sent_to(&r).contains("loginError="));
    assert_eq!(seen.load(Ordering::SeqCst), 1);
    let who: std::net::IpAddr = "192.168.1.10".parse().unwrap();
    let told = auth
        .oidc()
        .unwrap()
        .start("fake", "/#/", who)
        .await
        .unwrap_err()
        .detail;
    assert!(told.contains("trying again in"), "{told}");
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "the window began with the fetch"
    );
    elapsed.fetch_add(9, Ordering::SeqCst);
    let _ = start_from(&app, "192.168.1.10", None).await;
    assert_eq!(seen.load(Ordering::SeqCst), 1, "not at 9 s");
    elapsed.fetch_add(1, Ordering::SeqCst);
    let _ = start_from(&app, "192.168.1.10", None).await;
    assert_eq!(seen.load(Ordering::SeqCst), 2, "a try at 10 s");
}

/// REQ: API-004 (ADR-258) — a held document keeps serving while the provider is down, but only until
/// a day after its hour is over; after that the caller is told, as with nothing held.
#[tokio::test]
async fn api_004_a_held_document_is_served_for_a_day_past_its_hour_and_no_longer() {
    let (flaky, seen, down) = flaky_provider();
    let (app, _auth, elapsed) = app_with(flaky);
    let told = |r: &axum::http::Response<Body>| sent_to(r).contains("loginError=");
    assert!(!told(&start_from(&app, "192.168.1.10", None).await));
    down.store(true, Ordering::SeqCst);
    // Just inside the cap (an hour and a day): a try is made, it fails, the document serves.
    elapsed.fetch_add(3600 + 24 * 3600 - 10, Ordering::SeqCst);
    let before = seen.load(Ordering::SeqCst);
    assert!(!told(&start_from(&app, "192.168.1.10", None).await));
    assert_eq!(seen.load(Ordering::SeqCst), before + 1, "one try");
    elapsed.fetch_add(9, Ordering::SeqCst);
    assert!(
        !told(&start_from(&app, "192.168.1.10", None).await),
        "still held at 1 s inside the cap"
    );
    assert_eq!(seen.load(Ordering::SeqCst), before + 1, "inside its window");
    // Past it, nothing is served: the caller gets the error, and the provider is asked again once
    // the short wait for the case of nothing held is over.
    elapsed.fetch_add(2, Ordering::SeqCst);
    assert!(
        told(&start_from(&app, "192.168.1.10", None).await),
        "past the cap"
    );
    assert_eq!(seen.load(Ordering::SeqCst), before + 2, "asked again");
    // The provider comes back: signing in works again.
    down.store(false, Ordering::SeqCst);
    elapsed.fetch_add(10, Ordering::SeqCst);
    assert!(!told(&start_from(&app, "192.168.1.10", None).await));
}

/// REQ: API-004 (ADR-258) — a loopback address in `X-Forwarded-For` from a peer that is not a listed
/// proxy is not believed: the peer is counted and capped like any other client.
#[tokio::test]
async fn api_004_a_forwarded_loopback_address_from_an_untrusted_peer_is_counted() {
    let h = harness(Settings::default());
    for _ in 0..20 {
        let r = start_from(&h.app, "192.168.1.50", Some("127.0.0.1")).await;
        assert_eq!(r.status(), StatusCode::FOUND);
    }
    let r = start_from(&h.app, "192.168.1.50", Some("127.0.0.1")).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
}

/// REQ: API-004 (ADR-258) — a failed fetch keeps its whole cause for the log (the line that is
/// logged carries it) and gives the page a fixed class by what went wrong: nothing came back, the
/// answer was not a discovery document, an HTTP status was an error.
#[tokio::test]
async fn api_004_the_cause_of_a_failed_fetch_goes_to_the_log_and_has_a_class() {
    let clock: super::Clock = Arc::new(std::time::Instant::now);
    let provider = fake_provider();
    let long = long_failure();
    let silent: Fetch = {
        let long = long.clone();
        Arc::new(move |_req: Request<Vec<u8>>| {
            let why = long.clone();
            Box::pin(async move { Err(why) })
        })
    };
    let f = super::fetch_provider(&silent, &clock, &provider)
        .await
        .unwrap_err();
    assert_eq!(f.class, "the provider did not answer");
    assert!(
        f.cause.contains(&long),
        "the whole text is kept: {}",
        f.cause
    );
    let line = super::failure_note("fake", &f, std::time::Duration::from_secs(10));
    assert!(line.contains(&long) && line.contains("`fake`"), "{line}");
    assert!(line.contains("10 s"), "{line}");
    // An answer that is not a discovery document, and one that is an error status.
    for (status, body) in [
        (200_u16, b"<html>not json</html>".to_vec()),
        (404, b"{}".to_vec()),
    ] {
        let odd: Fetch = Arc::new(move |_req: Request<Vec<u8>>| {
            let body = body.clone();
            Box::pin(async move {
                Ok(axum::http::Response::builder()
                    .status(status)
                    .body(body)
                    .unwrap())
            })
        });
        let f = super::fetch_provider(&odd, &clock, &provider)
            .await
            .unwrap_err();
        assert_eq!(
            f.class, "the provider's answer was not understood",
            "{status}"
        );
    }
}
