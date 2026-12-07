//! Shared by the QUIC listener tests. quinn doesn't say which key-exchange group a connection
//! agreed or whether it took a `HelloRetryRequest` round trip, so these tests run the handshake of
//! a client TLS config against a listener's server TLS config between two in-memory ends and read
//! both from rustls.

use std::sync::Arc;

use rustls::{HandshakeKind, NamedGroup};
use rustls_pki_types::ServerName;

/// What the two ends of one handshake report.
#[derive(Debug, PartialEq)]
pub(crate) struct Negotiated {
    /// The key-exchange group the client reports.
    pub(crate) group: Option<NamedGroup>,
    /// The kind of handshake the client reports: a plain full one, or one with a
    /// `HelloRetryRequest`.
    pub(crate) client_kind: Option<HandshakeKind>,
    /// The same, as the listener's TLS reports it.
    pub(crate) server_kind: Option<HandshakeKind>,
}

/// Runs a QUIC TLS handshake between a client with `client` and a listener's `server` config.
pub(crate) fn quic_negotiation(
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
) -> Negotiated {
    let name = ServerName::try_from("kids.dns.test".to_owned()).unwrap();
    let mut c =
        rustls::quic::ClientConnection::new(client, rustls::quic::Version::V1, name, vec![1, 2, 3])
            .unwrap();
    let mut s =
        rustls::quic::ServerConnection::new(server, rustls::quic::Version::V1, vec![4, 5]).unwrap();
    for _ in 0..16 {
        let mut flight = Vec::new();
        c.write_hs(&mut flight);
        if !flight.is_empty() {
            s.read_hs_in_space(&flight, rustls::quic::Space::Initial)
                .unwrap();
        }
        let mut flight = Vec::new();
        s.write_hs(&mut flight);
        if !flight.is_empty() {
            c.read_hs_in_space(&flight, rustls::quic::Space::Initial)
                .unwrap();
        }
        if !c.is_handshaking() && !s.is_handshaking() {
            break;
        }
    }
    assert!(
        !c.is_handshaking() && !s.is_handshaking(),
        "the handshake didn't finish"
    );
    Negotiated {
        group: c
            .negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name),
        client_kind: c.handshake_kind(),
        server_kind: s.handshake_kind(),
    }
}
