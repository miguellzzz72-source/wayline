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
