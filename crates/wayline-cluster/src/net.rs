//! The cluster channel (REQ: CLU-001; `spec/12` §3): mTLS over HTTP/2 on the cluster port.
//!
//! - `POST /cluster/v1/join`: no client certificate needed; the joining node verified *us*
//!   by the CA fingerprint in its token and proves the token secret; it gets a certificate.
//! - `POST /cluster/v1/stream`: client certificate required (signed by the cluster CA). One
//!   persistent bidirectional stream per peer pair: length-prefixed protobuf frames, a Hello
//!   each way, then heartbeats every [`HEARTBEAT`]. Replicas dial out (so only the primary's
//!   port must be reachable, across sites and NAT) and reconnect with jittered backoff.
//!
//! Peers verify each other's certificate against the cluster CA and the shared name
//! [`CLUSTER_NAME`], so trust doesn't depend on the address a peer was dialed at. This module
//! never touches DNS answering (CLU-004): a dead cluster link only marks peers down.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, channel::Channel};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, watch};
use tracing::{debug, info, warn};

use crate::node::{Identity, JoinRequest, JoinResponse, Role, TrustStep, TrustVersion};
use crate::pki::CLUSTER_NAME;
use crate::sync::{BlobRef, BlobStore, ClusterManifest, Signed};
use crate::token::Token;
use crate::wire::{
    self, Body, Frame, Heartbeat, Hello, KeyShare, ManifestMsg, PROTOCOL, RpcRequest, RpcResponse,
};

#[path = "net_port.rs"]
mod port;
pub use port::{Limits, PortEnd, PortKind};

/// Heartbeat interval; a peer silent for three intervals is down.
pub const HEARTBEAT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// REQ: CLU-001 (ADR-212) — the cluster listener's HTTP/2 reset limits, set explicitly so a
/// hyper or h2 update can't move them (the values it had before: h2's and hyper's defaults),
/// the same on both kinds of connection (`net_port.rs`).
/// Streams the peer opened and reset that may wait at once to be taken up (the count drops as
/// the listener takes them up); one more and the connection is closed (GOAWAY
/// `ENHANCE_YOUR_CALM`).
const H2_MAX_PENDING_ACCEPT_RESET_STREAMS: usize = 20;
/// Requests the listener may refuse or reset in one connection's life (malformed ones, and ones
/// over the stream limit); one more and the connection is closed.
const H2_MAX_LOCAL_ERROR_RESET_STREAMS: usize = 1024;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// REQ: CLU-001 (ADR-051, GitHub issue #4) — how soon a replica whose stream is to another
/// replica first looks for the primary again, and the longest it waits between looks (each
/// wait is jittered and doubles). The first wait starts when the link has said Hello
/// ([`HELLO_WAIT`]). Tests look sooner.
#[cfg(not(test))]
const REPROBE_MIN: Duration = Duration::from_secs(2);
#[cfg(not(test))]
const REPROBE_MAX: Duration = Duration::from_secs(30);
#[cfg(test)]
const REPROBE_MIN: Duration = Duration::from_millis(100);
#[cfg(test)]
const REPROBE_MAX: Duration = Duration::from_millis(400);
/// REQ: CLU-001 (ADR-205) — the longest [`primary_is_back`] waits for the first Hello of its link
/// before it starts to look anyway: a peer that doesn't say Hello is looked past.
const HELLO_WAIT: Duration = CONNECT_TIMEOUT;
/// A look at the primary that takes longer than this counts as no answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// How often [`mesh`] runs: the sweep for stray peers on every node, and, in automatic failover,
/// the streams to the other voters. Tests look sooner.
#[cfg(not(test))]
const MESH_EVERY: Duration = Duration::from_secs(3);
#[cfg(test)]
const MESH_EVERY: Duration = Duration::from_millis(100);

/// REQ: CLU-001, DNS-002 (ADR-247) — the crypto provider of the cluster channel, from the one
/// helper that applies `[node] post_quantum_key_exchange` (the process default, set at start-up).
fn provider() -> Arc<CryptoProvider> {
    wayline_net::tls::process_provider()
}

/// REQ: CLU-005 (ADR-154) — the decision behind [`Cluster::defers_to_git_node`], on plain
/// facts: `others` is `(is Git-managed, is up, is an eligible voter)` for every other member.
fn defers_to_git(
    authority: &str,
    own_source: &str,
    others: impl IntoIterator<Item = (bool, bool, bool)>,
) -> bool {
    authority == "gitops"
        && own_source != "gitops"
        && others
            .into_iter()
            .any(|(git, up, eligible)| git && up && eligible)
}

/// REQ: CLU-001, CLU-005, CLU-008 (ADR-173) — whether a node keeps a peer that has gone silent
/// in its member list (and so in `wayline_cluster_peer_up`, as down). The primary keeps every
/// peer: each one is meant to dial it. A replica keeps the primary (`peer_primary`: its Hello
/// said so, or the last version this node applied names it, see [`applied_primary`]), and under
/// automatic failover the other voters (`voter_link`: [`mesh`] keeps a stream to each). Any
/// other peer was a passing stream, such as one replica's fallback to another while the primary
/// didn't answer, and is forgotten.
fn keeps_silent_peer(self_primary: bool, peer_primary: bool, voter_link: bool) -> bool {
    self_primary || peer_primary || voter_link
}

/// REQ: CLU-005 (ADR-205) — the rule behind [`Cluster::may_lead`], on plain facts: `registry` is
/// what `me` keeps. Only a node that can lead counts as primary: one the registry lists as
/// eligible and not a witness. A node whose registry lists no node but itself has none yet (it
/// joined and hasn't applied a version, which brings the registry), so nothing can be checked:
/// it takes the claim as it comes, as before.
fn can_lead(registry: &[crate::node::NodeRecord], me: &str, node: &str) -> bool {
    registry.iter().all(|n| n.node_id == me)
        || registry
            .iter()
            .any(|n| n.node_id == node && n.eligible && !n.witness)
}

/// REQ: CLU-001 (ADR-173) — the node the last version this node applied names as the primary
/// (`applied.json`, which replication writes next to the identity), if any. A member's `primary`
/// flag comes from its Hellos: a node sends one when a stream opens and, from ADR-205 on, again
/// on every open stream when its role or epoch changes. A peer on an older build sends one only
/// when the stream opens, so a node promoted on a stream that was already open can still read as
/// a replica there (see [`Cluster::defers_to_git_node`]); the version it publishes next names
/// it, and a replica applies that one.
fn applied_primary(id: &Identity) -> Option<String> {
    #[derive(Deserialize)]
    struct Applied {
        #[serde(default)]
        primary: String,
    }
    let bytes = std::fs::read(id.dir.join("applied.json")).ok()?;
    let applied: Applied = serde_json::from_slice(&bytes).ok()?;
    (!applied.primary.is_empty()).then_some(applied.primary)
}

/// REQ: CLU-005 (ADR-154) — how long a node leaves the election to a Git-managed node while no
/// primary is up; after that it stands anyway, as it did before ADR-154 (an emergency primary
/// is better than none).
const DEFER_MAX_MS: u64 = 60_000;

/// REQ: CLU-005 (ADR-154) — bounds the deference in time. `wants`: it would defer; `primary_up`:
/// a primary (this node included) is up, so no election is wanted anyway; `since`: when it began
/// deferring with no primary up (0: it didn't), kept between calls. Defers while a primary is
/// up (that is the handover window), and with none up for at most [`DEFER_MAX_MS`].
fn bounded_deference(wants: bool, primary_up: bool, since: &AtomicU64, now: u64) -> bool {
    if !wants || primary_up {
        since.store(0, Ordering::Release);
        return wants;
    }
    let first = match since.load(Ordering::Acquire) {
        0 => {
            since.store(now, Ordering::Release);
            now
        }
        t => t,
    };
    now.saturating_sub(first) < DEFER_MAX_MS
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The wall clock in Unix ms (maintenance windows and handover timing are on it).
pub(crate) fn wall_ms() -> u64 {
    now_ms()
}

fn certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("certificate: {e}"))
}

fn key(pem: &str) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|e| format!("key: {e}"))
}

fn roots(ca_pem: &str) -> Result<RootCertStore, String> {
    let mut r = RootCertStore::empty();
    for c in certs(ca_pem)? {
        r.add(c).map_err(|e| format!("CA: {e}"))?;
    }
    Ok(r)
}

/// The listener's TLS: our chain (node + CA, so joiners can pin the CA), client certificates
/// from the cluster CA verified when presented (the join route takes none).
pub fn server_config(id: &Identity) -> Result<Arc<ServerConfig>, String> {
    server_config_using(id, provider())
}

/// REQ: CLU-001, DNS-002 (ADR-247) — [`server_config`] with the hybrid post-quantum key exchange
/// on or off, whatever the process default is.
pub fn server_config_with(id: &Identity, post_quantum: bool) -> Result<Arc<ServerConfig>, String> {
    server_config_using(id, wayline_net::tls::crypto_provider(post_quantum))
}

fn server_config_using(id: &Identity, p: Arc<CryptoProvider>) -> Result<Arc<ServerConfig>, String> {
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots(&id.ca_pem)?), Arc::clone(&p))
            .allow_unauthenticated()
            .build()
            .map_err(|e| e.to_string())?;
    let mut chain = certs(&id.cert_pem)?;
    chain.extend(certs(&id.ca_pem)?);
    let mut cfg = ServerConfig::builder_with_provider(p)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key(&id.key_pem)?)
        .map_err(|e| e.to_string())?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}

/// Our TLS as a member dialing a peer: present our certificate, trust the cluster CA.
pub fn client_config(id: &Identity) -> Result<Arc<ClientConfig>, String> {
    client_config_using(id, provider())
}

/// REQ: CLU-001, DNS-002 (ADR-247) — [`client_config`] with the hybrid post-quantum key exchange
/// on or off, whatever the process default is.
pub fn client_config_with(id: &Identity, post_quantum: bool) -> Result<Arc<ClientConfig>, String> {
    client_config_using(id, wayline_net::tls::crypto_provider(post_quantum))
}

fn client_config_using(id: &Identity, p: Arc<CryptoProvider>) -> Result<Arc<ClientConfig>, String> {
    let mut cfg = ClientConfig::builder_with_provider(p)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots(&id.ca_pem)?)
        .with_client_auth_cert(certs(&id.cert_pem)?, key(&id.key_pem)?)
        .map_err(|e| e.to_string())?;
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}

/// Where the bootstrap secret comes from.
#[derive(Debug)]
enum BootstrapSecret {
    Value(String),
    File(PathBuf),
}

/// What `POST /cluster/v1/ca` returns: the CA, and proof the server knows the bootstrap secret.
#[derive(Debug, Serialize, Deserialize)]
struct BootstrapCa {
    cluster_id: String,
    cluster_name: String,
    ca_pem: String,
    /// HMAC-SHA256(secret, nonce + ":" + CA fingerprint), hex.
    proof: String,
}

fn bootstrap_proof(secret: &str, nonce: &str, ca_fp_hex: &str) -> String {
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret.as_bytes());
    let tag = aws_lc_rs::hmac::sign(&key, format!("{nonce}:{ca_fp_hex}").as_bytes());
    crate::pki::hex(tag.as_ref())
}

/// Accepts any server certificate: used only to fetch the CA, which is then checked by the
/// bootstrap proof before anything trusts it.
#[derive(Debug)]
struct AnyServer(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Builds a join token from a bootstrap secret (CLU-009): fetches the CA from `url` and
/// trusts it only if the server proves it knows `secret` (HMAC over a fresh nonce and the CA's
/// fingerprint). The token never expires; it's never stored.
pub async fn bootstrap_token(url: &str, secret: &str) -> Result<crate::token::Token, String> {
    let p = provider();
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&p))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer(p)))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls = tls_connect(url, Arc::new(cfg)).await?;
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let nonce = crate::pki::hex(&rand::random::<[u8; 16]>());
    let r = send
        .send_request(
            Request::post(format!("https://{CLUSTER_NAME}/cluster/v1/ca"))
                .body(Full::new(Bytes::from(nonce.clone())))
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
    let status = r.status();
    let bytes = Limited::new(r.into_body(), 64 * 1024)
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    if !status.is_success() {
        return Err(format!("{url}: {}", String::from_utf8_lossy(&bytes)));
    }
    let b: BootstrapCa =
        serde_json::from_slice(&bytes).map_err(|e| format!("{url}: bad answer: {e}"))?;
    let fp = crate::pki::hex(&crate::pki::fingerprint(&b.ca_pem).map_err(|e| e.to_string())?);
    let want = bootstrap_proof(secret, &nonce, &fp);
    if !crate::node::same(want.as_bytes(), b.proof.as_bytes()) {
        return Err(format!(
            "{url} didn't prove it knows the bootstrap secret; not trusting its CA"
        ));
    }
    Ok(crate::token::Token {
        v: 1,
        cluster_id: b.cluster_id,
        cluster_name: b.cluster_name,
        ca_fp: fp,
        urls: vec![url.to_owned()],
        secret: secret.to_owned(),
        exp: u64::MAX,
    })
}

/// Verifies a server by the CA fingerprint in a join token: the CA must be in the chain the
/// server sends, hash to the pinned value, and have signed the server's certificate.
#[derive(Debug)]
struct PinnedCa {
    fp: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCa {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let ca = intermediates
            .iter()
            .find(|c| aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, c).as_ref() == self.fp)
            .ok_or_else(|| {
                rustls::Error::General("the server's CA doesn't match the join token".into())
            })?;
        let mut r = RootCertStore::empty();
        r.add(ca.clone().into_owned())
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(r),
            Arc::clone(&self.provider),
        )
        .build()
        .map_err(|e| rustls::Error::General(e.to_string()))?
        .verify_server_cert(end_entity, &[], server_name, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The node ID in a certificate (`<id>.node.wayline.invalid`).
pub fn peer_node_id(cert: &CertificateDer<'_>) -> Option<String> {
    let (_, c) = x509_parser::parse_x509_certificate(cert).ok()?;
    let san = c.subject_alternative_name().ok()??;
    san.value.general_names.iter().find_map(|n| match n {
        x509_parser::extensions::GeneralName::DNSName(d) => {
            d.strip_suffix(".node.wayline.invalid").map(str::to_owned)
        }
        _ => None,
    })
}

/// This node's own (main) stream: the URL it dialed and the node ID the server's certificate
/// names, if it named one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MainLink {
    url: String,
    node: Option<String>,
}

/// REQ: CLU-001 (ADR-205) — the primary a verified version names (`ClusterManifest::primary`, the
/// node that published it and serves its blobs) and the URLs the registry lists for it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedPrimary {
    node_id: String,
    advertise: Vec<String>,
}

impl NamedPrimary {
    /// The primary `m` names, with its URLs from the registry `m` carries, else from the
    /// registry this node keeps (`registry`). `None` when `m` names none.
    fn of(m: &ClusterManifest, registry: &[crate::node::NodeRecord]) -> Option<Self> {
        if m.primary.is_empty() {
            return None;
        }
        let advertise = m
            .nodes
            .iter()
            .chain(registry)
            .find(|n| n.node_id == m.primary && !n.advertise.is_empty())
            .map(|n| n.advertise.clone())
            .unwrap_or_default();
        Some(Self {
            node_id: m.primary.clone(),
            advertise,
        })
    }
}

/// What this node knows about a peer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // a record of independent flags
pub struct Member {
    pub node_id: String,
    pub site: String,
    pub version: String,
    pub advertise: Vec<String>,
    pub eligible: bool,
    pub primary: bool,
    pub last_seen_ms: u64,
    pub epoch: u64,
    pub applied_seq: u64,
    pub qps: u64,
    /// REQ: CLU-008 — the queries it answered over the last minute (exact; `qps` rounds down).
    pub queries_last_minute: u64,
    /// `inbound` (it dialed us) or `outbound`.
    pub via: &'static str,
    /// Whether a stream to it is open right now.
    pub connected: bool,
    /// When the current (or last) stream came up (Unix ms).
    pub connected_ms: u64,
    /// Round-trip time measured from heartbeat echoes.
    pub rtt_ms: Option<u32>,
    pub ready: bool,
    pub servfail_permille: u32,
    pub p90_us: u64,
    pub uptime_s: u64,
    /// Since when its applied configuration has been older than the newest known (Unix ms).
    pub behind_since_ms: Option<u64>,
    /// `gitops` or `file` (ADR-048).
    pub config_source: String,
    /// The cluster protocol it speaks (CLU-010).
    pub protocol: u32,
    /// The Git commit of the configuration it serves (ADR-049).
    pub source_commit: String,
    /// The CAs it trusts ([`crate::pki::trust_fp`]) and the CA that issued its certificate
    /// (hex fingerprint), from its heartbeats: CA rotation readiness (T5.4c).
    pub trust_fp: String,
    pub issuer_fp: String,
    /// The machine it runs on, from its heartbeats (T6.11); absent from older nodes.
    pub host: Option<crate::wire::HostStats>,
    /// Its clock minus ours, estimated from heartbeat timestamps and the round-trip time.
    pub clock_offset_ms: Option<i64>,
    /// REQ: CLU-008 (T6.14) — Kubernetes node and pod (empty elsewhere), process start, how
    /// often we've seen it restart, and its cache, from its heartbeats.
    pub kube_node: String,
    pub pod: String,
    pub started_ms: u64,
    pub restarts: u32,
    pub cache_entries: Option<u64>,
    pub cache_hit_permille: Option<u32>,
    /// REQ: OPS-010 — its maintenance window, from its heartbeats (kept while it's silent, so a
    /// node stopped during its window stays in maintenance until the window ends).
    pub maintenance: Option<MaintenanceWindow>,
    /// REQ: CLU-013 — it can be a canary (older nodes: never), why it couldn't apply the
    /// newest version, and whether its listener probes fail, from its heartbeats.
    pub rollouts: bool,
    pub sync_error: String,
    pub probe_failing: bool,
    /// REQ: CLU-013 — while it runs a canary version, the stable `seq` that one would replace.
    pub canary_of: u64,
    /// REQ: CLU-014 — it understands drills (older nodes: no), and the drill it runs.
    pub drills: bool,
    pub drill: Option<DrillMark>,
}

/// REQ: CLU-014 (ADR-151) — a drill as heartbeats carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrillMark {
    pub id: String,
    /// Start and end (Unix ms, the drilled node's clock).
    pub since_ms: u64,
    pub until_ms: u64,
}

/// REQ: CLU-013 — the stable version a node is at: its applied version, or, while it runs a
/// canary version, the stable one that would replace (configuration lag counts only stable
/// versions, so nodes waiting out a bake aren't behind).
fn stable_seq(applied_seq: u64, canary_of: u64) -> u64 {
    if canary_of > 0 {
        canary_of
    } else {
        applied_seq
    }
}

/// REQ: OPS-010 (ADR-118) — a node's maintenance window, as heartbeats carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceWindow {
    /// When it ends and when it started (Unix ms, the node's clock).
    pub until_ms: u64,
    pub since_ms: u64,
    pub reason: String,
    /// `alice`, `alice via pi`, or an agent.
    pub by: String,
}

impl MaintenanceWindow {
    /// Whether the window is still open at `now_ms`.
    pub fn active(&self, now_ms: u64) -> bool {
        now_ms < self.until_ms
    }
}

impl Member {
    /// REQ: CLU-013 — the stable version it's at (see [`stable_seq`]).
    pub fn stable_seq(&self) -> u64 {
        stable_seq(self.applied_seq, self.canary_of)
    }

    /// REQ: OPS-010 — its maintenance window, while it's open.
    pub fn in_maintenance(&self, now_ms: u64) -> Option<&MaintenanceWindow> {
        self.maintenance.as_ref().filter(|w| w.active(now_ms))
    }

    /// Up when heard from within three heartbeats.
    pub fn up(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_seen_ms)
            <= 3 * u64::try_from(HEARTBEAT.as_millis()).unwrap_or(15_000)
    }
}

/// Values this node reports in its Hello and heartbeats.
#[derive(Debug, Clone, Default)]
pub struct LocalState {
    /// The Git commit of the configuration this node serves (ADR-049).
    pub source_commit: String,
    pub epoch: u64,
    pub applied_seq: u64,
    pub qps: u64,
    /// REQ: CLU-008 — queries answered over the last minute (exact; `qps` rounds down).
    pub queries_last_minute: u64,
    pub ready: bool,
    pub servfail_permille: u32,
    pub p90_us: u64,
    pub uptime_s: u64,
    /// The machine this node runs on (T6.11), refreshed by the binary's collector.
    pub host: Option<crate::wire::HostStats>,
    /// T6.14 — Kubernetes node and pod names, process start (Unix ms), and the cache.
    pub kube_node: String,
    pub pod: String,
    pub started_ms: u64,
    pub cache_entries: Option<u64>,
    pub cache_hit_permille: Option<u32>,
    /// REQ: OPS-010 — this node's maintenance window (heartbeats carry it).
    pub maintenance: Option<MaintenanceWindow>,
    /// REQ: CLU-013 — one of this node's listener probes is failing.
    pub probe_failing: bool,
    /// REQ: CLU-013 — while this node runs a canary version, the stable `seq` it would replace.
    pub canary_of: u64,
    /// REQ: CLU-014 — the drill this node runs (heartbeats carry it).
    pub drill: Option<DrillMark>,
}

/// REQ: CLU-013 (T13.2, ADR-116) — the canary head: a version sent only to these peers (node
/// IDs) while it bakes; everyone else gets the stable head.
#[derive(Debug, Clone)]
pub struct Canary {
    pub signed: Arc<Signed>,
    pub peers: Arc<std::collections::BTreeSet<String>>,
}

/// REQ: OPS-010 — a handover that hasn't produced a new primary after this long is given up:
/// the primary renews again (four lease windows: a replica that could win would have).
pub const HANDOVER_GIVE_UP_MS: u64 = 60_000;

/// Host samples kept per peer: one hour at the collector's 15 s interval (T6.11).
pub const HOST_HISTORY: usize = 240;

/// REQ: CLU-009 (ADR-252) — nodes whose host samples are kept (about 40 KB each when full): a
/// cluster of fifty nodes with a few hundred resolver pods coming and going is under it. Past it,
/// the node heard from least recently loses its samples first.
pub const HOST_HISTORY_NODES: usize = 256;

/// Something that happened in the cluster, for the Cluster page's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub ts_ms: u64,
    /// `joined`, `connected`, `disconnected`, `restarted`, `published`, `applied`, `sync_failed`,
    /// `rejected`.
    pub kind: &'static str,
    /// The node it's about.
    pub node: String,
    pub detail: String,
}

/// The RPC an ephemeral member sends when it shuts down (CLU-009).
pub const LEAVE: &str = "cluster.leave";

/// Events kept in memory.
const MAX_EVENTS: usize = 200;

/// Answers peers' RPCs (CLU-002): `(peer node ID, kind, body)` → body, or an error. The peer
/// ID comes from the stream's mTLS certificate, so a handler can trust it.
pub type RpcHandler = Arc<
    dyn Fn(
            String,
            String,
            Vec<u8>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send>>
        + Send
        + Sync,
>;

/// The installed [`RpcHandler`] (a closure has no `Debug`).
struct HandlerSlot(RpcHandler);

impl std::fmt::Debug for HandlerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RpcHandler")
    }
}

/// RPCs awaiting an answer, by request ID.
/// Calls waiting for an answer: by request ID, the peer asked and where its answer goes.
type PendingCalls = HashMap<
    u64,
    (
        String,
        tokio::sync::oneshot::Sender<Result<Vec<u8>, String>>,
    ),
>;

/// Largest RPC answer (the frame limit, less framing).
const MAX_RPC: usize = crate::wire::MAX_FRAME - 1024;

/// REQ: CLU-002, CLU-004 (ADR-252) — the most requests of one stream being answered at once, and
/// the most this node answers at once over all streams, for every kind but the cluster's own
/// upkeep and a pod leaving (a read, a forwarded write, a shipped segment, a drill: one lane).
///
/// Sized from what a healthy peer sends at once. A federated read of a range of time is one call
/// for each window of it on each peer, all at once on the peer's one stream (`start_calls`): at
/// most `TIMESERIES_MAX_WINDOWS` (256) windows a read, 88 for the longest range any step documents
/// (ADR-174), and a dashboard refresh makes two such reads. So one stream may have 512 requests in
/// flight: two reads of the most windows one may ask for, or five refreshes of 7 days of minutes (43
/// windows, 86 calls) at once. Over all streams, 2,048 is 23 such refreshes at once: it assumes a
/// handful of nodes that serve a UI. It isn't raised without evidence (a place holds an answer of
/// up to 1 MiB until it is written; the busy counter shows when it is reached). A peer that asks
/// for more is told the node is busy for the rest.
pub(crate) const RPC_STREAM_READS: usize = 512;
pub(crate) const RPC_NODE_READS: usize = 2048;
/// The lane of the cluster's own election and certificate upkeep, which a full read lane never
/// holds up at admission: votes and lease renewals (`elect.ask`), a handover, a certificate
/// renewal. A node asks each voter once a round, a round lasts 2 s at most and a renewal comes
/// every 5 s, so a stream has a handful of these at once: 16 is well over that. Over all streams,
/// 128 is two for each of fifty nodes at the same moment, and every one of them is a quick
/// answer.
pub(crate) const RPC_STREAM_CONTROL: usize = 16;
pub(crate) const RPC_NODE_CONTROL: usize = 128;
/// REQ: CLU-009 (ADR-252) — the lane of a resolver pod leaving (`cluster.leave`), apart from the
/// election's: a pod sends one when it shuts down, so a stream has one or two at once, and a
/// scale-in sends one from each pod it removes at about the same moment. Each takes the registry's
/// lock and writes it, so 64 at once is already more than the primary can do in a moment. A leave
/// that is told busy costs nothing but time: the pod exits, and the registry drops it after
/// `cluster.ephemeral_ttl_secs` without a stream (`gc_ephemeral`), as it does when the primary
/// can't be reached at all.
pub(crate) const RPC_STREAM_LEAVE: usize = 8;
pub(crate) const RPC_NODE_LEAVE: usize = 64;
/// Frames the control channel of a stream holds: the answers to the election's requests and the
/// requests this node makes for it, which a read's answers waiting for room never queue behind.
const RPC_CONTROL_OUTBOX: usize = 32;
/// Threads of the pool the election's handlers run on (see [`run_control`]).
const CONTROL_THREADS: usize = 4;
/// How long an answer waits for room on a stream that isn't being read before it is dropped (the
/// peer's own call gave up long before: its deadline is a few seconds).
const RPC_ANSWER_WAIT: Duration = Duration::from_secs(30);
/// What a peer is told when its request finds the lane full.
const RPC_BUSY: &str = "this node is busy answering other requests; try again shortly";

/// REQ: CLU-002, CLU-005 (ADR-252) — whether `kind` is the cluster's election and certificate
/// upkeep: its own lane at admission, its own channel on a stream, and its own threads for the
/// handler.
fn is_control_kind(kind: &str) -> bool {
    kind == crate::failover::KIND
        || kind == crate::failover::HANDOVER_KIND
        || kind == crate::renew::KIND
}

/// REQ: CLU-002, CLU-004 (ADR-252) — the lanes a request is admitted in, each with places of its
/// own on a stream and on the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcLane {
    /// Everything but the two below: reads, forwarded writes, shipped segments, drills.
    Reads,
    /// Votes, lease renewals, handovers and certificate renewals.
    Control,
    /// A pod leaving.
    Leave,
}

impl RpcLane {
    /// Every lane, in the order of [`Cluster::rpc_busy`].
    pub const ALL: [Self; 3] = [Self::Reads, Self::Control, Self::Leave];

    /// The lane's name in the metric `wayline_cluster_rpc_busy_total{lane}` and the log.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reads => "reads",
            Self::Control => "control",
            Self::Leave => "leave",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Reads => 0,
            Self::Control => 1,
            Self::Leave => 2,
        }
    }

    fn of(kind: &str) -> Self {
        if kind == LEAVE {
            Self::Leave
        } else if is_control_kind(kind) {
            Self::Control
        } else {
            Self::Reads
        }
    }
}

/// REQ: CLU-004, OBS-005 (ADR-252) — the requests answered "busy", by lane, and each lane's log
/// line: written for the first, then at most once a minute, with the number since the last one.
/// Atomics only, taken on the refusing path.
#[derive(Debug, Default)]
struct RpcBusy {
    total: [AtomicU64; 3],
    unlogged: [AtomicU64; 3],
    lines: [OncePerMinute; 3],
}

impl RpcBusy {
    /// Counts one request refused in `lane` at `now_ms`; `Some(n)` when the lane's line is due:
    /// `n` requests were refused in it since the last line, this one included.
    fn record(&self, lane: RpcLane, now_ms: u64) -> Option<u64> {
        let i = lane.index();
        self.total[i].fetch_add(1, Ordering::Relaxed);
        self.unlogged[i].fetch_add(1, Ordering::Relaxed);
        self.lines[i]
            .due(now_ms)
            .then(|| self.unlogged[i].swap(0, Ordering::Relaxed))
    }

    fn counts(&self) -> [(&'static str, u64); 3] {
        RpcLane::ALL.map(|l| (l.label(), self.total[l.index()].load(Ordering::Relaxed)))
    }
}

/// REQ: CLU-005 (ADR-252) — runs `work`, a vote's, a lease renewal's, a handover's or a
/// certificate renewal's answer (a few small file reads and writes), on threads that only the
/// election uses, so a node whose blocking pool is full of reads (up to 512 threads, each held for
/// a read, with more queued) answers a vote and renews a lease on the same schedule. A pool that
/// can't be built leaves the work on the shared one (and is logged, once).
///
/// The closure runs on a thread of a runtime that nothing drives: only that runtime's blocking pool
/// is used. So `work` must be plain blocking work (files, `std` locks, a `watch` send): it must not
/// call `tokio::spawn`, `Handle::current` or `block_on`, or use a tokio timer or socket, because a
/// task started there would never run. (The same closure has to be right on the shared pool, which
/// is what a pool that can't be built falls back to.)
pub async fn run_control<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    static POOL: std::sync::OnceLock<Option<tokio::runtime::Runtime>> = std::sync::OnceLock::new();
    // A runtime nothing runs on (no worker, no `block_on`): only its blocking pool is used.
    let pool = POOL.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(CONTROL_THREADS)
            .thread_name("wayline-control")
            .build()
            .map_err(|e| {
                warn!(
                    "cluster: the election's own threads couldn't be started ({e}); its work runs on the shared pool"
                );
            })
            .ok()
    });
    let job = match pool {
        Some(rt) => rt.handle().spawn_blocking(work),
        None => tokio::task::spawn_blocking(work),
    };
    job.await.map_err(|e| e.to_string())
}

/// REQ: CLU-002, CLU-004 (ADR-252) — room for requests being answered, by lane: taken without
/// waiting when a request arrives, given back when its answer has been handled.
#[derive(Debug)]
struct RpcLanes {
    reads: Arc<Semaphore>,
    control: Arc<Semaphore>,
    leave: Arc<Semaphore>,
}

impl RpcLanes {
    fn new(reads: usize, control: usize, leave: usize) -> Self {
        Self {
            reads: Arc::new(Semaphore::new(reads)),
            control: Arc::new(Semaphore::new(control)),
            leave: Arc::new(Semaphore::new(leave)),
        }
    }

    fn lane(&self, lane: RpcLane) -> &Arc<Semaphore> {
        match lane {
            RpcLane::Reads => &self.reads,
            RpcLane::Control => &self.control,
            RpcLane::Leave => &self.leave,
        }
    }
}

impl Default for RpcLanes {
    /// One stream's room.
    fn default() -> Self {
        Self::new(RPC_STREAM_READS, RPC_STREAM_CONTROL, RPC_STREAM_LEAVE)
    }
}

/// What one stream's reader and writer share, one per stream.
#[derive(Debug, Default)]
struct StreamSlot {
    /// The last heartbeat received on the stream, echoed back on the same stream.
    echo: Mutex<Option<(u64, tokio::time::Instant)>>,
    /// REQ: CLU-001 (ADR-205) — the peer's Hello has been read on this stream: the next one on it
    /// is a refresh of what the first said (a peer sends one again when its role or epoch
    /// changes), not a new connection.
    hello_read: std::sync::atomic::AtomicBool,
    /// REQ: CLU-001 (ADR-205) — this is the stream this node dialed as its own main link
    /// ([`stream_once`] with `main`): the first Hello read on it starts the look for the primary
    /// ([`Cluster::main_hello`]).
    main: std::sync::atomic::AtomicBool,
    /// REQ: CLU-002, CLU-004 (ADR-252) — the requests this stream's peer has being answered.
    rpc: RpcLanes,
}

/// A stream's [`StreamSlot`] (the name is what it held first: the heartbeat to echo).
type EchoSlot = Arc<StreamSlot>;

/// Where the primary reads a blob it serves.
#[derive(Debug, Clone)]
pub enum BlobSource {
    Bytes(Bytes),
    File(PathBuf),
}

/// Joins accepted per minute (T10.7): a rollout of a few dozen pods fits; a loop doesn't.
const MAX_JOINS_PER_MINUTE: usize = 30;

/// REQ: CLU-009, OBS-005 — why the cluster listener refused a join, as
/// `wayline_cluster_join_refused_total` labels it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinRefusal {
    /// Its secret is no join token still valid and isn't the bootstrap secret (`403`). It
    /// doesn't count toward the joins accepted per minute.
    Secret,
    /// Its secret was accepted, but the minute's accepted joins (30) were all taken (`429`).
    Limit,
    /// The rest, on the node that holds the cluster CA: too large, unreadable, it asks for more
    /// than its join token allows, or its certificate request can't be signed. (A join sent to a
    /// node that doesn't hold the CA isn't counted.)
    Request,
}

impl JoinRefusal {
    /// Every reason, in the order [`Cluster::join_refusals`] gives them.
    pub const ALL: [Self; 3] = [Self::Secret, Self::Limit, Self::Request];

    /// The `reason` label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::Limit => "limit",
            Self::Request => "request",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Secret => 0,
            Self::Limit => 1,
            Self::Request => 2,
        }
    }
}

/// REQ: CLU-009, OBS-005 — one log line's gate: due the first time, then at most once a minute.
/// The same gate as the DNS listeners' (`OncePerMinute` in `wayline-net`, private to that crate,
/// which this one doesn't use). The caller brings the clock, so tests move it by hand.
#[derive(Debug, Default)]
struct OncePerMinute {
    /// The clock at the last line, plus one: zero is "never".
    last: AtomicU64,
}

impl OncePerMinute {
    const EVERY_MS: u64 = 60_000;

    /// Whether the line is due at `now_ms`: the first time, then once a minute has passed. Of
    /// any number of threads that find it due together, exactly one is told so.
    fn due(&self, now_ms: u64) -> bool {
        let stamp = now_ms.saturating_add(1);
        let last = self.last.load(Ordering::Acquire);
        if last != 0 && stamp.saturating_sub(last) < Self::EVERY_MS {
            return false;
        }
        self.last
            .compare_exchange(last, stamp, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// REQ: CLU-009, OBS-005 — the joins this node refused since it started, by reason, and each
/// reason's log line: written for the first refusal, then at most once a minute, with the number
/// refused since the last one. Atomics only.
#[derive(Debug, Default)]
struct JoinRefusals {
    total: [AtomicU64; 3],
    /// Refused since the reason's last line.
    unlogged: [AtomicU64; 3],
    lines: [OncePerMinute; 3],
}

impl JoinRefusals {
    /// Counts one join refused for `why` at `now_ms` (the lines' clock). `Some(n)` when the
    /// reason's line is due: `n` joins were refused for it since the last line, this one
    /// included.
    fn record(&self, why: JoinRefusal, now_ms: u64) -> Option<u64> {
        let i = why.index();
        self.total[i].fetch_add(1, Ordering::Relaxed);
        self.unlogged[i].fetch_add(1, Ordering::Relaxed);
        self.lines[i]
            .due(now_ms)
            .then(|| self.unlogged[i].swap(0, Ordering::Relaxed))
    }

    fn counts(&self) -> [(&'static str, u64); 3] {
        JoinRefusal::ALL.map(|why| (why.label(), self.total[why.index()].load(Ordering::Relaxed)))
    }
}

/// Milliseconds on a monotonic clock that starts with the first call: the clock of the join
/// refusals' log lines (a wall clock set back would hold a line back).
fn lines_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    u64::try_from(
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

/// Largest blob a replica accepts (FST shards of a few million names are ~5 MB).
const MAX_BLOB: usize = 256 << 20;
/// Blobs fetched at once.
const FETCH_PARALLEL: usize = 8;

/// One live stream's RPC senders in [`Cluster::outbox`]: `(stream_id, sender, control sender)`.
/// REQ: CLU-002, CLU-005 (ADR-252) — the control sender is a second channel to the stream's
/// writer, for the election's requests and answers: the writer looks at it before the first
/// channel (a read's answers), so a frame on it goes out next, after the one being written (that
/// one isn't interrupted); `None` for a stream with one channel only.
type OutboxEntry = (
    u64,
    tokio::sync::mpsc::Sender<Frame>,
    Option<tokio::sync::mpsc::Sender<Frame>>,
);

/// Active RPC senders per peer, keyed by node ID.
type OutboxMap = HashMap<String, Vec<OutboxEntry>>;

/// Removes a stream's outbox entry on drop when `write_frames` exits.
struct UnregisterOnDrop(Arc<Cluster>, u64);

impl Drop for UnregisterOnDrop {
    fn drop(&mut self) {
        self.0.unregister_outbox(self.1);
    }
}

/// A node's cluster runtime: identity, peers, and its own reported state.
#[derive(Debug)]
pub struct Cluster {
    pub identity: Identity,
    pub version: String,
    members: Mutex<BTreeMap<String, Member>>,
    local: Mutex<LocalState>,
    /// The manifest this node publishes (primary), sent on every stream: the stable head.
    published: watch::Sender<Option<Arc<Signed>>>,
    /// REQ: CLU-013 — the canary head, sent instead of the stable one to its peers.
    canary: watch::Sender<Option<Canary>>,
    /// Blobs this node serves, by hash.
    served: Mutex<HashMap<String, BlobSource>>,
    /// REQ: CLU-003 (T10.7, ADR-143) — served blobs that hold the users and tokens: not
    /// served to ephemeral members (resolver pods serve no API, so they never need them).
    withheld: Mutex<std::collections::HashSet<String>>,
    /// This node is an ephemeral member (`[cluster] ephemeral`, CLU-009).
    ephemeral: std::sync::atomic::AtomicBool,
    /// When recent joins were accepted (ms), for [`MAX_JOINS_PER_MINUTE`].
    joins: Mutex<std::collections::VecDeque<u64>>,
    /// REQ: CLU-009, OBS-005 — the joins refused, by reason (`wayline_cluster_join_refused_total`).
    join_refusals: JoinRefusals,
    /// REQ: CLU-004, OBS-005 (ADR-252) — the requests answered "busy", by lane
    /// (`wayline_cluster_rpc_busy_total`).
    rpc_busy: RpcBusy,
    /// REQ: CLU-001, OBS-005 — the cluster port's connections, open and ended
    /// (`wayline_cluster_port_connections`, `wayline_cluster_port_ended_total`).
    port: port::PortStats,
    /// The newest manifest received from a peer (verified by whoever applies it).
    incoming: watch::Sender<Option<Arc<Signed>>>,
    /// This node's own stream to the primary (or to the node it fell back to), while it's up.
    /// Blobs are fetched over it only while it's to the primary, or to the primary a verified
    /// version names ([`Cluster::fetch_urls_for`], ADR-205).
    connected: Mutex<Option<MainLink>>,
    /// REQ: CLU-001 (ADR-205) — counts the main links' first Hellos: bumped when the Hello of the
    /// stream this node dialed as its own link is read for the first time, so that
    /// [`primary_is_back`] starts its clock then (a link that has not said Hello is not yet known
    /// to be to the primary). A refresh Hello, a stream the peer dialed, and a stream to a voter
    /// don't count.
    main_hello: watch::Sender<u64>,
    /// Replication state, for the API and the Cluster page.
    sync: Mutex<SyncStatus>,
    /// Bumped when the applied version changes, so the next heartbeat goes out at once.
    local_changed: watch::Sender<u64>,
    events: Mutex<VecDeque<Event>>,
    /// Since when this node's own applied version has been behind the newest known.
    behind_since: Mutex<Option<u64>>,
    /// This node's role and the epoch it holds it in (ADR-051); persisted on change.
    role: watch::Sender<(Role, u64)>,
    /// ADR-051 — held while the role changes and while a manifest is published, so a primary
    /// that's being fenced never publishes in the new epoch (see [`Cluster::publish_as`]).
    fence: Mutex<()>,
    /// `gitops` or `file`: how this node's own configuration is managed (ADR-048).
    config_source: Mutex<String>,
    /// Active RPC senders per peer (`(stream_id, sender)`, newest last). A peer can briefly hold
    /// both an inbound and an outbound stream at once (CLU-001, GitHub issue #175): tagging each
    /// sender with its stream ID lets a closing stream remove only itself without stranding any
    /// other still-open stream.
    outbox: Mutex<OutboxMap>,
    next_stream: std::sync::atomic::AtomicU64,
    /// RPCs awaiting an answer, by request ID.
    pending: Mutex<PendingCalls>,
    next_rpc: std::sync::atomic::AtomicU64,
    rpc_handler: std::sync::OnceLock<HandlerSlot>,
    /// The running election, in automatic failover (ADR-056).
    pub(crate) election: Mutex<Option<crate::election::Elector>>,
    /// Whether this node may publish: a primary holding a valid lease (always, in manual mode).
    lease_ok: std::sync::atomic::AtomicBool,
    failover_view: Mutex<crate::failover::FailoverView>,
    /// Bumped when this node's certificate is renewed: TLS settings are rebuilt (T5.4c).
    cert_gen: AtomicU64,
    /// The shared join secret this node accepts (CLU-009).
    bootstrap: std::sync::OnceLock<BootstrapSecret>,
    /// When this process started (Unix ms), for expiring ephemeral members.
    started_ms: u64,
    /// Each peer's recent host samples, oldest first (T6.11), and when (Unix ms, this node's
    /// clock) the newest arrived. REQ: CLU-009 (ADR-252) — a node's entry goes when the node does
    /// ([`Cluster::forget_host`]), and there are at most [`HOST_HISTORY_NODES`] of them.
    host_history: Mutex<HashMap<String, (u64, VecDeque<crate::wire::HostStats>)>>,
    /// REQ: CLU-002, CLU-004 (ADR-252) — the requests this node is answering for all streams.
    rpc_node: RpcLanes,
    /// REQ: OPS-010 — when this primary started handing over (Unix ms; 0: it isn't).
    handover_since_ms: AtomicU64,
    /// REQ: CLU-005 (ADR-154) — since when this node has left the election to a Git-managed node
    /// with no primary up (Unix ms; 0: it isn't). See [`bounded_deference`].
    defer_since_ms: AtomicU64,
}

/// What this node has applied from the primary (replica) or published (primary).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncStatus {
    pub epoch: u64,
    pub seq: u64,
    /// When the manifest was created on the primary (Unix ms).
    pub created_ms: u64,
    /// When this node applied (or published) it (Unix ms).
    pub applied_ms: u64,
    /// Blobs fetched for it (0 on the primary).
    pub fetched: usize,
    /// Fetch + apply time.
    pub duration_ms: u64,
    /// The last failure, cleared by the next success.
    pub error: Option<String>,
}

impl Cluster {
    pub fn new(identity: Identity, version: &str) -> Arc<Self> {
        let identity_role = identity.meta.role.unwrap_or(Role::Replica);
        let identity_epoch = identity.meta.epoch;
        let wait_for_lease = crate::failover::active(&identity) && identity.is_primary();
        Arc::new(Self {
            local: Mutex::new(LocalState {
                epoch: identity.meta.epoch,
                ..LocalState::default()
            }),
            identity,
            version: version.to_owned(),
            members: Mutex::new(BTreeMap::new()),
            published: watch::Sender::new(None),
            canary: watch::Sender::new(None),
            served: Mutex::new(HashMap::new()),
            incoming: watch::Sender::new(None),
            connected: Mutex::new(None),
            main_hello: watch::Sender::new(0),
            sync: Mutex::new(SyncStatus::default()),
            local_changed: watch::Sender::new(0),
            events: Mutex::new(VecDeque::new()),
            host_history: Mutex::new(HashMap::new()),
            rpc_node: RpcLanes::new(RPC_NODE_READS, RPC_NODE_CONTROL, RPC_NODE_LEAVE),
            behind_since: Mutex::new(None),
            role: watch::Sender::new((identity_role, identity_epoch)),
            fence: Mutex::new(()),
            config_source: Mutex::new("file".into()),
            outbox: Mutex::new(HashMap::new()),
            next_stream: std::sync::atomic::AtomicU64::new(1),
            withheld: Mutex::new(std::collections::HashSet::new()),
            ephemeral: std::sync::atomic::AtomicBool::new(false),
            joins: Mutex::new(std::collections::VecDeque::new()),
            join_refusals: JoinRefusals::default(),
            rpc_busy: RpcBusy::default(),
            port: port::PortStats::default(),
            pending: Mutex::new(HashMap::new()),
            // T10.7 — not guessable from one process to the next.
            next_rpc: std::sync::atomic::AtomicU64::new(rand::random::<u64>() >> 1),
            rpc_handler: std::sync::OnceLock::new(),
            election: Mutex::new(None),
            // ADR-056 — a primary in automatic failover waits for its first renewal.
            lease_ok: std::sync::atomic::AtomicBool::new(!wait_for_lease),
            failover_view: Mutex::new(crate::failover::FailoverView::default()),
            cert_gen: AtomicU64::new(0),
            bootstrap: std::sync::OnceLock::new(),
            started_ms: now_ms(),
            handover_since_ms: AtomicU64::new(0),
            defer_since_ms: AtomicU64::new(0),
        })
    }

    /// REQ: OPS-010 (ADR-118) — starts (`Some`) or ends (`None`) this node's maintenance: the
    /// next heartbeat (sent at once) carries it, elections leave the node out as a candidate,
    /// and with `handover` a primary stops renewing its lease so another node is elected.
    pub fn set_maintenance(&self, w: Option<MaintenanceWindow>, handover: bool) {
        let me = self.identity.meta.node_id.clone();
        let detail = w.as_ref().map(|w| {
            format!(
                "for {} min ({}), by {}",
                w.until_ms.saturating_sub(w.since_ms).div_ceil(60_000),
                w.reason,
                w.by
            )
        });
        let starting = handover && w.is_some();
        self.handover_since_ms
            .store(if starting { now_ms() } else { 0 }, Ordering::Release);
        {
            let mut l = self.local.lock().unwrap_or_else(PoisonError::into_inner);
            l.maintenance = w;
        }
        self.local_changed.send_modify(|n| *n += 1);
        match detail {
            Some(d) => self.event("maintenance", &me, d),
            None => self.event("maintenance_ended", &me, "back in service"),
        }
        if starting {
            self.event(
                "handover",
                &me,
                "maintenance: this primary stops renewing its lease so another node is elected",
            );
        }
    }

    /// REQ: OPS-010 — whether this node is in maintenance now.
    pub fn in_maintenance(&self) -> bool {
        self.local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .maintenance
            .as_ref()
            .is_some_and(|w| w.active(now_ms()))
    }

    /// REQ: OPS-010 — whether this primary is handing over (it stops renewing its lease).
    pub fn stepping_down(&self) -> bool {
        self.handover_since_ms.load(Ordering::Acquire) != 0
    }

    /// REQ: OPS-010 — a handover running past [`HANDOVER_GIVE_UP_MS`] without a new primary
    /// is given up (the node renews again); returns whether it was.
    pub(crate) fn give_up_handover(&self, now: u64) -> bool {
        let since = self.handover_since_ms.load(Ordering::Acquire);
        if since == 0 || now.saturating_sub(since) < HANDOVER_GIVE_UP_MS {
            return false;
        }
        self.handover_since_ms.store(0, Ordering::Release);
        warn!("cluster: no other node took over within 60 s; this primary keeps the role");
        self.event(
            "handover_failed",
            &self.identity.meta.node_id.clone(),
            "no other node was elected within 60 s; this node stays the primary (promote another node first)",
        );
        true
    }

    /// REQ: CLU-005 (ADR-154, GitHub issue #3) — a Git-managed node asked this emergency primary
    /// to hand over: it stops renewing its lease, so the election (in which nodes that aren't
    /// Git-managed hold back) picks the node that can publish. Not a maintenance window: the
    /// node stays in service. Returns whether a handover started (false when one is running).
    pub fn start_handover(&self, by: &str) -> bool {
        if self
            .handover_since_ms
            .compare_exchange(0, now_ms(), Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.event(
            "handover",
            &self.identity.meta.node_id.clone(),
            format!("{by} (Git-managed) asked this emergency primary to hand over: it stops renewing its lease so that node is elected"),
        );
        true
    }

    /// REQ: CLU-005 (ADR-154) — ends a handover that wasn't a maintenance window's: this node
    /// stepped down, so a later election must not find it still refusing to renew.
    pub(crate) fn end_handover(&self) {
        if !self.in_maintenance() {
            self.handover_since_ms.store(0, Ordering::Release);
        }
    }

    /// REQ: CLU-005 (ADR-154) — whether this node leaves the election to a Git-managed one:
    /// the cluster's configuration comes from Git, this node isn't Git-managed, and an eligible
    /// node that is Git-managed is up. Only a Git-managed primary can publish, so an election it
    /// can win shouldn't be won by an emergency primary. With no such node up, nothing changes:
    /// an emergency primary is still elected.
    ///
    /// Bounded in time ([`bounded_deference`]): a node that has left the election to a
    /// Git-managed node for [`DEFER_MAX_MS`] with no primary up stands anyway, since that node
    /// may be up but unable to win. `lease_held`: a lease this node granted to a primary still
    /// runs, which is what "a primary is up" means here. A member's `primary` flag isn't used: it
    /// comes from its Hellos, and a peer on an older build sends one only when a stream opens, so
    /// there it stays as it was, true or false, after the node is elected or fenced.
    pub fn defers_to_git_node(&self, id: &Identity, lease_held: bool) -> bool {
        let now = now_ms();
        let registry = id.registry();
        let members = self.members();
        let wants = defers_to_git(
            &id.meta.config_authority,
            &self.config_source(),
            members
                .iter()
                .filter(|m| m.node_id != id.meta.node_id)
                .map(|m| {
                    (
                        m.config_source == "gitops",
                        m.up(now),
                        registry
                            .iter()
                            .any(|n| n.node_id == m.node_id && n.eligible && !n.witness),
                    )
                }),
        );
        let primary_up = self.is_primary() || lease_held;
        bounded_deference(wants, primary_up, &self.defer_since_ms, now)
    }

    /// The key-share frame for `peer`, when this node is the primary, holds the key, and the
    /// registry marks `peer` eligible.
    fn key_share_for(&self, peer: &str) -> Option<Frame> {
        if !self.is_primary() {
            return None;
        }
        let eligible = self
            .identity
            .registry()
            .iter()
            .any(|n| n.node_id == peer && n.eligible);
        if !eligible {
            return None;
        }
        let id = self.identity.reload();
        let key = id.ca_key_pem().ok()?;
        Some(Frame {
            body: Some(Body::KeyShare(KeyShare {
                ca_key_pem: key,
                // During a CA rotation, the new CA's key too (T5.4c).
                next_ca_key_pem: id.next_ca_key_pem().unwrap_or_default(),
            })),
        })
    }

    /// Adds or updates `node_id` in the primary's registry from what its Hello said.
    fn record_member(&self, node_id: &str) {
        let Some(m) = self.members().into_iter().find(|m| m.node_id == node_id) else {
            return;
        };
        // REQ: CLU-001, CLU-009 — in one step with the registry's other writes (a join accepted
        // meanwhile stays in it).
        let stored = self.identity.update_registry(|nodes| {
            let known = nodes.iter().find(|n| n.node_id == node_id);
            let rec = crate::node::NodeRecord {
                node_id: m.node_id.clone(),
                site: m.site.clone(),
                // ADR-051, ADR-058 — eligibility was decided at join: a Hello can't raise it, so
                // the key share never follows a peer's claim. REQ: CLU-005 (T10.7, ADR-143) — nor
                // can a member the registry doesn't know (a resolver pod that left, or expired,
                // and reconnected with its certificate) claim it back: it comes back as a plain
                // ephemeral member, which expires again when it stops being heard from.
                eligible: known.is_some_and(|n| n.eligible),
                advertise: m.advertise.clone(),
                joined: known.map_or_else(|| now_ms() / 1000, |n| n.joined),
                // Set at join (ADR-056, CLU-009); Hello doesn't carry them.
                witness: known.is_some_and(|n| n.witness),
                ephemeral: known.is_none_or(|n| n.ephemeral),
            };
            if nodes.contains(&rec) {
                return false;
            }
            nodes.retain(|n| n.node_id != node_id);
            nodes.push(rec);
            true
        });
        if let Err(e) = stored {
            warn!("cluster: can't record {node_id} in the registry: {e}");
        }
    }

    /// Changes whenever this node's certificate is renewed.
    pub fn cert_generation(&self) -> u64 {
        self.cert_gen.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn bump_cert_generation(&self) {
        self.cert_gen
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Whether this node may publish configuration now (ADR-056): in automatic failover, only a
    /// primary whose lease holds.
    pub fn may_publish(&self) -> bool {
        self.lease_ok.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn set_lease_ok(&self, ok: bool) {
        let was = self.lease_ok.swap(ok, std::sync::atomic::Ordering::AcqRel);
        if was && !ok && self.is_primary() && self.stepping_down() {
            // REQ: OPS-010, CLU-005 (ADR-154) — expected: the lease ran out on purpose, for
            // maintenance or because a Git-managed node asked this emergency primary to hand over.
            let why = if self.in_maintenance() {
                "maintenance"
            } else {
                "a Git-managed node's request"
            };
            info!(
                "cluster: handing over for {why}: publishing stopped; another node is elected within seconds"
            );
            self.event(
                "lease_released",
                &self.identity.meta.node_id.clone(),
                format!("handing over for {why}"),
            );
        } else if was && !ok && self.is_primary() {
            warn!(
                "cluster: this primary's lease lapsed; publishing paused until a majority renews it"
            );
            self.event(
                "lease_lost",
                &self.identity.meta.node_id.clone(),
                "publishing paused",
            );
        }
    }

    /// The election as the Cluster page shows it.
    pub fn failover_view(&self) -> crate::failover::FailoverView {
        self.failover_view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set_failover_view(&self, v: crate::failover::FailoverView) {
        *self
            .failover_view
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = v;
    }

    /// Records a vote this node granted, in the event log.
    pub(crate) fn note_vote(&self, candidate: &str, epoch: u64) {
        let last = self.events().last().map(|e| (e.kind, e.detail.clone()));
        let detail = format!("voted for {candidate} in epoch {epoch}");
        if last != Some(("voted", detail.clone())) {
            self.event("voted", &self.identity.meta.node_id.clone(), detail);
        }
    }

    /// The shared bootstrap secret this node accepts for joins (CLU-009), once.
    pub fn set_bootstrap_secret(&self, secret: String) {
        let _ = self.bootstrap.set(BootstrapSecret::Value(secret));
    }

    /// Like [`Self::set_bootstrap_secret`], read from `path` at every use, so a rotated
    /// Kubernetes Secret takes effect without a restart.
    pub fn set_bootstrap_file(&self, path: PathBuf) {
        let _ = self.bootstrap.set(BootstrapSecret::File(path));
    }

    /// The bootstrap secret, now.
    fn bootstrap_secret(&self) -> Option<String> {
        let s = match self.bootstrap.get()? {
            BootstrapSecret::Value(v) => v.clone(),
            BootstrapSecret::File(p) => std::fs::read_to_string(p).ok()?,
        };
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_owned())
    }

    /// REQ: CLU-001, CLU-005, CLU-008 (ADR-173) — forgets the peers this node has no standing
    /// link to once their stream has ended and they've been silent past [`Member::up`]'s window
    /// (see [`keeps_silent_peer`]); a peer it has a stream open to is never forgotten. Without
    /// this, a replica that streamed to another replica for a while (it fell back to it while
    /// the primary didn't answer, or the other dialed in) kept it for good as a down peer, and
    /// `WaylineClusterPeerDown` fired on both of them. `id` is the current identity
    /// (failover mode and registry). Returns the IDs forgotten. With automatic failover and a
    /// registry that can't be read, it forgets nothing.
    pub fn forget_stray_peers(&self, id: &Identity) -> Vec<String> {
        self.forget_stray_peers_at(id, now_ms())
    }

    fn forget_stray_peers_at(&self, id: &Identity, now: u64) -> Vec<String> {
        let primary = self.is_primary();
        // REQ: CLU-001, CLU-005 (ADR-173) — what a replica keeps is read, once, before `members`
        // is locked (the registry and `applied.json` are files). The primary keeps everyone and
        // reads nothing.
        let (voters, named) = if primary {
            (Vec::new(), None)
        } else {
            let registry = id.registry();
            let all = crate::failover::voters_in(&registry);
            if id.meta.failover == "auto" && registry.len() < 2 {
                // Fails closed: a registry that lists no node but this one couldn't be read (a
                // replica always lists the primary), so who the voters are isn't known, and a
                // voter must not be forgotten for that. `registry()` falls back to this node
                // alone, which reads as "automatic failover isn't active".
                return Vec::new();
            }
            let voters = if crate::failover::active_among(id, &all) {
                all
            } else {
                Vec::new()
            };
            (voters, applied_primary(id))
        };
        // REQ: CLU-001, CLU-008 (ADR-173) — a peer with a stream still open is never forgotten:
        // `connected` is one flag per node, cleared by whichever of its streams ends, and a
        // heartbeat never adds a member that is missing (only a Hello does), so forgetting a
        // peer that is still talking would drop it from the list and the metrics for good.
        let open = self.reachable_peers();
        let mut members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
        let gone: Vec<String> = members
            .values()
            .filter(|m| {
                !m.connected
                    && !m.up(now)
                    && !open.contains(&m.node_id)
                    && !keeps_silent_peer(
                        primary,
                        m.primary || named.as_deref() == Some(m.node_id.as_str()),
                        voters.contains(&m.node_id),
                    )
            })
            .map(|m| m.node_id.clone())
            .collect();
        for g in &gone {
            members.remove(g);
        }
        drop(members);
        // Not under the lock. At `info`: a node leaving this list is what an operator looking at
        // a replica's metrics or peer list (`/api/v1/system/info`) wants an explanation for.
        for g in &gone {
            self.forget_host(g);
            info!(
                peer = %g,
                "cluster: forgot a peer this node keeps no link to: its stream has ended and it \
                 has been silent past the up window"
            );
        }
        gone
    }

    /// Drops ephemeral members not heard from for `ttl` from the registry (primary only, CLU-009).
    /// Returns the IDs dropped.
    pub fn gc_ephemeral(&self, ttl: Duration) -> Vec<String> {
        if !self.is_primary() {
            return Vec::new();
        }
        let now = now_ms();
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        let members = self.members();
        let mut gone = Vec::new();
        // REQ: CLU-001, CLU-009 — in one step with the registry's other writes (a join accepted
        // meanwhile stays in it).
        let _ = self.identity.update_registry(|nodes| {
            nodes.retain(|n| {
                if !n.ephemeral {
                    return true;
                }
                // Last heard: from its stream, else when it joined, else when this node started.
                let heard = members.iter().find(|m| m.node_id == n.node_id).map_or_else(
                    || (n.joined * 1000).max(self.started_ms),
                    |m| m.last_seen_ms,
                );
                let keep = members
                    .iter()
                    .any(|m| m.node_id == n.node_id && m.connected)
                    || now.saturating_sub(heard) < ttl_ms;
                if !keep {
                    gone.push(n.node_id.clone());
                }
                keep
            });
            !gone.is_empty()
        });
        if !gone.is_empty() {
            let mut m = self.members.lock().unwrap_or_else(PoisonError::into_inner);
            for id in &gone {
                m.remove(id);
                self.forget_host(id);
                self.event("expired", id, "ephemeral member not heard from");
            }
        }
        gone
    }

    /// REQ: CLU-009 — an ephemeral member (a resolver pod) that's shutting down leaves at once
    /// instead of showing as down until it expires (primary only). Members that aren't
    /// ephemeral stay: a Pi or a controller restarting is still part of the cluster.
    pub fn remove_ephemeral(&self, id: &str) -> Result<(), String> {
        if !self.is_primary() {
            return Err("only the primary keeps the member list".into());
        }
        // REQ: CLU-001, CLU-009 — in one step with the registry's other writes (a join accepted
        // meanwhile stays in it).
        let mut lasting = false;
        self.identity
            .update_registry(|nodes| match nodes.iter().find(|n| n.node_id == id) {
                Some(n) if !n.ephemeral => {
                    lasting = true;
                    false
                }
                Some(_) => {
                    nodes.retain(|n| n.node_id != id);
                    true
                }
                None => false,
            })?;
        if lasting {
            return Err("only ephemeral members (resolver pods) leave this way".into());
        }
        self.members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.forget_host(id);
        // Nothing can be asked of a member that left (the reply to its own leave goes out on a
        // sender the caller already holds). Without this its stream lingered in the outbox and
        // every federated read listed it as a node that didn't answer, by bare node ID.
        self.outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
        self.event("left", id, "shut down (scaled in, replaced, or deleted)");
        Ok(())
    }

    /// REQ: CLU-001 (ADR-155, GitHub issue #5) — whether `node` was removed from the cluster:
    /// its certificate may still be valid, but no stream from it is accepted.
    pub fn is_removed(&self, node: &str) -> bool {
        self.identity.removed().iter().any(|n| n == node)
    }

    /// REQ: CLU-001 (ADR-155) — adopts the removed nodes a manifest carries (an empty list, from
    /// a primary that predates removal, leaves the one this node has): their streams end at the
    /// next frame, and they stop being listed here.
    pub fn adopt_removed(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        if let Err(e) = self.identity.save_removed(ids) {
            warn!("cluster: can't store the removed nodes: {e}");
            return;
        }
        {
            let mut members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
            for id in ids {
                members.remove(id);
                self.forget_host(id);
            }
        }
        let mut outbox = self.outbox.lock().unwrap_or_else(PoisonError::into_inner);
        for id in ids {
            outbox.remove(id);
        }
    }

    /// REQ: CLU-001 (ADR-155, GitHub issue #5) — removes `node` from the cluster (primary only):
    /// out of the member registry (so it no longer votes, and the Cluster page stops listing it),
    /// and onto the removed list that travels with every manifest, so no node accepts a stream
    /// from it again, even while its certificate is still valid. A node that is up is removed
    /// only with `force` (its stream is closed at its next frame). With `dry_run` nothing
    /// changes and the answer says what would.
    pub fn remove_member(
        &self,
        node: &str,
        force: bool,
        dry_run: bool,
        by: &str,
    ) -> Result<crate::removal::Removal, crate::removal::RemoveError> {
        use crate::removal::{Removal, RemoveError};
        if !self.is_primary() {
            return Err(RemoveError::NotPrimary);
        }
        if node == self.identity.meta.node_id {
            return Err(RemoveError::IsSelf);
        }
        let nodes = self.identity.registry();
        let Some(rec) = nodes.iter().find(|n| n.node_id == node).cloned() else {
            return Err(RemoveError::Unknown);
        };
        let now = now_ms();
        let up = self
            .members()
            .iter()
            .any(|m| m.node_id == node && (m.connected || m.up(now)));
        if up && !force {
            return Err(RemoveError::Up);
        }
        // The answer (voters after, automatic failover after) comes from the registry as read
        // above. It is informational: with another removal at the same moment, it doesn't count
        // that one. The writes below each change the files as they are when they run.
        let voters_after = nodes
            .iter()
            .filter(|n| n.node_id != node && n.voter())
            .count();
        let auto_was_on = crate::failover::active(&self.identity.reload());
        let auto_after = auto_was_on && voters_after >= 3;
        let answer = Removal {
            node_id: rec.node_id.clone(),
            site: rec.site.clone(),
            up,
            eligible: rec.eligible,
            witness: rec.witness,
            ephemeral: rec.ephemeral,
            held_cluster_key: rec.eligible,
            voters_after,
            automatic_failover_after: auto_after,
            removed: !dry_run,
            notes: crate::removal::notes(
                rec.eligible,
                up,
                (auto_was_on && !auto_after).then_some(voters_after),
            ),
        };
        if dry_run {
            return Ok(answer);
        }
        // The removed list first: a crash between the two writes leaves a refused node that is
        // still listed, and removing it again finishes the job.
        self.identity
            .add_removed(node)
            .map_err(RemoveError::Store)?;
        // REQ: CLU-001, CLU-009 — in one step with the registry's other writes (a join accepted
        // meanwhile stays in it).
        self.identity
            .update_registry(|nodes| {
                nodes.retain(|n| n.node_id != node);
                true
            })
            .map_err(RemoveError::Store)?;
        self.members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(node);
        self.forget_host(node);
        self.outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(node);
        self.event(
            "removed",
            node,
            format!(
                "removed from the cluster by {by}{}",
                if up { " while it was up" } else { "" }
            ),
        );
        info!(node, by, up, "cluster: member removed");
        Ok(answer)
    }

    /// REQ: CLU-009 — on shutdown, an ephemeral member asks the primary to drop it now (see
    /// [`Self::remove_ephemeral`], which refuses members that aren't ephemeral). Bounded by
    /// `timeout`.
    pub async fn leave(&self, timeout: Duration) -> Result<(), String> {
        // The stream may be reconnecting right now: wait for it (within `timeout`).
        let deadline = tokio::time::Instant::now() + timeout;
        let primary = loop {
            if let Some(p) = self.reachable_primary() {
                break p;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("the primary isn't reachable; this member will expire instead".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let left = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .max(Duration::from_millis(500));
        self.call(&primary, LEAVE, Vec::new(), left)
            .await
            .map(|_| ())
    }

    /// REQ: CLU-009, OBS-005 — counts a join refused for `why` and logs it: the first one, then
    /// at most one line a minute for each reason, with how many were refused since the last.
    /// `detail` says why for [`JoinRefusal::Request`] (text this node wrote). Returns the line it
    /// wrote, or `None` when none was due.
    fn join_refused(&self, why: JoinRefusal, detail: &str) -> Option<String> {
        let n = self.join_refusals.record(why, lines_ms())?;
        let line = match why {
            JoinRefusal::Secret => format!(
                "cluster: refused {n} join(s) whose secret is no join token still valid and isn't the bootstrap secret, since the last such line (counted in wayline_cluster_join_refused_total; logged at most once a minute)"
            ),
            JoinRefusal::Limit => format!(
                "cluster: refused {n} join(s) because {MAX_JOINS_PER_MINUTE} joins were accepted in the last minute, since the last such line (counted in wayline_cluster_join_refused_total; logged at most once a minute)"
            ),
            JoinRefusal::Request => format!(
                "cluster: refused {n} join request(s) since the last such line, the latest: {detail} (counted in wayline_cluster_join_refused_total; logged at most once a minute)"
            ),
        };
        warn!(reason = why.label(), refused = n, "{line}");
        Some(line)
    }

    /// REQ: CLU-009, OBS-005 — the joins this node refused since it started, by reason
    /// (`(label, count)`, every reason), for `wayline_cluster_join_refused_total`.
    pub fn join_refusals(&self) -> [(&'static str, u64); 3] {
        self.join_refusals.counts()
    }

    /// REQ: CLU-004, OBS-005 (ADR-252) — the requests this node answered "busy" since it started,
    /// by lane (`(label, count)`, every lane), for `wayline_cluster_rpc_busy_total`.
    pub fn rpc_busy(&self) -> [(&'static str, u64); 3] {
        self.rpc_busy.counts()
    }

    /// REQ: CLU-004, OBS-005 (ADR-252) — counts a request answered "busy" in `lane` and logs it:
    /// the first one, then at most one line a minute for each lane, with how many since the last.
    /// Returns the line it wrote, or `None` when none was due.
    fn rpc_refused(&self, lane: RpcLane) -> Option<String> {
        let n = self.rpc_busy.record(lane, lines_ms())?;
        let said = format!(
            "cluster: answered {n} request(s) in the {} lane \"busy\" since the last such line, because its places on a stream or on this node were all taken (counted in wayline_cluster_rpc_busy_total; logged at most once a minute)",
            lane.label()
        );
        warn!(lane = lane.label(), refused = n, "{said}");
        Some(said)
    }

    /// REQ: CLU-001, CLU-009 (T10.7) — whether another join may be accepted now: at most
    /// [`MAX_JOINS_PER_MINUTE`]. Every join is a new member with its own share of the shipped
    /// query log's retention, and the bootstrap secret is in every resolver pod. Only a join
    /// whose secret was accepted asks ([`serve_join`]), so only accepted joins take a place.
    fn admit_join(&self, now_ms: u64) -> bool {
        let mut joins = self.joins.lock().unwrap_or_else(PoisonError::into_inner);
        while joins
            .front()
            .is_some_and(|t| now_ms.saturating_sub(*t) >= 60_000)
        {
            joins.pop_front();
        }
        if joins.len() >= MAX_JOINS_PER_MINUTE {
            return false;
        }
        joins.push_back(now_ms);
        true
    }

    /// REQ: CLU-009 — marks this node an ephemeral member (a resolver pod), from its config.
    pub fn set_ephemeral(&self, on: bool) {
        self.ephemeral
            .store(on, std::sync::atomic::Ordering::Release);
    }

    /// Whether this node is an ephemeral member: by its config, or by the registry.
    pub fn is_ephemeral(&self) -> bool {
        self.ephemeral.load(std::sync::atomic::Ordering::Acquire)
            || self
                .identity
                .registry()
                .iter()
                .any(|n| n.node_id == self.identity.meta.node_id && n.ephemeral)
    }

    /// Sets what answers peers' federated reads (once).
    pub fn set_rpc_handler(&self, h: RpcHandler) {
        let _ = self.rpc_handler.set(HandlerSlot(h));
    }

    /// Allocates a unique ID for a cluster stream pair (`read_frames` + `write_frames`).
    pub(crate) fn next_stream_id(&self) -> u64 {
        self.next_stream
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Records a stream's RPC sender for `peer`, keeping any other live senders intact so a
    /// closing duplicate stream never strands an open stream without an outbox entry
    /// (REQ: CLU-001, CLU-002; GitHub issue #175).
    pub(crate) fn register_outbox(
        &self,
        peer: &str,
        stream_id: u64,
        tx: tokio::sync::mpsc::Sender<Frame>,
        control: Option<tokio::sync::mpsc::Sender<Frame>>,
    ) {
        let mut outbox = self.outbox.lock().unwrap_or_else(PoisonError::into_inner);
        let list = outbox.entry(peer.to_owned()).or_default();
        list.retain(|(id, s, _)| *id != stream_id && !s.is_closed());
        list.push((stream_id, tx, control));
    }

    /// Removes `stream_id`'s sender (plus any closed senders) from the outbox, leaving any other
    /// live stream for the same peer intact.
    pub(crate) fn unregister_outbox(&self, stream_id: u64) {
        let mut outbox = self.outbox.lock().unwrap_or_else(PoisonError::into_inner);
        outbox.retain(|_, list| {
            list.retain(|(id, s, _)| *id != stream_id && !s.is_closed());
            !list.is_empty()
        });
    }

    /// Drops closed senders from the outbox, removing a peer only once none remain live.
    pub(crate) fn prune_outbox(&self) {
        let mut outbox = self.outbox.lock().unwrap_or_else(PoisonError::into_inner);
        outbox.retain(|_, list| {
            list.retain(|(_, s, _)| !s.is_closed());
            !list.is_empty()
        });
    }

    /// Returns the newest live RPC sender for `peer`, pruning any closed senders along the way.
    fn outbox_sender(&self, peer: &str) -> Option<tokio::sync::mpsc::Sender<Frame>> {
        self.outbox_lane(peer, false)
    }

    /// [`Self::outbox_sender`], or with `control` the stream's control sender (the election's
    /// frames: [`is_control_kind`]) when it has one.
    fn outbox_lane(&self, peer: &str, control: bool) -> Option<tokio::sync::mpsc::Sender<Frame>> {
        let mut outbox = self.outbox.lock().unwrap_or_else(PoisonError::into_inner);
        let list = outbox.get_mut(peer)?;
        list.retain(|(_, s, _)| !s.is_closed());
        let sender = list.last().map(|(_, s, c)| match c {
            Some(c) if control => c.clone(),
            _ => s.clone(),
        });
        if list.is_empty() {
            outbox.remove(peer);
        }
        sender
    }

    /// Whether `peer` still has at least one live stream sender registered in the outbox.
    fn has_open_stream(&self, peer: &str) -> bool {
        self.outbox_sender(peer).is_some()
    }

    /// Peers with an open stream (their node IDs). A stream whose write side has ended is
    /// dropped here: the read side ends first, and it purges before the writer notices, so a
    /// peer that left would otherwise stay listed (and show up as a node that didn't answer).
    pub fn reachable_peers(&self) -> Vec<String> {
        self.prune_outbox();
        self.outbox
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// REQ: CLU-002 (ADR-056) — the node IDs the registry marks as witnesses. A witness only
    /// votes in elections: it serves no DNS and answers no reads.
    pub fn witnesses(&self) -> Vec<String> {
        self.identity
            .registry()
            .into_iter()
            .filter(|n| n.witness)
            .map(|n| n.node_id)
            .collect()
    }

    /// REQ: CLU-002 (ADR-056) — the reachable peers that answer reads: [`Self::reachable_peers`]
    /// without the witnesses. A read that fans out across the cluster (statistics, the query
    /// log, a live tail) asks these, so a witness is never asked, and never reported as a
    /// node that didn't answer.
    pub fn serving_peers(&self) -> Vec<String> {
        let witnesses = self.witnesses();
        self.reachable_peers()
            .into_iter()
            .filter(|p| !witnesses.contains(p))
            .collect()
    }

    /// REQ: CLU-002 (ADR-056) — the members that serve: [`Self::members`] without the witnesses.
    /// A cluster-wide call that asks each node for its data, or to act on its own DNS state, and
    /// lists the nodes that didn't (pausing blocking, the cache, drills, a support package, a
    /// simulation), goes over these, so a witness is neither asked nor listed, up or down. What
    /// reports on every member (the Cluster page, the node-down alert) keeps [`Self::members`].
    pub fn serving_members(&self) -> Vec<Member> {
        let witnesses = self.witnesses();
        self.members()
            .into_iter()
            .filter(|m| !witnesses.contains(&m.node_id))
            .collect()
    }

    /// Calls `kind` on `peer` over its stream; fails fast when no stream is open, and after
    /// `timeout` when the peer doesn't answer (CLU-002: a dead node never hangs a read).
    pub async fn call(
        &self,
        peer: &str,
        kind: &str,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        // REQ: CLU-005 (ADR-252) — a vote or a lease renewal goes out on the stream's control
        // channel: it doesn't wait behind the frames of a read's answers.
        let tx = self
            .outbox_lane(peer, is_control_kind(kind))
            .ok_or_else(|| format!("no stream to {peer}"))?;
        let id = self
            .next_rpc
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (done, answer) = tokio::sync::oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, (peer.to_owned(), done));
        let frame = Frame {
            body: Some(Body::RpcRequest(RpcRequest {
                id,
                kind: kind.to_owned(),
                body,
            })),
        };
        let result = async {
            tx.send(frame)
                .await
                .map_err(|_| format!("the stream to {peer} closed"))?;
            answer
                .await
                .map_err(|_| format!("the stream to {peer} closed"))?
        };
        let r = tokio::time::timeout(timeout, result).await;
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        r.unwrap_or_else(|_| Err(format!("{peer} didn't answer within {timeout:?}")))
    }

    /// Calls `kind` on every reachable peer at once: `(peer, answer)` per peer.
    pub async fn call_all(
        &self,
        kind: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Vec<(String, Result<Vec<u8>, String>)> {
        let peers = self.reachable_peers();
        let calls = peers
            .iter()
            .map(|p| self.call(p, kind, body.to_vec(), timeout));
        let answers = futures_join_all(calls).await;
        peers.into_iter().zip(answers).collect()
    }

    /// Answers an RPC from a peer on its stream.
    ///
    /// REQ: CLU-002, CLU-004 (ADR-252) — the room for requests being answered (this stream's and
    /// this node's, in the lane of the request's kind) is taken here, without waiting: a request
    /// that finds none is answered "busy" at once, and no task is started for it. The stream's
    /// room is given back once the answer is on the stream (or has waited [`RPC_ANSWER_WAIT`] for
    /// room there), the node's as soon as the handler is done, so a stream whose peer doesn't read
    /// holds only its own room.
    fn on_rpc(self: &Arc<Self>, peer: &str, req: RpcRequest, stream: &RpcLanes) {
        let lane = RpcLane::of(&req.kind);
        let Some(tx) = self.outbox_lane(peer, lane == RpcLane::Control) else {
            return;
        };
        let (Ok(stream_room), Ok(node_room)) = (
            Arc::clone(stream.lane(lane)).try_acquire_owned(),
            Arc::clone(self.rpc_node.lane(lane)).try_acquire_owned(),
        ) else {
            // REQ: CLU-004, OBS-005 (ADR-252) — counted, and said in the log once a minute.
            self.rpc_refused(lane);
            // Without waiting: on a stream with no room even for this, the peer isn't answered
            // (its call times out).
            let _ = tx.try_send(Frame {
                body: Some(Body::RpcResponse(RpcResponse {
                    id: req.id,
                    error: RPC_BUSY.to_owned(),
                    body: Vec::new(),
                })),
            });
            return;
        };
        let handler = self.rpc_handler.get().map(|h| Arc::clone(&h.0));
        let peer = peer.to_owned();
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let result = if req.kind == LEAVE {
                // The peer's ID comes from its certificate: a member can only remove itself.
                // REQ: CLU-009 (ADR-252) — on a blocking thread: it takes the registry's lock and
                // writes the file, which a runtime worker never waits for. A job that fails or
                // panics is an error answer, and the places below are given back all the same.
                tokio::task::spawn_blocking(move || me.remove_ephemeral(&peer))
                    .await
                    .unwrap_or_else(|e| Err(format!("the leave couldn't be handled: {e}")))
                    .map(|()| Vec::new())
            } else {
                match handler {
                    Some(h) => h(peer, req.kind, req.body).await,
                    None => Err("this node doesn't answer federated reads".into()),
                }
            };
            drop(node_room);
            let (body, error) = match result {
                Ok(b) if b.len() <= MAX_RPC => (b, String::new()),
                Ok(b) => (Vec::new(), format!("answer too large ({} bytes)", b.len())),
                Err(e) => (Vec::new(), e),
            };
            let _ = tokio::time::timeout(
                RPC_ANSWER_WAIT,
                tx.send(Frame {
                    body: Some(Body::RpcResponse(RpcResponse {
                        id: req.id,
                        error,
                        body,
                    })),
                }),
            )
            .await;
            drop(stream_room);
        });
    }

    /// The primary's node ID while a stream to it is open.
    pub fn reachable_primary(&self) -> Option<String> {
        let reachable = self.reachable_peers();
        self.members()
            .into_iter()
            .find(|m| m.primary && reachable.contains(&m.node_id))
            .map(|m| m.node_id)
    }

    /// This node's role and epoch.
    pub fn role(&self) -> (Role, u64) {
        *self.role.borrow()
    }

    /// Role changes (promotion, fencing).
    pub fn role_watch(&self) -> watch::Receiver<(Role, u64)> {
        self.role.subscribe()
    }

    pub fn is_primary(&self) -> bool {
        matches!(self.role().0, Role::Primary | Role::Emergency)
    }

    /// Where to reach the primary or other eligible nodes, best first (ADR-051): the advertise
    /// URLs of the peer that's primary in the highest epoch, then the URLs from joining, then
    /// every eligible node in the registry. This node's own URLs are left out.
    pub fn candidate_urls(&self) -> Vec<String> {
        let own = &self.identity.meta.advertise;
        let mut out: Vec<String> = Vec::new();
        let mut push = |u: &String| {
            if !own.contains(u) && !out.contains(u) {
                out.push(u.clone());
            }
        };
        let mut members = self.members();
        members.sort_by_key(|m| std::cmp::Reverse((m.primary, m.epoch)));
        for m in members.iter().filter(|m| m.primary) {
            m.advertise.iter().for_each(&mut push);
        }
        if !self.is_primary() {
            self.identity.meta.primary_urls.iter().for_each(&mut push);
        }
        for n in self.identity.registry() {
            if n.eligible && n.node_id != self.identity.meta.node_id {
                n.advertise.iter().for_each(&mut push);
            }
        }
        out
    }

    /// REQ: CLU-001 (ADR-051, GitHub issue #4) — where the primary is believed to be: the
    /// advertise URLs of the nodes that said they're primary (highest epoch first), then the URLs
    /// from joining. This node's own URLs are left out, and so are the URLs of nodes known not to
    /// be primary: a joining URL can belong to an old primary that is a replica now, and a node
    /// that moved to it would have to move again.
    ///
    /// REQ: CLU-005 (ADR-205) — only a node that can lead counts as primary ([`can_lead`]), and
    /// the URLs a Hello advertises count here only from such a node, whether it says it is
    /// primary or not.
    pub fn primary_urls(&self) -> Vec<String> {
        let own = &self.identity.meta.advertise;
        let registry = self.identity.registry();
        let me = &self.identity.meta.node_id;
        let mut members = self.members();
        let replicas: Vec<String> = members
            .iter()
            .filter(|m| !m.primary && can_lead(&registry, me, &m.node_id))
            .flat_map(|m| m.advertise.iter().cloned())
            .collect();
        let mut out: Vec<String> = Vec::new();
        let mut push = |u: &String| {
            if !own.contains(u) && !replicas.contains(u) && !out.contains(u) {
                out.push(u.clone());
            }
        };
        members.sort_by_key(|m| std::cmp::Reverse((m.primary, m.epoch)));
        for m in members.iter().filter(|m| m.primary) {
            m.advertise.iter().for_each(&mut push);
        }
        if !self.is_primary() {
            self.identity.meta.primary_urls.iter().for_each(&mut push);
        }
        out
    }

    /// Whether a stream to the node that's primary is open right now.
    pub fn connected_to_primary(&self) -> bool {
        self.members().iter().any(|m| m.primary && m.connected)
    }

    /// [`Self::fetch_urls_for`] with no version's primary to go by.
    #[cfg(test)]
    fn fetch_urls(&self) -> Vec<String> {
        self.fetch_urls_for(None)
    }

    /// REQ: CLU-001 (GitHub issue #43) — the URLs to fetch blobs from, in order. Only the
    /// primary serves them, so this node's own stream is first only while it's to the primary
    /// (it's the URL known to work from here); a stream to another replica is never used. Then
    /// every URL the primary is believed to be at ([`Self::primary_urls`]): its first advertised
    /// URL can be one only some nodes reach (an in-cluster Service name, unknown to a node
    /// outside Kubernetes), so each is tried in turn.
    ///
    /// REQ: CLU-001 (ADR-205) — for the blobs of a verified version whose primary is `named`,
    /// the order is: this node's own stream when it's to that node, that node's URLs from the
    /// version's registry, this node's own stream when it's to another node that said it's
    /// primary, then [`Self::primary_urls`]. The version is signed, so it names the node that
    /// serves its blobs even while this node's member table still says that node is a replica,
    /// or still has another node as the primary (a node elsewhere serves only its own blobs).
    fn fetch_urls_for(&self, named: Option<&NamedPrimary>) -> Vec<String> {
        let own = &self.identity.meta.advertise;
        let link = self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let to_named = named.is_some_and(|n| {
            link.as_ref()
                .is_some_and(|l| l.node.as_deref() == Some(n.node_id.as_str()))
        });
        let link_url = link.map(|l| l.url);
        let mut out: Vec<String> = Vec::new();
        if to_named {
            out.extend(link_url.clone());
        }
        for u in named.iter().flat_map(|n| n.advertise.iter()) {
            if !own.contains(u) && !out.contains(u) {
                out.push(u.clone());
            }
        }
        if !to_named
            && self.main_link_to_primary()
            && let Some(u) = link_url
            && !out.contains(&u)
        {
            out.push(u);
        }
        for u in self.primary_urls() {
            if !out.contains(&u) {
                out.push(u);
            }
        }
        out
    }

    /// A TLS connection to fetch blobs over: the first of [`Self::fetch_urls_for`] that answers
    /// with a certificate of a node not known to be a replica, or of the node `named` (ADR-205).
    async fn connect_for_fetch(
        &self,
        cfg: &Arc<ClientConfig>,
        named: Option<&NamedPrimary>,
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
        let urls = self.fetch_urls_for(named);
        if urls.is_empty() {
            return Err("not connected to the primary".into());
        }
        let mut errors = Vec::new();
        for url in &urls {
            let tls = match tls_connect(url, Arc::clone(cfg)).await {
                Ok(t) => t,
                Err(e) => {
                    errors.push(e);
                    continue;
                }
            };
            let id = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .and_then(peer_node_id);
            // REQ: CLU-001 (ADR-205) — the node the verified version names is its primary, whatever
            // its last Hello here said.
            let replica = id.as_ref().is_some_and(|id| {
                named.is_none_or(|n| &n.node_id != id)
                    && self
                        .members()
                        .iter()
                        .any(|m| &m.node_id == id && !m.primary)
            });
            if replica {
                errors.push(format!("{url}: not the primary"));
                continue;
            }
            return Ok(tls);
        }
        Err(errors.join("; "))
    }

    /// Changes the role (persisted in `cluster.json`) and tells every stream and task.
    pub fn set_role(&self, role: Role, epoch: u64) -> Result<(), String> {
        let _fence = self.fence.lock().unwrap_or_else(PoisonError::into_inner);
        let mut id = self.identity.reload();
        id.save_role(role, epoch)?;
        self.role.send_replace((role, epoch));
        self.set_local(|l| l.epoch = l.epoch.max(epoch));
        Ok(())
    }

    /// How this node's own configuration is managed (`gitops` or `file`), for Hello.
    pub fn set_config_source(&self, s: &str) {
        s.clone_into(
            &mut self
                .config_source
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    pub fn config_source(&self) -> String {
        self.config_source
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether `node` may announce an epoch (ADR-051): a voter, that is an eligible node or a
    /// witness, in the registry. REQ: CLU-005 (T10.7, ADR-143) — a member the registry doesn't
    /// know may not (it used to be taken at its word, for clusters from before registries):
    /// otherwise a resolver pod that left could fence the primary with one frame.
    pub fn may_announce_epoch(&self, node: &str) -> bool {
        self.identity
            .registry()
            .iter()
            .find(|n| n.node_id == node)
            .is_some_and(crate::node::NodeRecord::voter)
    }

    /// REQ: CLU-005 (ADR-205, ADR-143) — whether `node` counts as the primary when its Hello says
    /// it is: only a node that can lead counts as primary, that is a node the registry lists as
    /// eligible and not a witness, as for votes. See [`can_lead`] for a node that has no registry
    /// yet.
    pub fn may_lead(&self, node: &str) -> bool {
        can_lead(&self.identity.registry(), &self.identity.meta.node_id, node)
    }

    /// Fencing (ADR-051): a primary that hears of a higher epoch steps down at once.
    fn observe_epoch(&self, epoch: u64, from: &str) {
        let (role, mine) = self.role();
        if epoch > mine && !self.may_announce_epoch(from) {
            // Hellos and heartbeats aren't signed: a member that can't vote (a resolver pod)
            // could otherwise fence the primary and freeze the cluster with one frame.
            debug!(
                epoch,
                from, "ignoring a newer epoch from a member that can't vote"
            );
            return;
        }
        if epoch > mine {
            if role == Role::Primary {
                warn!(epoch, mine, from, "a newer primary exists: stepping down");
                self.event(
                    "fenced",
                    &self.identity.meta.node_id,
                    format!("epoch {epoch} from {from} is newer than ours ({mine}); now a replica"),
                );
            }
            if let Err(e) = self.set_role(Role::Replica, epoch) {
                warn!("cluster: can't record the newer epoch: {e}");
            }
        }
    }

    /// Records an event (newest last; the oldest are dropped past [`MAX_EVENTS`]).
    pub fn event(&self, kind: &'static str, node: &str, detail: impl Into<String>) {
        let mut ev = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        if ev.len() == MAX_EVENTS {
            ev.pop_front();
        }
        ev.push_back(Event {
            ts_ms: now_ms(),
            kind,
            node: node.to_owned(),
            detail: detail.into(),
        });
    }

    /// Recent events, oldest first.
    pub fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }

    /// The newest configuration version any node reports (this one included).
    ///
    /// REQ: CLU-013 — counting stable versions only: a canary version baking isn't "newest" for
    /// the nodes that wait for it.
    pub fn newest_seq(&self) -> u64 {
        let own = self.own_stable_seq();
        self.members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(Member::stable_seq)
            .fold(own, u64::max)
    }

    /// REQ: CLU-013 — the stable version this node is at.
    pub fn own_stable_seq(&self) -> u64 {
        let l = self.local.lock().unwrap_or_else(PoisonError::into_inner);
        stable_seq(l.applied_seq, l.canary_of)
    }

    /// Since when this node's applied version has been behind the newest known (Unix ms).
    pub fn behind_since(&self) -> Option<u64> {
        let newest = self.newest_seq();
        let own = self.own_stable_seq();
        let mut b = self
            .behind_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if own >= newest {
            *b = None;
        } else if b.is_none() {
            *b = Some(now_ms());
        }
        *b
    }

    /// This node's own reported state.
    pub fn local_state(&self) -> LocalState {
        self.local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replication state.
    pub fn sync_status(&self) -> SyncStatus {
        self.sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records replication state (the primary records what it published).
    pub fn set_sync_status(&self, f: impl FnOnce(&mut SyncStatus)) {
        f(&mut self.sync.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// Publishes a manifest and the blobs it names (primary): every connected peer gets it at
    /// once, and peers that connect later get it first thing. It's the stable head: a canary
    /// head ends.
    pub fn publish(&self, signed: Signed, blobs: HashMap<String, BlobSource>) {
        *self.withheld.lock().unwrap_or_else(PoisonError::into_inner) =
            identities_of(&signed).into_iter().collect();
        *self.served.lock().unwrap_or_else(PoisonError::into_inner) = blobs;
        self.canary.send_replace(None);
        self.published.send_replace(Some(Arc::new(signed)));
    }

    /// REQ: CLU-013 (ADR-116) — publishes `signed` to `peers` only, as the canary head (if
    /// this node is still the primary of `epoch`); every other peer keeps the stable head. The
    /// blobs are served beside the stable head's. Returns whether it was published.
    pub fn publish_canary_as(
        &self,
        epoch: u64,
        signed: Signed,
        peers: std::collections::BTreeSet<String>,
        blobs: HashMap<String, BlobSource>,
    ) -> bool {
        let _fence = self.fence.lock().unwrap_or_else(PoisonError::into_inner);
        let (role, current) = self.role();
        if !matches!(role, Role::Primary | Role::Emergency) || current != epoch {
            return false;
        }
        self.withheld
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(identities_of(&signed));
        self.served
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(blobs);
        self.canary.send_replace(Some(Canary {
            signed: Arc::new(signed),
            peers: Arc::new(peers),
        }));
        true
    }

    /// REQ: CLU-013 — the canary head, if a version is baking.
    pub fn canary(&self) -> Option<Canary> {
        self.canary.borrow().clone()
    }

    /// REQ: CLU-013 — the head `peer` is sent: the canary one when it's among the canary's
    /// peers, else the stable one. Every path that sends a manifest goes through here.
    pub fn head_for(&self, peer: Option<&str>) -> Option<Arc<Signed>> {
        if let (Some(p), Some(c)) = (peer, self.canary.borrow().as_ref())
            && c.peers.contains(p)
        {
            return Some(Arc::clone(&c.signed));
        }
        self.published.borrow().clone()
    }

    /// REQ: CLU-005 (ADR-051) — publishes `signed` only if this node is still the primary (or
    /// emergency primary) in `epoch`, checked under the same lock as role changes: a step-down
    /// either happens first (nothing is published) or after (a version of the old epoch, which
    /// the new primary's newer epoch outranks). Returns whether it was published.
    pub fn publish_as(
        &self,
        epoch: u64,
        signed: Signed,
        blobs: HashMap<String, BlobSource>,
    ) -> bool {
        let _fence = self.fence.lock().unwrap_or_else(PoisonError::into_inner);
        let (role, current) = self.role();
        if !matches!(role, Role::Primary | Role::Emergency) || current != epoch {
            return false;
        }
        self.publish(signed, blobs);
        true
    }

    /// The manifest this node publishes, if any.
    pub fn published(&self) -> Option<Arc<Signed>> {
        self.published.borrow().clone()
    }

    /// Manifests received from peers (latest wins).
    pub fn incoming(&self) -> watch::Receiver<Option<Arc<Signed>>> {
        self.incoming.subscribe()
    }

    /// The primary URL this node's stream is connected to.
    pub fn connected_primary(&self) -> Option<String> {
        self.connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|l| l.url.clone())
    }

    /// REQ: CLU-001 (GitHub issue #43) — whether this node's own stream, the one blobs are
    /// fetched over, is to the primary. A stream the primary opened to this node doesn't count:
    /// the primary dials eligible nodes too, so a replica that fell back to another replica would
    /// otherwise look attached and never move back, and every fetch would go to the replica. If
    /// the stream's server didn't name itself, any open stream to the primary counts (as before).
    pub fn main_link_to_primary(&self) -> bool {
        let node = self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|l| l.node.clone());
        match node {
            None => false,
            Some(Some(id)) => self.members().iter().any(|m| m.primary && m.node_id == id),
            Some(None) => self.connected_to_primary(),
        }
    }

    /// Fetches the blobs in `refs` that `store` lacks from the primary; returns how many were
    /// fetched. Each is checked against its hash before it's stored.
    pub async fn fetch(&self, refs: &[BlobRef], store: &BlobStore) -> Result<usize, String> {
        self.fetch_from(refs, store, None).await
    }

    /// REQ: CLU-001 (ADR-205) — [`Self::fetch`] for a verified version whose primary is `named`:
    /// from that node too ([`Self::fetch_urls_for`]). Integrity doesn't depend on where a blob
    /// comes from: each is checked against the hash the signed version gives it.
    async fn fetch_from(
        &self,
        refs: &[BlobRef],
        store: &BlobStore,
        named: Option<&NamedPrimary>,
    ) -> Result<usize, String> {
        let mut missing: Vec<BlobRef> = refs.iter().filter(|b| !store.has(b)).cloned().collect();
        missing.sort_by(|a, b| a.hash.cmp(&b.hash));
        missing.dedup_by(|a, b| a.hash == b.hash);
        if missing.is_empty() {
            return Ok(0);
        }
        // The current certificate and trusted CAs: they change with renewals and CA rotations.
        let tls = self
            .connect_for_fetch(&client_config(&self.identity.reload())?, named)
            .await?;
        let (send, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .map_err(|e| e.to_string())?;
        let conn = tokio::spawn(conn);
        let n = missing.len();
        let mut set = tokio::task::JoinSet::new();
        let mut queue = missing.into_iter();
        let mut result = Ok(n);
        loop {
            while set.len() < FETCH_PARALLEL {
                let Some(b) = queue.next() else { break };
                let (mut send, store) = (send.clone(), store.clone());
                set.spawn(async move {
                    let r = send
                        .send_request(
                            Request::get(format!(
                                "https://{CLUSTER_NAME}/cluster/v1/blob/{}",
                                b.hash
                            ))
                            .body(Full::new(Bytes::new()))
                            .map_err(|e| e.to_string())?,
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if !r.status().is_success() {
                        return Err(format!("blob {}: {}", b.name, r.status()));
                    }
                    let bytes = Limited::new(r.into_body(), MAX_BLOB)
                        .collect()
                        .await
                        .map_err(|e| format!("blob {}: {e}", b.name))?
                        .to_bytes();
                    tokio::task::spawn_blocking(move || store.put(&b, &bytes))
                        .await
                        .map_err(|e| e.to_string())?
                });
            }
            match set.join_next().await {
                None => break,
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(e))) => result = Err(e),
                Some(Err(e)) => result = Err(e.to_string()),
            }
        }
        conn.abort();
        result
    }

    /// Peers, by node ID.
    pub fn members(&self) -> Vec<Member> {
        self.members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// A peer's recent host samples, oldest first (T6.11).
    pub fn host_history(&self, node_id: &str) -> Vec<crate::wire::HostStats> {
        self.host_history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(node_id)
            .map(|(_, h)| h.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// REQ: CLU-009 (ADR-252) — drops a node's host samples: it left, was removed or was
    /// forgotten.
    fn forget_host(&self, node_id: &str) {
        self.host_history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(node_id);
    }

    /// Updates what this node reports (qps from telemetry, applied version from replication).
    pub fn set_local(&self, f: impl FnOnce(&mut LocalState)) {
        let mut l = self.local.lock().unwrap_or_else(PoisonError::into_inner);
        let before = (l.epoch, l.applied_seq);
        f(&mut l);
        if (l.epoch, l.applied_seq) != before {
            self.local_changed.send_modify(|n| *n += 1);
        }
    }

    /// Appends a peer's host sample to its history, once per sample (heartbeats repeat it).
    fn record_host(&self, node_id: &str, h: &crate::wire::HostStats) {
        let mut all = self
            .host_history
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if all
            .get(node_id)
            .is_some_and(|(_, q)| q.back().is_some_and(|last| last.ts_ms == h.ts_ms))
        {
            return;
        }
        // REQ: CLU-009 (ADR-252) — room for a node not kept yet: the one heard from longest ago
        // gives up its samples.
        if all.len() >= HOST_HISTORY_NODES
            && !all.contains_key(node_id)
            && let Some(stalest) = all
                .iter()
                .min_by_key(|(_, (heard, _))| *heard)
                .map(|(k, _)| k.clone())
        {
            all.remove(&stalest);
        }
        let (heard, q) = all.entry(node_id.to_owned()).or_default();
        *heard = now_ms();
        if q.len() == HOST_HISTORY {
            q.pop_front();
        }
        q.push_back(h.clone());
    }

    fn hello(&self) -> Frame {
        let m = &self.identity.meta;
        let l = self
            .local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Frame {
            body: Some(Body::Hello(Hello {
                source_commit: l.source_commit.clone(),
                protocol: PROTOCOL,
                cluster_id: m.cluster_id.clone(),
                node_id: m.node_id.clone(),
                version: self.version.clone(),
                site: m.site.clone(),
                eligible: m.eligible,
                advertise: m.advertise.clone(),
                epoch: l.epoch.max(self.role().1),
                applied_seq: l.applied_seq,
                primary: self.is_primary(),
                config_source: self.config_source(),
            })),
        }
    }

    fn heartbeat(&self, echo: &EchoSlot) -> Frame {
        let l = self
            .local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (echo_ms, echo_delay_ms) = echo
            .echo
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or((0, 0), |(ts, at)| {
                (
                    ts,
                    u32::try_from(at.elapsed().as_millis()).unwrap_or(u32::MAX),
                )
            });
        // T5.4c — what this node trusts, and who issued its certificate.
        let id = self.identity.reload();
        let trust_fp = crate::pki::trust_fp(&id.ca_pem);
        let issuer_fp = crate::pki::issuer_fp(&id.cert_pem, &id.ca_pem).unwrap_or_default();
        Frame {
            body: Some(Body::Heartbeat(Heartbeat {
                source_commit: l.source_commit.clone(),
                trust_fp,
                issuer_fp,
                ts_ms: now_ms(),
                epoch: l.epoch.max(self.role().1),
                applied_seq: l.applied_seq,
                qps: l.qps,
                queries_last_minute: Some(l.queries_last_minute),
                echo_ms,
                echo_delay_ms,
                ready: l.ready,
                servfail_permille: l.servfail_permille,
                p90_us: l.p90_us,
                uptime_s: l.uptime_s,
                host: l.host.clone().map(Box::new),
                kube_node: l.kube_node.clone(),
                pod: l.pod.clone(),
                started_ms: l.started_ms,
                cache_entries: l.cache_entries,
                cache_hit_permille: l.cache_hit_permille,
                maintenance_until_ms: l.maintenance.as_ref().map_or(0, |w| w.until_ms),
                maintenance_since_ms: l.maintenance.as_ref().map_or(0, |w| w.since_ms),
                maintenance_reason: l
                    .maintenance
                    .as_ref()
                    .map(|w| w.reason.clone())
                    .unwrap_or_default(),
                maintenance_by: l
                    .maintenance
                    .as_ref()
                    .map(|w| w.by.clone())
                    .unwrap_or_default(),
                rollouts: true,
                sync_error: self
                    .sync
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .error
                    .clone()
                    .unwrap_or_default(),
                probe_failing: l.probe_failing,
                canary_of: l.canary_of,
                drills: true,
                drill_id: l.drill.as_ref().map(|d| d.id.clone()).unwrap_or_default(),
                drill_since_ms: l.drill.as_ref().map_or(0, |d| d.since_ms),
                drill_until_ms: l.drill.as_ref().map_or(0, |d| d.until_ms),
            })),
        }
    }

    #[allow(clippy::too_many_lines)] // one match over the frame types
    /// Applies a frame from `peer` (whose ID the TLS certificate proved, when known).
    fn on_frame(
        self: &Arc<Self>,
        peer: &mut Option<String>,
        f: Frame,
        via: &'static str,
        echo: &EchoSlot,
    ) -> Result<(), String> {
        // REQ: CLU-001 (ADR-155, GitHub issue #5) — a removed node's certificate is still valid
        // until it expires: its streams end here, at the first frame after the removal.
        if peer.as_deref().is_some_and(|p| self.is_removed(p)) {
            return Err("this node was removed from the cluster".into());
        }
        // REQ: CLU-005 (ADR-205) — whether a Hello's sender can lead, read before `members` is
        // locked (the registry is a file).
        let leads =
            matches!(&f.body, Some(Body::Hello(h)) if h.primary && self.may_lead(&h.node_id));
        let mut members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
        match f.body {
            Some(Body::Hello(h)) => {
                // REQ: CLU-010 — N and N-1 interoperate.
                if !crate::wire::protocol_compatible(h.protocol) {
                    return Err(format!(
                        "peer speaks protocol {}, we speak {PROTOCOL}: more than one version apart (upgrade it)",
                        h.protocol
                    ));
                }
                if h.cluster_id != self.identity.meta.cluster_id {
                    return Err("peer is in another cluster".into());
                }
                if self.is_removed(&h.node_id) {
                    return Err("this node was removed from the cluster".into());
                }
                if let Some(p) = peer.as_ref()
                    && *p != h.node_id
                {
                    return Err("peer's Hello doesn't match its certificate".into());
                }
                *peer = Some(h.node_id.clone());
                let detail = format!("{} at site {}, version {}", via, h.site, h.version);
                let prev = members.get(&h.node_id).cloned();
                // REQ: CLU-001 (ADR-205) — a second Hello on the same stream refreshes what the
                // first said (role, epoch, URLs, eligibility): the stream keeps the time it came
                // up, and it isn't another connection.
                let refresh = echo.hello_read.swap(true, Ordering::AcqRel) && prev.is_some();
                // REQ: CLU-005 (ADR-205, ADR-143) — only a node that can lead counts as primary.
                if h.primary && !leads {
                    debug!(
                        from = %h.node_id,
                        "cluster: a Hello says primary from a member that can't lead; it counts as a replica"
                    );
                }
                let connected_ms = prev
                    .as_ref()
                    .filter(|_| refresh)
                    .map_or_else(now_ms, |p| p.connected_ms);
                members.insert(
                    h.node_id.clone(),
                    Member {
                        node_id: h.node_id.clone(),
                        site: h.site,
                        version: h.version,
                        advertise: h.advertise,
                        eligible: h.eligible,
                        primary: h.primary && leads,
                        last_seen_ms: now_ms(),
                        epoch: h.epoch,
                        applied_seq: h.applied_seq,
                        qps: prev.as_ref().map_or(0, |p| p.qps),
                        queries_last_minute: prev.as_ref().map_or(0, |p| p.queries_last_minute),
                        via,
                        connected: true,
                        connected_ms,
                        rtt_ms: prev.as_ref().and_then(|p| p.rtt_ms),
                        ready: prev.as_ref().is_some_and(|p| p.ready),
                        servfail_permille: prev.as_ref().map_or(0, |p| p.servfail_permille),
                        p90_us: prev.as_ref().map_or(0, |p| p.p90_us),
                        uptime_s: prev.as_ref().map_or(0, |p| p.uptime_s),
                        behind_since_ms: prev.as_ref().and_then(|p| p.behind_since_ms),
                        config_source: h.config_source,
                        protocol: h.protocol,
                        source_commit: h.source_commit,
                        trust_fp: prev
                            .as_ref()
                            .map(|p| p.trust_fp.clone())
                            .unwrap_or_default(),
                        issuer_fp: prev
                            .as_ref()
                            .map(|p| p.issuer_fp.clone())
                            .unwrap_or_default(),
                        host: prev.as_ref().and_then(|p| p.host.clone()),
                        clock_offset_ms: prev.as_ref().and_then(|p| p.clock_offset_ms),
                        kube_node: prev
                            .as_ref()
                            .map(|p| p.kube_node.clone())
                            .unwrap_or_default(),
                        pod: prev.as_ref().map(|p| p.pod.clone()).unwrap_or_default(),
                        started_ms: prev.as_ref().map_or(0, |p| p.started_ms),
                        restarts: prev.as_ref().map_or(0, |p| p.restarts),
                        cache_entries: prev.as_ref().and_then(|p| p.cache_entries),
                        cache_hit_permille: prev.as_ref().and_then(|p| p.cache_hit_permille),
                        maintenance: prev.as_ref().and_then(|p| p.maintenance.clone()),
                        rollouts: prev.as_ref().is_some_and(|p| p.rollouts),
                        sync_error: prev
                            .as_ref()
                            .map(|p| p.sync_error.clone())
                            .unwrap_or_default(),
                        probe_failing: prev.as_ref().is_some_and(|p| p.probe_failing),
                        canary_of: prev.as_ref().map_or(0, |p| p.canary_of),
                        drills: prev.as_ref().is_some_and(|p| p.drills),
                        drill: prev.as_ref().and_then(|p| p.drill.clone()),
                    },
                );
                drop(members);
                if refresh {
                    debug!(
                        peer = %h.node_id,
                        primary = h.primary && leads,
                        epoch = h.epoch,
                        "cluster: a peer announced its role again"
                    );
                } else {
                    self.event("connected", &h.node_id, detail);
                }
                // REQ: CLU-001 (ADR-205) — the first Hello of this node's own link (a stream this
                // node dialed as its main link, so never one the peer dialed): what the look for
                // the primary waits for ([`primary_is_back`]). It is stored in the member table
                // above, so a look that follows reads the flag.
                if !refresh && echo.main.load(Ordering::Acquire) {
                    self.main_hello.send_modify(|n| *n = n.wrapping_add(1));
                }
                self.observe_epoch(h.epoch, &h.node_id);
                // ADR-051 — the primary keeps the registry current: nodes that joined before it
                // existed, or whose URLs changed, are recorded from their (authenticated) Hello.
                if self.is_primary() {
                    self.record_member(&h.node_id);
                }
                return Ok(());
            }
            Some(Body::Heartbeat(mut hb)) => {
                let id = peer.as_ref().ok_or("heartbeat before Hello")?;
                *echo.echo.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some((hb.ts_ms, tokio::time::Instant::now()));
                let now = now_ms();
                let own = {
                    let l = self.local.lock().unwrap_or_else(PoisonError::into_inner);
                    stable_seq(l.applied_seq, l.canary_of)
                };
                let newest = members
                    .values()
                    .map(Member::stable_seq)
                    .fold(own, u64::max)
                    .max(stable_seq(hb.applied_seq, hb.canary_of));
                let mut restarted = false;
                let mut maintenance_changed = None;
                if let Some(m) = members.get_mut(id) {
                    // REQ: OPS-010 — its maintenance window (an older node sends none).
                    let window = (hb.maintenance_until_ms > 0).then(|| MaintenanceWindow {
                        until_ms: hb.maintenance_until_ms,
                        since_ms: hb.maintenance_since_ms,
                        reason: std::mem::take(&mut hb.maintenance_reason),
                        by: std::mem::take(&mut hb.maintenance_by),
                    });
                    if window.as_ref().map(|w| w.until_ms)
                        != m.maintenance.as_ref().map(|w| w.until_ms)
                        && (window.is_some() || m.in_maintenance(now).is_some())
                    {
                        maintenance_changed = Some(window.as_ref().map_or_else(
                            || "back in service".to_owned(),
                            |w| {
                                format!(
                                    "for {} min ({}), by {}",
                                    w.until_ms.saturating_sub(w.since_ms).div_ceil(60_000),
                                    w.reason,
                                    w.by
                                )
                            },
                        ));
                    }
                    m.maintenance = window;
                    // REQ: CLU-014 — whether it drills, and the drill it runs (older: none).
                    m.drills = hb.drills;
                    m.drill = (!hb.drill_id.is_empty()).then(|| DrillMark {
                        id: std::mem::take(&mut hb.drill_id),
                        since_ms: hb.drill_since_ms,
                        until_ms: hb.drill_until_ms,
                    });
                    m.rollouts = hb.rollouts;
                    m.sync_error = std::mem::take(&mut hb.sync_error);
                    m.probe_failing = hb.probe_failing;
                    m.canary_of = hb.canary_of;
                    m.last_seen_ms = now;
                    if !hb.trust_fp.is_empty() {
                        m.trust_fp.clone_from(&hb.trust_fp);
                        m.issuer_fp.clone_from(&hb.issuer_fp);
                    }
                    m.epoch = hb.epoch;
                    m.applied_seq = hb.applied_seq;
                    m.qps = hb.qps;
                    m.queries_last_minute = hb
                        .queries_last_minute
                        .unwrap_or_else(|| hb.qps.saturating_mul(60));
                    m.ready = hb.ready;
                    m.servfail_permille = hb.servfail_permille;
                    m.p90_us = hb.p90_us;
                    m.uptime_s = hb.uptime_s;
                    m.source_commit = hb.source_commit;
                    // T6.14 — a new start time on a node we already knew: it restarted.
                    if m.started_ms != 0 && hb.started_ms != 0 && hb.started_ms != m.started_ms {
                        m.restarts = m.restarts.saturating_add(1);
                        restarted = true;
                    }
                    if hb.started_ms != 0 {
                        m.started_ms = hb.started_ms;
                    }
                    m.kube_node = hb.kube_node;
                    m.pod = hb.pod;
                    m.cache_entries = hb.cache_entries;
                    m.cache_hit_permille = hb.cache_hit_permille;
                    if hb.echo_ms > 0 {
                        let rtt = now
                            .saturating_sub(hb.echo_ms)
                            .saturating_sub(u64::from(hb.echo_delay_ms));
                        m.rtt_ms = Some(u32::try_from(rtt).unwrap_or(u32::MAX));
                        // T6.11 — its clock was at ts_ms about half a round trip ago.
                        let theirs = i128::from(hb.ts_ms) + i128::from(rtt / 2);
                        m.clock_offset_ms = i64::try_from(theirs - i128::from(now)).ok();
                    }
                    if let Some(h) = hb.host {
                        self.record_host(id, &h);
                        m.host = Some(*h);
                    }
                    if m.stable_seq() >= newest {
                        m.behind_since_ms = None;
                    } else if m.behind_since_ms.is_none() {
                        m.behind_since_ms = Some(now);
                    }
                }
                let id = id.clone();
                drop(members);
                if restarted {
                    self.event("restarted", &id, "its process started again");
                }
                if let Some(detail) = maintenance_changed {
                    let kind = if detail == "back in service" {
                        "maintenance_ended"
                    } else {
                        "maintenance"
                    };
                    self.event(kind, &id, detail);
                }
                self.observe_epoch(hb.epoch, &id);
                return Ok(());
            }
            Some(Body::RpcRequest(r)) => {
                let id = peer.as_ref().ok_or("request before Hello")?.clone();
                drop(members);
                self.on_rpc(&id, r, &echo.rpc);
                return Ok(());
            }
            Some(Body::RpcResponse(r)) => {
                drop(members);
                // REQ: CLU-002 (T10.7) — an answer counts only on the stream of the peer that
                // was asked: another member can't answer (or fail) a call made to someone else,
                // such as a vote request or a federated read.
                let done = {
                    let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
                    let ours = pending
                        .get(&r.id)
                        .is_some_and(|(to, _)| peer.as_deref() == Some(to.as_str()));
                    if ours { pending.remove(&r.id) } else { None }
                };
                if let Some((_, done)) = done {
                    let _ = done.send(if r.error.is_empty() {
                        Ok(r.body)
                    } else {
                        Err(r.error)
                    });
                }
                return Ok(());
            }
            Some(Body::KeyShare(k)) => {
                let id = peer.as_ref().ok_or("key before Hello")?;
                let from_primary = members
                    .get(id)
                    .is_some_and(|m| m.primary && m.epoch >= self.role().1);
                drop(members);
                if !from_primary {
                    // Refused, but the stream stays up: an old primary that comes back sends
                    // its key before it learns the newer epoch. Ending the read side here left
                    // its writer on a stream nobody read, and its RPC answers were lost
                    // (found by the T13.4 failover e2e).
                    warn!(from = %id, "cluster: ignoring a cluster key from a node that isn't the primary");
                    return Ok(());
                }
                if !k.next_ca_key_pem.is_empty()
                    && let Err(e) = self.identity.store_ca_key(&k.next_ca_key_pem)
                {
                    warn!("cluster: the next CA key was refused: {e}");
                }
                match self.identity.store_ca_key(&k.ca_key_pem) {
                    Ok(true) => {
                        info!(from = %id, "received the cluster signing key (this node can now be promoted)");
                        self.event(
                            "key_received",
                            &self.identity.meta.node_id,
                            format!("from {id}"),
                        );
                    }
                    Ok(false) => {}
                    Err(e) => return Err(format!("cluster key refused: {e}")),
                }
                return Ok(());
            }
            Some(Body::Manifest(m)) => {
                peer.as_ref().ok_or("manifest before Hello")?;
                self.incoming.send_replace(Some(Arc::new(Signed {
                    json: m.json,
                    sig: m.sig,
                })));
            }
            None => {}
        }
        Ok(())
    }
}

/// A body the cluster port reads: hyper's, or, on a connection without a member certificate, the
/// one that tells the connection when it has come in whole (`net_port.rs`).
trait FrameBody:
    hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Unpin + 'static
{
}

impl<T> FrameBody for T where
    T: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Unpin + 'static
{
}

/// Reads frames from `body` into `cluster` until it ends, or until `switch` (when given) is
/// notified; either way the peer is marked disconnected.
async fn read_frames(
    cluster: &Arc<Cluster>,
    body: impl FrameBody,
    mut peer: Option<String>,
    via: &'static str,
    echo: &EchoSlot,
    switch: Option<&Notify>,
    stream_id: u64,
) -> Result<(), String> {
    // REQ: CLU-001, CLU-008 (ADR-173) — a stream the caller ends (a replica moving back to the
    // primary) is marked disconnected too: ending it from outside used to skip the clean-up
    // below, and the replica it had been on stayed connected (and listed, down) for good.
    let result = match switch {
        Some(s) => tokio::select! {
            r = read_loop(cluster, body, &mut peer, via, echo) => r,
            () = s.notified() => Ok(()),
        },
        None => read_loop(cluster, body, &mut peer, via, echo).await,
    };
    // Remove only this stream's sender from the outbox (plus any closed ones), keeping any other
    // live stream for the same peer intact (REQ: CLU-001, GitHub issue #175).
    cluster.unregister_outbox(stream_id);
    if let Some(id) = &peer
        && !cluster.has_open_stream(id)
    {
        let mut members = cluster
            .members
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(m) = members.get_mut(id) {
            m.connected = false;
        }
        drop(members);
        let why = result
            .as_ref()
            .err()
            .map_or("stream closed".to_owned(), Clone::clone);
        cluster.event("disconnected", id, why);
    }
    result
}

async fn read_loop(
    cluster: &Arc<Cluster>,
    mut body: impl FrameBody,
    peer: &mut Option<String>,
    via: &'static str,
    echo: &EchoSlot,
) -> Result<(), String> {
    let mut buf = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| e.to_string())?;
        if let Ok(data) = frame.into_data() {
            buf.extend_from_slice(&data);
            for f in wire::decode_all(&mut buf)? {
                cluster.on_frame(peer, f, via, echo)?;
            }
        }
    }
    Ok(())
}

/// Sends our Hello, then heartbeats, until the receiver goes away. REQ: CLU-001 (ADR-205) — and
/// the Hello again whenever this node's role or epoch changes: a stream stays open through an
/// election, and a peer learns who is primary from Hellos only.
async fn write_frames(
    cluster: Arc<Cluster>,
    mut tx: http_body_util::channel::Sender<Bytes>,
    echo: EchoSlot,
    peer: Option<String>,
    stream_id: u64,
) {
    // Watched before the first Hello is made, so a change in between is announced too.
    let mut roles = cluster.role_watch();
    let mut announced = *roles.borrow_and_update();
    if tx
        .send_data(Bytes::from(wire::encode(&cluster.hello())))
        .await
        .is_err()
    {
        return;
    }
    let mut manifests = cluster.published.subscribe();
    // REQ: CLU-013 — the canary head reaches only its peers (`head_for`).
    let mut canaries = cluster.canary.subscribe();
    let mut changed = cluster.local_changed.subscribe();
    // RPC frames for this peer go out on this stream (CLU-002, GitHub issue #175).
    // Remove only this stream's sender if the writer exits before the reader notices.
    let _unregister = UnregisterOnDrop(Arc::clone(&cluster), stream_id);
    let (out_tx, mut outbox) = tokio::sync::mpsc::channel::<Frame>(64);
    // REQ: CLU-002, CLU-005 (ADR-252) — a second channel for the election's frames. The select
    // below is `biased` and looks at it first, so its frame is the next one written (after the one
    // being written), whatever the first channel holds. It holds few frames (the stream's 16
    // upkeep requests at once and this node's own asks, 32 in all), so the first channel and the
    // heartbeat go on whenever it is empty.
    let (control_tx, mut control) = tokio::sync::mpsc::channel::<Frame>(RPC_CONTROL_OUTBOX);
    if let Some(p) = &peer {
        cluster.register_outbox(p, stream_id, out_tx, Some(control_tx));
    }
    let mut tick = tokio::time::interval(HEARTBEAT);
    tick.tick().await;
    // A heartbeat right away, so the peer can echo it and both sides know the round-trip
    // time within one exchange.
    if tx
        .send_data(Bytes::from(wire::encode(&cluster.heartbeat(&echo))))
        .await
        .is_err()
    {
        return;
    }
    // ADR-051 — the primary shares the signing key with eligible peers (by certified ID),
    // as soon as the registry lists them (checked again on every heartbeat), and again whenever
    // the share changes (a CA rotation adds the next key, T5.4c).
    let mut key_shared: Option<Vec<u8>> = None;
    // The current manifest first (a peer that just connected), then whatever happens next:
    // the head for this peer, sent again only when it changes.
    manifests.borrow_and_update();
    canaries.borrow_and_update();
    let mut pending = cluster.head_for(peer.as_deref());
    let mut sent: Option<Arc<Signed>> = None;
    loop {
        if let Some(frame) = peer.as_deref().and_then(|p| cluster.key_share_for(p)) {
            let bytes = wire::encode(&frame);
            if key_shared.as_deref() != Some(bytes.as_slice()) {
                if tx.send_data(Bytes::from(bytes.clone())).await.is_err() {
                    return;
                }
                key_shared = Some(bytes);
            }
        }
        let frame = if let Some(m) = pending.take() {
            if sent.as_ref().is_some_and(|s| Arc::ptr_eq(s, &m)) {
                continue;
            }
            let f = manifest_frame(&m);
            sent = Some(m);
            f
        } else {
            tokio::select! {
                biased;
                // The heartbeat is polled first: it is ready once an interval, so it cannot hold
                // the control channel back, and a peer that keeps the upkeep lane busy cannot
                // delay this node's heartbeat to it.
                _ = tick.tick() => cluster.heartbeat(&echo),
                Some(f) = control.recv() => f,
                r = changed.changed() => {
                    if r.is_err() { return; }
                    cluster.heartbeat(&echo)
                }
                r = manifests.changed() => {
                    if r.is_err() { return; }
                    manifests.borrow_and_update();
                    pending = cluster.head_for(peer.as_deref());
                    continue;
                }
                r = canaries.changed() => {
                    if r.is_err() { return; }
                    canaries.borrow_and_update();
                    pending = cluster.head_for(peer.as_deref());
                    continue;
                }
                // REQ: CLU-001 (ADR-205) — elected, fenced, or a new epoch: say so on this stream.
                r = roles.changed() => {
                    if r.is_err() { return; }
                    let now = *roles.borrow_and_update();
                    if now == announced { continue; }
                    announced = now;
                    cluster.hello()
                }
                Some(f) = outbox.recv() => f,
            }
        };
        if tx
            .send_data(Bytes::from(wire::encode(&frame)))
            .await
            .is_err()
        {
            return;
        }
    }
}

fn manifest_frame(m: &Signed) -> Frame {
    Frame {
        body: Some(Body::Manifest(ManifestMsg {
            json: m.json.clone(),
            sig: m.sig.clone(),
        })),
    }
}

type HttpBody = http_body_util::Either<Full<Bytes>, Channel<Bytes>>;

fn reply(status: StatusCode, text: String) -> Response<HttpBody> {
    let mut r = Response::new(http_body_util::Either::Left(Full::new(Bytes::from(text))));
    *r.status_mut() = status;
    r
}

/// `POST /cluster/v1/ca` (CLU-009): the CA, with proof this node knows the bootstrap secret.
async fn serve_ca(cluster: &Cluster, req: Request<impl FrameBody>) -> Response<HttpBody> {
    let (Some(secret), true) = (cluster.bootstrap_secret(), cluster.identity.holds_ca()) else {
        return reply(StatusCode::NOT_FOUND, "no bootstrap secret here".into());
    };
    let Ok(body) = Limited::new(req.into_body(), 1024).collect().await else {
        return reply(StatusCode::PAYLOAD_TOO_LARGE, "request too large".into());
    };
    let nonce = String::from_utf8_lossy(&body.to_bytes()).into_owned();
    // REQ: CLU-009 — the CA alone, as `ca.crt` holds it now (a CA rotation changes it), not this
    // node's whole identity. The secret above is still read at every call, so a rotated
    // Kubernetes Secret applies without a restart.
    let ca_pem = cluster.identity.ca_pem_now();
    let Ok(fp) = crate::pki::fingerprint(&ca_pem) else {
        return reply(StatusCode::INTERNAL_SERVER_ERROR, "CA unreadable".into());
    };
    let r = BootstrapCa {
        cluster_id: cluster.identity.meta.cluster_id.clone(),
        cluster_name: cluster.identity.meta.cluster_name.clone(),
        proof: bootstrap_proof(&secret, &nonce, &crate::pki::hex(&fp)),
        ca_pem,
    };
    reply(
        StatusCode::OK,
        serde_json::to_string(&r).unwrap_or_default(),
    )
}

/// `POST /cluster/v1/join` (CLU-009): a node joins with a join token or the bootstrap secret and
/// gets its certificate.
///
/// REQ: CLU-009 (T10.7) — a join is checked before it counts toward the joins accepted per
/// minute. The secret comes first ([`Identity::join_grant`], which doesn't read the CA key): a
/// join it refuses gets `403` and takes none of the minute's [`MAX_JOINS_PER_MINUTE`] places.
/// Only a join with an accepted secret takes one ([`Cluster::admit_join`], `429` past the limit),
/// and only then is its certificate issued ([`Identity::issue_join`]).
async fn serve_join(cluster: &Cluster, req: Request<impl FrameBody>) -> Response<HttpBody> {
    if !cluster.identity.holds_ca() {
        return reply(
            StatusCode::FORBIDDEN,
            "this node can't issue certificates; join through the primary".into(),
        );
    }
    let Ok(body) = Limited::new(req.into_body(), 64 * 1024).collect().await else {
        cluster.join_refused(JoinRefusal::Request, "request too large");
        return reply(StatusCode::PAYLOAD_TOO_LARGE, "request too large".into());
    };
    let Ok(jr) = serde_json::from_slice::<JoinRequest>(&body.to_bytes()) else {
        cluster.join_refused(JoinRefusal::Request, "bad join request");
        return reply(StatusCode::BAD_REQUEST, "bad join request".into());
    };
    let grant = match cluster
        .identity
        .join_grant(&jr, cluster.bootstrap_secret().as_deref())
    {
        Ok(grant) => grant,
        Err(e) => {
            cluster.join_refused(JoinRefusal::Secret, &e);
            return reply(StatusCode::FORBIDDEN, e);
        }
    };
    if !cluster.admit_join(now_ms()) {
        cluster.join_refused(JoinRefusal::Limit, "");
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "too many nodes are joining; try again in a minute".into(),
        );
    }
    // REQ: CLU-001, CLU-009 (T5.4c) — issued by the identity as it is on disk now, as a renewal is
    // (`renew::answer`): after a CA rotation's switch the new CA signs (its key is `ca.key`, it
    // comes first in `ca.crt`), and the answer carries the bundle as `ca.crt` holds it now.
    match cluster.identity.reload().issue_join(&jr, grant) {
        Ok(resp) => {
            info!(node = %resp.node_id, site = %jr.site, "a node joined the cluster");
            cluster.event(
                "joined",
                &resp.node_id,
                format!("site {}, version {}", jr.site, jr.version),
            );
            reply(
                StatusCode::OK,
                serde_json::to_string(&resp).unwrap_or_default(),
            )
        }
        Err(e) => {
            cluster.join_refused(JoinRefusal::Request, &e);
            reply(StatusCode::FORBIDDEN, e)
        }
    }
}

async fn handle(
    cluster: Arc<Cluster>,
    peer: Option<String>,
    req: Request<impl FrameBody>,
) -> Response<HttpBody> {
    match (req.method(), req.uri().path()) {
        (&Method::POST, "/cluster/v1/join") => serve_join(&cluster, req).await,
        // REQ: CLU-009 — a node joining with the bootstrap secret asks for the CA first, and
        // trusts it only if this node proves it knows the secret too.
        (&Method::POST, "/cluster/v1/ca") => serve_ca(&cluster, req).await,
        (&Method::POST, "/cluster/v1/stream") => {
            let Some(id) = peer else {
                return reply(
                    StatusCode::UNAUTHORIZED,
                    "a cluster certificate is required".into(),
                );
            };
            // REQ: CLU-001 (ADR-155) — a removed node's certificate is still valid, but it is
            // told why it's refused.
            if cluster.is_removed(&id) {
                return reply(
                    StatusCode::FORBIDDEN,
                    "this node was removed from the cluster".into(),
                );
            }
            let (tx, body) = Channel::<Bytes>::new(16);
            let c = Arc::clone(&cluster);
            let echo = EchoSlot::default();
            let stream_id = cluster.next_stream_id();
            let writer = tokio::spawn(write_frames(
                Arc::clone(&cluster),
                tx,
                Arc::clone(&echo),
                Some(id.clone()),
                stream_id,
            ));
            tokio::spawn(async move {
                if let Err(e) = read_frames(
                    &c,
                    req.into_body(),
                    Some(id.clone()),
                    "inbound",
                    &echo,
                    None,
                    stream_id,
                )
                .await
                {
                    debug!(peer = %id, "cluster stream ended: {e}");
                }
                writer.abort();
            });
            Response::new(http_body_util::Either::Right(body))
        }
        (&Method::GET, path) if path.starts_with("/cluster/v1/blob/") => {
            serve_blob(
                &cluster,
                peer.as_deref(),
                &path["/cluster/v1/blob/".len()..],
            )
            .await
        }
        _ => reply(StatusCode::NOT_FOUND, "not found".into()),
    }
}

/// Serves blob `hash` to `peer` (a cluster certificate's node ID).
async fn serve_blob(cluster: &Cluster, peer: Option<&str>, hash: &str) -> Response<HttpBody> {
    let Some(who) = peer else {
        return reply(
            StatusCode::UNAUTHORIZED,
            "a cluster certificate is required".into(),
        );
    };
    // REQ: CLU-001 (ADR-155) — a removed node gets nothing, though its certificate is valid.
    if cluster.is_removed(who) {
        return reply(
            StatusCode::FORBIDDEN,
            "this node was removed from the cluster".into(),
        );
    }
    // REQ: CLU-003 (T10.7, ADR-143) — users and tokens go only to members the registry
    // lists as permanent: not to resolver pods, nor to a peer it doesn't know.
    let withheld = cluster
        .withheld
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(hash);
    if withheld
        && !cluster
            .identity
            .registry()
            .iter()
            .any(|n| Some(n.node_id.as_str()) == peer && !n.ephemeral)
    {
        return reply(
            StatusCode::FORBIDDEN,
            "users and tokens aren't sent to ephemeral members".into(),
        );
    }
    let source = cluster
        .served
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(hash)
        .cloned();
    let bytes = match source {
        None => return reply(StatusCode::NOT_FOUND, "no such blob".into()),
        Some(BlobSource::Bytes(b)) => b,
        Some(BlobSource::File(p)) => match tokio::fs::read(&p).await {
            Ok(b) => Bytes::from(b),
            Err(e) => return reply(StatusCode::GONE, format!("blob unavailable: {e}")),
        },
    };
    Response::new(http_body_util::Either::Left(Full::new(bytes)))
}

/// The identities blob a manifest names (its hash), read from the primary's own signed bytes.
fn identities_of(signed: &Signed) -> Option<String> {
    serde_json::from_slice::<ClusterManifest>(&signed.json)
        .ok()?
        .identities
        .map(|b| b.hash)
}

/// Serves the cluster port until `stop` changes, with the production [`Limits`].
pub async fn serve(
    cluster: Arc<Cluster>,
    addr: SocketAddr,
    stop: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with_limits(cluster, addr, stop, Limits::default()).await
}

/// REQ: CLU-001, CLU-004 — serves the cluster port until `stop` changes. Each connection is
/// served by `net_port.rs`: its TLS handshake within `limits`, then as a member connection or as
/// one without a member certificate, with that kind's limits. Before anything is read from it, a
/// new connection takes a place in the port's TLS pool (`admission.rs`), closing an older one when
/// the pool is full.
pub async fn serve_with_limits(
    cluster: Arc<Cluster>,
    addr: SocketAddr,
    mut stop: watch::Receiver<bool>,
    limits: Limits,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let mut tls = server_config(&cluster.identity).map_err(std::io::Error::other)?;
    let mut generation = cluster.cert_generation();
    let admission = limits.admission();
    let limits = Arc::new(limits);
    let mut accepted = 0u64;
    info!(%addr, "cluster port listening");
    loop {
        let (sock, remote) = tokio::select! {
            _ = stop.changed() => return Ok(()),
            r = listener.accept() => if let Ok(x) = r { x } else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            },
        };
        accepted = accepted.wrapping_add(1);
        // REQ: CLU-001, CLU-004 — the per-address check first, then the whole pool's; an older
        // connection is closed to make room. Only when the places that could make room are all
        // closing already is the new one closed instead.
        let Some(place) = admission.enter(remote.ip(), accepted) else {
            drop(sock);
            cluster.port_end(PortEnd::UnauthenticatedLimit, &limits);
            continue;
        };
        // A renewed certificate is served from the next handshake on (T5.4c).
        if cluster.cert_generation() != generation {
            generation = cluster.cert_generation();
            match server_config(&cluster.identity.reload()) {
                Ok(c) => tls = c,
                Err(e) => warn!("cluster: renewed certificate unusable, keeping the old one: {e}"),
            }
        }
        let (tls, cluster, limits) = (Arc::clone(&tls), Arc::clone(&cluster), Arc::clone(&limits));
        tokio::spawn(async move {
            port::connection(&cluster, sock, remote, tls, &limits, place).await;
        });
    }
}

/// `host:port` of a cluster URL.
fn authority(url: &str) -> Result<String, String> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let a = rest.split('/').next().unwrap_or("");
    if a.is_empty() {
        return Err(format!("bad cluster URL `{url}`"));
    }
    Ok(if a.contains(':') && !a.ends_with(']') {
        a.to_owned()
    } else {
        format!("{a}:8443")
    })
}

/// A TLS connection to the cluster listener at `url`: the CA request, a join, a blob fetch, a
/// look at the primary, a cluster stream.
async fn tls_connect(
    url: &str,
    cfg: Arc<ClientConfig>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, String> {
    let a = authority(url)?;
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&a))
        .await
        .map_err(|_| format!("{a}: timed out"))?
        .map_err(|e| format!("{a}: {e}"))?;
    // REQ: CLU-001 — small writes go out at once: a joining node's request isn't held back a
    // round trip behind the end of its TLS handshake (HTTP/2 frames its own writes).
    let _ = tcp.set_nodelay(true);
    let name = ServerName::try_from(CLUSTER_NAME).map_err(|e| e.to_string())?;
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_rustls::TlsConnector::from(cfg).connect(name, tcp),
    )
    .await
    .map_err(|_| format!("{a}: TLS timed out"))?
    .map_err(|e| format!("{a}: {e}"))
}

/// Joins the cluster in `token`: tries each URL, pins the CA, proves the secret.
pub async fn join(token: &Token, req: &JoinRequest) -> Result<JoinResponse, String> {
    let mut fp = [0u8; 32];
    for (i, b) in fp.iter_mut().enumerate() {
        *b = u8::from_str_radix(token.ca_fp.get(i * 2..i * 2 + 2).unwrap_or("zz"), 16)
            .map_err(|_| "the token's CA fingerprint is damaged".to_owned())?;
    }
    let p = provider();
    let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&p))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCa { fp, provider: p }))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let cfg = Arc::new(cfg);
    let mut last = String::from("the token lists no URLs");
    for url in &token.urls {
        match join_one(url, Arc::clone(&cfg), req).await {
            // The URL that worked is the first to dial afterwards (CLU-009: a node outside
            // Kubernetes joined through an address that reaches the controller).
            Ok(mut r) => {
                r.primary_urls.retain(|u| u != url);
                r.primary_urls.insert(0, url.clone());
                return Ok(r);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn join_one(
    url: &str,
    cfg: Arc<ClientConfig>,
    req: &JoinRequest,
) -> Result<JoinResponse, String> {
    let tls = tls_connect(url, cfg).await?;
    // REQ: CLU-005 (ADR-228) — the node ID in the certificate that answered: `PinnedCa` has checked
    // that certificate against the CA the token pins.
    let server_id = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(peer_node_id);
    let (mut send, conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let body = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    let r = send
        .send_request(
            Request::post(format!("https://{CLUSTER_NAME}/cluster/v1/join"))
                .body(Full::new(Bytes::from(body)))
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
    let status = r.status();
    let bytes = Limited::new(r.into_body(), 256 * 1024)
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    if !status.is_success() {
        return Err(format!("{url}: {}", String::from_utf8_lossy(&bytes)));
    }
    let resp: JoinResponse =
        serde_json::from_slice(&bytes).map_err(|e| format!("{url}: bad join response: {e}"))?;
    Ok(with_issuer(resp, server_id))
}

/// REQ: CLU-005 (ADR-228) — `resp` with its `issuer` set to `server_id`, the node ID in the
/// certificate that answered (empty when that names no node): what the certificate says, never
/// what the answer itself carries.
fn with_issuer(mut resp: JoinResponse, server_id: Option<String>) -> JoinResponse {
    resp.issuer = server_id.unwrap_or_default();
    resp
}

/// The loop that runs every `MESH_EVERY` on every node, whatever the failover mode:
/// - REQ: CLU-001, CLU-008 (ADR-173) — forgets the peers this node keeps no link to once they're
///   silent ([`Cluster::forget_stray_peers`]);
/// - REQ: CLU-005 (ADR-056) — in automatic failover, keeps a stream to every other voter: votes
///   need one. Of each pair, the node with the lower ID dials; the other side gets an inbound
///   stream.
pub async fn mesh(cluster: Arc<Cluster>, mut stop: watch::Receiver<bool>) {
    let dialing: Arc<Mutex<std::collections::HashSet<String>>> = Arc::default();
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            () = tokio::time::sleep(MESH_EVERY) => {}
        }
        let id = cluster.identity.reload();
        // REQ: CLU-001, CLU-008 (ADR-173) — the peers this node keeps no link to leave its member
        // list once they're silent, in any failover mode.
        cluster.forget_stray_peers(&id);
        let Ok(cfg) = client_config(&id) else {
            continue;
        };
        if !crate::failover::active(&id) {
            continue;
        }
        let me = id.meta.node_id.clone();
        let reachable = cluster.reachable_peers();
        for n in id.registry() {
            if !n.voter() || n.node_id <= me || reachable.contains(&n.node_id) {
                continue;
            }
            if !dialing
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(n.node_id.clone())
            {
                continue;
            }
            let (c, cfg, dialing, stop) = (
                Arc::clone(&cluster),
                Arc::clone(&cfg),
                Arc::clone(&dialing),
                stop.clone(),
            );
            tokio::spawn(async move {
                let mut stop = stop;
                for url in &n.advertise {
                    tokio::select! {
                        _ = stop.changed() => break,
                        r = stream_once(Arc::clone(&c), url, Arc::clone(&cfg), false, Arc::new(Notify::new())) => {
                            if let Err(e) = r {
                                debug!(%url, "voter stream: {e}");
                            }
                        }
                    }
                }
                dialing
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&n.node_id);
            });
        }
    }
}

/// Keeps a stream to the first reachable URL open, reconnecting with jittered backoff until
/// `stop` changes.
pub async fn dial(cluster: Arc<Cluster>, mut stop: watch::Receiver<bool>) {
    let mut cfg = match client_config(&cluster.identity.reload()) {
        Ok(c) => c,
        Err(e) => {
            warn!("cluster: can't build TLS settings: {e}");
            return;
        }
    };
    let mut generation = cluster.cert_generation();
    let mut backoff = Duration::from_secs(1);
    // REQ: CLU-001 (ADR-205) — the primary URL that answered when this node last left a link: the
    // next round tries it first. The candidates alone can list the node just left first again (a
    // joining URL of a node that is a replica now), and the move would repeat every probe.
    let mut answered: Option<String> = None;
    loop {
        // A renewed certificate is used from the next connection on (T5.4c).
        if cluster.cert_generation() != generation {
            generation = cluster.cert_generation();
            match client_config(&cluster.identity.reload()) {
                Ok(c) => cfg = c,
                Err(e) => warn!("cluster: renewed certificate unusable, keeping the old one: {e}"),
            }
        }
        // The candidates change: a promotion names a new primary, the registry grows.
        let mut candidates = cluster.candidate_urls();
        if let Some(u) = answered.take() {
            candidates.retain(|c| *c != u);
            candidates.insert(0, u);
        }
        let mut moved = false;
        for url in candidates {
            let started = tokio::time::Instant::now();
            // REQ: CLU-001 (GitHub issue #4) — a stream to a node that isn't the primary (the
            // primary's URLs failed, a replica answered) is not the end of the search: while
            // it's open, look for the primary now and then, and move back when it answers.
            let switch = Arc::new(Notify::new());
            // REQ: CLU-001 (ADR-205) — taken before the stream starts, so the Hello of this link
            // is counted whenever it comes.
            let hello = cluster.main_hello.subscribe();
            let stream = stream_once(
                Arc::clone(&cluster),
                &url,
                Arc::clone(&cfg),
                true,
                Arc::clone(&switch),
            );
            tokio::pin!(stream);
            let back = primary_is_back(&cluster, &cfg, &url, hello, HELLO_WAIT);
            tokio::pin!(back);
            let mut found: Option<String> = None;
            let r = loop {
                tokio::select! {
                    _ = stop.changed() => return,
                    r = &mut stream => break r,
                    u = &mut back, if found.is_none() => {
                        found = Some(u);
                        switch.notify_one();
                    }
                }
            };
            match r {
                Ok(()) => debug!(%url, "cluster stream closed"),
                Err(e) => debug!(%url, "cluster stream: {e}"),
            }
            if let Some(next) = found {
                // REQ: CLU-001 (ADR-205) — `leaving` is the link this node leaves; `next` is the
                // primary URL that answered, tried first.
                info!(
                    leaving = %url,
                    %next,
                    "cluster: the primary answers again; leaving this link for the URL that answered"
                );
                answered = Some(next);
                moved = true;
                break;
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1); // it was up for a while
            }
        }
        if moved {
            // Not a failure: try the candidates again at once, the URL that answered first.
            backoff = Duration::from_secs(1);
            continue;
        }
        // Full jitter: wait a random share of the backoff.
        let wait = backoff
            .mul_f64(f64::from(rand::random::<u16>()) / f64::from(u16::MAX))
            .max(Duration::from_millis(200));
        tokio::select! {
            _ = stop.changed() => return,
            () = tokio::time::sleep(wait) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// REQ: CLU-001 (GitHub issue #4) — resolves when the primary answers while this node's stream is
/// to another node (a replica it fell back to when the primary's URLs didn't answer). It never
/// resolves while the stream is to the primary, or on the primary itself. It looks on a jittered
/// interval that doubles up to [`REPROBE_MAX`], at the primary's URLs only (not the stream's
/// own): a completed TLS connection, which the cluster's certificate authority must have
/// vouched for, is enough to try the primary again. REQ: CLU-001 (ADR-205) — it gives the URL
/// that answered, and it starts to look only when the link it belongs to has said Hello (`hello`,
/// from [`Cluster::main_hello`], taken before the link starts) or `hello_wait` has passed: until
/// the Hello is read the member table can't say whether the link's node is the primary, and a
/// look would find the primary's other URLs answering and leave a link that is only slow to
/// come up. A probe that answers after the link was found to be to the primary is not followed.
async fn primary_is_back(
    cluster: &Cluster,
    cfg: &Arc<ClientConfig>,
    current: &str,
    mut hello: watch::Receiver<u64>,
    hello_wait: Duration,
) -> String {
    // Either the Hello came, or the bound did: both start the looks.
    let _ = tokio::time::timeout(hello_wait, hello.changed()).await;
    let mut wait = REPROBE_MIN;
    loop {
        let jitter = 0.5 + f64::from(rand::random::<u16>()) / f64::from(u16::MAX) / 2.0;
        tokio::time::sleep(wait.mul_f64(jitter)).await;
        wait = (wait * 2).min(REPROBE_MAX);
        // REQ: CLU-001 (GitHub issue #43) — only this node's own stream says it's attached.
        if cluster.is_primary() || cluster.main_link_to_primary() {
            continue;
        }
        for url in cluster.primary_urls() {
            if url == current {
                continue;
            }
            let probe = tokio::time::timeout(PROBE_TIMEOUT, tls_connect(&url, Arc::clone(cfg)));
            if matches!(probe.await, Ok(Ok(_))) {
                // REQ: CLU-001 (ADR-205) — the probe took time: the link's Hello can have come
                // meanwhile and said it's to the primary. Then it stays, and looks again later.
                if cluster.is_primary() || cluster.main_link_to_primary() {
                    break;
                }
                return url;
            }
        }
    }
}

/// One stream to `url`, until it closes. `switch` ends it from outside (the caller found a
/// better node to be attached to); the clean-up below still runs.
async fn stream_once(
    cluster: Arc<Cluster>,
    url: &str,
    cfg: Arc<ClientConfig>,
    main: bool,
    switch: Arc<Notify>,
) -> Result<(), String> {
    let tls = tls_connect(url, cfg).await?;
    let server_id = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(peer_node_id);
    let (mut send, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
        .timer(TokioTimer::new())
        .keep_alive_interval(Some(HEARTBEAT * 2))
        .handshake(TokioIo::new(tls))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(conn);
    let (tx, body) = Channel::<Bytes>::new(16);
    let echo = EchoSlot::new(StreamSlot {
        main: main.into(),
        ..StreamSlot::default()
    });
    let stream_id = cluster.next_stream_id();
    let writer = tokio::spawn(write_frames(
        Arc::clone(&cluster),
        tx,
        Arc::clone(&echo),
        server_id.clone(),
        stream_id,
    ));
    let r = send
        .send_request(
            Request::post(format!("https://{CLUSTER_NAME}/cluster/v1/stream"))
                .body(body)
                .map_err(|e| e.to_string())?,
        )
        .await
        .map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        writer.abort();
        return Err(format!("{url}: {}", r.status()));
    }
    // The main link is the one replication follows (and fetches over while it's to the
    // primary). REQ: CLU-001 (GitHub issue #43) — logged, so where it went can be seen.
    if main {
        info!(
            %url,
            node = server_id.as_deref().unwrap_or("unknown"),
            "cluster: linked to a peer"
        );
        *cluster
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(MainLink {
            url: url.to_owned(),
            node: server_id.clone(),
        });
    }
    let result = read_frames(
        &cluster,
        r.into_body(),
        server_id,
        "outbound",
        &echo,
        Some(&switch),
        stream_id,
    )
    .await;
    writer.abort();
    cluster
        .connected
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take_if(|l| l.url == url);
    result
}

/// Runs futures concurrently and returns their outputs in order (no `futures` dependency).
async fn futures_join_all<F: std::future::Future>(
    fs: impl IntoIterator<Item = F>,
) -> Vec<F::Output> {
    let mut pinned: Vec<std::pin::Pin<Box<F>>> = fs.into_iter().map(Box::pin).collect();
    let mut out: Vec<Option<F::Output>> = pinned.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in pinned.iter_mut().enumerate() {
            if out[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => out[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    out.into_iter().flatten().collect()
}

/// How long a failed fetch or apply waits before trying the same manifest again.
const SYNC_RETRY: Duration = Duration::from_secs(2);

/// REQ: CLU-001, CLU-005 (T5.4c) — checks a manifest's signature against the CAs this node
/// trusts now (`ca.crt` on disk, which a CA rotation changes while the node runs), not the ones
/// it started with. Every reader of the primary's manifests uses it: the replica's [`follow`],
/// [`follow_trust`], and the witness.
pub fn verify_now(cluster: &Cluster, signed: &Signed) -> Result<ClusterManifest, String> {
    signed.verify(&cluster.identity.reload().ca_pem)
}

/// REQ: CLU-001 (T5.4c) — adopts the CAs a verified manifest says to trust (step by step,
/// never dropping every CA this node trusts) and rebuilds TLS for new connections.
///
/// REQ: CLU-001, CLU-005 (ADR-177) — in order only: nothing from a manifest of an older epoch
/// than the one this node knows, nor from one older than the manifest it last took its CAs from
/// (a replay, or a former primary's last manifest, still verifies). Returns `false` for such a
/// manifest: it is older than one already taken, so it isn't applied either.
pub fn adopt_manifest_trust(cluster: &Cluster, m: &ClusterManifest) -> bool {
    if m.ca_bundle.is_empty() {
        return true;
    }
    let step = if m.epoch < cluster.role().1 {
        Ok(TrustStep::Older)
    } else {
        let at = TrustVersion {
            cluster_id: m.cluster_id.clone(),
            epoch: m.epoch,
            seq: m.seq,
        };
        cluster.identity.adopt_trust(&m.ca_bundle, &at)
    };
    match step {
        Ok(TrustStep::Older) => {
            // One line, at debug: a replay can repeat it as often as it likes.
            debug!(
                epoch = m.epoch,
                seq = m.seq,
                "cluster: not taking the CAs of an older manifest"
            );
            return false;
        }
        Ok(TrustStep::Changed) => {
            cluster.bump_cert_generation();
            let n = crate::pki::certs_of(&m.ca_bundle).len();
            info!(cas = n, "cluster: trusted CAs updated from the primary");
            cluster.event(
                "trust_updated",
                &cluster.identity.meta.node_id,
                format!("{n} CA(s) trusted"),
            );
        }
        Ok(TrustStep::Unchanged) => {}
        Err(e) => warn!("cluster: the primary's CA bundle was refused: {e}"),
    }
    true
}

/// For nodes that don't apply configuration (witnesses): follows the primary's manifests only
/// for the CAs to trust, so a CA rotation reaches them too (T5.4c).
pub async fn follow_trust(cluster: Arc<Cluster>, mut stop: watch::Receiver<bool>) {
    let mut incoming = cluster.incoming();
    incoming.mark_changed();
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            r = incoming.changed() => if r.is_err() { return },
        }
        let Some(signed) = incoming.borrow_and_update().clone() else {
            continue;
        };
        match verify_now(&cluster, &signed) {
            Ok(m) if m.cluster_id == cluster.identity.meta.cluster_id => {
                adopt_manifest_trust(&cluster, &m);
            }
            Ok(_) => {}
            Err(e) => warn!("ignoring a cluster manifest: {e}"),
        }
    }
}

/// Replica side of CLU-003: follows the manifests the primary sends, starting after
/// `(epoch, seq)` (what's already applied). For each newer manifest whose signature verifies,
/// fetches the missing blobs into `store` and calls `apply`; on success the new version is
/// reported in heartbeats. A newer manifest arriving mid-sync supersedes the one in progress.
#[allow(clippy::too_many_lines)] // one loop: verify, keep the order, fetch, apply, report
pub async fn follow<F, Fut>(
    cluster: Arc<Cluster>,
    store: BlobStore,
    applied: (u64, u64),
    mut apply: F,
    mut stop: watch::Receiver<bool>,
) where
    F: FnMut(ClusterManifest) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let (mut epoch, mut seq) = applied;
    cluster.set_local(|l| l.applied_seq = seq);
    let mut incoming = cluster.incoming();
    // A manifest that arrived before this follower started counts too: without this, a
    // replica whose stream came up first waited for the primary's next change (CLU-003).
    incoming.mark_changed();
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            r = incoming.changed() => if r.is_err() { return },
        }
        loop {
            let Some(signed) = incoming.borrow_and_update().clone() else {
                break;
            };
            // T5.4c — the trusted CAs change during a rotation: read them fresh.
            let m = match verify_now(&cluster, &signed) {
                Ok(m) if m.cluster_id == cluster.identity.meta.cluster_id => m,
                Ok(_) => {
                    warn!("ignoring a manifest from another cluster");
                    break;
                }
                Err(e) => {
                    warn!("ignoring a cluster manifest: {e}");
                    cluster.event("rejected", &cluster.identity.meta.node_id, e.clone());
                    cluster.set_sync_status(|s| s.error = Some(e));
                    break;
                }
            };
            // REQ: CLU-001 (ADR-177) — the CAs first, in order; one out of order isn't applied.
            let in_order = adopt_manifest_trust(&cluster, &m);
            if !in_order || !m.newer_than(epoch, seq) || m.epoch < cluster.role().1 {
                break;
            }
            let t = tokio::time::Instant::now();
            // REQ: CLU-003 (T10.7) — a resolver pod isn't sent the users and tokens.
            let refs: Vec<BlobRef> = m
                .blobs_for(cluster.is_ephemeral())
                .into_iter()
                .cloned()
                .collect();
            // REQ: CLU-001 (ADR-205) — from the primary this version names, which may still be a
            // replica in the member table (an older peer that was elected on an open stream).
            let named = NamedPrimary::of(&m, &cluster.identity.registry());
            let result = match cluster.fetch_from(&refs, &store, named.as_ref()).await {
                Ok(n) => apply(m.clone()).await.map(|()| n),
                Err(e) => Err(format!("fetching from the primary: {e}")),
            };
            match result {
                Ok(fetched) => {
                    (epoch, seq) = (m.epoch, m.seq);
                    // REQ: CLU-013 — a canary version says which stable one it would replace.
                    let canary_of = m.rollout.as_ref().map_or(0, |r| r.of.1);
                    cluster.set_local(|l| {
                        l.applied_seq = seq;
                        l.epoch = l.epoch.max(epoch);
                        l.canary_of = canary_of;
                    });
                    let duration_ms = u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX);
                    cluster.set_sync_status(|s| {
                        *s = SyncStatus {
                            epoch,
                            seq,
                            created_ms: m.created_ms,
                            applied_ms: now_ms(),
                            fetched,
                            duration_ms,
                            error: None,
                        };
                    });
                    info!(
                        seq,
                        epoch,
                        fetched,
                        ms = duration_ms,
                        "applied cluster configuration"
                    );
                    cluster.event(
                        "applied",
                        &cluster.identity.meta.node_id,
                        format!("version {seq}: {fetched} blob(s) fetched, {duration_ms} ms"),
                    );
                    store.retain(&m.blobs());
                }
                Err(e) => {
                    warn!(
                        seq = m.seq,
                        "cluster configuration not applied (will retry): {e}"
                    );
                    cluster.event(
                        "sync_failed",
                        &cluster.identity.meta.node_id,
                        format!("version {}: {e}", m.seq),
                    );
                    cluster.set_sync_status(|s| s.error = Some(e));
                    tokio::select! {
                        _ = stop.changed() => return,
                        () = tokio::time::sleep(SYNC_RETRY) => {}
                    }
                    // Retry the newest manifest (this one, unless a newer one arrived).
                    incoming.mark_changed();
                }
            }
            if !incoming.has_changed().unwrap_or(false) {
                break;
            }
        }
    }
}

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "net_trust_tests.rs"]
mod trust_tests;

#[cfg(test)]
#[path = "net_join_tests.rs"]
mod join_tests;
