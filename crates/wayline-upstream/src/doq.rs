//! DNS over QUIC upstreams (REQ: UPS-002, RFC 9250; T7.7): `quic://host[:853]`.
//!
//! One QUIC connection per upstream, opened on first use and again after it closes (idle,
//! error, server restart); one bidirectional stream per query, so queries never wait on each
//! other. 0-RTT stays off: an early query could be replayed (`spec/04` §2).
//!
//! REQ: UPS-002 (ADR-213) — a query that finds the connection it reused gone (closed or reset by
//! the server, timed out, or its stream stopped before the query went out) is sent once more on
//! a new connection, within the same attempt. A query on a connection it just opened is not
//! (a server that refuses isn't asked twice), and neither is one whose stream the server reset:
//! that is the server's answer to that query.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::ServerName;
use tokio::sync::Mutex;

use crate::conn::ConnStats;
use crate::upstream::ExchangeError;

/// A query's length prefix plus the largest DNS message.
const MAX_RESPONSE: usize = 2 + 65_535;

/// Where to connect, resolved per connection (hostnames through bootstrap).
pub(crate) type Resolve = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SocketAddr, ExchangeError>> + Send>,
        > + Send
        + Sync,
>;

/// QUIC client endpoints, one per address family, made on first use (they need a runtime).
/// Shared by DoQ and DoH over HTTP/3.
#[derive(Debug, Default)]
pub(crate) struct Endpoints(Mutex<[Option<quinn::Endpoint>; 2]>);

impl Endpoints {
    pub(crate) async fn for_addr(
        &self,
        addr: SocketAddr,
    ) -> Result<quinn::Endpoint, ExchangeError> {
        let mut eps = self.0.lock().await;
        let i = usize::from(addr.is_ipv6());
        if eps[i].is_none() {
            let bind: SocketAddr = if addr.is_ipv6() {
                (Ipv6Addr::UNSPECIFIED, 0).into()
            } else {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            };
            eps[i] = Some(quinn::Endpoint::client(bind)?);
        }
        eps[i].clone().ok_or(ExchangeError::Unresolved)
    }
}

pub(crate) struct Doq {
    resolve: Resolve,
    client: quinn::ClientConfig,
    name: String,
    endpoints: Endpoints,
    conn: Mutex<Option<quinn::Connection>>,
    /// REQ: UPS-008 — the upstream's connection counters.
    stats: Arc<ConnStats>,
}

impl std::fmt::Debug for Doq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Doq")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// How a query on one connection failed.
enum Failed {
    /// The connection is gone (closed, reset, timed out), or stopped taking the query: worth
    /// one more try on a new connection when this one was reused.
    Connection(ExchangeError),
    /// Anything else, a stream the server reset included: final.
    Other(ExchangeError),
}

fn io(e: &dyn std::fmt::Display) -> ExchangeError {
    ExchangeError::Io(std::io::Error::other(e.to_string()))
}

impl Doq {
    pub(crate) fn new(
        resolve: Resolve,
        tls: Arc<rustls::ClientConfig>,
        name: &ServerName<'static>,
        idle: Duration,
        stats: Arc<ConnStats>,
    ) -> Result<Self, String> {
        let crypto =
            QuicClientConfig::try_from(tls).map_err(|e| format!("DoQ needs TLS 1.3: {e}"))?;
        let mut client = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_idle_timeout(quinn::IdleTimeout::try_from(idle).ok())
            .keep_alive_interval(None);
        client.transport_config(Arc::new(transport));
        Ok(Self {
            resolve,
            client,
            name: name.to_str().into_owned(),
            endpoints: Endpoints::default(),
            conn: Mutex::new(None),
            stats,
        })
    }

    /// The open connection and `true` (reused), or a new one and `false`.
    async fn connection(&self) -> Result<(quinn::Connection, bool), ExchangeError> {
        let mut slot = self.conn.lock().await;
        if let Some(c) = slot.as_ref().filter(|c| c.close_reason().is_none()) {
            return Ok((c.clone(), true));
        }
        let addr = (self.resolve)().await?;
        let endpoint = self.endpoints.for_addr(addr).await?;
        let conn = endpoint
            .connect_with(self.client.clone(), addr, &self.name)
            .map_err(|e| io(&e))?
            .await
            .map_err(|e| io(&e))?;
        *slot = Some(conn.clone());
        Ok((conn, false))
    }

    /// Forgets `conn` if it is still the one in use, so the next query opens a new one.
    async fn forget(&self, conn: &quinn::Connection) {
        let mut slot = self.conn.lock().await;
        if slot
            .as_ref()
            .is_some_and(|c| c.stable_id() == conn.stable_id())
        {
            *slot = None;
        }
    }

    /// One query (its ID already 0) and its answer.
    pub(crate) async fn exchange(&self, query: &[u8]) -> Result<Vec<u8>, ExchangeError> {
        let len = u16::try_from(query.len()).map_err(|_| ExchangeError::BadResponse)?;
        let mut framed = Vec::with_capacity(2 + query.len());
        framed.extend_from_slice(&len.to_be_bytes());
        framed.extend_from_slice(query);
        let mut retried = false;
        let data = loop {
            let (conn, reused) = self.connection().await?;
            match ask(&conn, &framed).await {
                Ok(data) => break data,
                Err(Failed::Connection(e)) => {
                    // A closed connection is replaced by the next query anyway; one that only
                    // stopped this stream is still open, so it's forgotten here.
                    if conn.close_reason().is_none() {
                        self.forget(&conn).await;
                    }
                    if !reused || retried {
                        return Err(e);
                    }
                    // REQ: UPS-002 (ADR-213) — the connection was reused and turned out to be
                    // gone (the server closed or forgot it, or it timed out): the same query,
                    // once more, on a new connection verified the same way, within this
                    // attempt's time.
                    retried = true;
                    self.stats.retry();
                    tracing::debug!(
                        server = %self.name,
                        error = %e,
                        "DoQ: the reused connection was gone; sending the query again on a new connection"
                    );
                }
                Err(Failed::Other(e)) => return Err(e),
            }
        };
        let (n, msg) = data
            .split_first_chunk::<2>()
            .ok_or(ExchangeError::BadResponse)?;
        if usize::from(u16::from_be_bytes(*n)) != msg.len() {
            return Err(ExchangeError::BadResponse);
        }
        Ok(msg.to_vec())
    }
}

/// One query on `conn`, on a stream of its own: the framed query out, the framed answer back.
async fn ask(conn: &quinn::Connection, framed: &[u8]) -> Result<Vec<u8>, Failed> {
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| Failed::Connection(io(&e)))?;
    send.write_all(framed).await.map_err(|e| match e {
        quinn::WriteError::ConnectionLost(_) | quinn::WriteError::Stopped(_) => {
            Failed::Connection(io(&e))
        }
        _ => Failed::Other(io(&e)),
    })?;
    send.finish().map_err(|e| Failed::Other(io(&e)))?;
    recv.read_to_end(MAX_RESPONSE).await.map_err(|e| match e {
        quinn::ReadToEndError::Read(quinn::ReadError::ConnectionLost(_)) => {
            Failed::Connection(io(&e))
        }
        _ => Failed::Other(io(&e)),
    })
}
