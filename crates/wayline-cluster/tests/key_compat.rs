//! REQ: CLU-001, CLU-003, NFR-005 — what an earlier build wrote keeps working. `testdata/` holds a
//! cluster CA, a node key and request, and a signed manifest made by the build that used the
//! `ring` crypto provider (Ed25519 keys as PKCS#8 with the public key attached, as `rcgen`
//! writes them). They must load, sign and verify the same way now; the cluster's TLS must use
//! the hybrid post-quantum key exchange while a peer that only has classic X25519 still joins.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{HandshakeKind, NamedGroup};
use wayline_cluster::net::{client_config, server_config};
use wayline_cluster::node::{Identity, Meta, Role};
use wayline_cluster::pki::{self, Ca};
use wayline_cluster::sync::{ClusterManifest, Signed};

const CA_CERT: &str = include_str!("testdata/ca.crt");
const CA_KEY: &str = include_str!("testdata/ca.key");
const NODE_KEY: &str = include_str!("testdata/node.key");
const NODE_CSR: &str = include_str!("testdata/node.csr");
const MANIFEST: &str = include_str!("testdata/manifest.json");
const MANIFEST_SIG: &str = include_str!("testdata/manifest.sig.hex");

fn ca() -> Ca {
    Ca {
        cert_pem: CA_CERT.to_owned(),
        key_pem: CA_KEY.to_owned(),
    }
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.trim().len() / 2)
        .map(|i| u8::from_str_radix(&s.trim()[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

#[test]
fn clu_001_a_ca_made_by_an_earlier_build_issues_and_verifies() {
    // The CA's self-signature, made by the earlier build, verifies.
    pki::verify_issued(CA_CERT, CA_CERT).unwrap();
    assert_eq!(
        pki::fingerprint(CA_CERT).unwrap().to_vec(),
        unhex("578f17d9ac19e2cc7925993d869c044cbfba477124d7dce7b3313282851c1eed")
    );
    assert_eq!(pki::trust_fp(CA_CERT), "c190e04452edb96a99d07a6280366df2");
    // Its key signs a request the earlier build made, and the result verifies and names the
    // node by the same ID.
    let (id, cert) = pki::issue(&ca(), NODE_CSR, &["pi.lan".into()]).unwrap();
    assert_eq!(id, "eba652b8bf522368");
    pki::verify_issued(&cert, CA_CERT).unwrap();
    assert!(pki::names(&cert).unwrap().iter().any(|n| n == "pi.lan"));
    // A key from an earlier build still makes requests (a renewal keeps the node key).
    assert!(
        pki::csr_for(NODE_KEY)
            .unwrap()
            .contains("CERTIFICATE REQUEST")
    );
    // A different CA doesn't verify it.
    let other = pki::new_ca("other").unwrap();
    assert!(pki::verify_issued(&cert, &other.cert_pem).is_err());
}

#[test]
fn clu_001_a_manifest_signed_by_an_earlier_build_verifies_and_is_reproduced() {
    let signed = Signed {
        json: MANIFEST.as_bytes().to_vec(),
        sig: unhex(MANIFEST_SIG),
    };
    let m = signed.verify(CA_CERT).unwrap();
    assert_eq!((m.cluster_id.as_str(), m.epoch, m.seq), ("kat", 2, 7));
    // Ed25519 signatures are deterministic: signing the same manifest gives the same bytes.
    let again = Signed::sign(&m, CA_KEY).unwrap();
    assert_eq!(again.json, signed.json);
    assert_eq!(again.sig, signed.sig);
    // A changed byte, or a different CA, doesn't verify.
    let mut bad = signed.clone();
    bad.json[3] ^= 1;
    assert!(bad.verify(CA_CERT).is_err());
    let other = pki::new_ca("other").unwrap();
    assert!(signed.verify(&other.cert_pem).is_err());
    let _: ClusterManifest = m;
}

/// A node identity from the earlier build's key, with a certificate the CA issues now.
fn identity() -> Identity {
    let (id, cert) = pki::issue(&ca(), NODE_CSR, &[]).unwrap();
    Identity {
        dir: std::env::temp_dir(),
        meta: Meta {
            cluster_id: "kat".into(),
            cluster_name: "kat".into(),
            node_id: id,
            site: "lab".into(),
            eligible: true,
            advertise: vec![],
            primary_urls: vec![],
            epoch: 1,
            role: Some(Role::Primary),
            config_authority: "api".into(),
            witness: false,
            failover: "manual".into(),
            joined_via: None,
        },
        key_pem: NODE_KEY.to_owned(),
        cert_pem: cert,
        ca_pem: CA_CERT.to_owned(),
    }
}

/// Runs a TLS handshake between two in-memory ends.
fn handshake(c: &mut rustls::ClientConnection, s: &mut rustls::ServerConnection) {
    for _ in 0..16 {
        let mut buf = Vec::new();
        while c.wants_write() {
            c.write_tls(&mut buf).unwrap();
        }
        let mut rd = buf.as_slice();
        while !rd.is_empty() {
            s.read_tls(&mut rd).unwrap();
            s.process_new_packets().unwrap();
        }
        let mut buf = Vec::new();
        while s.wants_write() {
            s.write_tls(&mut buf).unwrap();
        }
        let mut rd = buf.as_slice();
        while !rd.is_empty() {
            c.read_tls(&mut rd).unwrap();
            c.process_new_packets().unwrap();
        }
        if !c.is_handshaking() && !s.is_handshaking() {
            return;
        }
    }
    assert!(
        !c.is_handshaking() && !s.is_handshaking(),
        "the handshake didn't finish"
    );
}

fn name() -> ServerName<'static> {
    ServerName::try_from(pki::CLUSTER_NAME).unwrap()
}

#[test]
fn clu_001_cluster_tls_with_an_earlier_key_negotiates_the_hybrid_group() {
    let id = identity();
    let mut c = rustls::ClientConnection::new(client_config(&id).unwrap(), name()).unwrap();
    let mut s = rustls::ServerConnection::new(server_config(&id).unwrap()).unwrap();
    handshake(&mut c, &mut s);
    assert_eq!(
        c.negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name),
        Some(NamedGroup::X25519MLKEM768)
    );
    assert_eq!(
        s.negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name),
        Some(NamedGroup::X25519MLKEM768)
    );
    // Both ends report a plain full handshake: the key share the client sent is taken, with no
    // HelloRetryRequest round trip.
    assert_eq!(c.handshake_kind(), Some(HandshakeKind::Full), "client");
    assert_eq!(s.handshake_kind(), Some(HandshakeKind::Full), "server");
}

#[test]
fn clu_001_a_peer_with_only_classic_x25519_still_joins_the_cluster_tls() {
    let id = identity();
    // The same client the cluster builds, but its provider offers only classic X25519.
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(CA_CERT.as_bytes()).unwrap())
        .unwrap();
    let default = client_config(&id).unwrap();
    let mut provider = (**default.crypto_provider()).clone();
    provider
        .kx_groups
        .retain(|g| g.name() == NamedGroup::X25519);
    assert_eq!(provider.kx_groups.len(), 1);
    let chain = vec![CertificateDer::from_pem_slice(id.cert_pem.as_bytes()).unwrap()];
    let key = PrivateKeyDer::from_pem_slice(NODE_KEY.as_bytes()).unwrap();
    let classic = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)
        .unwrap();
    let mut c = rustls::ClientConnection::new(Arc::new(classic), name()).unwrap();
    let mut s = rustls::ServerConnection::new(server_config(&id).unwrap()).unwrap();
    handshake(&mut c, &mut s);
    assert_eq!(
        c.negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name),
        Some(NamedGroup::X25519)
    );
    // The classic share rides in the same ClientHello as the hybrid one, so this peer is served
    // in one round trip too.
    assert_eq!(c.handshake_kind(), Some(HandshakeKind::Full), "client");
    assert_eq!(s.handshake_kind(), Some(HandshakeKind::Full), "server");
}

/// The start of an Ed25519 key as PKCS#8 version 2: SEQUENCE (81 bytes), INTEGER 1, the
/// algorithm identifier with the OID 1.3.101.112, then OCTET STRING { OCTET STRING (32 bytes) },
/// which is the seed.
const ED25519_PKCS8_V2_HEAD: [u8; 16] = [
    0x30, 0x51, 0x02, 0x01, 0x01, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
/// What follows the seed: the public key, as an implicit `[1]` BIT STRING (0 unused bits, 32 bytes).
const ED25519_PKCS8_V2_PUBLIC: [u8; 3] = [0x81, 0x21, 0x00];

/// The DER of the PKCS#8 private key in `pem`.
fn pkcs8_der(pem: &str) -> Vec<u8> {
    let key = PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap();
    assert!(matches!(key, PrivateKeyDer::Pkcs8(_)), "a PKCS#8 key");
    key.secret_der().to_vec()
}

/// The layout every Ed25519 key of this cluster has had since the earlier build: 83 bytes, the
/// head above, the seed, `81 21 00`, and then the key's own public key.
fn assert_earlier_ed25519_layout(what: &str, pem: &str) {
    let der = pkcs8_der(pem);
    let public = rcgen::KeyPair::from_pem(pem)
        .unwrap()
        .public_key_raw()
        .to_vec();
    assert_eq!(public.len(), 32, "{what}: public key length");
    assert_eq!(der.len(), 83, "{what}: length");
    assert_eq!(der[..16], ED25519_PKCS8_V2_HEAD, "{what}: version 2 head");
    assert_eq!(
        der[48..51],
        ED25519_PKCS8_V2_PUBLIC,
        "{what}: the public key is attached after the seed"
    );
    assert_eq!(
        &der[51..],
        public.as_slice(),
        "{what}: the attached key is the key's own"
    );
}

/// REQ: CLU-001, NFR-005 (ADR-247) — a node that goes back to the earlier version reads the keys
/// this build wrote. The CA key and the node key made now have the layout of the keys the earlier
/// build made (the fixtures): the same 83 bytes, with the public key attached after the seed.
#[test]
fn clu_001_keys_made_by_this_build_keep_the_ring_layout() {
    // The earlier build's own keys set the layout.
    assert_earlier_ed25519_layout("the earlier CA key", CA_KEY);
    assert_earlier_ed25519_layout("the earlier node key", NODE_KEY);
    // The keys made now have it too.
    let ca = pki::new_ca("layout").unwrap();
    let node = pki::new_node_key().unwrap();
    assert_earlier_ed25519_layout("a new CA key", &ca.key_pem);
    assert_earlier_ed25519_layout("a new node key", &node.key_pem);
    // And they are different keys, not a constant.
    assert_ne!(pkcs8_der(&ca.key_pem), pkcs8_der(&node.key_pem));
}

/// What a handshake between `client_on` and `server_on` agreed: the group and the two kinds.
fn cluster_negotiation(
    client_on: bool,
    server_on: bool,
) -> (
    Option<NamedGroup>,
    Option<HandshakeKind>,
    Option<HandshakeKind>,
) {
    use wayline_cluster::net::{client_config_with, server_config_with};
    let id = identity();
    let mut c =
        rustls::ClientConnection::new(client_config_with(&id, client_on).unwrap(), name()).unwrap();
    let mut s = rustls::ServerConnection::new(server_config_with(&id, server_on).unwrap()).unwrap();
    handshake(&mut c, &mut s);
    let group = |g: Option<&'static dyn rustls::crypto::SupportedKxGroup>| {
        g.map(rustls::crypto::SupportedKxGroup::name)
    };
    assert_eq!(
        group(c.negotiated_key_exchange_group()),
        group(s.negotiated_key_exchange_group()),
        "both ends agree"
    );
    (
        group(c.negotiated_key_exchange_group()),
        c.handshake_kind(),
        s.handshake_kind(),
    )
}

/// REQ: CLU-001, DNS-002 (ADR-247) — with the hybrid key exchange switched off, the cluster channel
/// uses a classic group on either side of the switch. A client with the switch off offers no ML-KEM
/// share (its first group is P-384 and it sends that share), so a listener with the hybrid group
/// agrees P-384 in a plain full handshake, and so does a listener with the switch off. A client
/// that does offer the hybrid group (the library's order: hybrid, P-384, X25519, P-256, shares for
/// the hybrid group and X25519) meets a listener with the switch off, which takes the first of the
/// client's groups it has, P-384, and asks for that share in a `HelloRetryRequest`: one more round
/// trip, and the channel comes up.
#[test]
fn clu_001_cluster_tls_without_post_quantum_agrees_a_classic_group() {
    let both_off = cluster_negotiation(false, false);
    assert_eq!(
        both_off,
        (
            Some(NamedGroup::secp384r1),
            Some(HandshakeKind::Full),
            Some(HandshakeKind::Full)
        )
    );
    let client_off = cluster_negotiation(false, true);
    assert_eq!(
        client_off,
        (
            Some(NamedGroup::secp384r1),
            Some(HandshakeKind::Full),
            Some(HandshakeKind::Full)
        ),
        "a client without the switch sends no ML-KEM share, so a listener with it takes P-384"
    );
    let server_off = cluster_negotiation(true, false);
    assert_eq!(
        server_off,
        (
            Some(NamedGroup::secp384r1),
            Some(HandshakeKind::FullWithHelloRetryRequest),
            Some(HandshakeKind::FullWithHelloRetryRequest)
        ),
        "a listener without the group asks a client that offers it for P-384"
    );
}
