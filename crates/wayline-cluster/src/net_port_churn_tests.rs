//! REQ: CLU-001, CLU-004 — the cluster port under a sustained churn of connections from six
//! loopback addresses (127.0.0.2 to 127.0.0.7; Linux routes all of 127/8 to loopback), with the
//! production limits. The churn never closes a connection itself: only the port's own rules end
//! them. A node joining and a member reconnecting from 127.0.0.1 get through, and the port's open
//! sockets stay within its places. These run for several seconds, open thousands of connections
//! and measure the process's file descriptors (raise the soft limit, as the service unit does), so
//! they're left out of the normal run (`#[ignore]`) and run on their own (`--ignored
//! --test-threads 1`) by the release gate.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::net::tests::join_tls;
use crate::net::*;
use crate::node::{Identity, JoinRequest};
use crate::pki;

/// The bootstrap secret the test primary accepts.
const SECRET: &str = "s3cret-shared-by-helm-for-the-churn-tests";

/// The addresses the churn comes from.
fn sources() -> Vec<IpAddr> {
    (2..=7).map(|i| IpAddr::from([127, 0, 0, i])).collect()
}

/// The process's open file descriptors.
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count)
}

/// The process's resident memory now and its peak, in KiB.
fn rss_kib() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("VmHWM:"))
}

/// The process's CPU time so far (user and system), in clock ticks (`USER_HZ`, 100 a second on
/// Linux).
fn cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    // After the command name's `)`: field 3 (state) first; utime and stime are fields 14 and 15.
    let fields: Vec<u64> = stat
        .rsplit_once(')')
        .map_or("", |(_, rest)| rest)
        .split_whitespace()
        .map(|f| f.parse().unwrap_or(0))
        .collect();
    fields.get(11).copied().unwrap_or(0) + fields.get(12).copied().unwrap_or(0)
}

/// What a TLS client sends first (a `ClientHello` offering `h2`), made once and sent as is.
fn client_hello() -> Vec<u8> {
    let mut cfg = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let name = ServerName::try_from(CLUSTER_NAME).unwrap();
    let mut c = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
    let mut out = Vec::new();
    c.write_tls(&mut out).unwrap();
    out
}

async fn connect_from(src: IpAddr, to: SocketAddr) -> std::io::Result<TcpStream> {
    let s = TcpSocket::new_v4()?;
    s.bind(SocketAddr::new(src, 0))?;
    s.connect(to).await
}

/// A primary with the production limits on a free loopback port, with [`SECRET`] as its
/// bootstrap secret: the cluster, its URL and address, and the listener's stop.
async fn primary(dir: &std::path::Path) -> (Arc<Cluster>, String, SocketAddr, watch::Sender<bool>) {
    let addr = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let url = format!("https://{addr}");
    let id = Identity::init(dir, "home", vec![url.clone()], "k8s").unwrap();
    let cluster = Cluster::new(id, "0.1.0");
    cluster.set_bootstrap_secret(SECRET.into());
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(serve(Arc::clone(&cluster), addr, stop));
    for _ in 0..200 {
        if TcpStream::connect(addr).await.is_ok() {
            return (cluster, url, addr, stop_tx);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the cluster listener never came up");
}

/// A resolver pod's join request with `secret` and a fresh key.
fn join_request(secret: &str, csr_pem: String) -> JoinRequest {
    JoinRequest {
        witness: false,
        ephemeral: true,
        secret: secret.into(),
        csr_pem,
        advertise: vec![],
        site: "k8s".into(),
        eligible: false,
        version: "0.1.0".into(),
    }
}

fn ended(cluster: &Cluster, reason: &str) -> u64 {
    cluster
        .port_ended()
        .iter()
        .find(|(r, _)| *r == reason)
        .map_or(0, |(_, n)| *n)
}

/// What the churn shares: when to stop, connections made, connections failed, and the client's
/// own open sockets (subtracted from the process's descriptors to get the listener's).
#[derive(Debug, Default)]
struct Churn {
    stop: AtomicBool,
    made: AtomicU64,
    failed: AtomicU64,
    open: AtomicUsize,
}

/// Keeps `s` open (counted in the churn's open sockets) until the listener closes it: what the
/// listener sends (a TLS server's first flight, say) is read and dropped until the end of the
/// stream. The client never closes a connection itself, so only the listener's own rules end
/// them.
fn hold<S>(s: S, c: &Arc<Churn>)
where
    S: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    c.open.fetch_add(1, Ordering::Relaxed);
    let c = Arc::clone(c);
    tokio::spawn(async move {
        let mut s = s;
        let mut buf = [0u8; 512];
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
        drop(s);
        c.open.fetch_sub(1, Ordering::Relaxed);
    });
}

/// Opens connections from `src` to `to` until told to stop: every other one sends `hello` (a TLS
/// `ClientHello`) and then nothing, the rest send nothing at all. Each stays open until the
/// listener closes it ([`hold`]).
async fn bare_and_hello(src: IpAddr, to: SocketAddr, hello: Arc<Vec<u8>>, c: Arc<Churn>) {
    let mut n = 0u64;
    while !c.stop.load(Ordering::Relaxed) {
        let Ok(mut s) = connect_from(src, to).await else {
            c.failed.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            continue;
        };
        n += 1;
        if n.is_multiple_of(2) {
            let _ = s.write_all(&hello).await;
        }
        c.made.fetch_add(1, Ordering::Relaxed);
        hold(s, &c);
    }
}

/// Opens connections from `src` to `to` that finish their TLS handshake without a client
/// certificate and then send nothing, until told to stop. Each stays open until the listener
/// closes it ([`hold`]).
async fn finish_tls(src: IpAddr, to: SocketAddr, cfg: Arc<ClientConfig>, c: Arc<Churn>) {
    let name = ServerName::try_from(CLUSTER_NAME).unwrap();
    while !c.stop.load(Ordering::Relaxed) {
        let tls = match connect_from(src, to).await {
            Ok(s) => {
                tokio::time::timeout(
                    Duration::from_secs(10),
                    tokio_rustls::TlsConnector::from(Arc::clone(&cfg)).connect(name.clone(), s),
                )
                .await
            }
            Err(e) => Ok(Err(e)),
        };
        let Ok(Ok(tls)) = tls else {
            c.failed.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            continue;
        };
        c.made.fetch_add(1, Ordering::Relaxed);
        hold(tls, &c);
    }
}

/// Samples the listener's open descriptors (the process's, less the baseline and the client's own
/// sockets) every 20 ms until the churn stops: the highest seen.
async fn peak_listener_fds(baseline: usize, c: Arc<Churn>) -> usize {
    let mut peak = 0;
    while !c.stop.load(Ordering::Relaxed) {
        let fds = open_fds().saturating_sub(baseline + c.open.load(Ordering::Relaxed));
        peak = peak.max(fds);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    peak
}

/// One request with a member's certificate on a connection of its own: a blob the primary doesn't
/// have is `404` for a member (it would be `401` without a member certificate).
async fn member_request(url: &str, cfg: &Arc<ClientConfig>) -> Result<StatusCode, String> {
    let tls = tls_connect(url, Arc::clone(cfg)).await?;
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let path = format!("https://{CLUSTER_NAME}/cluster/v1/blob/{}", "0".repeat(64));
    let r = send
        .send_request(Request::get(path).body(Full::new(Bytes::new())).unwrap())
        .await
        .map_err(|e| e.to_string())?;
    Ok(r.status())
}

/// REQ: CLU-001, CLU-004 — 2,000 or more connections a second for 5 s from six other addresses,
/// half of them sending nothing and half a TLS `ClientHello` only: a node joining the way a
/// resolver pod does (the CA, then the join) and a member reconnecting, both from 127.0.0.1, each
/// get through within 3 attempts, and the listener's open sockets stay within its places
/// (256 + 64, and 32 more).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "5 s of 2,000+ connections a second; the release gate runs it with --ignored"]
async fn clu_001_a_join_and_a_member_get_through_a_connection_churn() {
    let (dir, mdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (primary, url, addr, _stop) = primary(dir.path()).await;
    let token = primary
        .identity
        .create_token(600, Some(vec![url.clone()]))
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let mut req = join_request(&token.secret, key.csr_pem.clone());
    req.ephemeral = false;
    let resp = join(&token, &req).await.unwrap();
    let member =
        Identity::save_joined(mdir.path(), &key.key_pem, &resp, "pi", false, vec![]).unwrap();
    let member = client_config(&member).unwrap();
    assert_eq!(
        member_request(&url, &member).await,
        Ok(StatusCode::NOT_FOUND)
    );

    let baseline = open_fds();
    let hello = Arc::new(client_hello());
    let c = Arc::new(Churn::default());
    let mut tasks = Vec::new();
    for src in sources() {
        for _ in 0..4 {
            tasks.push(tokio::spawn(bare_and_hello(
                src,
                addr,
                Arc::clone(&hello),
                Arc::clone(&c),
            )));
        }
    }
    let peak = tokio::spawn(peak_listener_fds(baseline, Arc::clone(&c)));
    let (t0, cpu0) = (Instant::now(), cpu_ticks());
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut join_attempts = 0;
    let joined = loop {
        join_attempts += 1;
        let attempt = tokio::time::timeout(Duration::from_secs(10), async {
            let t = bootstrap_token(&url, SECRET).await?;
            join(
                &t,
                &join_request(&t.secret, pki::new_node_key().unwrap().csr_pem),
            )
            .await
        })
        .await;
        match attempt {
            Ok(Ok(_)) => break true,
            Ok(Err(e)) => eprintln!("join attempt {join_attempts}: {e}"),
            Err(_) => eprintln!("join attempt {join_attempts}: no answer in 10 s"),
        }
        if join_attempts == 3 {
            break false;
        }
    };
    let mut member_attempts = 0;
    let reconnected = loop {
        member_attempts += 1;
        let attempt =
            tokio::time::timeout(Duration::from_secs(10), member_request(&url, &member)).await;
        match attempt {
            Ok(Ok(StatusCode::NOT_FOUND)) => break true,
            other => eprintln!("member attempt {member_attempts}: {other:?}"),
        }
        if member_attempts == 3 {
            break false;
        }
    };
    tokio::time::sleep_until(t0 + Duration::from_secs(5)).await;
    let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap();
    c.stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    let peak = peak.await.unwrap();
    let (made, failed) = (
        c.made.load(Ordering::Relaxed),
        c.failed.load(Ordering::Relaxed),
    );
    let cpu = cpu_ticks() - cpu0;
    let rate = made * 1000 / elapsed_ms;
    eprintln!(
        "NB7P_CHURN_HELLO connections={made} failed={failed} ms={elapsed_ms} per_s={rate} \
         cpu_ticks={cpu} cpu_us_per_connection={} join_attempts={join_attempts} \
         member_attempts={member_attempts} peak_listener_fds={peak} rss_kib={:?} ended={:?}",
        cpu * 10_000 / made.max(1),
        rss_kib(),
        primary.port_ended()
    );
    assert!(joined, "the join didn't get through in 3 attempts");
    assert!(reconnected, "the member didn't get through in 3 attempts");
    assert!(
        rate >= 2_000,
        "the churn ran at {rate} connections a second"
    );
    assert!(
        peak <= 256 + 64 + 32,
        "the listener held {peak} descriptors"
    );
    assert!(ended(&primary, "unauthenticated_limit") > 0);
}

/// REQ: CLU-001, CLU-004 — for 10 s, connections from six other addresses that finish their TLS
/// handshake without a member certificate and then wait, each closed by the port to make room for
/// a newer one: the listener's open sockets stay within its places (256 + 64, and 32 more), and
/// the process's memory with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "10 s of TLS handshakes; the release gate runs it with --ignored"]
async fn clu_001_connections_that_finish_tls_stay_within_the_ports_places() {
    let dir = tempfile::tempdir().unwrap();
    let (primary, _url, addr, _stop) = primary(dir.path()).await;
    let cfg = join_tls(&primary.identity.create_token(600, None).unwrap());
    let baseline = open_fds();
    let c = Arc::new(Churn::default());
    let mut tasks = Vec::new();
    for src in sources() {
        for _ in 0..2 {
            tasks.push(tokio::spawn(finish_tls(
                src,
                addr,
                Arc::clone(&cfg),
                Arc::clone(&c),
            )));
        }
    }
    let peak = tokio::spawn(peak_listener_fds(baseline, Arc::clone(&c)));
    let (t0, cpu0) = (Instant::now(), cpu_ticks());
    tokio::time::sleep(Duration::from_secs(10)).await;
    let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap();
    c.stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    let peak = peak.await.unwrap();
    let (made, failed) = (
        c.made.load(Ordering::Relaxed),
        c.failed.load(Ordering::Relaxed),
    );
    let cpu = cpu_ticks() - cpu0;
    eprintln!(
        "NB7P_CHURN_TLS handshakes={made} failed={failed} ms={elapsed_ms} per_s={} \
         cpu_ticks={cpu} cpu_us_per_handshake_both_ends={} peak_listener_fds={peak} rss_kib={:?} \
         ended={:?} open={:?}",
        made * 1000 / elapsed_ms,
        cpu * 10_000 / made.max(1),
        rss_kib(),
        primary.port_ended(),
        primary.port_connections()
    );
    assert!(made > 1_000, "only {made} handshakes");
    assert!(
        peak <= 256 + 64 + 32,
        "the listener held {peak} descriptors"
    );
    assert!(ended(&primary, "unauthenticated_limit") > 0);
}
