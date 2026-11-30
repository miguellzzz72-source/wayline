//! DNS over HTTPS over HTTP/3 upstreams (REQ: UPS-002; T7.8): `h3://host/path`, or an
//! `https://` upstream with `http_version = "3"`.
//!
//! One QUIC connection per upstream with an HTTP/3 session on it, opened on first use and again
//! after it closes; every query is its own request (`POST application/dns-message`, ID 0), so
//! they run side by side.
//!
//! REQ: UPS-002 (ADR-213) — a request that finds the connection it reused gone (closed or reset
//! by the server, timed out) or closing (GOAWAY) is sent once more on a new connection, within
//! the same attempt; not on a connection it just opened, and not when the server reset the
//! request's stream.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::ServerName;
use tokio::sync::Mutex;

use crate::doq::{Endpoints, Resolve};
use crate::upstream::ExchangeError;

const DNS_MESSAGE: &str = "application/dns-message";
const MAX_RESPONSE: usize = 65_535;

type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;

pub(crate) struct Doh3 {
    resolve: Resolve,
    client: quinn::ClientConfig,
    name: String,
    uri: String,
    headers: Vec<(http::HeaderName, http::HeaderValue)>,
    endpoints: Endpoints,
    session: Mutex<Option<(quinn::Connection, Sender)>>,
}

impl std::fmt::Debug for Doh3 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Doh3")
            .field("uri", &self.uri)
            .finish_non_exhaustive()
    }
}

fn io(e: &dyn std::fmt::Display) -> ExchangeError {
    ExchangeError::Io(std::io::Error::other(e.to_string()))
}

/// How a request on one connection failed.
enum Failed {
    /// The connection is gone, or the server is closing it: worth one more try on a new
    /// connection when this one was reused.
    Connection(ExchangeError),
    /// Anything else, a request stream the server reset included: final.
    Other(ExchangeError),
}

fn failed(e: &h3::error::StreamError) -> Failed {
    match e {
        h3::error::StreamError::ConnectionError { .. }
        | h3::error::StreamError::RemoteClosing { .. } => Failed::Connection(io(e)),
        _ => Failed::Other(io(e)),
    }
}

impl Doh3 {
    pub(crate) fn new(
        resolve: Resolve,
        tls: Arc<rustls::ClientConfig>,
        name: &ServerName<'static>,
        authority: &str,
        path: &str,
        headers: &[(String, String)],
        idle: Duration,
    ) -> Result<Self, String> {
        let crypto =
            QuicClientConfig::try_from(tls).map_err(|e| format!("HTTP/3 needs TLS 1.3: {e}"))?;
        let mut client = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport.max_idle_timeout(quinn::IdleTimeout::try_from(idle).ok());
        client.transport_config(Arc::new(transport));
        let headers = headers
            .iter()
            .map(|(k, v)| {
                Ok((
                    http::HeaderName::try_from(k.as_str())
                        .map_err(|e| format!("header `{k}`: {e}"))?,
                    http::HeaderValue::try_from(v.as_str())
                        .map_err(|e| format!("header `{k}`: {e}"))?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Self {
            resolve,
            client,
            name: name.to_str().into_owned(),
            uri: format!("https://{authority}{path}"),
            headers,
            endpoints: Endpoints::default(),
            session: Mutex::new(None),
        })
    }

    /// The open HTTP/3 session and `true` (reused), or a new one and `false`.
    async fn sender(&self) -> Result<(quinn::Connection, Sender, bool), ExchangeError> {
        let mut slot = self.session.lock().await;
        if let Some((c, s)) = slot.as_ref()
            && c.close_reason().is_none()
        {
            return Ok((c.clone(), s.clone(), true));
        }
        let addr: SocketAddr = (self.resolve)().await?;
        let endpoint = self.endpoints.for_addr(addr).await?;
        let conn = endpoint
            .connect_with(self.client.clone(), addr, &self.name)
            .map_err(|e| io(&e))?
            .await
            .map_err(|e| io(&e))?;
        let (mut driver, send) = h3::client::new(h3_quinn::Connection::new(conn.clone()))
            .await
            .map_err(|e| io(&e))?;
        // The session's own work (settings, GOAWAY); it ends when the connection does.
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });
        *slot = Some((conn.clone(), send.clone()));
        Ok((conn, send, false))
    }

    /// Forgets `conn`'s session if it is still the one in use, so the next query opens a new
    /// one.
    async fn forget(&self, conn: &quinn::Connection) {
        let mut slot = self.session.lock().await;
        if slot
            .as_ref()
            .is_some_and(|(c, _)| c.stable_id() == conn.stable_id())
        {
            *slot = None;
        }
    }

    /// One query (ID 0) and its answer.
    pub(crate) async fn exchange(&self, query: &[u8]) -> Result<Vec<u8>, ExchangeError> {
        let body = Bytes::copy_from_slice(query);
        let mut retried = false;
        loop {
            let (conn, send, reused) = self.sender().await?;
            match self.request(send, body.clone()).await {
                Ok(answer) => return Ok(answer),
                Err(Failed::Connection(e)) => {
                    self.forget(&conn).await;
                    if !reused || retried {
                        return Err(e);
                    }
                    // REQ: UPS-002 (ADR-213) — the reused connection was gone or closing: the
                    // same query, once more, on a new connection, within this attempt's time.
                    retried = true;
                    tracing::debug!(
                        uri = %self.uri,
                        error = %e,
                        "DoH3: the reused connection was gone; sending the query again on a new connection"
                    );
                }
                Err(Failed::Other(e)) => return Err(e),
            }
        }
    }

    /// One request on `send`'s connection.
    async fn request(&self, mut send: Sender, body: Bytes) -> Result<Vec<u8>, Failed> {
        let mut req = http::Request::post(&self.uri)
            .header(http::header::CONTENT_TYPE, DNS_MESSAGE)
            .header(http::header::ACCEPT, DNS_MESSAGE);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        let req = req.body(()).map_err(|e| Failed::Other(io(&e)))?;
        let mut stream = send.send_request(req).await.map_err(|e| failed(&e))?;
        stream.send_data(body).await.map_err(|e| failed(&e))?;
        stream.finish().await.map_err(|e| failed(&e))?;
        let resp = stream.recv_response().await.map_err(|e| failed(&e))?;
        if resp.status() != http::StatusCode::OK {
            return Err(Failed::Other(ExchangeError::BadResponse));
        }
        let mut out = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.map_err(|e| failed(&e))? {
            if out.len() + chunk.remaining() > MAX_RESPONSE {
                return Err(Failed::Other(ExchangeError::BadResponse));
            }
            while chunk.has_remaining() {
                let part = chunk.chunk();
                out.extend_from_slice(part);
                let n = part.len();
                chunk.advance(n);
            }
        }
        Ok(out)
    }
}
