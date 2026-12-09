//! An outbound proxy for the list/update HTTP client (REQ: OPS-004, ADR-240): HTTP CONNECT
//! (`http://`) or SOCKS5 (`socks5://`, `socks5h://`), with optional credentials and a host
//! name or IP address. Used by the update check; other fetches keep connecting directly.
//!
//! The proxy carries the TCP stream only: an `https://` URL is still TLS end to end, with the
//! server's certificate checked for the URL's host. Credentials never appear in `Debug` output
//! or in a handshake error.

use std::fmt;
use std::io;
use std::net::IpAddr;

use wayline_config::url_secrets::is_plain_scheme;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A configured outbound proxy.
#[derive(Clone, PartialEq, Eq)]
pub enum Proxy {
    Socks5 {
        host: String,
        port: u16,
        auth: Option<(String, String)>,
    },
    HttpConnect {
        host: String,
        port: u16,
        /// `user:password`, sent as Basic credentials.
        auth: Option<String>,
    },
}

impl fmt::Debug for Proxy {
    // Never print credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (scheme, host, port, auth) = match self {
            Self::Socks5 { host, port, auth } => ("socks5", host, port, auth.is_some()),
            Self::HttpConnect { host, port, auth } => ("http", host, port, auth.is_some()),
        };
        write!(
            f,
            "{scheme}://{}{host}:{port}",
            if auth { "***@" } else { "" }
        )
    }
}

impl Proxy {
    /// Parses `http://[user:password@]host:port` or `socks5://[user:password@]host:port`.
    /// `host` is an IP address or a DNS name; the port is required.
    pub fn parse(url: &str) -> Result<Self, String> {
        let (scheme, rest) = url.split_once("://").ok_or_else(|| {
            "a proxy URL looks like http://proxy.example:3128 or socks5://127.0.0.1:1080".to_owned()
        })?;
        let scheme = scheme.to_ascii_lowercase();
        let rest = rest.trim_end_matches('/');
        let (auth, hostport) = match rest.rsplit_once('@') {
            Some((a, h)) => (Some(a), h),
            None => (None, rest),
        };
        let (host, port) = host_port(hostport, &scheme)?;
        match scheme.as_str() {
            "socks5" | "socks5h" => {
                let auth = match auth {
                    Some(a) => {
                        let (u, p) = a.split_once(':').ok_or_else(|| {
                            "proxy credentials look like user:password".to_owned()
                        })?;
                        if u.is_empty() || p.is_empty() || u.len() > 255 || p.len() > 255 {
                            return Err(
                                "SOCKS5 proxy credentials are user:password, 1 to 255 bytes each"
                                    .to_owned(),
                            );
                        }
                        Some((u.to_owned(), p.to_owned()))
                    }
                    None => None,
                };
                Ok(Self::Socks5 { host, port, auth })
            }
            "http" => {
                let auth = match auth {
                    Some(a) => {
                        let (u, _) = a.split_once(':').ok_or_else(|| {
                            "HTTP proxy credentials look like user:password".to_owned()
                        })?;
                        if u.is_empty() {
                            return Err("HTTP proxy credentials look like user:password".to_owned());
                        }
                        Some(a.to_owned())
                    }
                    None => None,
                };
                Ok(Self::HttpConnect { host, port, auth })
            }
            other if is_plain_scheme(other) => Err(format!(
                "proxy scheme `{other}://` isn't supported (http:// or socks5://)"
            )),
            _ => Err("proxy scheme isn't supported (http:// or socks5://)".to_owned()),
        }
    }

    /// The proxy's host, as configured (an IP literal or a name to resolve).
    pub(crate) fn host(&self) -> &str {
        match self {
            Self::Socks5 { host, .. } | Self::HttpConnect { host, .. } => host,
        }
    }

    pub(crate) fn port(&self) -> u16 {
        match self {
            Self::Socks5 { port, .. } | Self::HttpConnect { port, .. } => *port,
        }
    }

    /// Asks the proxy for a tunnel to `host:port` and returns the stream once it is open.
    /// `host` is sent to the proxy as given (a name is resolved by the proxy, never here).
    pub(crate) async fn tunnel(
        &self,
        mut stream: TcpStream,
        host: &str,
        port: u16,
    ) -> io::Result<TcpStream> {
        let _ = stream.set_nodelay(true);
        match self {
            Self::HttpConnect { auth, .. } => {
                http_connect(&mut stream, auth.as_deref(), host, port).await?;
            }
            Self::Socks5 { auth, .. } => {
                socks5(&mut stream, auth.as_ref(), host, port).await?;
            }
        }
        Ok(stream)
    }
}

/// Splits `host:port` (with `[v6]` brackets), accepting an IP address or a DNS name.
fn host_port(hostport: &str, scheme: &str) -> Result<(String, u16), String> {
    // REQ: API-002, UPS-011 (ADR-261) — a reason names the text before `://` only when it is a plain
    // scheme name: a reader of a log line finds an address that starts with one and hides its login,
    // and does not find a text whose first part holds a login, a path or a query, so that is not named.
    let named = if is_plain_scheme(scheme) {
        format!("proxy `{scheme}://…`")
    } else {
        "proxy".to_owned()
    };
    let bad = |what: &str| format!("{named}: {what}");
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (host, tail) = v6
            .split_once(']')
            .ok_or_else(|| bad("a bracketed IPv6 address needs ]"))?;
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(bad("the brackets hold an invalid IPv6 address"));
        }
        let port = tail
            .strip_prefix(':')
            .ok_or_else(|| bad("a port is required (e.g. [::1]:1080)"))?;
        (host.to_owned(), port)
    } else {
        let (host, port) = hostport
            .rsplit_once(':')
            .ok_or_else(|| bad("a port is required (e.g. 127.0.0.1:3128)"))?;
        if host.is_empty() || host.contains(':') {
            return Err(bad("use an IP address or a DNS name and a port"));
        }
        (host.to_owned(), port)
    };
    if host.is_empty() {
        return Err(bad("the host is empty"));
    }
    if host.parse::<IpAddr>().is_err()
        && !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(bad("the host is an IP address or a DNS name"));
    }
    let port: u16 = port
        .parse()
        .map_err(|_| bad("the port is a number from 1 to 65535"))?;
    if port == 0 {
        return Err(bad("the port is a number from 1 to 65535"));
    }
    Ok((host, port))
}

/// `CONNECT host:port HTTP/1.1`, with Basic credentials when configured.
async fn http_connect(
    stream: &mut TcpStream,
    auth: Option<&str>,
    host: &str,
    port: u16,
) -> io::Result<()> {
    let target = authority(host, port);
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = auth {
        use std::fmt::Write as _;
        let _ = write!(
            req,
            "Proxy-Authorization: Basic {}\r\n",
            base64(auth.as_bytes())
        );
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    // The response head, byte by byte (the tunnel starts right after it).
    let mut head = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 {
            return Err(fail("HTTP proxy sent an oversized response"));
        }
        stream.read_exact(&mut b).await?;
        head.push(b[0]);
    }
    let head_str = String::from_utf8_lossy(&head);
    let first = head_str.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") || status != "200" {
        return Err(fail(format!(
            "HTTP proxy answered {} to CONNECT {target}",
            if status.is_empty() {
                first.trim()
            } else {
                status
            }
        )));
    }
    Ok(())
}

/// SOCKS5 (RFC 1928), with username/password authentication (RFC 1929) when configured. The
/// destination is sent by name when it isn't an IP literal, so the proxy resolves it.
async fn socks5(
    stream: &mut TcpStream,
    auth: Option<&(String, String)>,
    host: &str,
    port: u16,
) -> io::Result<()> {
    let methods: &[u8] = if auth.is_some() {
        &[0x00, 0x02]
    } else {
        &[0x00]
    };
    let mut hello = vec![5, u8::try_from(methods.len()).unwrap_or(1)];
    hello.extend_from_slice(methods);
    stream.write_all(&hello).await?;
    let mut chosen = [0u8; 2];
    stream.read_exact(&mut chosen).await?;
    match (chosen, auth) {
        ([5, 0x00], _) => {}
        ([5, 0x02], Some((u, p))) => {
            let mut m = vec![1, u8::try_from(u.len()).unwrap_or(0)];
            m.extend_from_slice(u.as_bytes());
            m.push(u8::try_from(p.len()).unwrap_or(0));
            m.extend_from_slice(p.as_bytes());
            stream.write_all(&m).await?;
            let mut a = [0u8; 2];
            stream.read_exact(&mut a).await?;
            if a[0] != 1 || a[1] != 0 {
                return Err(fail("SOCKS5 proxy refused the username or password"));
            }
        }
        _ => {
            return Err(fail(
                "SOCKS5 proxy offers no authentication method we can use",
            ));
        }
    }
    let mut req = vec![5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.push(1);
            req.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            req.push(4);
            req.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            req.push(3);
            req.push(u8::try_from(host.len()).map_err(|_| fail("name too long for SOCKS5"))?);
            req.extend_from_slice(host.as_bytes());
        }
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[0] != 5 || head[1] != 0 {
        return Err(fail(format!(
            "SOCKS5 proxy couldn't connect to {} (reply {})",
            authority(host, port),
            head[1]
        )));
    }
    // Skip the bound address.
    let skip = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => {
            let mut l = [0u8; 1];
            stream.read_exact(&mut l).await?;
            usize::from(l[0]) + 2
        }
        _ => return Err(fail("SOCKS5 proxy sent a malformed reply")),
    };
    let mut rest = vec![0u8; skip];
    stream.read_exact(&mut rest).await?;
    Ok(())
}

fn authority(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn fail(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

/// Base64 (standard alphabet, padded), for Basic proxy credentials.
fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(
                    T[usize::try_from((n >> shift) & 63).unwrap_or(0)],
                ));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::http::{Client, Conditional};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    #[test]
    fn ops_004_proxy_url_parses_and_redacts() {
        let p = Proxy::parse("socks5://alice:s3cret@127.0.0.1:9050").unwrap();
        assert_eq!(format!("{p:?}"), "socks5://***@127.0.0.1:9050");
        assert!(matches!(
            Proxy::parse("http://proxy.example:3128").unwrap(),
            Proxy::HttpConnect { host, port: 3128, auth: None } if host == "proxy.example"
        ));
        assert_eq!(
            format!("{:?}", Proxy::parse("http://u:p@[::1]:3128/").unwrap()),
            "http://***@::1:3128"
        );
        assert!(Proxy::parse("socks4://127.0.0.1:1080").is_err());
        assert!(Proxy::parse("http://127.0.0.1").is_err());
        assert!(Proxy::parse("http://127.0.0.1:0").is_err());
        assert!(Proxy::parse("http://:3128").is_err());
        assert!(Proxy::parse("socks5://u@127.0.0.1:1080").is_err());
        assert!(Proxy::parse("http://u@127.0.0.1:3128").is_err());
        assert!(Proxy::parse("http://:p@127.0.0.1:3128").is_err());
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
    }

    /// REQ: API-002, UPS-011 (ADR-261) — a reason names the text before `://` only when it is a plain
    /// scheme name (a mistyped scheme still names itself): a reader of a log line finds an address that
    /// starts with a plain scheme and hides its login, and does not find a text whose first part holds a
    /// login, a path or a query, so that is not named.
    #[test]
    fn api_002_a_proxy_reason_names_the_text_before_the_separator_only_when_it_is_a_scheme() {
        use wayline_config::url_secrets::hide_urls_in_text;
        // Not a scheme before the `://`: one text for each reason that names it.
        for url in [
            "gu:SECRET_G9@10.0.0.1:1080://x",
            "gu:SECRET_G9@10.0.0.1:1080/p://localhost:x",
            "gu:SECRET_G9@h://127.0.0.1:1080",
            "x/y?token=SECRET_T&n=socks5://127.0.0.1:1080",
        ] {
            let e = Proxy::parse(url).unwrap_err();
            let shown = hide_urls_in_text(&format!("update proxy: {e}"));
            for text in [&e, &shown] {
                let text = text.to_ascii_lowercase();
                assert!(
                    !text.contains("secret") && !text.contains("10.0.0.1") && !text.contains("gu:"),
                    "{url}: the reason shows a piece of the text: {text}"
                );
            }
        }
        // A scheme: named.
        for (url, said) in [
            (
                "socks4://1.2.3.4:x",
                "proxy `socks4://…`: the port is a number from 1 to 65535",
            ),
            (
                "ftp://127.0.0.1",
                "proxy `ftp://…`: a port is required (e.g. 127.0.0.1:3128)",
            ),
            (
                "ftp://127.0.0.1:1080",
                "proxy scheme `ftp://` isn't supported (http:// or socks5://)",
            ),
        ] {
            assert_eq!(Proxy::parse(url).unwrap_err(), said, "{url}");
        }
    }

    #[tokio::test]
    async fn ops_004_http_connect_rejects_non_http_and_socks5_bad_auth_version() {
        // Non-HTTP response containing "200" must not be accepted as a CONNECT tunnel.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_head(&mut s).await;
            s.write_all(b"JUNK 200 OK\r\n\r\n").await.unwrap();
        });
        let proxy = Proxy::parse(&format!("http://{addr}")).unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        assert!(proxy.tunnel(stream, "updates.example", 443).await.is_err());
        server.await.unwrap();

        // SOCKS5 RFC 1929 auth reply with wrong version byte (2 != 1) must be rejected.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut hello = [0u8; 4];
            s.read_exact(&mut hello).await.unwrap();
            s.write_all(&[5, 0x02]).await.unwrap();
            let mut auth = [0u8; 10];
            s.read_exact(&mut auth).await.unwrap();
            s.write_all(&[2, 0]).await.unwrap();
        });
        let proxy = Proxy::parse(&format!("socks5://a:bcdefg@{addr}")).unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        assert!(proxy.tunnel(stream, "updates.example", 443).await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ops_004_http_connect_proxy_tunnels() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with("CONNECT updates.example:443 HTTP/1.1\r\n"),
                "{head}"
            );
            assert!(
                head.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"),
                "{head}"
            );
            s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let mut echo = [0u8; 4];
            s.read_exact(&mut echo).await.unwrap();
            s.write_all(&echo).await.unwrap();
        });
        let proxy = Proxy::parse(&format!("http://user:pass@{addr}")).unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tunnel = proxy.tunnel(stream, "updates.example", 443).await.unwrap();
        tunnel.write_all(b"ping").await.unwrap();
        let mut back = [0u8; 4];
        tunnel.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"ping");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ops_004_socks5_proxy_tunnels_by_name() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut hello = [0u8; 4];
            s.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 2, 0, 2], "no-auth and username/password offered");
            s.write_all(&[5, 2]).await.unwrap();
            let mut auth = [0u8; 2];
            s.read_exact(&mut auth).await.unwrap();
            assert_eq!(auth, [1, 5]);
            let mut user = [0u8; 5];
            s.read_exact(&mut user).await.unwrap();
            assert_eq!(&user, b"alice");
            let mut plen = [0u8; 1];
            s.read_exact(&mut plen).await.unwrap();
            let mut pass = vec![0u8; usize::from(plen[0])];
            s.read_exact(&mut pass).await.unwrap();
            assert_eq!(pass, b"s3cret");
            s.write_all(&[1, 0]).await.unwrap();
            let mut req = [0u8; 5];
            s.read_exact(&mut req).await.unwrap();
            assert_eq!(req, [5, 1, 0, 3, 15]);
            let mut name = [0u8; 15];
            s.read_exact(&mut name).await.unwrap();
            assert_eq!(&name, b"updates.example");
            let mut port = [0u8; 2];
            s.read_exact(&mut port).await.unwrap();
            assert_eq!(u16::from_be_bytes(port), 443);
            s.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
                .await
                .unwrap();
            let mut echo = [0u8; 4];
            s.read_exact(&mut echo).await.unwrap();
            s.write_all(&echo).await.unwrap();
        });
        let proxy = Proxy::parse(&format!("socks5://alice:s3cret@{addr}")).unwrap();
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut tunnel = proxy.tunnel(stream, "updates.example", 443).await.unwrap();
        tunnel.write_all(b"ping").await.unwrap();
        let mut back = [0u8; 4];
        tunnel.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"ping");
        server.await.unwrap();
    }

    /// The whole client, not only the handshake: an `http://` URL is fetched through the
    /// proxy, and every redirect hop asks the proxy for a new tunnel.
    #[tokio::test]
    async fn ops_004_client_fetches_and_follows_redirects_through_the_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // First hop: a redirect to another host.
            let (mut s, _) = listener.accept().await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with("CONNECT first.example:80 HTTP/1.1\r\n"),
                "{head}"
            );
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with("GET /releases.json HTTP/1.1\r\n"),
                "{head}"
            );
            s.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://second.example/final.json\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
            // Second hop: the body.
            let (mut s, _) = listener.accept().await.unwrap();
            let head = read_head(&mut s).await;
            assert!(
                head.starts_with("CONNECT second.example:80 HTTP/1.1\r\n"),
                "{head}"
            );
            s.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
            let head = read_head(&mut s).await;
            assert!(head.starts_with("GET /final.json HTTP/1.1\r\n"), "{head}");
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                .await
                .unwrap();
        });
        let proxy = Proxy::parse(&format!("http://{addr}")).unwrap();
        let client = Client::new(Arc::new(crate::fetch::SystemResolver), &[])
            .unwrap()
            .with_proxy(Some(proxy));
        let r = client
            .get(
                "http://first.example/releases.json",
                &Conditional::default(),
                1024,
            )
            .await
            .unwrap();
        match r {
            crate::fetch::Response::Body { data, .. } => assert_eq!(data, b"hello"),
            crate::fetch::Response::NotModified => panic!("unexpected 304"),
        }
        server.await.unwrap();
    }

    /// A link-local target stays refused even when a proxy would resolve or carry it.
    #[tokio::test]
    async fn ops_004_link_local_target_is_refused_through_a_proxy() {
        let proxy = Proxy::parse("http://127.0.0.1:9").unwrap();
        let client = Client::new(Arc::new(crate::fetch::SystemResolver), &[])
            .unwrap()
            .with_proxy(Some(proxy));
        let e = client
            .get(
                "http://169.254.169.254/latest/meta-data",
                &Conditional::default(),
                1024,
            )
            .await
            .unwrap_err();
        assert!(e.message.contains("link-local"), "{e:?}");
    }

    async fn read_head(s: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).await.unwrap();
            head.push(b[0]);
        }
        String::from_utf8(head).unwrap()
    }
}
