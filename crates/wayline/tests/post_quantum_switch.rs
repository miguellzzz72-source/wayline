//! REQ: DNS-002, UPS-001 (ADR-247) — `[node] post_quantum_key_exchange` reaches the real listeners of
//! the real binary. A node started with the setting `false` agrees a classic key-exchange group with
//! a client that offers the hybrid post-quantum one and says so in its log; a node started without
//! the setting agrees the hybrid group and logs nothing about it. The nodes are separate processes,
//! so no test here sets the process default that the tests of the other binaries read.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::NamedGroup;
use rustls::pki_types::ServerName;
use rustls::pki_types::pem::PemObject as _;

const OFF_LINE: &str = "post-quantum key exchange is switched off; TLS uses classic groups only";

fn testdata(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../wayline-net/testdata")
        .join(name)
}

fn free_tcp_port() -> u16 {
    let s = TcpListener::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("addr").port()
}

fn free_udp_port() -> u16 {
    let s = UdpSocket::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("addr").port()
}

/// A running node with a DoT listener on `dot`, the API's HTTPS port on `api`, and its log.
struct Node {
    child: Child,
    dot: u16,
    api: u16,
    log: PathBuf,
}

impl Node {
    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Starts a node in `dir` whose `[node]` section carries `node_extra`.
fn start(dir: &Path, node_extra: &str) -> Node {
    let (dot, udp, api, metrics) = (
        free_tcp_port(),
        free_udp_port(),
        free_tcp_port(),
        free_tcp_port(),
    );
    let cfg = dir.join("t.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"[node]
data_dir = "{data}"
{node_extra}

[[listen]]
proto = "udp"
addr = "127.0.0.1:{udp}"

[[listen]]
proto = "dot"
addr = "127.0.0.1:{dot}"
tls = {{ cert = "{cert}", key = "{key}" }}

[[upstream]]
name = "nowhere"
url = "udp://127.0.0.1:9"

[[upstream_group]]
name = "default"
members = ["nowhere"]

[telemetry.metrics]
listen = "127.0.0.1:{metrics}"

[api]
listen = "127.0.0.1:{api}"
tls = {{ cert = "{cert}", key = "{key}" }}
"#,
            data = dir.join("data").display(),
            cert = testdata("a.crt").display(),
            key = testdata("a.key").display(),
        ),
    )
    .expect("write config");
    let log = dir.join("node.log");
    let child = Command::new(env!("CARGO_BIN_EXE_wayline"))
        .args(["run", "-c"])
        .arg(&cfg)
        .env("WAYLINE_BOOTSTRAP_ADMIN_USER", "admin")
        .env(
            "WAYLINE_BOOTSTRAP_ADMIN_PASSWORD",
            "a post-quantum switch test password",
        )
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).expect("log file"))
        .spawn()
        .expect("start");
    Node {
        child,
        dot,
        api,
        log,
    }
}

/// What a client with the library's own provider (which offers the hybrid group first and lists
/// P-384 before X25519) agrees with the listener on `port` (the node's DoT listener, or the API's
/// HTTPS port): the group, once the listener answers.
fn negotiated_group(node: &mut Node, port: u16) -> NamedGroup {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from_pem_file(testdata("ca.crt")).expect("ca"))
        .expect("root");
    let cfg = Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    );
    assert_eq!(
        cfg.crypto_provider().kx_groups.first().map(|g| g.name()),
        Some(NamedGroup::X25519MLKEM768),
        "the client offers the hybrid group first"
    );
    let started = Instant::now();
    loop {
        if let Ok(mut tcp) = TcpStream::connect(("127.0.0.1", port)) {
            tcp.set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            let mut conn = rustls::ClientConnection::new(
                Arc::clone(&cfg),
                ServerName::try_from("kids-tablet.dns.test").expect("name"),
            )
            .expect("connection");
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp)
                    .unwrap_or_else(|e| panic!("handshake: {e}; log:\n{}", node.log_text()));
            }
            return conn
                .negotiated_key_exchange_group()
                .map(rustls::crypto::SupportedKxGroup::name)
                .expect("a group");
        }
        assert!(
            node.child.try_wait().expect("try_wait").is_none(),
            "the node exited during start-up; log:\n{}",
            node.log_text()
        );
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the listener on {port} never came up; log:\n{}",
            node.log_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn dns_002_the_node_setting_reaches_the_dot_listener_and_the_api_port_of_the_binary() {
    // On, by default: the hybrid group, and nothing in the log about it.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut node = start(tmp.path(), "");
    let (dot, api) = (node.dot, node.api);
    assert_eq!(negotiated_group(&mut node, dot), NamedGroup::X25519MLKEM768);
    assert_eq!(
        negotiated_group(&mut node, api),
        NamedGroup::X25519MLKEM768,
        "the API's HTTPS port too"
    );
    assert!(
        !node.log_text().contains("post-quantum"),
        "nothing is logged when the exchange is on:\n{}",
        node.log_text()
    );
    drop(node);

    // Off: a classic group with the same client, and one line that says so.
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut node = start(tmp.path(), "post_quantum_key_exchange = false");
    let (dot, api) = (node.dot, node.api);
    for (surface, port) in [("DoT", dot), ("the API's HTTPS port", api)] {
        let group = negotiated_group(&mut node, port);
        assert!(
            [
                NamedGroup::secp384r1,
                NamedGroup::X25519,
                NamedGroup::secp256r1
            ]
            .contains(&group),
            "{surface}: a classic group, got {group:?}; log:\n{}",
            node.log_text()
        );
    }
    let log = node.log_text();
    assert_eq!(
        log.matches(OFF_LINE).count(),
        1,
        "one line in the log:\n{log}"
    );
}
