//! TLS certificates for DoT and DoH (REQ: DNS-002, DNS-003; `spec/03` §1).
//!
//! The certificate and key come from PEM files and are re-read when either file changes
//! (cert-manager renews by swapping the Secret's files), so new handshakes use the new
//! certificate without a restart; established connections keep theirs. A failed reload keeps
//! the previous certificate.
//!
//! Client IDs from SNI (FLT-006): when the certificate has a wildcard name `*.dns.example.com`
//! and a client connects with SNI `kids-tablet.dns.example.com`, the client ID is
//! `kids-tablet`. No extra configuration: the certificate says which names are ours.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::SystemTime;

use rustls::NamedGroup;
use rustls::ServerConfig;
use rustls::crypto::CryptoProvider;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::handler::ClientId;

/// REQ: DNS-002, UPS-001 (ADR-247) — what the process does when a caller doesn't say: set once at
/// start-up from `[node] post_quantum_key_exchange` ([`set_process_post_quantum`]) and read when a
/// provider is built (a listener, a client, a connection), never per packet. Unset means on.
static PROCESS_POST_QUANTUM: OnceLock<bool> = OnceLock::new();

/// REQ: DNS-002, UPS-001 (ADR-247) — sets the process default for [`process_provider`] and
/// [`process_post_quantum`]: `false` takes the ML-KEM key-exchange groups out of every TLS and QUIC
/// surface this process builds afterwards. Meant to be called once, at start-up, before anything
/// binds or dials; the first call wins and a later one changes nothing (a change of the setting
/// takes a restart). The default is also fixed by the first read ([`process_post_quantum`]), so a
/// provider built before this call can't disagree with the ones built after it: once a provider
/// exists, this returns `false` and the value in use stays. `true`: it was set by this call.
pub fn set_process_post_quantum(on: bool) -> bool {
    PROCESS_POST_QUANTUM.set(on).is_ok()
}

/// REQ: DNS-002, UPS-001 (ADR-247) — whether this process offers the hybrid post-quantum key
/// exchange to the providers it builds with [`process_provider`]: on unless
/// [`set_process_post_quantum`] said otherwise. Reading it before anything set it fixes it at on
/// (so every provider of the process agrees from the first one built on).
pub fn process_post_quantum() -> bool {
    *PROCESS_POST_QUANTUM.get_or_init(|| true)
}

/// Whether `group` is a key exchange built on ML-KEM (the post-quantum part of a hybrid, or
/// ML-KEM alone). Matched by the group's TLS identifier, never by its name.
fn is_ml_kem(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::X25519MLKEM768
    )
}

/// REQ: DNS-002, UPS-001 (ADR-247) — the one place a TLS crypto provider is made. Every listener
/// and every client of this program takes its provider from here (the guard test
/// `dns_002_every_crypto_provider_comes_from_the_one_helper` keeps it so), so the switch
/// `[node] post_quantum_key_exchange` reaches all of them.
///
/// The groups are offered in an order set here, not the library's: `post_quantum` on, the hybrid
/// `X25519MLKEM768`, then X25519, P-256, P-384; off, the same without every ML-KEM group (X25519,
/// P-256, P-384). That is what the release that used `ring` offered (rustls 0.23.46: X25519, P-256,
/// P-384), and the library's default would not be: it lists P-384 before X25519, which costs a
/// `HelloRetryRequest` against every peer that has X25519 and takes the first group of the client's
/// list, and P-384 is the slower key exchange. A `ClientHello` carries a key share for the first
/// group (and X25519 beside the hybrid one): off, X25519 only and no ML-KEM share; a listener agrees
/// a classic group even with a client that offers the hybrid one.
pub fn crypto_provider(post_quantum: bool) -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    arrange_groups(&mut provider, post_quantum);
    Arc::new(provider)
}

/// Where a group goes in the offered order: lower first. Matched by the group's TLS identifier,
/// never by its name; a group not listed here goes after all of these (and keeps its place among
/// the others, the sort being stable).
fn rank(group: NamedGroup) -> u8 {
    match group {
        NamedGroup::X25519MLKEM768 => 0,
        NamedGroup::X25519 => 1,
        NamedGroup::secp256r1 => 2,
        NamedGroup::secp384r1 => 3,
        _ => 4,
    }
}

/// Sets the key-exchange groups of `provider`, in place: with `post_quantum` off every ML-KEM group
/// goes, and the ones left are put in the order of [`rank`].
fn arrange_groups(provider: &mut CryptoProvider, post_quantum: bool) {
    if !post_quantum {
        provider.kx_groups.retain(|g| !is_ml_kem(g.name()));
    }
    provider.kx_groups.sort_by_key(|g| rank(g.name()));
}

/// REQ: DNS-002, UPS-001 (ADR-247) — [`crypto_provider`] with the process default
/// ([`process_post_quantum`]): for the places that have no configuration in reach.
pub fn process_provider() -> Arc<CryptoProvider> {
    crypto_provider(process_post_quantum())
}

/// File identity used to notice changes: (modified time, length) of each file.
type Stamp = [(Option<SystemTime>, u64); 2];

#[derive(Debug)]
struct Loaded {
    key: Arc<CertifiedKey>,
    stamp: Stamp,
    /// Lowercased base names of the certificate's wildcard names (`dns.example.com`).
    wildcard_bases: Vec<String>,
}

/// A certificate and key from files, reloadable.
#[derive(Debug)]
pub struct CertStore {
    cert: PathBuf,
    key: PathBuf,
    provider: Arc<CryptoProvider>,
    current: RwLock<Arc<Loaded>>,
}

fn invalid(path: &Path, e: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {e}", path.display()),
    )
}

fn stamp(cert: &Path, key: &Path) -> Stamp {
    let one = |p: &Path| std::fs::metadata(p).map_or((None, 0), |m| (m.modified().ok(), m.len()));
    [one(cert), one(key)]
}

impl CertStore {
    /// Loads `cert` (a PEM chain, leaf first) and `key` (PEM PKCS#8, PKCS#1, or SEC1), with the
    /// process default for the key exchange ([`process_provider`]).
    pub fn load(cert: impl Into<PathBuf>, key: impl Into<PathBuf>) -> io::Result<Arc<Self>> {
        Self::load_with(cert, key, process_post_quantum())
    }

    /// [`CertStore::load`] with the hybrid post-quantum key exchange on or off for the listeners
    /// made from this store, whatever the process default is.
    pub fn load_with(
        cert: impl Into<PathBuf>,
        key: impl Into<PathBuf>,
        post_quantum: bool,
    ) -> io::Result<Arc<Self>> {
        let (cert, key) = (cert.into(), key.into());
        let provider = crypto_provider(post_quantum);
        let loaded = read(&cert, &key, &provider)?;
        Ok(Arc::new(Self {
            cert,
            key,
            provider,
            current: RwLock::new(Arc::new(loaded)),
        }))
    }

    fn get(&self) -> Arc<Loaded> {
        Arc::clone(&self.current.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Re-reads the files if either changed. `Ok(true)` when a new certificate is in use;
    /// on error the previous one stays.
    pub fn reload_if_changed(&self) -> io::Result<bool> {
        let now = stamp(&self.cert, &self.key);
        if now == self.get().stamp {
            return Ok(false);
        }
        let loaded = read(&self.cert, &self.key, &self.provider)?;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(loaded);
        Ok(true)
    }

    /// The certificate file (for logs).
    pub fn cert_path(&self) -> &Path {
        &self.cert
    }

    /// A server config that resolves to this store's current certificate, offering `alpn`.
    pub fn server_config(self: &Arc<Self>, alpn: &[&[u8]]) -> io::Result<Arc<ServerConfig>> {
        let mut cfg = ServerConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| invalid(&self.cert, e))?
            .with_no_client_auth()
            .with_cert_resolver(Arc::clone(self) as Arc<dyn ResolvesServerCert>);
        cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        Ok(Arc::new(cfg))
    }

    /// The client ID carried in `sni`: the single label in front of one of the
    /// certificate's wildcard names.
    pub fn client_id(&self, sni: &str) -> Option<ClientId> {
        let sni = sni.trim_end_matches('.').to_ascii_lowercase();
        let (label, rest) = sni.split_once('.')?;
        self.get()
            .wildcard_bases
            .iter()
            .any(|b| b == rest)
            .then(|| ClientId::new(label))
            .flatten()
    }
}

impl ResolvesServerCert for CertStore {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(Arc::clone(&self.get().key))
    }
}

fn read(cert: &Path, key: &Path, provider: &CryptoProvider) -> io::Result<Loaded> {
    // Stamp first: a change while reading is picked up by the next check.
    let stamp = stamp(cert, key);
    let chain = CertificateDer::pem_file_iter(cert)
        .map_err(|e| invalid(cert, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| invalid(cert, e))?;
    let leaf = chain
        .first()
        .ok_or_else(|| invalid(cert, "no certificate"))?;
    let wildcard_bases = webpki::EndEntityCert::try_from(leaf)
        .map_err(|e| invalid(cert, e))?
        .valid_dns_names()
        .filter_map(|n| n.strip_prefix("*.").map(str::to_ascii_lowercase))
        .collect();
    let key_der = PrivateKeyDer::from_pem_file(key).map_err(|e| invalid(key, e))?;
    let certified = CertifiedKey::from_der(chain, key_der, provider).map_err(|e| {
        invalid(
            key,
            format!("doesn't match the certificate or isn't supported: {e}"),
        )
    })?;
    Ok(Loaded {
        key: Arc::new(certified),
        stamp,
        wildcard_bases,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    #[test]
    fn dns_002_loads_and_reloads_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = (dir.path().join("tls.crt"), dir.path().join("tls.key"));
        std::fs::copy(fixture("a.crt"), &cert).unwrap();
        std::fs::copy(fixture("a.key"), &key).unwrap();
        let store = CertStore::load(&cert, &key).unwrap();
        let leaf = |s: &CertStore| s.get().key.end_entity_cert().unwrap().as_ref().to_vec();
        let first = leaf(&store);
        assert!(!store.reload_if_changed().unwrap(), "unchanged");

        // A renewal: both files replaced.
        std::fs::copy(fixture("b.crt"), &cert).unwrap();
        std::fs::copy(fixture("b.key"), &key).unwrap();
        assert!(store.reload_if_changed().unwrap());
        assert_ne!(leaf(&store), first);

        // A broken file keeps the last good certificate.
        std::fs::write(&key, "not a key, and a different length").unwrap();
        assert!(store.reload_if_changed().is_err());
        assert_ne!(leaf(&store), first);
        // A key that doesn't match the certificate is refused at load.
        assert!(CertStore::load(fixture("a.crt"), fixture("b.key")).is_err());
    }

    /// The groups of a provider, in its order.
    fn groups(p: &CryptoProvider) -> Vec<NamedGroup> {
        p.kx_groups.iter().map(|g| g.name()).collect()
    }

    /// The classic groups, in the order this program offers them (and rustls 0.23.46's `ring`
    /// provider did): X25519 first, so a peer that has it agrees it from the first flight.
    const CLASSIC: [NamedGroup; 3] = [
        NamedGroup::X25519,
        NamedGroup::secp256r1,
        NamedGroup::secp384r1,
    ];

    /// The same with the hybrid group in front, the order with the switch on.
    const WITH_HYBRID: [NamedGroup; 4] = [
        NamedGroup::X25519MLKEM768,
        NamedGroup::X25519,
        NamedGroup::secp256r1,
        NamedGroup::secp384r1,
    ];

    // REQ: DNS-002, DNS-003, DNS-004 — DoT, DoH over h2, DoQ and DoH over HTTP/3 all take their
    // TLS from this one server config. Its first key-exchange group is the hybrid post-quantum
    // one, and the classic ones stay offered, X25519 first, so a client without ML-KEM still
    // connects.
    #[test]
    fn dns_002_listener_tls_prefers_the_hybrid_key_exchange() {
        let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
        for alpn in [&b"dot"[..], b"h2", b"doq", b"h3"] {
            let cfg = store.server_config(&[alpn]).unwrap();
            assert_eq!(groups(cfg.crypto_provider()), WITH_HYBRID);
        }
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — the switch off removes the ML-KEM groups and only those: the
    // classic ones stay, in the order this program sets (X25519, P-256, P-384).
    #[test]
    fn dns_002_the_provider_without_post_quantum_keeps_exactly_the_classic_groups() {
        let on = groups(&crypto_provider(true));
        assert_eq!(on, WITH_HYBRID, "the order with the switch on");
        let off = groups(&crypto_provider(false));
        assert_eq!(off, CLASSIC, "the classic groups, in the order set here");
        assert_eq!(
            off,
            on.iter()
                .copied()
                .filter(|g| !is_ml_kem(*g))
                .collect::<Vec<_>>(),
            "off is on without the ML-KEM groups"
        );
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — the order is set by the helper, not inherited from the
    // library (whose default lists P-384 before X25519, and which has changed that order between
    // releases): the same groups listed in any order come out the same, and a group the helper has
    // no place for goes last, in the order it came in.
    #[test]
    fn dns_002_the_group_order_is_set_by_the_helper_not_by_the_library() {
        let library = rustls::crypto::aws_lc_rs::ALL_KX_GROUPS.to_vec();
        let mut reversed = library.clone();
        reversed.reverse();
        for (what, groups_in) in [("library order", library), ("reversed", reversed)] {
            for post_quantum in [true, false] {
                let mut p = rustls::crypto::aws_lc_rs::default_provider();
                p.kx_groups = groups_in.clone();
                let others_before: Vec<_> = groups(&p)
                    .into_iter()
                    .filter(|g| rank(*g) == 4 && (post_quantum || !is_ml_kem(*g)))
                    .collect();
                arrange_groups(&mut p, post_quantum);
                let got = groups(&p);
                let known = if post_quantum {
                    WITH_HYBRID.to_vec()
                } else {
                    CLASSIC.to_vec()
                };
                assert_eq!(
                    got[..known.len()],
                    known[..],
                    "{what}, post_quantum={post_quantum}: the known groups, in order"
                );
                assert_eq!(
                    got[known.len()..],
                    others_before[..],
                    "{what}, post_quantum={post_quantum}: the others last, in the order they came"
                );
            }
        }
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — the process default is fixed by its first read: a provider
    // built before the setting was applied keeps the default (on), a later `set` says it lost, and
    // the value in use does not change under the providers already built. The test never sets
    // `false` (the default is the one thing this process's other tests read), so it flips nothing.
    #[test]
    fn dns_002_the_process_default_is_fixed_by_its_first_read() {
        let first = process_post_quantum();
        assert!(first, "unset means on");
        assert!(
            !set_process_post_quantum(false),
            "a set after the first read loses"
        );
        assert!(process_post_quantum(), "and changes nothing");
        assert!(
            !set_process_post_quantum(true),
            "even a set to the same value is not the first"
        );
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — every key exchange the library has that is built on ML-KEM
    // goes, not only the one it offers by default: a provider with all of the library's groups is
    // left with the classic three. A group the library adds later and `is_ml_kem` doesn't know
    // fails here.
    #[test]
    fn dns_002_every_ml_kem_group_of_the_library_is_removed() {
        let mut all = rustls::crypto::aws_lc_rs::default_provider();
        all.kx_groups = rustls::crypto::aws_lc_rs::ALL_KX_GROUPS.to_vec();
        let before = groups(&all);
        for g in [
            NamedGroup::X25519MLKEM768,
            NamedGroup::secp256r1MLKEM768,
            NamedGroup::MLKEM768,
            NamedGroup::MLKEM1024,
        ] {
            assert!(before.contains(&g), "the library has {g:?}: {before:?}");
        }
        arrange_groups(&mut all, false);
        assert_eq!(groups(&all), CLASSIC);
    }

    // REQ: DNS-002, DNS-003, DNS-004 (ADR-247) — a listener made with the switch off lists the
    // classic groups only, for every protocol that takes its TLS from the store.
    #[test]
    fn dns_002_listener_tls_without_post_quantum_offers_classic_groups_only() {
        let store = CertStore::load_with(fixture("a.crt"), fixture("a.key"), false).unwrap();
        for alpn in [&b"dot"[..], b"h2", b"doq", b"h3"] {
            let cfg = store.server_config(&[alpn]).unwrap();
            assert_eq!(groups(cfg.crypto_provider()), CLASSIC);
        }
    }

    #[test]
    fn flt_006_client_id_from_sni() {
        // a.crt: dns.test and *.dns.test.
        let store = CertStore::load(fixture("a.crt"), fixture("a.key")).unwrap();
        assert_eq!(
            store.client_id("kids-tablet.dns.test").unwrap().as_str(),
            "kids-tablet"
        );
        assert_eq!(
            store.client_id("Kids-Tablet.DNS.test.").unwrap().as_str(),
            "kids-tablet"
        );
        assert!(store.client_id("dns.test").is_none());
        assert!(store.client_id("a.b.dns.test").is_none());
        assert!(store.client_id("x.other.test").is_none());
    }
}
