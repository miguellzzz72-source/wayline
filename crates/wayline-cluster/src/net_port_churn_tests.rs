//! REQ: CLU-001, CLU-004 — the cluster port under a sustained churn of connections from sixteen
//! loopback addresses (127.0.0.2 to 127.0.0.17; Linux routes all of 127/8 to loopback), with the
//! production limits. Sixteen addresses' shares (16 x 32 TLS places, 16 x 16 unauthenticated ones)
//! are more than either pool holds, so the whole pool's rule decides which place ends, not only the
//! per-address one. The churn never closes a connection itself: only the port's own rules end
//! them. A node joining and a member reconnecting from 127.0.0.1 get through, and the port's open
//! sockets stay within what its places allow. These run for several seconds, open tens of
//! thousands of connections and read the process's file descriptors, so they're left out of the
//! normal run (`#[ignore]`): run them with `--ignored --test-threads 1` and a soft descriptor
//! limit well above 1,024 (`ulimit -Sn 65536`, as the service unit's `LimitNOFILE`).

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
    (2..=17).map(|i| IpAddr::from([127, 0, 0, i])).collect()
}

/// The most descriptors the listener may hold for connections without a member certificate:
/// twice the places (a place told to close holds on until its socket is closed, and no more than
/// a pool's worth may be closing at once), plus some for the listener itself and the members.
const LISTENER_FDS: usize = 2 * (256 + 64) + 32;

/// The slowest churns that still say something, far below what the test machine does. Connections
/// that send nothing (or only a `ClientHello`) are held 5 s, so 100 a second keep the 256 TLS
/// places full; this client shares its runtime and the kernel's accept queue with the listener,
/// and its rate swings with the machine's load (between about 230 and 1,400 a second in a debug
/// build), so beyond this floor it is only reported. TLS handshakes are steadier (about 1,900 a
/// second).
const MIN_CONNECTIONS_PER_SECOND: u64 = 100;
const MIN_HANDSHAKES_PER_SECOND: u64 = 500;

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
pub(super) fn client_hello() -> Vec<u8> {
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
        // The listener's accept loop shares this runtime: let it run between connections, or the
        // kernel's queue of connections not yet accepted overflows and connects wait to retry.
        tokio::task::yield_now().await;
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

/// A member of `primary` (joined with a join token before any churn), as TLS with its certificate.
async fn member_of(primary: &Cluster, url: &str, dir: &std::path::Path) -> Arc<ClientConfig> {
    let token = primary
        .identity
        .create_token(600, Some(vec![url.to_owned()]))
        .unwrap();
    let key = pki::new_node_key().unwrap();
    let mut req = join_request(&token.secret, key.csr_pem.clone());
    req.ephemeral = false;
    let resp = join(&token, &req).await.unwrap();
    let member = Identity::save_joined(dir, &key.key_pem, &resp, "pi", false, vec![]).unwrap();
    let member = client_config(&member).unwrap();
    assert_eq!(
        member_request(url, &member).await,
        Ok(StatusCode::NOT_FOUND)
    );
    member
}

/// From 127.0.0.1: a node joining the way a resolver pod does (the CA, then the join), then a
/// member reconnecting (one request with its certificate), each up to 3 attempts: the attempt
/// each got through at (`None`: none did).
async fn join_and_reconnect(url: &str, member: &Arc<ClientConfig>) -> (Option<u32>, Option<u32>) {
    let mut joined = None;
    for attempt in 1..=3 {
        let tried = tokio::time::timeout(Duration::from_secs(10), async {
            let t = bootstrap_token(url, SECRET).await?;
            join(
                &t,
                &join_request(&t.secret, pki::new_node_key().unwrap().csr_pem),
            )
            .await
        })
        .await;
        match tried {
            Ok(Ok(_)) => {
                joined = Some(attempt);
                break;
            }
            Ok(Err(e)) => eprintln!("join attempt {attempt}: {e}"),
            Err(_) => eprintln!("join attempt {attempt}: no answer in 10 s"),
        }
    }
    let mut reconnected = None;
    for attempt in 1..=3 {
        let tried =
            tokio::time::timeout(Duration::from_secs(10), member_request(url, member)).await;
        match tried {
            Ok(Ok(StatusCode::NOT_FOUND)) => {
                reconnected = Some(attempt);
                break;
            }
            other => eprintln!("member attempt {attempt}: {other:?}"),
        }
    }
    (joined, reconnected)
}

/// REQ: CLU-001, CLU-004 — 5 s of connections from sixteen other addresses (as fast as the test
/// machine opens them; reported, and at least 100 a second), half of them sending nothing and
/// half a TLS `ClientHello` only, filling the TLS pool: a node joining the way a resolver pod does
/// (the CA, then the join) and a member reconnecting, both from 127.0.0.1, each get through within
/// 3 attempts, and the listener's open sockets stay within what its places allow.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "5 s of a full-speed connection churn; run with --ignored --test-threads 1 and a raised fd limit"]
async fn clu_001_a_join_and_a_member_get_through_a_connection_churn() {
    let (dir, mdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (primary, url, addr, _stop) = primary(dir.path()).await;
    let member = member_of(&primary, &url, mdir.path()).await;

    let baseline = open_fds();
    let hello = Arc::new(client_hello());
    let c = Arc::new(Churn::default());
    // One task per address: the client and the listener share this test's runtime, and more
    // client tasks would leave the listener's single accept loop too little of it (the kernel's
    // queue of connections not yet accepted then overflows, and connects wait a second to retry).
    let tasks: Vec<_> = sources()
        .into_iter()
        .map(|src| {
            tokio::spawn(bare_and_hello(
                src,
                addr,
                Arc::clone(&hello),
                Arc::clone(&c),
            ))
        })
        .collect();
    let peak = tokio::spawn(peak_listener_fds(baseline, Arc::clone(&c)));
    let (t0, cpu0) = (Instant::now(), cpu_ticks());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (joined, reconnected) = join_and_reconnect(&url, &member).await;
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
         cpu_ticks={cpu} cpu_us_per_connection={} join_attempt={joined:?} \
         member_attempt={reconnected:?} peak_listener_fds={peak} (at most {LISTENER_FDS}) \
         rss_kib={:?} ended={:?}",
        cpu * 10_000 / made.max(1),
        rss_kib(),
        primary.port_ended()
    );
    assert!(
        joined.is_some(),
        "the join didn't get through in 3 attempts"
    );
    assert!(
        reconnected.is_some(),
        "the member didn't get through in 3 attempts"
    );
    assert!(
        rate >= MIN_CONNECTIONS_PER_SECOND,
        "the churn ran at {rate} connections a second"
    );
    assert!(peak <= LISTENER_FDS, "the listener held {peak} descriptors");
    assert!(ended(&primary, "unauthenticated_limit") > 0);
}

/// REQ: CLU-001, CLU-004 — for 10 s, connections from sixteen other addresses that finish their
/// TLS handshake without a member certificate and then wait, each closed by the port to make room
/// for a newer one (sixteen addresses' shares are more than the unauthenticated pool holds, so the
/// whole pool's rule decides): a node joining and a member reconnecting from 127.0.0.1 each get
/// through within 3 attempts, and the listener's open sockets stay within what its places allow,
/// and the process's memory with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "10 s of TLS handshakes; run with --ignored --test-threads 1 and a raised fd limit"]
async fn clu_001_connections_that_finish_tls_stay_within_the_ports_places() {
    let (dir, mdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (primary, url, addr, _stop) = primary(dir.path()).await;
    let member = member_of(&primary, &url, mdir.path()).await;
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
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (joined, reconnected) = join_and_reconnect(&url, &member).await;
    tokio::time::sleep_until(t0 + Duration::from_secs(10)).await;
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
        "NB7P_CHURN_TLS handshakes={made} failed={failed} ms={elapsed_ms} per_s={rate} \
         cpu_ticks={cpu} cpu_us_per_handshake_both_ends={} join_attempt={joined:?} \
         member_attempt={reconnected:?} peak_listener_fds={peak} (at most {LISTENER_FDS}) \
         rss_kib={:?} ended={:?} open={:?}",
        cpu * 10_000 / made.max(1),
        rss_kib(),
        primary.port_ended(),
        primary.port_connections()
    );
    assert!(
        joined.is_some(),
        "the join didn't get through in 3 attempts"
    );
    assert!(
        reconnected.is_some(),
        "the member didn't get through in 3 attempts"
    );
    assert!(
        rate >= MIN_HANDSHAKES_PER_SECOND,
        "{rate} handshakes a second"
    );
    assert!(peak <= LISTENER_FDS, "the listener held {peak} descriptors");
    assert!(ended(&primary, "unauthenticated_limit") > 0);
}
