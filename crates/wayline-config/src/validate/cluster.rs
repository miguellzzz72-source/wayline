use super::Report;
use crate::schema::Config;

/// The largest `cluster.git.max_bytes` (64 MiB). REQ: CLU-003 (ADR-253).
const GIT_MAX_BYTES_CEILING: u64 = 64 * 1024 * 1024;

/// Whether `url` is a plain `http://` URL whose host is this machine itself: exactly
/// `127.0.0.1`, `localhost` or `[::1]`, with an optional port, then `/` or the end, and no
/// user information. Anything else (a longer name that starts the same way, a name after an
/// `@`) is not loopback. REQ: CLU-003 (ADR-253).
fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split_once('/').map_or(rest, |(a, _)| a);
    let (host, tail) = if authority.starts_with('[') {
        match authority.find(']') {
            Some(i) => authority.split_at(i + 1),
            None => return false,
        }
    } else {
        authority
            .find(':')
            .map_or((authority, ""), |i| authority.split_at(i))
    };
    let port_ok = tail.is_empty()
        || tail.strip_prefix(':').is_some_and(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
        });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]") && port_ok
}

// REQ: CLU-001 — the cluster port can't share an address with a listener (both default to
// 8443 for DoH and the cluster channel).
pub(super) fn validate(cfg: &Config, r: &mut Report) {
    if !matches!(cfg.cluster.config_source.as_str(), "file" | "gitops") {
        r.err("cluster.config_source", "must be `file` or `gitops`");
    }
    // REQ: CLU-009 — automatic cluster creation and joining (Helm).
    let c = &cfg.cluster;
    if let Some(init) = &c.init {
        if init.advertise.is_empty() {
            r.err(
                "cluster.init.advertise",
                "needs at least one URL peers can reach",
            );
        }
        if !matches!(init.config_authority.as_str(), "api" | "gitops") {
            r.err("cluster.init.config_authority", "must be `api` or `gitops`");
        }
        if c.join_url.is_some() {
            r.err(
                "cluster.join_url",
                "a node either creates a cluster (init) or joins one",
            );
        }
    }
    if c.join_url.is_some() && c.bootstrap_secret_file.is_none() {
        r.err(
            "cluster.join_url",
            "needs bootstrap_secret_file (the shared join secret)",
        );
    }
    if c.ephemeral && c.join_url.is_none() {
        r.warn("cluster.ephemeral only applies when joining with join_url");
    }
    if c.ephemeral_ttl_secs < 60 {
        r.err("cluster.ephemeral_ttl_secs", "must be at least 60");
    }
    // REQ: CLU-003 (ADR-049) — the Git config source.
    if let Some(g) = &c.git {
        let repo = g.repo.as_str();
        if !repo.starts_with("https://") && !is_loopback_http(repo) {
            r.err(
                "cluster.git.repo",
                "must be an https:// URL (plain http only on this host, for testing)",
            );
        }
        let path = g.path.as_str();
        if path.is_empty() || path.starts_with('/') || path.split('/').any(|p| p == "..") {
            r.err(
                "cluster.git.path",
                "must be a file inside the repository, e.g. wayline/shared.toml",
            );
        }
        if g.git_ref.as_str().is_empty() {
            r.err("cluster.git.ref", "must name a branch, tag, or commit");
        }
        if g.poll_secs < 5 {
            r.err("cluster.git.poll_secs", "must be at least 5");
        }
        // REQ: CLU-003 (ADR-253) — a fetch may inflate 16 times `max_bytes` in all, so the
        // setting has a ceiling: 64 MiB for one file is far beyond a settings file, and 16 times
        // it (1 GiB) still fits an address space of 32 bits.
        if g.max_bytes.bytes() > GIT_MAX_BYTES_CEILING {
            r.err("cluster.git.max_bytes", "must be at most 64MiB");
        }
        if g.require_signed && g.allowed_signers_file.is_none() {
            r.err(
                "cluster.git.allowed_signers_file",
                "require_signed needs the allowed signers",
            );
        }
    }
    let Ok(addr) = cfg.cluster.listen.as_str().parse::<std::net::SocketAddr>() else {
        r.err(
            "cluster.listen",
            "must be an address and port, e.g. 0.0.0.0:8443",
        );
        return;
    };
    // REQ: CLU-009. An ephemeral member that joins with `join_url` never opens the port.
    let opens = !(cfg.cluster.ephemeral && cfg.cluster.join_url.is_some()) || cfg.cluster.eligible;
    for (i, l) in cfg.listen.iter().enumerate() {
        if opens
            && matches!(
                l.proto,
                crate::ListenProto::Tcp | crate::ListenProto::Dot | crate::ListenProto::Doh
            )
            && l.addr.socket().is_some_and(|a| a.port() == addr.port())
        {
            r.warn(format!(
                "cluster.listen: listen[{i}] also uses TCP port {}; the cluster port opens only after `wayline cluster init|join`, and will then fail to bind",
                addr.port()
            ));
        }
    }
}
