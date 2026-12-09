//! Upstream URLs (`spec/04` §2): the scheme picks the protocol.

use std::fmt;
use std::net::{IpAddr, SocketAddr};

use wayline_config::url_secrets::is_plain_scheme;

/// Upstream wire protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Protocol {
    /// Plain DNS over UDP, with TCP fallback on truncation.
    Udp,
    /// Plain DNS over TCP.
    Tcp,
    /// DNS over TLS (RFC 7858).
    Tls,
    /// DNS over HTTPS (RFC 8484).
    Https,
    /// REQ: UPS-002 (T7.7) — DNS over QUIC (RFC 9250).
    Quic,
    /// REQ: UPS-002 (T7.8) — DNS over HTTPS over HTTP/3.
    H3,
    /// REQ: UPS-012 (T7.15) — our own resolver, from the root servers down.
    Recursive,
    /// REQ: UPS-011 (T7.16) — a plugin's Unix socket (DNS over a stream).
    Unix,
    /// REQ: UPS-011 (T7.16) — a plugin program Wayline starts and supervises.
    Exec,
    /// REQ: UPS-003 (T7.24) — DNSCrypt v2 (from an `sdns://` stamp).
    DnsCrypt,
}

impl Protocol {
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Udp | Self::Tcp | Self::Recursive | Self::Unix | Self::Exec => 53,
            Self::Tls | Self::Quic => 853,
            Self::Https | Self::H3 | Self::DnsCrypt => 443,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
            Self::Tls => "tls",
            Self::Https => "https",
            Self::Quic => "quic",
            Self::H3 => "h3",
            Self::Recursive => "recursive",
            Self::Unix => "unix",
            Self::Exec => "exec",
            Self::DnsCrypt => "dnscrypt",
        })
    }
}

/// Server host: an IP literal or a hostname (which needs bootstrap resolution, UPS-009).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Host {
    Ip(IpAddr),
    Name(String),
}

/// A parsed upstream URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub protocol: Protocol,
    pub host: Host,
    pub port: u16,
    /// HTTP path for DoH (default `/dns-query`).
    pub path: String,
}

impl Endpoint {
    /// Parses `udp://1.1.1.1`, `tcp://[2606:4700::1111]:53`, `tls://dns.quad9.net`,
    /// `https://dns.google/dns-query`, ...
    pub fn parse(url: &str) -> Result<Self, String> {
        // REQ: API-002, UPS-011 (ADR-261) — a reason quotes the address whole (as `scheme://…`,
        // where a reader finds it and hides its login) or not at all, and never a piece of it (its
        // host, its port, what stands after an IPv6 address): a text with no scheme, or whose text
        // before `://` is no plain scheme name, is not found as an address, so it is not quoted.
        let (scheme, rest) = url
            .split_once("://")
            .ok_or("missing scheme (e.g. udp://9.9.9.9)")?;
        // REQ: UPS-011 — `unix:///path.sock` and `exec:///path/to/program`: an absolute path.
        if scheme == "unix" || scheme == "exec" {
            if !rest.starts_with('/') || rest.len() < 2 {
                return Err(format!(
                    "`{url}`: use an absolute path, e.g. {scheme}:///run/plugin{}",
                    if scheme == "unix" { ".sock" } else { "" }
                ));
            }
            return Ok(Self {
                protocol: if scheme == "unix" {
                    Protocol::Unix
                } else {
                    Protocol::Exec
                },
                host: Host::Name("local".into()),
                port: 0,
                path: rest.to_owned(),
            });
        }
        // REQ: UPS-012 — `recursive://` has no host: it starts at the root servers.
        if scheme == "recursive" {
            if !rest.is_empty() && rest != "/" {
                return Err(format!("`{url}`: write `recursive://` (no host)"));
            }
            return Ok(Self {
                protocol: Protocol::Recursive,
                host: Host::Name("root-servers".into()),
                port: 53,
                path: String::new(),
            });
        }
        let protocol = match scheme {
            "udp" => Protocol::Udp,
            "tcp" => Protocol::Tcp,
            "tls" => Protocol::Tls,
            "https" => Protocol::Https,
            "quic" => Protocol::Quic,
            "h3" => Protocol::H3,
            // The address is quoted whole when its scheme is a plain scheme name, where a reader
            // finds it and hides its login; a text before `://` that is no scheme (it holds a
            // login, a path or a query) is not found as an address, so it is not quoted.
            _ => {
                let what =
                    "this scheme is not supported yet (use udp, tcp, tls, https, quic or h3)";
                return Err(if is_plain_scheme(scheme) {
                    format!("`{url}`: {what}")
                } else {
                    what.to_owned()
                });
            }
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let http = matches!(protocol, Protocol::Https | Protocol::H3);
        if !http && !path.is_empty() && path != "/" {
            return Err(format!(
                "`{url}`: a path is only valid for https:// and h3:// upstreams"
            ));
        }
        let (host, port) = split_host_port(authority).map_err(|e| format!("`{url}`: {e}"))?;
        let host = match host.parse::<IpAddr>() {
            Ok(ip) => Host::Ip(ip),
            Err(_) if is_hostname(host) => Host::Name(host.to_ascii_lowercase()),
            Err(_) => {
                return Err(format!(
                    "`{url}`: invalid host (an IP address or a host name)"
                ));
            }
        };
        Ok(Self {
            protocol,
            host,
            port: port.unwrap_or(protocol.default_port()),
            path: if http {
                if path.is_empty() {
                    "/dns-query".into()
                } else {
                    path.into()
                }
            } else {
                String::new()
            },
        })
    }

    /// The socket address when the host is an IP literal.
    pub fn socket_addr(&self) -> Option<SocketAddr> {
        match self.host {
            Host::Ip(ip) => Some(SocketAddr::new(ip, self.port)),
            Host::Name(_) => None,
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.protocol {
            Protocol::Recursive => return f.write_str("recursive://"),
            Protocol::Unix | Protocol::Exec => {
                return write!(f, "{}://{}", self.protocol, self.path);
            }
            _ => {}
        }
        match &self.host {
            Host::Ip(IpAddr::V6(ip)) => {
                write!(f, "{}://[{ip}]:{}{}", self.protocol, self.port, self.path)
            }
            Host::Ip(ip) => write!(f, "{}://{ip}:{}{}", self.protocol, self.port, self.path),
            Host::Name(n) => write!(f, "{}://{n}:{}{}", self.protocol, self.port, self.path),
        }
    }
}

fn split_host_port(a: &str) -> Result<(&str, Option<u16>), String> {
    // REQ: API-002, UPS-011 (ADR-261) — these reasons say what is wrong without the piece of the
    // address that is wrong: the piece may be a login.
    let parse_port = |p: &str| {
        p.parse::<u16>()
            .map_err(|_| "invalid port (a number from 0 to 65535)".to_owned())
    };
    if let Some(rest) = a.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("unterminated `[`")?;
        return match after.strip_prefix(':') {
            Some(p) => Ok((host, Some(parse_port(p)?))),
            None if after.is_empty() => Ok((host, None)),
            None => Err("unexpected text after the IPv6 address".to_owned()),
        };
    }
    match a.rsplit_once(':') {
        // A bare IPv6 address without brackets has several colons; treat it as host only.
        Some((h, p)) if !h.contains(':') => Ok((h, Some(parse_port(p)?))),
        _ => Ok((a, None)),
    }
}

fn is_hostname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !l.starts_with('-')
                && !l.ends_with('-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ups_001_endpoint_parsing() {
        let e = Endpoint::parse("udp://9.9.9.9").unwrap();
        assert_eq!(e.socket_addr(), Some("9.9.9.9:53".parse().unwrap()));
        let e = Endpoint::parse("tcp://[2606:4700::1111]:5353").unwrap();
        assert_eq!(
            e.socket_addr(),
            Some("[2606:4700::1111]:5353".parse().unwrap())
        );
        let e = Endpoint::parse("tls://Dns.Quad9.net").unwrap();
        assert_eq!((e.protocol, e.port), (Protocol::Tls, 853));
        assert_eq!(e.host, Host::Name("dns.quad9.net".into()));
        let e = Endpoint::parse("https://dns.google").unwrap();
        assert_eq!(e.path, "/dns-query");
        let e = Endpoint::parse("https://1.1.1.1/custom-path").unwrap();
        assert_eq!(e.path, "/custom-path");
        assert!(Endpoint::parse("9.9.9.9").is_err());
        assert!(Endpoint::parse("udp://9.9.9.9:99999").is_err());
        assert!(Endpoint::parse("udp://bad_host!").is_err());
        assert!(Endpoint::parse("udp://9.9.9.9/path").is_err());
        // UPS-002 (T7.7) — DoQ.
        let e = Endpoint::parse("quic://dns.adguard-dns.com").unwrap();
        assert_eq!((e.protocol, e.port), (Protocol::Quic, 853));
        assert!(Endpoint::parse("quic://9.9.9.9/path").is_err());
        // UPS-002 (T7.8) — DoH over HTTP/3.
        let e = Endpoint::parse("h3://dns.google").unwrap();
        assert_eq!(
            (e.protocol, e.port, e.path.as_str()),
            (Protocol::H3, 443, "/dns-query")
        );
    }

    /// REQ: API-002, UPS-011 (ADR-261) — the reason an address does not parse says what is wrong
    /// without quoting a piece of the address (its host, its port, what stands after an IPv6
    /// address): the address is quoted whole, where a reader can find and hide it, or not at all.
    #[test]
    fn api_002_an_endpoint_error_quotes_no_piece_of_the_address() {
        // (the address, what the reason says, whether the reason quotes the address whole)
        for (url, wants, whole) in [
            (
                "https://gu:SECRET_G1@dns3.example/dns-query?token=SECRET_G2",
                "invalid port",
                true,
            ),
            ("https://TOKEN_G3@dns3.example/", "invalid host", true),
            (
                "https://gu:SECRET_G4@dns3.example:443/dns-query",
                "invalid host",
                true,
            ),
            ("tls://TOKEN_G3@dns3.example:853", "invalid host", true),
            ("udp://9.9.9.9:SECRET_G1", "invalid port", true),
            (
                "tcp://[::1]x:SECRET_G5@dns3.example",
                "after the IPv6 address",
                true,
            ),
            ("https://[::1]SECRET_G5", "after the IPv6 address", true),
            (
                "https//gu:SECRET_G6@dns3.example/dns-query?token=SECRET_G7",
                "missing scheme",
                false,
            ),
            ("TOKEN_G3@dns3.example", "missing scheme", false),
            // The text before `://` is no scheme: a reader does not find the address, so the reason
            // does not quote it.
            (
                "gu:SECRET_G9@dns3.example://dns-query",
                "scheme is not supported",
                false,
            ),
        ] {
            let e = Endpoint::parse(url).unwrap_err();
            assert!(e.contains(wants), "{url}: {e}");
            assert_eq!(e.contains(url), whole, "{url}: {e}");
            // What is left of the message once the whole address, where it is quoted, is taken out.
            let rest = if whole { e.replace(url, "") } else { e.clone() };
            assert!(
                !rest.contains("SECRET") && !rest.contains("TOKEN"),
                "{url}: a piece of the address is quoted: {e}"
            );
        }
    }

    /// REQ: API-002, UPS-011 (ADR-261) — the reason for a scheme that is not supported quotes the
    /// address when its scheme is a plain scheme name (a mistyped one still gets its address back
    /// and the list of schemes), and says it without the quote otherwise: a text with a login, a
    /// path or a query before a later `://` is not found as an address, so nothing of it is quoted.
    #[test]
    fn api_002_an_unsupported_scheme_is_quoted_only_when_it_is_a_scheme() {
        use wayline_config::url_secrets::hide_urls_in_text;
        let supported = "use udp, tcp, tls, https, quic or h3";
        // Not a scheme before the `://`.
        for url in [
            "gu:SECRET_G9@dns3.example://dns-query",
            "dns.example/dns-query?token=SECRET_T&next=https://x.example",
            "TOKEN_G3@dns3.example/x://y",
            "gu:SECRET_G9@dns3.example:443://dns-query",
            "9dns.example://x",
            "://x",
        ] {
            let e = Endpoint::parse(url).unwrap_err();
            assert!(
                e.contains("scheme is not supported") && e.contains(supported),
                "{url}: {e}"
            );
            let shown = hide_urls_in_text(&format!("upstream `bad`: {e}"));
            for text in [&e, &shown] {
                assert!(
                    !text.contains("SECRET") && !text.contains("TOKEN") && !text.contains("dns3"),
                    "{url}: the reason shows a piece of the text: {text}"
                );
            }
        }
        // A scheme: the address is quoted whole, and what a reader hides from an address is hidden.
        for (url, shown) in [
            ("htps://dns.example/x", "htps://dns.example/x"),
            ("ftp://x", "ftp://x"),
            ("sdns+x.y-z://h", "sdns+x.y-z://h"),
            (
                "ftp://gu:SECRET_G1@dns3.example/x?token=SECRET_G2",
                "ftp://gu:(hidden)@dns3.example/x?token=(hidden)",
            ),
        ] {
            let e = Endpoint::parse(url).unwrap_err();
            assert!(
                e.contains(&format!("`{url}`")) && e.contains(supported),
                "{url}: {e}"
            );
            let line = hide_urls_in_text(&format!("upstream `bad`: {e}"));
            assert!(line.contains(&format!("`{shown}`")), "{url}: {line}");
            assert!(!line.contains("SECRET"), "{url}: {line}");
        }
    }
}
