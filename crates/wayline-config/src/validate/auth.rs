use super::Report;
use crate::schema::Config;
use std::collections::HashSet;

// REQ: API-003
pub(super) fn validate(cfg: &Config, r: &mut Report) {
    let a = &cfg.auth;
    if a.session_ttl_hours == 0 || a.session_ttl_hours > 24 * 366 {
        r.err("auth.session_ttl_hours", "must be 1 to 8784 (a year)");
    }
    if a.session_idle_hours == 0 || a.session_idle_hours > a.session_ttl_hours {
        r.err(
            "auth.session_idle_hours",
            "must be at least 1 and at most auth.session_ttl_hours",
        );
    }
    if a.allow_insecure_basic {
        r.warn("auth.allow_insecure_basic: passwords sent with HTTP Basic cross the network in the clear");
    }
    // REQ: API-003 (ADR-149)
    if let Some(t) = &cfg.api.tls {
        match (t.self_signed, &t.cert, &t.key) {
            (true, None, None) | (false, Some(_), Some(_)) => {}
            (true, _, _) => r.err(
                "api.tls",
                "self_signed = true makes its own certificate: leave out cert and key",
            ),
            (false, _, _) => r.err(
                "api.tls",
                "set self_signed = true, or both cert and key (PEM files)",
            ),
        }
    }
    oidc(&a.oidc, r);
}

// REQ: API-004
fn oidc(o: &crate::OidcConfig, r: &mut Report) {
    let url = o.public_url.as_str();
    if !o.provider.is_empty() {
        let ok = (url.starts_with("https://") || url.starts_with("http://"))
            && url.split_once("://").is_some_and(|(_, rest)| {
                !rest.is_empty() && !rest.trim_end_matches('/').contains('/')
            });
        if !ok {
            r.err(
                "auth.oidc.public_url",
                "required with providers: the address people open the UI at, like https://dns.example.com (no path)",
            );
        } else if url.starts_with("http://") {
            r.warn("auth.oidc.public_url: plain HTTP; providers may refuse http redirect URIs except for localhost");
        }
    }
    // REQ: AGT-008 (T7.4) — MCP sign-in uses one of the configured providers.
    if !o.mcp_provider.is_empty() && !o.provider.iter().any(|p| p.id == o.mcp_provider) {
        r.err(
            "auth.oidc.mcp_provider",
            format!(
                "`{}` isn't the id of an [[auth.oidc.provider]]",
                o.mcp_provider.as_str()
            ),
        );
    }
    if o.disable_local_login && o.provider.is_empty() {
        r.err(
            "auth.oidc.disable_local_login",
            "needs at least one [[auth.oidc.provider]]: otherwise only break-glass admins could sign in",
        );
    }
    // REQ: API-004 (issue #63) — no address may then use a password: with the provider down,
    // nobody can sign in (the way back is a config edit and a restart).
    if o.disable_local_login && o.allowed_admin_networks.is_empty() {
        r.warn("auth.oidc.allowed_admin_networks: empty while disable_local_login is on, so nobody can sign in with a password if the provider is down");
    }
    // REQ: API-004 (issue #193, ADR-263) — `auto_start` is only a hint to the sign-in page, and a warning, never an
    // error: with other than one provider, or with the password form open to everyone, the page is as without it.
    if o.auto_start && o.provider.len() != 1 {
        r.warn(format!(
            "auth.oidc.auto_start: has no effect: it needs exactly one [[auth.oidc.provider]] (this configuration has {})",
            o.provider.len()
        ));
    } else if o.auto_start && !o.disable_local_login {
        r.warn("auth.oidc.auto_start: has no effect while disable_local_login is off: the sign-in page offers the password form to everyone, and auto_start never takes a form away");
    }
    let mut ids = HashSet::new();
    for (n, p) in o.provider.iter().enumerate() {
        let at = format!("auth.oidc.provider[{n}]");
        let id = p.id.as_str();
        if id.is_empty()
            || id.len() > 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            r.err(format!("{at}.id"), "1-32 lowercase letters, digits, or -");
        }
        if !ids.insert(id) {
            r.err(format!("{at}.id"), format!("duplicate provider `{id}`"));
        }
        let issuer = p.issuer.as_str();
        if !(issuer.starts_with("https://") || issuer.starts_with("http://")) {
            r.err(format!("{at}.issuer"), "must be an http(s) URL");
        } else if issuer.starts_with("http://") {
            r.warn(format!(
                "{at}.issuer: plain HTTP is only safe for local testing"
            ));
        }
        if p.client_id.is_empty() {
            r.err(format!("{at}.client_id"), "must not be empty");
        }
        if p.client_secret.is_some() && p.client_secret_file.is_some() {
            r.err(
                format!("{at}.client_secret_file"),
                "set client_secret or client_secret_file, not both",
            );
        }
        if !p.scopes.iter().any(|s| s.as_str() == "openid") {
            r.err(format!("{at}.scopes"), "must include `openid`");
        }
        if p.role.is_empty() && p.default_role.is_none() {
            r.warn(format!(
                "{at}: no [[...role]] rules and no default_role: nobody can sign in with `{id}`"
            ));
        }
    }
}
