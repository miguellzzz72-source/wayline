// REQ: CLU-004, CLU-001 — DNS answers while the cluster port is busy: a node's UDP and TCP DNS
// listeners (the server's own listener code and pipeline) answer `localhost A` within a bound
// while connections churn on its cluster port (the production limits) from six other loopback
// addresses, half of them sending nothing and half a TLS ClientHello only, none closed by the
// client: only the port's own rules end them. Every connection takes a descriptor at both ends
// of this one process, which runs with the usual soft limit (1,024 by default). The churn runs for
// a few seconds at full speed on the test's runtime, so the test is left out of the normal run
// (`#[ignore]`): run it on its own with `--ignored`. It shows DNS answering while the port's
// descriptors are bounded; it doesn't load the machine with TLS handshakes.

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// One UDP and one TCP DNS listener on 127.0.0.1.
fn config() -> Config {
    Loader::new()
        .toml_str(
            "t.toml",
            "[[listen]]\nproto = \"udp\"\naddr = \"127.0.0.1:0\"\n\
             [[listen]]\nproto = \"tcp\"\naddr = \"127.0.0.1:0\"\n",
        )
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config
}

/// A `localhost A` query with `id`.
fn query(id: u16) -> Vec<u8> {
    let name = wayline_proto::NameBuf::from_presentation("localhost").unwrap();
    let mut q = [0u8; 512];
    let len =
        wayline_proto::build_query(&mut q, id, &name, wayline_proto::rtype::A, 1, true, None)
            .unwrap();
    q[..len].to_vec()
}

/// Whether `answer` answers query `id` with `NOERROR`.
fn answers(answer: &[u8], id: u16) -> bool {
    answer.len() >= 12
        && answer[..2] == id.to_be_bytes()
        && u16::from(answer[3] & 0x0f) == wayline_proto::rcode::NOERROR
}

async fn ask_udp(to: SocketAddr, id: u16) -> bool {
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    s.send_to(&query(id), to).await.unwrap();
    let mut buf = [0u8; 4096];
    let (n, _) = s.recv_from(&mut buf).await.unwrap();
    answers(&buf[..n], id)
}

async fn ask_tcp(to: SocketAddr, id: u16) -> bool {
    let mut s = tokio::net::TcpStream::connect(to).await.unwrap();
    let q = query(id);
    let mut msg = u16::try_from(q.len()).unwrap().to_be_bytes().to_vec();
    msg.extend(q);
    s.write_all(&msg).await.unwrap();
    let len = s.read_u16().await.unwrap();
    let mut buf = vec![0u8; usize::from(len)];
    s.read_exact(&mut buf).await.unwrap();
    answers(&buf, id)
}

/// What a TLS client sends first (a `ClientHello`), made once and sent as is.
fn client_hello() -> Vec<u8> {
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from("wayline").unwrap();
    let mut c = rustls::ClientConnection::new(Arc::new(cfg), name).unwrap();
    let mut out = Vec::new();
    c.write_tls(&mut out).unwrap();
    out
}

/// Opens connections from `src` to `to` until `stop`: every other one sends `hello` and then
/// nothing, the rest send nothing; it counts them in `made`. It never closes one itself: each
/// stays open until the cluster port closes it.
async fn churn(
    src: IpAddr,
    to: SocketAddr,
    hello: Arc<Vec<u8>>,
    stop: Arc<AtomicBool>,
    made: Arc<AtomicU64>,
) {
    let mut n = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let sock = tokio::net::TcpSocket::new_v4()
            .and_then(|sock| sock.bind(SocketAddr::new(src, 0)).map(|()| sock));
        let Ok(sock) = sock else {
            tokio::task::yield_now().await;
            continue;
        };
        let Ok(mut s) = sock.connect(to).await else {
            tokio::task::yield_now().await;
            continue;
        };
        n += 1;
        if n.is_multiple_of(2) {
            let _ = s.write_all(&hello).await;
        }
        made.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
        });
    }
}

/// REQ: CLU-004 — for 3 s of connections churning on the cluster port from six other addresses,
/// a UDP and a TCP DNS query every 100 ms are each answered within 2 s (they take milliseconds).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "3 s of a full-speed connection churn on the test's runtime; run it on its own with --ignored"]
async fn clu_004_dns_answers_while_the_cluster_port_is_busy() {
    let cfg = config();
    let (local, _) = LocalData::from_config(&cfg);
    let p = build_pipeline(
        &cfg,
        Arc::new(Cache::new(CachePolicy::default())),
        Arc::new(Router::default()),
        Policy::from_config(&cfg, local),
    );
    let mut ls = Listeners {
        udp: Vec::new(),
        streams: Vec::new(),
        workers: 1,
        handler: Arc::new(Handler(Arc::clone(&p))),
        rt: tokio::runtime::Handle::current(),
    };
    ls.apply(&cfg.listen).await.unwrap();
    let udp = ls.udp[0].1.local_addr();
    let tcp = ls.streams[0].1.socket_addr().unwrap();
    assert!(
        ask_udp(udp, 1).await && ask_tcp(tcp, 2).await,
        "answered before the churn"
    );

    let dir = tempfile::tempdir().unwrap();
    let port = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let id = wayline_cluster::node::Identity::init(
        dir.path(),
        "home",
        vec![format!("https://{port}")],
        "home",
    )
    .unwrap();
    let cluster = wayline_cluster::net::Cluster::new(id, "0.1.0");
    let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(wayline_cluster::net::serve(
        Arc::clone(&cluster),
        port,
        stop_rx,
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (hello, stop, made) = (
        Arc::new(client_hello()),
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
    );
    let mut tasks = Vec::new();
    for i in 2..=7u8 {
        for _ in 0..4 {
            tasks.push(tokio::spawn(churn(
                IpAddr::from([127, 0, 0, i]),
                port,
                Arc::clone(&hello),
                Arc::clone(&stop),
                Arc::clone(&made),
            )));
        }
    }
    let t0 = tokio::time::Instant::now();
    let (mut asked, mut slowest) = (0u16, Duration::ZERO);
    while t0.elapsed() < Duration::from_secs(3) {
        asked += 2;
        let t = tokio::time::Instant::now();
        let both = tokio::time::timeout(Duration::from_secs(2), async {
            ask_udp(udp, asked).await && ask_tcp(tcp, asked + 1).await
        })
        .await;
        slowest = slowest.max(t.elapsed());
        assert_eq!(
            both,
            Ok(true),
            "queries {asked} and {} while the port is busy",
            asked + 1
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    eprintln!(
        "NB7P_CLU004 cluster_port_connections={} dns_query_pairs={} slowest_pair_ms={} ended={:?}",
        made.load(Ordering::Relaxed),
        asked / 2,
        slowest.as_millis(),
        cluster.port_ended()
    );
    assert!(made.load(Ordering::Relaxed) > 1_000, "the churn ran");
    for (_, u) in ls.udp.drain(..) {
        u.shutdown();
    }
    for (_, s) in ls.streams.drain(..) {
        s.shutdown().await;
    }
}
