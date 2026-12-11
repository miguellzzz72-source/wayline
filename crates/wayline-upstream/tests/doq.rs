//! UPS-002 (T7.7) — DoQ upstreams (RFC 9250) against a local QUIC server with a throwaway
//! certificate: answers, verification, reconnecting after the server goes away, and (ADR-213)
//! a query that finds its reused connection gone is sent once more on a new one.

#![allow(clippy::unwrap_used, clippy::cast_possible_truncation)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use wayline_proto::{NameBuf, ResponseBuilder, parse_query, rcode, rtype, summarize};
use wayline_upstream::{
    Bootstrap, Close, Endpoint, ExchangeError, Question, TlsOptions, Upstream, UpstreamOptions,
};
use tokio::sync::Notify;

struct Cert {
    der: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

fn cert() -> Cert {
    let c = rcgen::generate_simple_self_signed(vec!["dns.test".into()]).unwrap();
    Cert {
        der: c.cert.der().clone(),
        key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(c.signing_key.serialize_der())),
    }
}

fn answer(req: &[u8]) -> Option<Vec<u8>> {
    let q = parse_query(req).ok()?;
    let mut out = [0u8; 512];
    let mut b = ResponseBuilder::new(&q, &mut out, rcode::NOERROR).ok()?;
    b.answer_a(300, Ipv4Addr::new(192, 0, 2, 9)).ok()?;
    let len = b.finish(None).ok()?;
    Some(out[..len].to_vec())
}

type Conns = Arc<std::sync::Mutex<Vec<quinn::Connection>>>;

/// What the test server does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Behave {
    /// Answers every query.
    Answer,
    /// Closes the connection when it accepts the n-th stream of that connection (1-based);
    /// answers the streams before it.
    CloseOnStream(u32),
    /// As `CloseOnStream`, on the first connection only; later ones answer every query.
    CloseFirstOnStream(u32),
    /// Closes the connection with `DOQ_EXCESSIVE_LOAD` (4, RFC 9250 §4.3) when it accepts the
    /// n-th stream of that connection; answers the streams before it.
    ExcessiveLoadOnStream(u32),
    /// Reads the n-th stream's query and resets the stream with `DOQ_UNSPECIFIED_ERROR` (5),
    /// RFC 9250 §4.3; answers the others.
    ResetStream(u32),
    /// Reads every stream's query and resets it with error 5 (sign of life without DNS answer).
    ResetEveryStream,
    /// Waits `Duration` after reading each query before answering (live transport, slow answers).
    SlowAnswer(Duration),
    /// Reads and ACKs every stream, then never sends a DNS answer (live transport, silent app).
    AckNeverAnswer,
    /// Stops (`STOP_SENDING`) and resets every stream with error 5 as it arrives; its stream
    /// window is 8 bytes, so the client is still writing the query when the stop comes.
    StopEveryStream,
    /// Refuses every connection attempt.
    Refuse,
    /// Refuses the held first connection attempt once released; accepts later ones.
    RefuseHeld,
}

/// What the test server saw.
#[derive(Debug, Default)]
struct Seen {
    /// Connection attempts (`Incoming`), counted as the endpoint hands them out.
    incoming: AtomicU32,
    /// Handshakes completed.
    conns: AtomicU32,
    /// Streams accepted.
    streams: AtomicU32,
    /// Queries whose ID wasn't 0.
    bad_ids: AtomicU32,
}

struct Server {
    addr: SocketAddr,
    seen: Arc<Seen>,
    /// The connections it accepted, so a test can close them.
    conns: Conns,
}

/// A DoQ server; with `hold`, the first connection attempt waits for that notification before
/// its handshake goes on.
fn doq_server(c: &Cert, behave: Behave, hold: Option<Arc<Notify>>) -> Server {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![c.der.clone()], c.key.clone_key())
    .unwrap();
    tls.alpn_protocols = vec![b"doq".to_vec()];
    let mut cfg =
        quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
    if behave == Behave::StopEveryStream {
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window(quinn::VarInt::from_u32(8));
        cfg.transport_config(Arc::new(transport));
    }
    let ep = quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    let conns: Conns = Arc::default();
    let seen = Arc::new(Seen::default());
    let (kept, counts) = (Arc::clone(&conns), Arc::clone(&seen));
    tokio::spawn(async move {
        let mut hold = hold;
        while let Some(incoming) = ep.accept().await {
            counts.incoming.fetch_add(1, Ordering::SeqCst);
            if behave == Behave::Refuse {
                incoming.refuse();
                continue;
            }
            let gate = hold.take();
            let (kept, counts) = (Arc::clone(&kept), Arc::clone(&counts));
            tokio::spawn(async move {
                let gated = gate.is_some();
                if let Some(gate) = gate {
                    gate.notified().await;
                }
                if gated && behave == Behave::RefuseHeld {
                    incoming.refuse();
                    return;
                }
                let Ok(conn) = incoming.await else { return };
                let no = counts.conns.fetch_add(1, Ordering::SeqCst) + 1;
                kept.lock().unwrap().push(conn.clone());
                let mut nth = 0;
                while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    nth += 1;
                    counts.streams.fetch_add(1, Ordering::SeqCst);
                    let close = match behave {
                        Behave::CloseOnStream(n) => (n == nth).then_some(0),
                        Behave::CloseFirstOnStream(n) => (n == nth && no == 1).then_some(0),
                        Behave::ExcessiveLoadOnStream(n) => (n == nth).then_some(4),
                        _ => None,
                    };
                    if let Some(code) = close {
                        conn.close(quinn::VarInt::from_u32(code), b"going away");
                        return;
                    }
                    if behave == Behave::StopEveryStream {
                        let _ = recv.stop(quinn::VarInt::from_u32(5));
                        let _ = send.reset(quinn::VarInt::from_u32(5));
                        continue;
                    }
                    let counts = Arc::clone(&counts);
                    tokio::spawn(async move {
                        let Ok(data) = recv.read_to_end(70_000).await else {
                            return;
                        };
                        if behave == Behave::ResetStream(nth) || behave == Behave::ResetEveryStream
                        {
                            let _ = send.reset(quinn::VarInt::from_u32(5));
                            return;
                        }
                        if behave == Behave::AckNeverAnswer {
                            // Keep the stream alive without answering so QUIC ACKs flow normally.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            let _ = send;
                            return;
                        }
                        if let Behave::SlowAnswer(delay) = behave {
                            tokio::time::sleep(delay).await;
                        }
                        let msg = &data[2..];
                        if msg[..2] != [0, 0] {
                            counts.bad_ids.fetch_add(1, Ordering::Relaxed);
                        }
                        let a = answer(msg).unwrap();
                        let mut f = (a.len() as u16).to_be_bytes().to_vec();
                        f.extend_from_slice(&a);
                        let _ = send.write_all(&f).await;
                        let _ = send.finish();
                    });
                }
            });
        }
    });
    Server { addr, seen, conns }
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

fn opts(name: &str) -> UpstreamOptions {
    UpstreamOptions {
        timeout: Duration::from_secs(2),
        tls_server_name: Some(name.into()),
        ..UpstreamOptions::default()
    }
}

fn trusted(c: &Cert) -> TlsOptions {
    TlsOptions {
        extra_roots: vec![c.der.clone()],
    }
}

/// A `quic://` upstream to `addr` that trusts `c`.
fn upstream(c: &Cert, addr: SocketAddr) -> Upstream {
    let ep = Endpoint::parse(&format!("quic://{addr}")).unwrap();
    Upstream::build(1, "doq", ep, &opts("dns.test"), &trusted(c)).unwrap()
}

/// As [`upstream`], with this idle timeout.
fn upstream_idle(c: &Cert, addr: SocketAddr, idle: Duration) -> Upstream {
    let ep = Endpoint::parse(&format!("quic://{addr}")).unwrap();
    let o = UpstreamOptions {
        idle_timeout: idle,
        ..opts("dns.test")
    };
    Upstream::build(1, "doq", ep, &o, &trusted(c)).unwrap()
}

/// A UDP relay to `to` on loopback that drops every datagram, both ways, while `down` is set.
async fn udp_relay(to: SocketAddr, down: Arc<AtomicBool>) -> SocketAddr {
    let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let back = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    back.connect(to).await.unwrap();
    let addr = front.local_addr().unwrap();
    let client = Arc::new(std::sync::Mutex::new(None::<SocketAddr>));
    let (f, b, cl, d) = (
        Arc::clone(&front),
        Arc::clone(&back),
        Arc::clone(&client),
        Arc::clone(&down),
    );
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        while let Ok((n, from)) = f.recv_from(&mut buf).await {
            *cl.lock().unwrap() = Some(from);
            if !d.load(Ordering::SeqCst) {
                let _ = b.send(&buf[..n]).await;
            }
        }
    });
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        while let Ok(n) = back.recv(&mut buf).await {
            let to = *client.lock().unwrap();
            if let Some(to) = to
                && !down.load(Ordering::SeqCst)
            {
                let _ = front.send_to(&buf[..n], to).await;
            }
        }
    });
    addr
}

async fn ask(up: &Upstream) -> Result<Vec<u8>, ExchangeError> {
    up.exchange(&question(), Duration::from_secs(2)).await
}

/// Waits (at most `limit`) until `f` holds.
async fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while !f() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

/// How many of `up`'s connections ended for `why`.
fn closed(up: &Upstream, why: Close) -> u64 {
    let i = Close::ALL.iter().position(|c| *c == why).unwrap();
    up.connections().snapshot().closed[i]
}

/// REQ: UPS-002 — `quic://` upstreams answer over one connection (ID 0 on every query),
/// verify the certificate, and reconnect when the server goes away.
#[tokio::test]
async fn ups_002_doq_upstream() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let ep = Endpoint::parse(&format!("quic://{}", srv.addr)).unwrap();
    assert_eq!(ep.protocol, wayline_upstream::Protocol::Quic);
    assert_eq!(Endpoint::parse("quic://9.9.9.9").unwrap().port, 853);
    let up = upstream(&c, srv.addr);
    for _ in 0..5 {
        let resp = ask(&up).await.unwrap();
        assert_eq!(summarize(&resp).unwrap().answers, 1);
    }
    assert_eq!(
        srv.seen.bad_ids.load(Ordering::Relaxed),
        0,
        "DoQ queries carry ID 0"
    );

    // The wrong name, or an unknown issuer: refused.
    let wrong = Upstream::build(2, "doq", ep.clone(), &opts("other.test"), &trusted(&c)).unwrap();
    assert!(ask(&wrong).await.is_err());
    let untrusted = Upstream::build(
        3,
        "doq",
        ep.clone(),
        &opts("dns.test"),
        &TlsOptions::default(),
    )
    .unwrap();
    assert!(ask(&untrusted).await.is_err());

    // The server closes the connection (say, a restart), and the next query goes out before
    // the client has heard of it: that query is sent again on a new connection (ADR-213), so
    // every query succeeds.
    let before = srv.conns.lock().unwrap().len();
    for conn in srv.conns.lock().unwrap().iter() {
        conn.close(quinn::VarInt::from_u32(0), b"restart");
    }
    let mut ok = 0;
    for _ in 0..3 {
        ok += usize::from(ask(&up).await.is_ok());
    }
    assert_eq!(
        ok, 3,
        "every query after the server closed the connection is answered ({ok}/3)"
    );
    assert!(
        srv.conns.lock().unwrap().len() > before,
        "a new connection was made"
    );
}

/// REQ: UPS-002 (ADR-213) — a reused connection the server closes when the query arrives: the
/// query is sent again, once, on a new connection, within the same attempt.
#[tokio::test]
async fn ups_002_doq_a_connection_the_server_closes_on_a_query_is_retried_on_a_new_one() {
    let c = cert();
    let srv = doq_server(&c, Behave::CloseOnStream(2), None);
    let up = upstream(&c, srv.addr);
    assert!(
        ask(&up).await.is_ok(),
        "the first query opens the connection"
    );
    let resp = ask(&up)
        .await
        .expect("the second query is answered on a new connection");
    assert_eq!(summarize(&resp).unwrap().answers, 1);
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 2, "two connections");
    assert_eq!(up.connections().snapshot().retried, 1);
}

/// REQ: UPS-002 (ADR-213) — a new connection is never retried: a server that refuses the
/// handshake, or closes a connection on its first query, sees one attempt per query.
#[tokio::test]
async fn ups_002_doq_a_refused_new_connection_is_not_retried() {
    let c = cert();
    let srv = doq_server(&c, Behave::Refuse, None);
    let up = upstream(&c, srv.addr);
    for _ in 0..3 {
        assert!(ask(&up).await.is_err());
    }
    assert_eq!(
        srv.seen.incoming.load(Ordering::SeqCst),
        3,
        "one handshake per query"
    );

    let srv = doq_server(&c, Behave::CloseOnStream(1), None);
    let up = upstream(&c, srv.addr);
    for _ in 0..3 {
        assert!(ask(&up).await.is_err());
    }
    assert_eq!(srv.seen.incoming.load(Ordering::SeqCst), 3);
    assert_eq!(
        srv.seen.streams.load(Ordering::SeqCst),
        3,
        "each query sent once"
    );
    assert_eq!(up.connections().snapshot().retried, 0);
}

/// REQ: UPS-002 (ADR-213) — a stream the server resets (error 5, `DOQ_UNSPECIFIED_ERROR`) is
/// its answer to that query: a failure, not retried, and the connection is kept.
#[tokio::test]
async fn ups_002_doq_a_stream_reset_by_the_peer_is_not_retried() {
    let c = cert();
    let srv = doq_server(&c, Behave::ResetStream(2), None);
    let up = upstream(&c, srv.addr);
    assert!(ask(&up).await.is_ok());
    let err = ask(&up).await.unwrap_err();
    assert!(err.to_string().contains("reset"), "{err}");
    assert_eq!(srv.seen.streams.load(Ordering::SeqCst), 2, "sent once");
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 1);
    assert_eq!(up.connections().snapshot().retried, 0);
    assert!(ask(&up).await.is_ok(), "the connection still answers");
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 1);
}

/// REQ: UPS-002 (ADR-213) — a handshake goes on when the query that started it runs out of
/// time, and the next queries take it instead of starting their own.
#[tokio::test]
async fn ups_002_doq_a_handshake_outlives_a_timed_out_query() {
    let c = cert();
    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::Answer, Some(Arc::clone(&hold)));
    let up = upstream(&c, srv.addr);
    // The server holds the first handshake: the query's time runs out.
    let first = up.exchange(&question(), Duration::from_millis(100)).await;
    assert!(matches!(first, Err(ExchangeError::Timeout)), "{first:?}");
    hold.notify_one();
    let (a, b, d) = tokio::join!(ask(&up), ask(&up), ask(&up));
    assert!(a.is_ok() && b.is_ok() && d.is_ok(), "{a:?} {b:?} {d:?}");
    assert_eq!(
        srv.seen.incoming.load(Ordering::SeqCst),
        1,
        "one handshake for all four queries"
    );
}

/// REQ: UPS-002 (ADR-213) — a dropped upstream (a reload) leaves nothing behind: its
/// connection is closed, and a handshake in progress is abandoned.
#[tokio::test]
async fn ups_002_doq_a_dropped_upstream_leaves_no_connection_or_handshake() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let up = upstream(&c, srv.addr);
    assert!(ask(&up).await.is_ok());
    let conn = srv.conns.lock().unwrap()[0].clone();
    drop(up);
    let why = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    assert!(
        matches!(why, Ok(quinn::ConnectionError::ApplicationClosed(_))),
        "the client closed it: {why:?}"
    );

    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::Answer, Some(Arc::clone(&hold)));
    let up = upstream(&c, srv.addr);
    let first = up.exchange(&question(), Duration::from_millis(100)).await;
    assert!(first.is_err());
    drop(up);
    hold.notify_one();
    // An abandoned handshake never completes; one that went on would within milliseconds.
    let completed = || srv.seen.conns.load(Ordering::SeqCst) > 0;
    assert!(
        !wait_until(Duration::from_secs(1), completed).await,
        "no handshake completed after the upstream was dropped"
    );
}

/// REQ: UPS-008 (ADR-213) — DoQ connections are counted like DoT's: opens, failed opens,
/// connect time, retries, closes by reason, and the open connection.
#[tokio::test]
async fn ups_008_doq_connections_are_counted() {
    let c = cert();
    let srv = doq_server(&c, Behave::CloseOnStream(2), None);
    let up = upstream(&c, srv.addr);
    assert!(ask(&up).await.is_ok());
    assert!(ask(&up).await.is_ok(), "answered on a new connection");
    assert!(
        wait_until(Duration::from_secs(5), || closed(&up, Close::Server) == 1).await,
        "the connection the server closed is counted"
    );
    let s = up.connections().snapshot();
    assert_eq!((s.opened, s.open_failed, s.retried, s.live), (2, 0, 1, 1));
    assert!(s.connect_us > 0);

    // A handshake that fails is a failed open.
    let ep = Endpoint::parse(&format!("quic://{}", srv.addr)).unwrap();
    let wrong = Upstream::build(2, "doq", ep, &opts("other.test"), &trusted(&c)).unwrap();
    assert!(ask(&wrong).await.is_err());
    let s = wrong.connections().snapshot();
    assert_eq!((s.opened, s.open_failed, s.live), (0, 1, 0));

    // A connection unused for the idle timeout is closed as idle.
    let srv = doq_server(&c, Behave::Answer, None);
    let ep = Endpoint::parse(&format!("quic://{}", srv.addr)).unwrap();
    let quick = UpstreamOptions {
        idle_timeout: Duration::from_millis(300),
        ..opts("dns.test")
    };
    let up = Upstream::build(3, "doq", ep, &quick, &trusted(&c)).unwrap();
    assert!(ask(&up).await.is_ok());
    assert!(
        wait_until(Duration::from_secs(5), || closed(&up, Close::Idle) == 1).await,
        "closed as idle"
    );
    assert_eq!(up.connections().snapshot().live, 0);
}

/// REQ: UPS-002 (ADR-213) — a handshake that completed after every query waiting for it had
/// run out of time, and whose connection has idled out since, is not handed to the next query:
/// that query opens a new connection and is answered.
#[tokio::test]
async fn ups_002_doq_an_expired_unclaimed_handshake_does_not_fail_the_next_query() {
    let c = cert();
    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::Answer, Some(Arc::clone(&hold)));
    let up = upstream_idle(&c, srv.addr, Duration::from_millis(600));
    let first = up.exchange(&question(), Duration::from_millis(100)).await;
    assert!(matches!(first, Err(ExchangeError::Timeout)), "{first:?}");
    hold.notify_one();
    // Nobody waits for the handshake now: it completes, and the connection idles out unused.
    assert!(wait_until(Duration::from_secs(5), || closed(&up, Close::Idle) == 1).await);
    let second = ask(&up).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(
        srv.seen.incoming.load(Ordering::SeqCst),
        2,
        "a new handshake for the next query"
    );
}

/// REQ: UPS-002 (ADR-213) — a handshake that failed after every query waiting for it had run
/// out of time is not the next query's answer: that query makes a handshake of its own.
#[tokio::test]
async fn ups_002_doq_a_failed_unclaimed_handshake_does_not_fail_the_next_query() {
    let c = cert();
    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::RefuseHeld, Some(Arc::clone(&hold)));
    let up = upstream(&c, srv.addr);
    let first = up.exchange(&question(), Duration::from_millis(100)).await;
    assert!(matches!(first, Err(ExchangeError::Timeout)), "{first:?}");
    hold.notify_one();
    assert!(
        wait_until(Duration::from_secs(5), || {
            up.connections().snapshot().open_failed == 1
        })
        .await,
        "the held handshake was refused"
    );
    let second = ask(&up).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(srv.seen.incoming.load(Ordering::SeqCst), 2);
}

/// REQ: UPS-002 (ADR-213) — an open connection from a handshake nobody waited for is used like
/// a kept one: if the server has closed it by the time the query arrives, the query is sent
/// again on a new connection.
#[tokio::test]
async fn ups_002_doq_an_unclaimed_handshake_counts_as_a_reused_connection() {
    let c = cert();
    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::CloseFirstOnStream(1), Some(Arc::clone(&hold)));
    let up = upstream(&c, srv.addr);
    let first = up.exchange(&question(), Duration::from_millis(100)).await;
    assert!(matches!(first, Err(ExchangeError::Timeout)), "{first:?}");
    hold.notify_one();
    assert!(
        wait_until(Duration::from_secs(5), || up
            .connections()
            .snapshot()
            .opened
            == 1)
        .await,
        "the held handshake completed"
    );
    let second = ask(&up).await;
    assert!(second.is_ok(), "{second:?}");
    assert_eq!(srv.seen.incoming.load(Ordering::SeqCst), 2);
    assert_eq!(up.connections().snapshot().retried, 1);
}

/// REQ: UPS-002 (ADR-213) — a stream the server stops (`STOP_SENDING`) is its refusal of that
/// query, like a reset: not retried, and the connection stays in use (one connection for 30
/// queries, not one each).
#[tokio::test]
async fn ups_002_doq_a_stream_the_server_stopped_is_not_retried_and_keeps_the_connection() {
    let c = cert();
    let srv = doq_server(&c, Behave::StopEveryStream, None);
    let up = upstream(&c, srv.addr);
    for _ in 0..30 {
        let err = ask(&up).await.unwrap_err();
        assert!(err.to_string().contains("stopped"), "{err}");
    }
    assert_eq!(
        srv.seen.incoming.load(Ordering::SeqCst),
        1,
        "one connection"
    );
    assert_eq!(
        srv.seen.streams.load(Ordering::SeqCst),
        30,
        "each query sent once"
    );
    let s = up.connections().snapshot();
    assert_eq!((s.opened, s.retried, s.live), (1, 0, 1));
}

/// REQ: UPS-002 (ADR-213) — a connection the server closes with `DOQ_EXCESSIVE_LOAD` (RFC 9250
/// §4.3) is not answered by sending its queries again at once on a new connection.
#[tokio::test]
async fn ups_002_doq_a_connection_closed_for_excessive_load_is_not_retried() {
    let c = cert();
    let srv = doq_server(&c, Behave::ExcessiveLoadOnStream(2), None);
    let up = upstream(&c, srv.addr);
    assert!(ask(&up).await.is_ok());
    assert!(ask(&up).await.is_err(), "not sent again");
    assert_eq!(srv.seen.incoming.load(Ordering::SeqCst), 1);
    assert_eq!(srv.seen.streams.load(Ordering::SeqCst), 2);
    assert_eq!(up.connections().snapshot().retried, 0);
}

/// REQ: UPS-002 (ADR-213) — a handshake begun while the path is down is given up after a short
/// bound, not kept while QUIC backs off its retransmissions: after the outage, the first
/// answer comes within that bound and one more attempt, not seconds later.
#[tokio::test]
async fn ups_002_doq_answers_soon_after_an_outage_ends() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let down = Arc::new(AtomicBool::new(true));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = upstream(&c, relay);
    let attempt = Duration::from_millis(400);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        assert!(up.exchange(&question(), attempt).await.is_err());
    }
    down.store(false, Ordering::SeqCst);
    let back = Instant::now();
    let answered = loop {
        if up.exchange(&question(), attempt).await.is_ok() {
            break back.elapsed();
        }
        assert!(
            back.elapsed() < Duration::from_secs(10),
            "no answer 10 s after the outage"
        );
    };
    // The bound is 3 s; a query waits at most one attempt (0.4 s) more.
    assert!(
        answered < Duration::from_millis(4_500),
        "first answer {answered:?} after the outage ended"
    );
}

/// A plain DNS server on loopback for bootstrap lookups: A questions get 127.0.0.1, any other
/// question an empty answer.
async fn bootstrap_server() -> SocketAddr {
    let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = sock.recv_from(&mut buf).await {
            let Ok(q) = parse_query(&buf[..n]) else {
                continue;
            };
            let mut out = [0u8; 512];
            let Ok(mut b) = ResponseBuilder::new(&q, &mut out, rcode::NOERROR) else {
                continue;
            };
            if q.qtype == rtype::A {
                let _ = b.answer_a(300, Ipv4Addr::LOCALHOST);
            }
            let Ok(len) = b.finish(None) else { continue };
            let _ = sock.send_to(&out[..len], from).await;
        }
    });
    addr
}

/// REQ: UPS-002, UPS-009 (ADR-213) — the 3 s bound covers the QUIC handshake only, not the
/// address lookup: a hostname upstream whose first bootstrap server never answers (each
/// lookup waits 2 s for it before asking the next, A and then AAAA) connects on its first
/// handshake, instead of having every handshake cut before its lookup is done.
#[tokio::test]
async fn ups_002_doq_a_slow_bootstrap_lookup_does_not_use_up_the_handshake_bound() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    // Bound and never read: queries to it go unanswered (no port-unreachable either).
    let dead = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let good = bootstrap_server().await;
    let ep = Endpoint::parse(&format!("quic://dns.test:{}", srv.addr.port())).unwrap();
    let o = UpstreamOptions {
        bootstrap: Some(Arc::new(Bootstrap::new(vec![
            dead.local_addr().unwrap(),
            good,
        ]))),
        ..opts("dns.test")
    };
    let up = Upstream::build(1, "doq", ep, &o, &trusted(&c)).unwrap();
    // The lookup takes about 4 s; queries of 2 s run out of time meanwhile.
    let start = Instant::now();
    let answered = loop {
        if ask(&up).await.is_ok() {
            break start.elapsed();
        }
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "never connected: {:?}",
            up.connections().snapshot()
        );
    };
    assert!(
        answered < Duration::from_secs(8),
        "answered after {answered:?}"
    );
    let s = up.connections().snapshot();
    assert_eq!((s.opened, s.open_failed), (1, 0), "one handshake, not cut");
    assert_eq!(srv.seen.incoming.load(Ordering::SeqCst), 1);
}

/// REQ: UPS-002 (ADR-213) — a caller with a longer timeout than any query attempt (the pre-save
/// check of a draft upstream, the synthetic probes) gives a new connection's handshake that
/// long, not 3 s.
#[tokio::test]
async fn ups_002_doq_a_longer_timeout_gives_the_handshake_that_long() {
    let c = cert();
    let hold = Arc::new(Notify::new());
    let srv = doq_server(&c, Behave::Answer, Some(Arc::clone(&hold)));
    let up = upstream(&c, srv.addr);
    // The server holds the handshake for 4 s, past the 3 s a query's handshake gets.
    let release = Arc::clone(&hold);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        release.notify_one();
    });
    let r = up.exchange(&question(), Duration::from_secs(6)).await;
    assert!(r.is_ok(), "{r:?}");
    let s = up.connections().snapshot();
    assert_eq!((s.opened, s.open_failed), (1, 0));
}

/// REQ: UPS-008 (ADR-235) — a DoQ connection whose idle timer expires while a query went
/// unanswered is counted as `unanswered`, not `idle`.
#[tokio::test]
async fn ups_008_doq_idle_timeout_with_unanswered_query_is_counted_unanswered() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let down = Arc::new(AtomicBool::new(false));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = upstream_idle(&c, relay, Duration::from_millis(400));
    assert!(ask(&up).await.is_ok());

    down.store(true, Ordering::SeqCst);
    let _ = up.exchange(&question(), Duration::from_secs(3)).await;
    assert!(
        wait_until(Duration::from_secs(5), || {
            closed(&up, Close::Unanswered) == 1
        })
        .await,
        "silent idle timeout with an unanswered query is counted unanswered: {:?}",
        up.connections().snapshot()
    );
    assert_eq!(closed(&up, Close::Idle), 0);
}

/// REQ: UPS-008 (ADR-235) — a quiet DoQ connection whose queries were all answered still closes
/// as `idle`, never `unanswered` (negative test N5).
#[tokio::test]
async fn ups_008_doq_quiet_idle_timeout_stays_idle() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let up = upstream_idle(&c, srv.addr, Duration::from_millis(250));
    assert!(ask(&up).await.is_ok());

    assert!(
        wait_until(Duration::from_secs(3), || closed(&up, Close::Idle) == 1).await,
        "quiet idle timeout stays idle: {:?}",
        up.connections().snapshot()
    );
    assert_eq!(closed(&up, Close::Unanswered), 0);

    // Next query after idle close opens a second connection cleanly.
    assert!(ask(&up).await.is_ok());
    assert_eq!(up.connections().snapshot().opened, 2);
}

/// REQ: UPS-002, UPS-008 (ADR-235) — a blackholed DoQ connection is evicted on transport
/// silence, replaced for in-flight queries, counted as `unanswered`, and keeps the breaker closed.
#[tokio::test]
async fn ups_002_doq_a_silent_connection_is_evicted_and_replaced() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let down = Arc::new(AtomicBool::new(false));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = Arc::new(upstream(&c, relay));
    assert!(ask(&up).await.is_ok());
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 1);

    down.store(true, Ordering::SeqCst);
    let r1 = up.exchange(&question(), Duration::from_millis(300)).await;
    assert!(matches!(r1, Err(ExchangeError::Timeout)), "{r1:?}");
    tokio::time::sleep(Duration::from_millis(800)).await;

    let inflight = {
        let up = Arc::clone(&up);
        tokio::spawn(async move { up.exchange(&question(), Duration::from_secs(6)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    let r2 = up.exchange(&question(), Duration::from_millis(300)).await;
    assert!(matches!(r2, Err(ExchangeError::Timeout)), "{r2:?}");
    down.store(false, Ordering::SeqCst);

    let inflight_res = inflight.await.unwrap();
    assert!(
        inflight_res.is_ok(),
        "in-flight query retried on replacement: {inflight_res:?}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            closed(&up, Close::Unanswered) == 1
        })
        .await,
        "evicted connection counted as unanswered: {:?}",
        up.connections().snapshot()
    );
    assert_eq!(
        srv.seen.conns.load(Ordering::SeqCst),
        2,
        "replacement connection opened"
    );
    assert_eq!(up.connections().snapshot().opened, 2);
    assert!(up.connections().snapshot().retried >= 1);
    assert_eq!(
        up.health.snapshot().breaker,
        wayline_upstream::health::Breaker::Closed
    );
}

/// REQ: UPS-002, UPS-006, UPS-008 (ADR-235) — when the breaker opens with cause `consecutive` on
/// a silent DoQ connection, the connection is evicted so the half-open probe opens a fresh one.
#[tokio::test]
async fn ups_002_doq_breaker_opening_evicts_silent_connection_for_probe() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let down = Arc::new(AtomicBool::new(false));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = upstream(&c, relay);
    assert!(ask(&up).await.is_ok());

    down.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        let r = up.exchange(&question(), Duration::from_millis(150)).await;
        assert!(matches!(r, Err(ExchangeError::Timeout)), "{r:?}");
    }
    assert_eq!(
        up.health.snapshot().breaker,
        wayline_upstream::health::Breaker::Open
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            closed(&up, Close::Unanswered) == 1
        })
        .await,
        "breaker opening evicted the silent connection: {:?}",
        up.connections().snapshot()
    );
    assert_eq!(up.connections().snapshot().live, 0);

    down.store(false, Ordering::SeqCst);
    assert!(ask(&up).await.is_ok());
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 2);
}

/// REQ: UPS-002, UPS-008 (ADR-235) — live transport with slow answers (hedged short timeout)
/// receives ACKs and keeps the connection open (negative test N1).
#[tokio::test]
async fn ups_002_doq_slow_answers_keep_the_connection() {
    let c = cert();
    let srv = doq_server(&c, Behave::SlowAnswer(Duration::from_millis(600)), None);
    let up = upstream(&c, srv.addr);
    up.set_doq_evict_timings(Duration::from_millis(100), Duration::from_millis(200));

    // Warm the connection first with a patient query.
    assert!(ask(&up).await.is_ok());
    assert_eq!(up.connections().snapshot().opened, 1);

    for _ in 0..5 {
        let r = up.exchange(&question(), Duration::from_millis(100)).await;
        assert!(matches!(r, Err(ExchangeError::Timeout)), "{r:?}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s = up.connections().snapshot();
    assert_eq!(s.opened, 1, "slow answers must not evict: {s:?}");
    assert_eq!(closed(&up, Close::Unanswered), 0, "{s:?}");
    assert!(up.health.snapshot().failures >= 5);
}

/// REQ: UPS-002, UPS-008 (ADR-235) — live transport whose server ACKs streams but never answers
/// keeps the connection open (negative test N2, distinguishes transport silence from app stall).
#[tokio::test]
async fn ups_002_doq_acked_unanswered_streams_keep_the_connection() {
    let c = cert();
    let srv = doq_server(&c, Behave::AckNeverAnswer, None);
    let up = upstream(&c, srv.addr);
    up.set_doq_evict_timings(Duration::from_millis(100), Duration::from_millis(200));

    for _ in 0..5 {
        let r = up.exchange(&question(), Duration::from_millis(150)).await;
        assert!(matches!(r, Err(ExchangeError::Timeout)), "{r:?}");
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let s = up.connections().snapshot();
    assert_eq!(s.opened, 1, "ACKing server must not be evicted: {s:?}");
    assert_eq!(closed(&up, Close::Unanswered), 0, "{s:?}");
}

/// REQ: UPS-002, UPS-008 (ADR-235) — overlapping timeouts count once and do not evict a
/// connection that answers afterwards (negative test N3).
#[tokio::test]
async fn ups_002_doq_overlapping_timeouts_do_not_evict() {
    let c = cert();
    let srv = doq_server(&c, Behave::Answer, None);
    let down = Arc::new(AtomicBool::new(false));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = Arc::new(upstream(&c, relay));
    up.set_doq_evict_timings(Duration::from_millis(50), Duration::from_millis(200));
    assert!(ask(&up).await.is_ok());

    down.store(true, Ordering::SeqCst);
    let q = question();
    let (r1, r2, r3) = tokio::join!(
        up.exchange(&q, Duration::from_millis(200)),
        up.exchange(&q, Duration::from_millis(250)),
        up.exchange(&q, Duration::from_millis(300)),
    );
    assert!(matches!(r1, Err(ExchangeError::Timeout)), "{r1:?}");
    assert!(matches!(r2, Err(ExchangeError::Timeout)), "{r2:?}");
    assert!(matches!(r3, Err(ExchangeError::Timeout)), "{r3:?}");

    down.store(false, Ordering::SeqCst);
    assert!(ask(&up).await.is_ok());
    let s = up.connections().snapshot();
    assert_eq!(s.opened, 1, "overlapping timeouts must not evict: {s:?}");
    assert_eq!(closed(&up, Close::Unanswered), 0, "{s:?}");
}

/// REQ: UPS-002, UPS-008 (ADR-235) — server stream resets are a sign of life, keep the
/// connection open, and let a subsequent idle close stay `idle` rather than `unanswered` (N4).
#[tokio::test]
async fn ups_002_doq_server_stream_resets_keep_the_connection() {
    let c = cert();
    let srv = doq_server(&c, Behave::ResetEveryStream, None);
    let up = upstream_idle(&c, srv.addr, Duration::from_millis(250));
    up.set_doq_evict_timings(Duration::from_millis(50), Duration::from_millis(200));

    for _ in 0..3 {
        let r = up.exchange(&question(), Duration::from_millis(300)).await;
        assert!(matches!(r, Err(ExchangeError::Io(_))), "{r:?}");
    }
    let s = up.connections().snapshot();
    assert_eq!(s.opened, 1, "stream resets keep the connection: {s:?}");
    assert_eq!(closed(&up, Close::Unanswered), 0, "{s:?}");
    assert!(
        wait_until(Duration::from_secs(3), || closed(&up, Close::Idle) == 1).await,
        "after server resets, idle close stays idle (record_life ran): {:?}",
        up.connections().snapshot()
    );
    assert_eq!(closed(&up, Close::Unanswered), 0);
}

async fn trigger_silent_evict(
    up: &Upstream,
    srv: &Server,
    down: &Arc<AtomicBool>,
    target_conns: u32,
    target_unanswered: u64,
) -> Instant {
    down.store(false, Ordering::SeqCst);
    let waiter = tokio::spawn({
        let down = Arc::clone(down);
        let seen = Arc::clone(&srv.seen);
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while seen.conns.load(Ordering::SeqCst) < target_conns
                && tokio::time::Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            down.store(true, Ordering::SeqCst);
        }
    });
    let _ = up.exchange(&question(), Duration::from_millis(80)).await;
    let _ = waiter.await;
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), target_conns);

    let deadline = Instant::now() + Duration::from_secs(4);
    while closed(up, Close::Unanswered) < target_unanswered {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for unanswered={target_unanswered}: {:?}",
            up.connections().snapshot()
        );
        let _ = up.exchange(&question(), Duration::from_millis(70)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Instant::now()
}

/// REQ: UPS-002, UPS-008 (ADR-235) — evictions are rate-limited per upstream and double their
/// cooldown while silent replacements fail to answer, then reset after an answer (test R1).
#[tokio::test]
async fn ups_002_doq_eviction_rate_limit_doubles_backoff() {
    let c = cert();
    // Server accepts handshakes, then delays answers 500 ms so the test can drop packets right
    // after each handshake before any DNS answer returns on that connection.
    let srv = doq_server(&c, Behave::SlowAnswer(Duration::from_millis(500)), None);
    let down = Arc::new(AtomicBool::new(false));
    let relay = udp_relay(srv.addr, Arc::clone(&down)).await;
    let up = upstream(&c, relay);
    up.set_doq_evict_timings(Duration::from_millis(100), Duration::from_millis(350));

    let t1 = trigger_silent_evict(&up, &srv, &down, 1, 1).await;
    let t2 = trigger_silent_evict(&up, &srv, &down, 2, 2).await;
    let t3 = trigger_silent_evict(&up, &srv, &down, 3, 3).await;

    let gap12 = t2.saturating_duration_since(t1);
    let gap23 = t3.saturating_duration_since(t2);
    assert!(
        gap12 >= Duration::from_millis(300),
        "eviction #2 must wait at least base interval (~350 ms), got {gap12:?}"
    );
    assert!(
        gap23 >= Duration::from_millis(620),
        "eviction #3 must wait doubled interval (~700 ms), got {gap23:?} (gap12={gap12:?})"
    );

    // An answer on the replacement connection resets the eviction backoff back to base_interval
    // (350 ms) instead of the doubled 1,400 ms wait from `t3`: total time from `t3` must stay
    // well below 1,400 ms (cannot pass if backoff failed to reset).
    down.store(false, Ordering::SeqCst);
    assert!(ask(&up).await.is_ok());
    assert_eq!(srv.seen.conns.load(Ordering::SeqCst), 4);
    let t_reset_start = Instant::now();
    down.store(true, Ordering::SeqCst);
    let deadline = Instant::now() + Duration::from_secs(3);
    while closed(&up, Close::Unanswered) < 4 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for post-answer eviction: {:?}",
            up.connections().snapshot()
        );
        let _ = up.exchange(&question(), Duration::from_millis(70)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let t4 = Instant::now();
    let since_t3 = t4.saturating_duration_since(t3);
    let since_answer = t4.saturating_duration_since(t_reset_start);
    assert!(
        since_t3 < Duration::from_millis(1250) && since_answer < Duration::from_millis(700),
        "backoff should have reset after an answer (since_t3={since_t3:?}, since_answer={since_answer:?})"
    );
}
