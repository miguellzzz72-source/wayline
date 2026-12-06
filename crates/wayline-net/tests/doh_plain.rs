//! Plain-HTTP DoH listener tests (REQ: DNS-003, DNS-020; ADR-194 Part B / T31.2).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use wayline_net::forwarded::Network;
use wayline_net::proxy::{NoAddress, SIGNATURE};
use wayline_net::{
    DEFAULT_UNIX_MODE, DohConfig, DohServer, DohStats, RequestMeta, Response, Transport,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

type Seen = Arc<Mutex<Vec<(SocketAddr, Option<String>, Transport)>>>;

fn handler(seen: Seen) -> impl wayline_net::QueryHandler {
    move |req: &[u8], meta: &RequestMeta, out: &mut [u8]| {
        seen.lock().unwrap().push((
            meta.peer,
            meta.client_id.map(|c| c.as_str().to_owned()),
            meta.transport,
        ));
        let mut r = vec![req[0], req[1], 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        r.extend_from_slice(&req[12..]);
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 1, 44, 0, 4, 1, 2, 3, 4]);
        out[..r.len()].copy_from_slice(&r);
        Response::Ready(r.len())
    }
}

fn query(id: u16) -> Vec<u8> {
    let [hi, lo] = id.to_be_bytes();
    let mut m = vec![hi, lo, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    m.extend_from_slice(b"\x03www\x07example\x03com\x00\x00\x01\x00\x01");
    m
}

fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            s.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    s
}

/// Raw PROXY v2 header with arbitrary `ver_cmd`, `fam_proto`, and payload.
fn proxy_header(ver_cmd: u8, fam_proto: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + payload.len());
    out.extend_from_slice(&SIGNATURE);
    out.push(ver_cmd);
    out.push(fam_proto);
    out.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn plain_tcp_server(set: impl FnOnce(&mut DohConfig)) -> (DohServer, Seen, Arc<DohStats>) {
    let seen = Seen::default();
    let mut cfg = DohConfig::plain_tcp("127.0.0.1:0".parse().unwrap());
    set(&mut cfg);
    let server = DohServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
    let stats = server.stats_handle();
    (server, seen, stats)
}

async fn tcp_from(src: &str, to: SocketAddr) -> TcpStream {
    let sock = TcpSocket::new_v4().unwrap();
    sock.bind(SocketAddr::new(src.parse().unwrap(), 0)).unwrap();
    sock.connect(to).await.unwrap()
}

/// REQ: DNS-003 (ADR-194) — a plain-HTTP DoH listener speaks HTTP/1.1 only: an HTTP/2
/// prior-knowledge preface is not served as HTTP/2 and never reaches the handler.
#[tokio::test]
async fn dns_003_plain_doh_http1_only() {
    let (server, seen, _stats) = plain_tcp_server(|c| {
        c.proxy_protocol = true;
    });
    let addr = server.socket_addr().unwrap();
    let client: SocketAddr = "192.0.2.7:4321".parse().unwrap();
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(&wayline_net::proxy::encode(client, addr))
        .await
        .unwrap();
    // HTTP/2 connection preface (RFC 9113 §3.4).
    s.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();
    let mut resp = Vec::new();
    let _ = s.read_to_end(&mut resp).await;
    // Must not return an HTTP/2 SETTINGS frame or answer DNS.
    assert!(
        seen.lock().unwrap().is_empty(),
        "HTTP/2 preface must never reach the DNS handler"
    );
    assert!(
        !resp.starts_with(b"\x00\x00\x00\x04"),
        "must not answer with HTTP/2 frames: {resp:?}"
    );

    // HTTP/1.1 `Upgrade: h2c` must never switch protocols (`101 Switching Protocols`).
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(&wayline_net::proxy::encode(client, addr))
        .await
        .unwrap();
    let upgrade = format!(
        "GET /dns-query?dns={} HTTP/1.1\r\nHost: dns.test\r\nConnection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQCAAAAAAIAAAAA\r\n\r\n",
        b64url(&query(9))
    );
    s.write_all(upgrade.as_bytes()).await.unwrap();
    let mut up_resp = Vec::new();
    let _ = s.read_to_end(&mut up_resp).await;
    let up_head = String::from_utf8_lossy(&up_resp);
    assert!(
        !up_head.starts_with("HTTP/1.1 101"),
        "plain DoH must not upgrade to h2c: {up_head}"
    );
    server.shutdown().await;
}

/// REQ: DNS-020 (ADR-194) — on a plain-HTTP DoH listener, PROXY headers with LOCAL, `AF_UNSPEC`,
/// `AF_UNIX`, unspecified, or loopback addresses close the connection before HTTP, never call the
/// handler, and count in `no_client_address` only (never `proxy_no_address`).
#[tokio::test]
async fn dns_020_plain_doh_local_or_unix_family_refused() {
    let (server, seen, stats) = plain_tcp_server(|c| {
        c.proxy_protocol = true;
    });
    let addr = server.socket_addr().unwrap();

    let bad_headers: Vec<(&str, Vec<u8>)> = vec![
        ("LOCAL", proxy_header(0x20, 0x00, &[])),
        ("AF_UNSPEC", proxy_header(0x21, 0x00, &[])),
        ("AF_UNIX", proxy_header(0x21, 0x31, &[0u8; 216])),
        (
            "0.0.0.0",
            wayline_net::proxy::encode("0.0.0.0:1234".parse().unwrap(), addr),
        ),
        (
            "::",
            wayline_net::proxy::encode("[::]:1234".parse().unwrap(), addr),
        ),
        (
            "127.0.0.5",
            wayline_net::proxy::encode("127.0.0.5:1234".parse().unwrap(), addr),
        ),
        (
            "::1",
            wayline_net::proxy::encode("[::1]:1234".parse().unwrap(), addr),
        ),
        (
            "::ffff:127.0.0.1",
            wayline_net::proxy::encode("[::ffff:127.0.0.1]:1234".parse().unwrap(), addr),
        ),
    ];

    let req = format!(
        "GET /dns-query?dns={} HTTP/1.1\r\nHost: dns.test\r\n\r\n",
        b64url(&query(1))
    );
    for (label, hdr) in &bad_headers {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(hdr).await.unwrap();
        let _ = s.write_all(req.as_bytes()).await;
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp).await;
        assert!(
            resp.is_empty(),
            "{label}: expected closed connection with no HTTP response, got {:?}",
            String::from_utf8_lossy(&resp)
        );
    }

    assert!(
        seen.lock().unwrap().is_empty(),
        "handler must not be called"
    );
    assert_eq!(
        stats.no_client_address.load(Relaxed),
        bad_headers.len() as u64
    );
    for kind in NoAddress::ALL {
        assert_eq!(
            stats.proxy_no_address.counter(kind).load(Relaxed),
            0,
            "{kind:?}: must not count in proxy_no_address"
        );
    }
    server.shutdown().await;
}

/// REQ: DNS-020 (ADR-194) — a plain-HTTP DoH listener with `proxy_protocol = true` serves at most
/// one request per connection: two pipelined HTTP/1.1 requests get one answer and then EOF, and
/// the handler is called once.
#[tokio::test]
async fn dns_020_plain_doh_proxy_v2_one_request_per_connection() {
    let (server, seen, _stats) = plain_tcp_server(|c| {
        c.proxy_protocol = true;
        c.alt_svc = Some("h3=\":443\"; ma=86400".into());
    });
    let addr = server.socket_addr().unwrap();
    let client: SocketAddr = "192.0.2.10:0".parse().unwrap();
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(&wayline_net::proxy::encode(
        client,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
    ))
    .await
    .unwrap();
    let q1 = b64url(&query(1));
    let q2 = b64url(&query(2));
    let pipelined = format!(
        "GET /dns-query/tablet?dns={q1} HTTP/1.1\r\nHost: dns.test\r\nConnection: keep-alive\r\n\r\n\
         GET /dns-query/other?dns={q2} HTTP/1.1\r\nHost: dns.test\r\nConnection: close\r\n\r\n"
    );
    s.write_all(pipelined.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    s.read_to_end(&mut resp).await.unwrap();

    let text = String::from_utf8_lossy(&resp);
    let statuses = text.matches("HTTP/1.1 200").count();
    assert_eq!(statuses, 1, "expected exactly one 200 response: {text}");
    assert!(
        text.to_ascii_lowercase().contains("connection: close"),
        "expected Connection: close header: {text}"
    );
    assert!(
        !text.to_ascii_lowercase().contains("alt-svc"),
        "plain DoH must not send Alt-Svc: {text}"
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "second pipelined request must never run");
        assert_eq!(seen[0].0, client);
        assert_eq!(seen[0].1.as_deref(), Some("tablet"));
        assert_eq!(seen[0].2, Transport::Doh);
    }
    server.shutdown().await;
}

/// REQ: DNS-003 (ADR-194) — plain-HTTP DoH over loopback with `x_forwarded_for` enforces
/// `trusted_proxies`, keeps path client IDs, sends no `Alt-Svc`, and refuses missing headers.
#[tokio::test]
async fn dns_003_plain_doh_loopback_xff_and_defense_in_depth() {
    // Defense in depth: non-loopback or missing client-address source refused at bind.
    let mut non_loop = DohConfig::plain_tcp("0.0.0.0:0".parse().unwrap());
    non_loop.proxy_protocol = true;
    assert!(DohServer::bind(non_loop, Arc::new(handler(Seen::default()))).is_err());

    let no_src = DohConfig::plain_tcp("127.0.0.1:0".parse().unwrap());
    assert!(DohServer::bind(no_src, Arc::new(handler(Seen::default()))).is_err());

    let (server, seen, stats) = plain_tcp_server(|c| {
        c.x_forwarded_for = true;
        c.trusted_proxies = vec![Network {
            addr: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
            prefix: 32,
        }];
        c.alt_svc = Some("h3=\":443\"; ma=86400".into());
    });
    let addr = server.socket_addr().unwrap();

    // Unlisted loopback peer (127.0.0.1) is closed at accept.
    let mut unlisted = tcp_from("127.0.0.1", addr).await;
    let _ = unlisted
        .write_all(
            b"GET /dns-query HTTP/1.1\r\nHost: dns.test\r\nX-Forwarded-For: 192.0.2.5\r\n\r\n",
        )
        .await;
    let mut buf = Vec::new();
    let _ = unlisted.read_to_end(&mut buf).await;
    assert_eq!(buf.as_slice(), b"");
    assert_eq!(stats.unlisted_peer.load(Relaxed), 1);

    // Listed peer (127.0.0.2) with X-Forwarded-For succeeds.
    let s = tcp_from("127.0.0.2", addr).await;
    let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s))
        .await
        .unwrap();
    tokio::spawn(conn);
    let req = hyper::Request::get(format!("/dns-query/phone?dns={}", b64url(&query(7))))
        .header("host", "dns.test")
        .header("x-forwarded-for", "192.0.2.77")
        .body(Full::new(Bytes::new()))
        .unwrap();
    let r = send.send_request(req).await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().get("alt-svc").is_none());
    let _ = r.into_body().collect().await.unwrap();

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "192.0.2.77:0".parse::<SocketAddr>().unwrap());
        assert_eq!(seen[0].1.as_deref(), Some("phone"));
    }
    server.shutdown().await;
}

#[cfg(unix)]
mod unix_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// REQ: DNS-003 (ADR-194) — Unix socket file mode is set before listen (both default 0660 and
    /// explicit `unix_mode`).
    #[tokio::test]
    async fn dns_003_unix_socket_mode_set_before_listen() {
        let dir = tempfile::tempdir().unwrap();
        for (name, mode) in [("default.sock", DEFAULT_UNIX_MODE), ("tight.sock", 0o600)] {
            let path = dir.path().join(name);
            let mut cfg = DohConfig::plain_unix(path.clone(), mode);
            cfg.proxy_protocol = true;
            let server = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
            let actual = std::fs::symlink_metadata(&path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(actual, mode, "{name}: expected {mode:#o}, got {actual:#o}");
            server.shutdown().await;
        }
    }

    /// REQ: DNS-003 (ADR-194) — binding a Unix socket never replaces a regular file, symlink,
    /// directory, or live socket, and does replace a stale (unbound) socket.
    #[tokio::test]
    async fn dns_003_unix_socket_never_replaces_a_file_or_a_live_socket() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Regular file: refused, file untouched.
        let file = dir.path().join("regular");
        std::fs::write(&file, b"keep-me").unwrap();
        let mut cfg = DohConfig::plain_unix(file.clone(), DEFAULT_UNIX_MODE);
        cfg.proxy_protocol = true;
        let err = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert_eq!(std::fs::read(&file).unwrap(), b"keep-me");

        // 2. Symlink: refused, symlink and target untouched.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let mut cfg = DohConfig::plain_unix(link.clone(), DEFAULT_UNIX_MODE);
        cfg.proxy_protocol = true;
        let err = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"keep-me");

        // 3. Live socket: refused, first listener keeps serving.
        let sock = dir.path().join("live.sock");
        let mut cfg1 = DohConfig::plain_unix(sock.clone(), DEFAULT_UNIX_MODE);
        cfg1.proxy_protocol = true;
        let server1 = DohServer::bind(cfg1, Arc::new(handler(Seen::default()))).unwrap();
        let mut cfg2 = DohConfig::plain_unix(sock.clone(), DEFAULT_UNIX_MODE);
        cfg2.proxy_protocol = true;
        let err = DohServer::bind(cfg2, Arc::new(handler(Seen::default()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        server1.shutdown().await;

        // 4. Directory: refused and left untouched.
        let sub = dir.path().join("subdir");
        std::fs::create_dir(&sub).unwrap();
        let mut cfg_dir = DohConfig::plain_unix(sub.clone(), DEFAULT_UNIX_MODE);
        cfg_dir.proxy_protocol = true;
        let err = DohServer::bind(cfg_dir, Arc::new(handler(Seen::default()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(sub.is_dir());

        // 5. Stale socket (left behind without a listener) via a symlink: symlink is refused and
        //    neither symlink nor stale target is removed.
        let stale = dir.path().join("stale.sock");
        {
            let _dead = std::os::unix::net::UnixListener::bind(&stale).unwrap();
            // Dropping std UnixListener leaves the socket file on disk.
        }
        assert!(stale.exists());
        let stale_link = dir.path().join("stale-link.sock");
        std::os::unix::fs::symlink(&stale, &stale_link).unwrap();
        let mut cfg_link = DohConfig::plain_unix(stale_link.clone(), DEFAULT_UNIX_MODE);
        cfg_link.proxy_protocol = true;
        let err = DohServer::bind(cfg_link, Arc::new(handler(Seen::default()))).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(
            stale_link
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(stale.exists());

        // 6. Direct stale socket path: replaced cleanly.
        let mut cfg3 = DohConfig::plain_unix(stale.clone(), DEFAULT_UNIX_MODE);
        cfg3.proxy_protocol = true;
        let server3 = DohServer::bind(cfg3, Arc::new(handler(Seen::default()))).unwrap();
        server3.shutdown().await;
    }

    /// REQ: DNS-003 (ADR-194) — the Unix socket file is removed when the listener shuts down,
    /// unless another file was put at the same path (inode-checked unlink).
    #[tokio::test]
    async fn dns_003_unix_socket_removed_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("close.sock");
        let mut cfg = DohConfig::plain_unix(path.clone(), DEFAULT_UNIX_MODE);
        cfg.proxy_protocol = true;
        let server = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
        assert!(path.exists());
        assert_eq!(server.bound().unix_path(), Some(path.as_path()));
        assert!(server.socket_addr().is_none());
        server.shutdown().await;
        assert!(!path.exists(), "socket file should be removed on shutdown");

        // If the path is replaced with a different inode before shutdown, shutdown leaves it alone.
        let replaced = dir.path().join("replaced.sock");
        let mut cfg = DohConfig::plain_unix(replaced.clone(), DEFAULT_UNIX_MODE);
        cfg.proxy_protocol = true;
        let server = DohServer::bind(cfg, Arc::new(handler(Seen::default()))).unwrap();
        std::fs::remove_file(&replaced).unwrap();
        std::fs::write(&replaced, b"replacement").unwrap();
        server.shutdown().await;
        assert_eq!(std::fs::read(&replaced).unwrap(), b"replacement");
    }

    /// REQ: DNS-020, DNS-003 (ADR-194) — Caddy's shape over a Unix socket (PROXY v2 TCP4/TCP6
    /// with source port 0 and all-zero destination) is accepted; `AF_UNIX` and LOCAL are refused;
    /// and `x_forwarded_for` also works over a Unix socket.
    #[tokio::test]
    async fn dns_020_proxy_v2_over_unix_socket_tcp4_family_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("caddy.sock");
        let seen = Seen::default();
        let mut cfg = DohConfig::plain_unix(path.clone(), DEFAULT_UNIX_MODE);
        cfg.proxy_protocol = true;
        let server = DohServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
        let stats = server.stats_handle();

        // TCP4 client with port 0 and all-zero destination (exact Caddy v2.11 shape).
        let v4_client: SocketAddr = "192.0.2.55:0".parse().unwrap();
        let mut s = tokio::net::UnixStream::connect(&path).await.unwrap();
        s.write_all(&wayline_net::proxy::encode(
            v4_client,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        ))
        .await
        .unwrap();
        let req = format!(
            "GET /dns-query/laptop?dns={} HTTP/1.1\r\nHost: dns.test\r\n\r\n",
            b64url(&query(11))
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        assert!(
            String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&resp)
        );

        // TCP6 client with port 0 and all-zero destination.
        let v6_client: SocketAddr = "[2001:db8::7]:0".parse().unwrap();
        let mut s = tokio::net::UnixStream::connect(&path).await.unwrap();
        s.write_all(&wayline_net::proxy::encode(
            v6_client,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        ))
        .await
        .unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).starts_with("HTTP/1.1 200"));

        // AF_UNIX and LOCAL over Unix socket must be refused.
        for hdr in [
            proxy_header(0x21, 0x31, &[0u8; 216]),
            proxy_header(0x20, 0x00, &[]),
        ] {
            let mut s = tokio::net::UnixStream::connect(&path).await.unwrap();
            s.write_all(&hdr).await.unwrap();
            let _ = s.write_all(req.as_bytes()).await;
            let mut resp = Vec::new();
            let _ = s.read_to_end(&mut resp).await;
            assert_eq!(resp.as_slice(), b"");
        }

        // Defense in depth: `trusted_proxies` with `proxy_protocol` on Unix is refused at bind.
        let mut bad_unix_tp = DohConfig::plain_unix(dir.path().join("bad.sock"), DEFAULT_UNIX_MODE);
        bad_unix_tp.proxy_protocol = true;
        bad_unix_tp.trusted_proxies = vec![Network {
            addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            prefix: 32,
        }];
        assert!(DohServer::bind(bad_unix_tp, Arc::new(handler(Seen::default()))).is_err());

        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].0, v4_client);
            assert_eq!(seen[0].1.as_deref(), Some("laptop"));
            assert_eq!(seen[1].0, v6_client);
        }
        assert_eq!(stats.no_client_address.load(Relaxed), 2);
        server.shutdown().await;
    }

    /// REQ: DNS-003 (ADR-194) — `x_forwarded_for` over a Unix socket skips `trusted_proxies`
    /// hops and refuses missing or loopback headers with 403 + close without calling the handler.
    #[tokio::test]
    async fn dns_003_unix_socket_xff_refuses_missing_and_skips_hops() {
        let dir = tempfile::tempdir().unwrap();
        let xff_path = dir.path().join("xff.sock");
        let seen = Seen::default();
        let mut cfg = DohConfig::plain_unix(xff_path.clone(), DEFAULT_UNIX_MODE);
        cfg.x_forwarded_for = true;
        cfg.trusted_proxies = vec![Network {
            addr: IpAddr::V4(Ipv4Addr::new(10, 0, 5, 20)),
            prefix: 32,
        }];
        let server = DohServer::bind(cfg, Arc::new(handler(Arc::clone(&seen)))).unwrap();
        let stats = server.stats_handle();

        // Missing or loopback X-Forwarded-For gets 403 and closes; placeholder peer never reaches
        // the DNS handler.
        for bad_hdr in [None, Some("127.0.0.1"), Some("10.0.5.20")] {
            let s = tokio::net::UnixStream::connect(&xff_path).await.unwrap();
            let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s))
                .await
                .unwrap();
            tokio::spawn(conn);
            let mut b = hyper::Request::get(format!("/dns-query?dns={}", b64url(&query(21))))
                .header("host", "dns.test");
            if let Some(v) = bad_hdr {
                b = b.header("x-forwarded-for", v);
            }
            let r = send
                .send_request(b.body(Full::new(Bytes::new())).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), 403, "{bad_hdr:?}");
            let _ = r.into_body().collect().await.unwrap();
        }
        assert!(seen.lock().unwrap().is_empty());
        assert_eq!(stats.no_client_address.load(Relaxed), 3);

        // Hop in `trusted_proxies` is skipped, revealing the real client to the left.
        let s = tokio::net::UnixStream::connect(&xff_path).await.unwrap();
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s))
            .await
            .unwrap();
        tokio::spawn(conn);
        let req = hyper::Request::get(format!("/dns-query?dns={}", b64url(&query(22))))
            .header("host", "dns.test")
            .header("x-forwarded-for", "198.51.100.8, 10.0.5.20")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let r = send.send_request(req).await.unwrap();
        assert_eq!(r.status(), 200);
        let _ = r.into_body().collect().await.unwrap();
        assert_eq!(
            seen.lock().unwrap()[0].0,
            "198.51.100.8:0".parse::<SocketAddr>().unwrap()
        );
        server.shutdown().await;
    }
}
