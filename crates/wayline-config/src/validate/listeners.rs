use super::Report;
use crate::schema::CONFIG_VERSION;
use crate::schema::Config;
use std::collections::HashSet;

fn node(cfg: &Config, r: &mut Report) {
    if cfg.config_version != CONFIG_VERSION {
        r.err(
            "config_version",
            format!(
                "unsupported version {} (this build supports {CONFIG_VERSION})",
                cfg.config_version
            ),
        );
    }
    if cfg.node.workers > 1024 {
        r.err("node.workers", "must be at most 1024 (0 = auto)");
    }
    if cfg.node.data_dir.is_empty() {
        r.err("node.data_dir", "must not be empty");
    }
}

/// REQ: DNS-001 (ADR-236) — Linux `dev_valid_name` (`IFNAMSIZ - 1` = 15 bytes, no whitespace,
/// `/`, or `:`, and not `.` or `..`).
pub fn valid_interface_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 15
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

/// REQ: DNS-001 (ADR-236) — whether `s` names a loopback interface (`lo` or `lo0`, `lo1`, ...),
/// without misclassifying names like `local0` or `longhorn0`.
pub fn is_loopback_interface_name(s: &str) -> bool {
    s == "lo"
        || s.strip_prefix("lo")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn listener_interface(
    l: &crate::schema::Listener,
    p: &str,
    any_iface: &mut HashSet<(crate::ListenProto, std::net::SocketAddr)>,
    bound_iface: &mut HashSet<(crate::ListenProto, std::net::SocketAddr)>,
    r: &mut Report,
) {
    if let Some(name) = l.interface.as_deref() {
        if l.addr.is_unix() {
            r.err(format!("{p}.interface"), "not valid for a unix socket");
        } else if !valid_interface_name(name) {
            r.err(
                format!("{p}.interface"),
                "must be a valid network interface name (1–15 ASCII characters, no whitespace, `/`, or `:`)",
            );
        } else if let Some(sa) = l.addr.socket()
            && sa.ip().to_canonical().is_loopback()
            && !is_loopback_interface_name(name)
        {
            r.warn(format!(
                "{p}.interface: loopback address {} paired with non-loopback interface `{name}`",
                sa.ip()
            ));
        }
        if let Some(sa) = l.addr.socket() {
            if any_iface.contains(&(l.proto, sa)) {
                r.err(
                    format!("{p}.interface"),
                    format!(
                        "cannot mix an all-interfaces listener and an interface-bound listener on {:?} {}",
                        l.proto, l.addr
                    ),
                );
            }
            bound_iface.insert((l.proto, sa));
        }
    } else if let Some(sa) = l.addr.socket() {
        if bound_iface.contains(&(l.proto, sa)) {
            r.err(
                p,
                format!(
                    "cannot mix an all-interfaces listener and an interface-bound listener on {:?} {}",
                    l.proto, l.addr
                ),
            );
        }
        any_iface.insert((l.proto, sa));
    }
}

fn listeners(cfg: &Config, r: &mut Report) {
    if cfg.listen.is_empty() {
        r.err("listen", "at least one listener is required");
    }
    let mut seen = HashSet::new();
    let mut any_iface = HashSet::new();
    let mut bound_iface = HashSet::new();
    for (i, l) in cfg.listen.iter().enumerate() {
        let p = format!("listen[{i}]");
        let iface = l.interface.as_deref();
        if !seen.insert((l.proto, l.addr.clone(), iface)) {
            let suffix = iface.map_or_else(String::new, |name| format!(" on interface `{name}`"));
            r.err(
                &p,
                format!("duplicate listener {:?} on {}{suffix}", l.proto, l.addr),
            );
        }
        listener_interface(l, &p, &mut any_iface, &mut bound_iface, r);
        // REQ: DNS-003 (ADR-194) — forgetting `tls` on a `doh` listener still gives today's
        // message unless `plain_http = true` opts in explicitly.
        let plain_doh = l.proto == crate::ListenProto::Doh && l.plain_http;
        if l.proto.needs_tls() && l.tls.is_none() && !plain_doh {
            r.err(
                format!("{p}.tls"),
                "required for dot, doh, doh3, and doq listeners",
            );
        }
        if !l.proto.needs_tls() && l.tls.is_some() {
            r.err(
                format!("{p}.tls"),
                "only valid for dot, doh, doh3, and doq listeners",
            );
        }
        if let Some(path) = &l.path {
            if !l.proto.is_http() {
                r.err(format!("{p}.path"), "only valid for doh and doh3 listeners");
            } else if !path.starts_with('/') {
                r.err(format!("{p}.path"), "must start with `/`");
            }
        }
        if l.proxy_protocol && !l.proto.is_tcp_based() {
            r.err(
                format!("{p}.proxy_protocol"),
                "only valid for tcp, dot, and doh listeners",
            );
        }
        plain_http(l, &p, r);
        behind_proxies(l, &p, r);
        if l.proto == crate::ListenProto::Udp {
            if l.max_connections.is_some() {
                r.err(
                    format!("{p}.max_connections"),
                    "not valid for udp listeners",
                );
            }
            if l.max_connections_per_address.is_some() {
                r.err(
                    format!("{p}.max_connections_per_address"),
                    "not valid for udp listeners",
                );
            }
        }
        if l.max_connections == Some(0) {
            r.err(format!("{p}.max_connections"), "must be at least 1");
        }
    }
}

/// REQ: DNS-003 (ADR-194) — a plain-HTTP `doh` listener for a TLS-terminating proxy on the same
/// host: only on loopback or a Unix socket, never with `tls`, and always with a client-address
/// source (`proxy_protocol` or `x_forwarded_for`).
fn plain_http(l: &crate::schema::Listener, p: &str, r: &mut Report) {
    let doh = l.proto == crate::ListenProto::Doh;
    if l.plain_http {
        if doh {
            if l.tls.is_some() {
                r.err(
                    format!("{p}.plain_http"),
                    "set `tls` or `plain_http`, not both",
                );
            }
            if !l.addr.is_loopback() && !l.addr.is_unix() {
                r.err(
                    format!("{p}.addr"),
                    "a plain_http listener must listen on loopback (127.0.0.0/8 or ::1) or a unix socket, e.g. 127.0.0.1:8053: plain HTTP must not cross a network",
                );
            }
            if !l.proxy_protocol && !l.x_forwarded_for {
                r.err(
                    format!("{p}.plain_http"),
                    "needs the client's address from the proxy: set `proxy_protocol = true` or `x_forwarded_for = true`",
                );
            }
        } else {
            r.err(format!("{p}.plain_http"), "only valid for doh listeners");
        }
    }
    if let Some(path) = l.addr.unix_path() {
        if !(doh && l.plain_http) {
            r.err(
                format!("{p}.addr"),
                "a unix socket is only valid for a doh listener with `plain_http`",
            );
        // REQ: DNS-003. Check the Unix target's path syntax even on a Windows
        // workstation running an offline configuration check.
        } else if !path.as_os_str().as_encoded_bytes().starts_with(b"/") {
            r.err(
                format!("{p}.addr"),
                "a unix socket needs an absolute path, e.g. unix:/run/wayline/doh.sock",
            );
        }
    }
    if let Some(m) = &l.unix_mode {
        if !l.addr.is_unix() {
            r.err(format!("{p}.unix_mode"), "only valid for a unix socket");
        } else if let Some(mode) = crate::parse_octal_mode(m.as_str()) {
            if mode & 0o002 != 0 {
                r.warn(format!(
                    "{p}.unix_mode: `{m}` lets every local user connect and name any client"
                ));
            }
        } else {
            r.err(
                format!("{p}.unix_mode"),
                "must be an octal mode such as 0660",
            );
        }
    }
}

/// REQ: DNS-003, DNS-020 (ADR-194) — a `doh` listener behind proxies the operator lists:
/// `trusted_proxies` goes with one source of client addresses (`proxy_protocol` or
/// `x_forwarded_for`), `x_forwarded_for` needs the list on address listeners (optional on a Unix
/// socket, where it only skips hops), and the list names proxies, not everyone.
fn behind_proxies(l: &crate::schema::Listener, p: &str, r: &mut Report) {
    let doh = l.proto == crate::ListenProto::Doh;
    if l.x_forwarded_for {
        if !doh {
            r.err(
                format!("{p}.x_forwarded_for"),
                "only valid for doh listeners",
            );
        } else if l.proxy_protocol {
            r.err(
                format!("{p}.x_forwarded_for"),
                "set `proxy_protocol` or `x_forwarded_for`, not both",
            );
        } else if l.trusted_proxies.is_empty() && !l.addr.is_unix() {
            r.err(
                format!("{p}.trusted_proxies"),
                "required with `x_forwarded_for`: list your proxies' addresses, e.g. [\"10.0.5.20/32\"]",
            );
        } else if l.max_connections_per_address.is_none() && !l.addr.is_unix() {
            r.warn(format!(
                "{p}.max_connections_per_address: with `x_forwarded_for` every connection is the proxy's; the default 32 may refuse it: raise it or set 0"
            ));
        }
    }
    if l.trusted_proxies.is_empty() {
        return;
    }
    if !doh || !(l.proxy_protocol || l.x_forwarded_for) {
        r.err(
            format!("{p}.trusted_proxies"),
            "only valid on a doh listener with `proxy_protocol` or `x_forwarded_for`",
        );
    } else if l.addr.is_unix() && !l.x_forwarded_for {
        r.err(
            format!("{p}.trusted_proxies"),
            "on a unix socket, `trusted_proxies` is only valid with `x_forwarded_for` (use `unix_mode` to restrict who connects)",
        );
    }
    let loopback = |ip: std::net::IpAddr| ip.to_canonical().is_loopback();
    for (j, n) in l.trusted_proxies.iter().enumerate() {
        let host = if n.addr.is_ipv4() { 32 } else { 128 };
        if n.prefix == 0 {
            r.err(
                format!("{p}.trusted_proxies[{j}]"),
                format!("`{n}` trusts every address: list only your proxies"),
            );
            continue;
        }
        if n.prefix < host {
            r.warn(format!(
                "{p}.trusted_proxies[{j}]: `{n}` is a network, not one proxy: every machine in it can name any client; list only your proxies"
            ));
        }
        // A loopback listener's peers are this host in the listener's own family: `127.0.0.0/8`
        // for an IPv4 one, `::1` for an IPv6 one.
        if let Some(sa) = l.addr.socket() {
            let sees_this_host = if sa.ip().to_canonical().is_ipv4() {
                let a = n.addr.to_canonical();
                (a.is_ipv4() && a.is_loopback()) || n.contains(std::net::Ipv4Addr::LOCALHOST.into())
            } else {
                n.contains(std::net::Ipv6Addr::LOCALHOST.into())
            };
            if loopback(sa.ip()) && !sees_this_host {
                r.warn(format!(
                    "{p}.trusted_proxies[{j}]: a loopback listener only sees this host; `{n}` never connects"
                ));
            }
        }
    }
}

pub(super) fn validate(cfg: &Config, r: &mut Report) {
    node(cfg, r);
    listeners(cfg, r);
}
