//! REQ: UPS-003 (T7.24) — the DNSCrypt upstream against a test resolver on loopback: the
//! certificate fetched and checked, queries boxed both ways, with `XChaCha20` and `XSalsa20`.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use wayline_proto::{NameBuf, ResponseBuilder, parse_query, rcode, rtype, summarize};
use wayline_upstream::dnscrypt::server::TestResolver;
use wayline_upstream::{
    Endpoint, ExchangeError, Host, Protocol, Question, TlsOptions, Upstream, UpstreamOptions,
};
use tokio::net::UdpSocket;

const PROVIDER: &str = "2.dnscrypt-cert.test";

/// The TXT answer carrying `cert` (one character-string per 255 bytes).
fn cert_answer(req: &[u8], cert: &[u8]) -> Vec<u8> {
    let q = parse_query(req).unwrap();
    let mut rdata = Vec::new();
    for chunk in cert.chunks(255) {
        rdata.push(u8::try_from(chunk.len()).unwrap());
        rdata.extend_from_slice(chunk);
    }
    let mut out = vec![0u8; 1024];
    let mut b = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
    b.answer_rdata(None, rtype::TXT, 3600, &rdata).unwrap();
    let len = b.finish(None).unwrap();
    out.truncate(len);
    out
}

/// A plain answer: A 10.9.9.9.
fn answer(req: &[u8]) -> Vec<u8> {
    let q = parse_query(req).unwrap();
    let mut out = vec![0u8; 512];
    let mut b = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).unwrap();
    b.answer_a(60, std::net::Ipv4Addr::new(10, 9, 9, 9))
        .unwrap();
    let len = b.finish(None).unwrap();
    out.truncate(len);
    out
}

/// Serves `served` (the certificate) and answers with `r`'s keys.
async fn serve(r: Arc<TestResolver>, served: Vec<u8>) -> std::net::SocketAddr {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = s.recv_from(&mut buf).await else {
                return;
            };
            let pkt = &buf[..n];
            let reply = if let Some((q, pk, half)) = r.open(pkt) {
                r.seal(&answer(&q), &pk, &half)
            } else if parse_query(pkt).is_ok() {
                Some(cert_answer(pkt, &served))
            } else {
                None
            };
            if let Some(reply) = reply {
                let _ = s.send_to(&reply, from).await;
            }
        }
    });
    addr
}

fn upstream(addr: std::net::SocketAddr, provider: [u8; 32]) -> Upstream {
    upstream_via(addr, provider, None)
}

fn upstream_via(
    addr: std::net::SocketAddr,
    provider: [u8; 32],
    relay: Option<std::net::SocketAddr>,
) -> Upstream {
    upstream_with(addr, provider, relay, Duration::from_secs(2))
}

/// The upstream with its configured `timeout`.
fn upstream_with(
    addr: std::net::SocketAddr,
    provider: [u8; 32],
    relay: Option<std::net::SocketAddr>,
    timeout: Duration,
) -> Upstream {
    let ep = Endpoint {
        protocol: Protocol::DnsCrypt,
        host: Host::Ip(addr.ip()),
        port: addr.port(),
        path: String::new(),
    };
    let opts = UpstreamOptions {
        timeout,
        dnscrypt: Some((provider, PROVIDER.to_owned())),
        dnscrypt_relay: relay,
        ..UpstreamOptions::default()
    };
    Upstream::build(1, "dnscrypt", ep, &opts, &TlsOptions::default()).unwrap()
}

fn question() -> Question {
    Question {
        name: NameBuf::from_presentation("example.com").unwrap(),
        qtype: rtype::A,
        qclass: 1,
        dnssec_ok: false,
        checking_disabled: false,
        client_subnet: 0,
    }
}

/// REQ: UPS-003 — both constructions answer through the box.
#[tokio::test]
async fn ups_003_dnscrypt_round_trip() {
    for xchacha in [true, false] {
        let r = Arc::new(TestResolver::new(xchacha));
        let pk = r.provider.verifying_key().to_bytes();
        let addr = serve(Arc::clone(&r), r.cert.clone()).await;
        let up = upstream(addr, pk);
        for _ in 0..3 {
            let resp = up
                .exchange(&question(), Duration::from_secs(2))
                .await
                .unwrap();
            let s = summarize(&resp).unwrap();
            assert_eq!(
                (s.rcode, s.answers),
                (rcode::NOERROR, 1),
                "xchacha {xchacha}"
            );
            assert!(resp.ends_with(&[10, 9, 9, 9]));
        }
    }
}

/// REQ: UPS-003 — a certificate not signed by the stamp's provider key is refused.
#[tokio::test]
async fn ups_003_dnscrypt_rejects_a_foreign_certificate() {
    let r = Arc::new(TestResolver::new(true));
    let other = TestResolver::new(true);
    let addr = serve(Arc::clone(&r), r.cert.clone()).await;
    // The stamp names another provider's key.
    let up = upstream(addr, other.provider.verifying_key().to_bytes());
    assert!(
        up.exchange(&question(), Duration::from_secs(2))
            .await
            .is_err()
    );
}

/// A fake anonymized relay: checks the header, forwards the rest to the address it names,
/// and passes the reply back. Counts what it relayed.
async fn relay(count: Arc<std::sync::atomic::AtomicUsize>) -> std::net::SocketAddr {
    let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap();
    tokio::spawn(async move {
        let up = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = s.recv_from(&mut buf).await else {
                return;
            };
            let pkt = &buf[..n];
            assert_eq!(
                &pkt[..10],
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 0]
            );
            let ip: [u8; 16] = pkt[10..26].try_into().unwrap();
            let ip = std::net::Ipv6Addr::from(ip).to_ipv4_mapped().unwrap();
            let port = u16::from_be_bytes([pkt[26], pkt[27]]);
            up.send_to(&pkt[28..], (ip, port)).await.unwrap();
            let mut rb = vec![0u8; 4096];
            let (m, _) = up.recv_from(&mut rb).await.unwrap();
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _ = s.send_to(&rb[..m], from).await;
        }
    });
    addr
}

/// REQ: UPS-003 (T9.9) — anonymized DNSCrypt: the certificate fetch and the encrypted
/// queries all go through the relay, which forwards to the resolver its header names.
#[tokio::test]
async fn ups_003_dnscrypt_through_a_relay() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let server = serve(Arc::clone(&r), r.cert.clone()).await;
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let via = relay(Arc::clone(&count)).await;
    let up = upstream_via(server, pk, Some(via));
    for _ in 0..2 {
        let resp = up
            .exchange(&question(), Duration::from_secs(2))
            .await
            .unwrap();
        assert!(resp.ends_with(&[10, 9, 9, 9]));
    }
    // One certificate fetch and two queries.
    assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 3);
    assert_eq!(
        wayline_upstream::dnscrypt::parse_relay("sdns://gQ0xMjcuMC4wLjE6NDQz").unwrap(),
        "127.0.0.1:443".parse().unwrap()
    );
    assert_eq!(
        wayline_upstream::dnscrypt::parse_relay("203.0.113.7:8443").unwrap(),
        "203.0.113.7:8443".parse().unwrap()
    );
    assert!(wayline_upstream::dnscrypt::parse_relay(&format!("sdns://{}", "AQ")).is_err());
}

/// How the TCP side of a certificate-fetch stub behaves after the UDP side said "truncated".
#[derive(Clone, Copy)]
enum Tcp {
    /// Accepts and never answers.
    Silent,
    /// Announces a long answer and sends one byte every 100 ms.
    Drip,
    /// Answers with the certificate, framed, after the given time.
    Cert(Duration),
}

/// A resolver whose UDP side answers the certificate query "truncated" and whose TCP side
/// behaves as `mode` says; the encrypted queries are answered over UDP as usual.
async fn serve_truncated(r: Arc<TestResolver>, mode: Tcp) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind(addr).await.unwrap();
    let cert = r.cert.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = tcp.accept().await else {
                return;
            };
            let cert = cert.clone();
            tokio::spawn(async move {
                let mut lb = [0u8; 2];
                if s.read_exact(&mut lb).await.is_err() {
                    return;
                }
                let mut q = vec![0u8; usize::from(u16::from_be_bytes(lb))];
                if s.read_exact(&mut q).await.is_err() {
                    return;
                }
                match mode {
                    Tcp::Silent => std::future::pending::<()>().await,
                    Tcp::Drip => {
                        let _ = s.write_all(&2000u16.to_be_bytes()).await;
                        loop {
                            if s.write_all(&[0]).await.is_err() {
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                    Tcp::Cert(delay) => {
                        tokio::time::sleep(delay).await;
                        let a = cert_answer(&q, &cert);
                        let mut out = u16::try_from(a.len()).unwrap().to_be_bytes().to_vec();
                        out.extend_from_slice(&a);
                        let _ = s.write_all(&out).await;
                        // Keep the connection open, as a server would.
                        std::future::pending::<()>().await;
                    }
                }
            });
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = udp.recv_from(&mut buf).await else {
                return;
            };
            let pkt = &buf[..n];
            let reply = if let Some((q, pk, half)) = r.open(pkt) {
                r.seal(&answer(&q), &pk, &half)
            } else if parse_query(pkt).is_ok() {
                // The certificate query: the same message back, as a truncated response.
                let mut t = pkt.to_vec();
                t[2] |= 0x82;
                Some(t)
            } else {
                None
            };
            if let Some(reply) = reply {
                let _ = udp.send_to(&reply, from).await;
            }
        }
    });
    addr
}

/// REQ: UPS-003 (T39.4, ADR-260) — the certificate fetch ends within the query's deadline
/// when the TCP side of a truncated answer accepts and never replies.
#[tokio::test]
async fn ups_003_dnscrypt_cert_fetch_silent_tcp_ends_at_the_deadline() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let addr = serve_truncated(Arc::clone(&r), Tcp::Silent).await;
    let up = upstream_with(addr, pk, None, Duration::from_millis(700));
    let t = std::time::Instant::now();
    let done = tokio::time::timeout(
        Duration::from_secs(6),
        up.exchange(&question(), Duration::from_millis(700)),
    )
    .await;
    let Ok(res) = done else {
        panic!("the exchange did not end within 6 s");
    };
    assert!(matches!(res, Err(ExchangeError::Timeout)), "{res:?}");
    assert!(
        t.elapsed() < Duration::from_millis(1800),
        "took {:?}",
        t.elapsed()
    );
}

/// REQ: UPS-003 (T39.4, ADR-260) — a TCP side that answers one byte at a time is cut off at
/// the same deadline.
#[tokio::test]
async fn ups_003_dnscrypt_cert_fetch_slow_tcp_ends_at_the_deadline() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let addr = serve_truncated(Arc::clone(&r), Tcp::Drip).await;
    let up = upstream_with(addr, pk, None, Duration::from_millis(700));
    let t = std::time::Instant::now();
    let done = tokio::time::timeout(
        Duration::from_secs(6),
        up.exchange(&question(), Duration::from_millis(700)),
    )
    .await;
    let Ok(res) = done else {
        panic!("the exchange did not end within 6 s");
    };
    assert!(matches!(res, Err(ExchangeError::Timeout)), "{res:?}");
    assert!(
        t.elapsed() < Duration::from_millis(1800),
        "took {:?}",
        t.elapsed()
    );
}

/// REQ: UPS-003 (T39.4, ADR-260) — a second query to the same upstream while a certificate
/// fetch is pending waits no longer than its own deadline.
#[tokio::test]
async fn ups_003_dnscrypt_a_pending_fetch_does_not_hold_other_queries() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let addr = serve_truncated(Arc::clone(&r), Tcp::Silent).await;
    let up = Arc::new(upstream_with(addr, pk, None, Duration::from_millis(500)));
    let first = {
        let up = Arc::clone(&up);
        tokio::spawn(async move { up.exchange(&question(), Duration::from_secs(2)).await })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    let t = std::time::Instant::now();
    let done = tokio::time::timeout(
        Duration::from_secs(6),
        up.exchange(&question(), Duration::from_millis(500)),
    )
    .await;
    let Ok(res) = done else {
        panic!("the second exchange did not end within 6 s");
    };
    assert!(matches!(res, Err(ExchangeError::Timeout)), "{res:?}");
    assert!(
        t.elapsed() < Duration::from_millis(1200),
        "the second query took {:?}",
        t.elapsed()
    );
    first.abort();
}

/// REQ: UPS-003 (T39.4, ADR-260) — a certificate set too large for UDP still arrives over TCP.
#[tokio::test]
async fn ups_003_dnscrypt_cert_fetch_over_tcp_still_works() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let addr = serve_truncated(Arc::clone(&r), Tcp::Cert(Duration::ZERO)).await;
    let up = upstream(addr, pk);
    let resp = up
        .exchange(&question(), Duration::from_secs(2))
        .await
        .unwrap();
    assert!(resp.ends_with(&[10, 9, 9, 9]));
}

/// REQ: UPS-003 (T39.4, ADR-260) — the adaptive timeout is calibrated on small UDP answers: a
/// certificate set that needs TCP and arrives after it, within the configured timeout, is
/// still fetched, and the next query (certificate in hand) is answered within the short one.
#[tokio::test]
async fn ups_003_dnscrypt_cert_fetch_over_tcp_gets_the_configured_timeout() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let addr = serve_truncated(Arc::clone(&r), Tcp::Cert(Duration::from_millis(600))).await;
    let up = upstream_with(addr, pk, None, Duration::from_secs(2));
    let short = Duration::from_millis(250);
    let done = tokio::time::timeout(Duration::from_secs(6), up.exchange(&question(), short)).await;
    let Ok(res) = done else {
        panic!("the exchange did not end within 6 s");
    };
    let resp = res.unwrap();
    assert!(resp.ends_with(&[10, 9, 9, 9]));
    let again = up.exchange(&question(), short).await.unwrap();
    assert!(again.ends_with(&[10, 9, 9, 9]));
}

/// A resolver that answers every encrypted query over UDP with a sealed, truncated answer, and
/// over TCP (framed) with a sealed full answer after `delay`; the certificate goes over UDP.
/// Returns the address and the number of encrypted queries it saw over TCP.
async fn serve_sealed_truncated(
    r: Arc<TestResolver>,
    delay: Duration,
) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let udp = UdpSocket::bind(addr).await.unwrap();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (rt, counted) = (Arc::clone(&r), Arc::clone(&seen));
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = tcp.accept().await else {
                return;
            };
            let (r, counted) = (Arc::clone(&rt), Arc::clone(&counted));
            tokio::spawn(async move {
                let mut lb = [0u8; 2];
                if s.read_exact(&mut lb).await.is_err() {
                    return;
                }
                let mut pkt = vec![0u8; usize::from(u16::from_be_bytes(lb))];
                if s.read_exact(&mut pkt).await.is_err() {
                    return;
                }
                let Some((q, pk, half)) = r.open(&pkt) else {
                    return;
                };
                counted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(delay).await;
                let Some(sealed) = r.seal(&answer(&q), &pk, &half) else {
                    return;
                };
                let mut out = u16::try_from(sealed.len()).unwrap().to_be_bytes().to_vec();
                out.extend_from_slice(&sealed);
                let _ = s.write_all(&out).await;
                std::future::pending::<()>().await;
            });
        }
    });
    let cert = r.cert.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            let Ok((n, from)) = udp.recv_from(&mut buf).await else {
                return;
            };
            let pkt = &buf[..n];
            let reply = if let Some((q, pk, half)) = r.open(pkt) {
                // The answer, sealed, with the truncated flag set.
                let mut a = answer(&q);
                a[2] |= 0x02;
                r.seal(&a, &pk, &half)
            } else if parse_query(pkt).is_ok() {
                Some(cert_answer(pkt, &cert))
            } else {
                None
            };
            if let Some(reply) = reply {
                let _ = udp.send_to(&reply, from).await;
            }
        }
    });
    (addr, seen)
}

/// REQ: UPS-003 (T39.4, ADR-260) — the adaptive timeout bounds the first (UDP) round only: the
/// retry over TCP that a truncated encrypted answer asks for gets the configured timeout, so
/// an answer that arrives after the short timeout and within the configured one is returned.
#[tokio::test]
async fn ups_003_dnscrypt_truncated_answer_tcp_retry_gets_the_configured_timeout() {
    let r = Arc::new(TestResolver::new(true));
    let pk = r.provider.verifying_key().to_bytes();
    let (addr, seen) = serve_sealed_truncated(Arc::clone(&r), Duration::from_millis(600)).await;
    let up = upstream_with(addr, pk, None, Duration::from_secs(2));
    let short = Duration::from_millis(250);
    let done = tokio::time::timeout(Duration::from_secs(6), up.exchange(&question(), short)).await;
    let Ok(res) = done else {
        panic!("the exchange did not end within 6 s");
    };
    let resp = res.unwrap();
    assert!(resp.ends_with(&[10, 9, 9, 9]));
    assert_eq!(seen.load(std::sync::atomic::Ordering::Relaxed), 1);
}
