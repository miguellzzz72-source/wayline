//! Minimal HTTP/1.1 GET client for list downloads: rustls, conditional requests, redirects,
//! and a hard body-size cap. One connection per request (lists refresh daily; pooling would
//! only hold sockets open).

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    ACCEPT_ENCODING, ETAG, HOST, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, LOCATION,
    USER_AGENT,
};
use http::{Request, StatusCode, Uri};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const MAX_REDIRECTS: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolves list hostnames. The binary supplies one that never loops through our own
/// listeners (UPS-009 bootstrap rules); tests supply fixed answers.
pub trait Resolve: Send + Sync + 'static {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>>;
}

/// The OS resolver (`getaddrinfo` / musl's `/etc/resolv.conf` reader).
#[derive(Debug, Default)]
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, 0))
                .await
                .map_err(|e| format!("cannot resolve {host}: {e}"))?;
            Ok(addrs.map(|a| a.ip()).collect())
        })
    }
}

/// Validators from the previous download.
#[derive(Debug, Default, Clone)]
pub struct Conditional {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug)]
pub enum Response {
    /// 304: the stored copy is current.
    NotModified,
    /// 200 with the full body.
    Body {
        data: Vec<u8>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// A failed attempt, and whether trying again might help.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub message: String,
    pub retryable: bool,
}

impl HttpError {
    fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let proxy = self.proxy.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("Client")
            .field("user_agent", &self.user_agent)
            .field("proxy", &*proxy)
            .finish_non_exhaustive()
    }
}

/// HTTP client settings shared by all downloads.
#[derive(Clone)]
pub struct Client {
    tls: TlsConnector,
    resolver: Arc<dyn Resolve>,
    user_agent: String,
    /// Whether link-local and cloud-metadata addresses may be fetched ([`Client::allow_link_local`]).
    link_local: bool,
    /// The name the server's certificate is checked against, instead of the URL's host
    /// ([`Client::with_server_name`]).
    server_name: Option<String>,
    /// REQ: OPS-004 (ADR-240) — an outbound proxy for every request this client makes
    /// ([`Client::with_proxy`], updated live on reload via [`Client::set_proxy`]); none by default.
    proxy: Arc<RwLock<Option<super::proxy::Proxy>>>,
}

/// REQ: API-002, AGT-009 (review 06 q5) — addresses no list or integration needs and a
/// fetcher that takes URLs from an API mustn't reach: link-local (169.254.0.0/16, `fe80::/10`,
/// where cloud instances serve their metadata and credentials) and AWS's IPv6 metadata address.
pub(super) fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.to_ipv4_mapped().is_some_and(|v4| v4.is_link_local())
                || v6.segments()[0] & 0xffc0 == 0xfe80
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// REQ: OBS-010, API-002 (ADR-255) — whether `ip` is of the class a fetcher or a mail client
/// that takes its host from the configuration or an API doesn't connect to (the one [`Client`]
/// refuses unless `allow_link_local`): link-local, and the cloud metadata address. Loopback and
/// private ranges are not in it.
#[must_use]
pub fn is_link_local_or_metadata(ip: IpAddr) -> bool {
    link_local(ip)
}

impl Client {
    /// Trusts the built-in Mozilla roots (no CA files needed in a scratch image) plus
    /// `extra_roots` (private list servers, tests).
    pub fn new(
        resolver: Arc<dyn Resolve>,
        extra_roots: &[CertificateDer<'static>],
    ) -> Result<Self, String> {
        Self::with_provider(resolver, extra_roots, wayline_net::tls::process_provider())
    }

    /// REQ: FLT-004, UPS-001 (ADR-247) — [`Client::new`] with the hybrid post-quantum key exchange
    /// on or off, whatever the process default is.
    pub fn new_with(
        resolver: Arc<dyn Resolve>,
        extra_roots: &[CertificateDer<'static>],
        post_quantum: bool,
    ) -> Result<Self, String> {
        Self::with_provider(
            resolver,
            extra_roots,
            wayline_net::tls::crypto_provider(post_quantum),
        )
    }

    fn with_provider(
        resolver: Arc<dyn Resolve>,
        extra_roots: &[CertificateDer<'static>],
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> Result<Self, String> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for der in extra_roots {
            roots.add(der.clone()).map_err(|e| e.to_string())?;
        }
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: TlsConnector::from(Arc::new(cfg)),
            resolver,
            user_agent: format!(
                "Wayline/{} (+https://github.com/miguellzzz72-source/wayline)",
                env!("CARGO_PKG_VERSION")
            ),
            link_local: false,
            server_name: None,
            proxy: Arc::new(RwLock::new(None)),
        })
    }

    /// Allows fetching from link-local addresses (refused by default: see [`link_local`]),
    /// for a list hosted on such an address (`[filter] allow_link_local_urls`).
    #[must_use]
    pub fn allow_link_local(mut self, allow: bool) -> Self {
        self.link_local = allow;
        self
    }

    /// REQ: T8.2 — checks the server's certificate against `name` instead of the URL's host
    /// (also sent as SNI), for every request this client makes. A UniFi console's
    /// self-signed certificate names `unifi.local`, never its address: with this and the
    /// certificate as `tls_ca`, it's verified while connecting by address.
    #[must_use]
    pub fn with_server_name(mut self, name: Option<&str>) -> Self {
        self.server_name = name.map(str::to_owned);
        self
    }

    /// REQ: OPS-004 (ADR-240) — sends every request through `proxy` (an HTTP CONNECT or
    /// SOCKS5 proxy). The update check and the list fetcher set this from `[outbound] proxy`; other callers leave
    /// it unset and connect directly.
    #[must_use]
    pub fn with_proxy(self, proxy: Option<super::proxy::Proxy>) -> Self {
        self.set_proxy(proxy);
        self
    }

    /// REQ: OPS-004, FLT-004 (ADR-240) — updates the outbound proxy for subsequent requests
    /// (used on config reload and cluster sync so the list fetcher doesn't need a restart).
    pub fn set_proxy(&self, proxy: Option<super::proxy::Proxy>) {
        *self.proxy.write().unwrap_or_else(PoisonError::into_inner) = proxy;
    }

    /// The TLS name for a connection to `bare_host`.
    fn tls_name(&self, bare_host: &str) -> Result<ServerName<'static>, HttpError> {
        let name = self.server_name.as_deref().unwrap_or(bare_host);
        ServerName::try_from(name.to_owned())
            .map_err(|e| HttpError::fatal(format!("invalid TLS name {name}: {e}")))
    }

    /// A client that also trusts the certificates in the PEM file at `path` (a self-signed
    /// router console, a private CA).
    pub fn with_ca_file(resolver: Arc<dyn Resolve>, path: &str) -> Result<Self, String> {
        use rustls::pki_types::pem::PemObject;
        let roots = CertificateDer::pem_file_iter(path)
            .map_err(|e| format!("{path}: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{path}: {e}"))?;
        Self::new(resolver, &roots)
    }

    /// REQ: T8.2 (ADR-208) — a router console's client: [`Client::with_ca_file`], and a server
    /// certificate that is one of the file's, byte for byte, is accepted even where the chain
    /// check refuses it: a FRITZ!Box's self-signed certificate is marked as a CA, and webpki won't
    /// take a CA as the server's own (`CaUsedAsEndEntity`). An exact copy pins that one
    /// certificate, whatever its dates, key usage or CA flag; it must still name the server, and
    /// the handshake signature is still checked. For routers only: every other client built from
    /// a CA file uses [`Client::with_ca_file`], whose chain check is whole.
    pub fn with_pinned_ca_file(resolver: Arc<dyn Resolve>, path: &str) -> Result<Self, String> {
        use rustls::pki_types::pem::PemObject;
        let pins = CertificateDer::pem_file_iter(path)
            .map_err(|e| format!("{path}: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{path}: {e}"))?;
        let provider = wayline_net::tls::process_provider();
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for der in &pins {
            roots.add(der.clone()).map_err(|e| format!("{path}: {e}"))?;
        }
        let chain = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::clone(&provider),
        )
        .build()
        .map_err(|e| format!("{path}: {e}"))?;
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned { chain, pins }))
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: TlsConnector::from(Arc::new(cfg)),
            ..Self::new(resolver, &[])?
        })
    }

    /// A client that skips certificate verification (signatures are still checked, so the
    /// handshake is sound, but not the server's identity): only for the explicit
    /// `tls_insecure_skip_verify` of router integrations with self-signed consoles.
    pub fn insecure(resolver: Arc<dyn Resolve>) -> Result<Self, String> {
        let provider = wayline_net::tls::process_provider();
        let mut cfg = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: TlsConnector::from(Arc::new(cfg)),
            resolver,
            user_agent: format!(
                "Wayline/{} (+https://github.com/miguellzzz72-source/wayline)",
                env!("CARGO_PKG_VERSION")
            ),
            link_local: false,
            server_name: None,
            proxy: Arc::new(RwLock::new(None)),
        })
    }

    /// GETs `url`, following up to 5 redirects (never from https to http), and fails once
    /// the body exceeds `max_bytes`. The caller applies the overall timeout.
    pub async fn get(
        &self,
        url: &str,
        cond: &Conditional,
        max_bytes: u64,
    ) -> Result<Response, HttpError> {
        let mut uri: Uri = url
            .parse()
            .map_err(|e| HttpError::fatal(format!("invalid URL: {e}")))?;
        for _ in 0..=MAX_REDIRECTS {
            match self.get_once(&uri, cond, max_bytes).await? {
                Step::Done(r) => return Ok(r),
                Step::Redirect(location) => {
                    let next = resolve_location(&uri, &location)?;
                    if uri.scheme_str() == Some("https") && next.scheme_str() != Some("https") {
                        return Err(HttpError::fatal(format!(
                            "refusing redirect from https to {next}"
                        )));
                    }
                    uri = next;
                }
            }
        }
        Err(HttpError::fatal(format!(
            "more than {MAX_REDIRECTS} redirects"
        )))
    }

    async fn get_once(
        &self,
        uri: &Uri,
        cond: &Conditional,
        max_bytes: u64,
    ) -> Result<Step, HttpError> {
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            other => {
                return Err(HttpError::fatal(format!(
                    "unsupported scheme {}",
                    other.unwrap_or("(none)")
                )));
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| HttpError::fatal("URL has no host"))?;
        let bare_host = host.trim_start_matches('[').trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let tcp = self.connect(bare_host, port).await?;

        let path = uri.path_and_query().map_or("/", |p| p.as_str());
        let authority = uri.authority().map_or(host, |a| a.as_str());
        let mut req = Request::get(path)
            .header(HOST, authority)
            .header(USER_AGENT, &self.user_agent)
            // Lists are text; asking for identity keeps the size cap meaningful.
            .header(ACCEPT_ENCODING, "identity");
        if let Some(etag) = &cond.etag {
            req = req.header(IF_NONE_MATCH, etag);
        }
        if let Some(lm) = &cond.last_modified {
            req = req.header(IF_MODIFIED_SINCE, lm);
        }
        let req = req
            .body(Empty::<Bytes>::new())
            .map_err(|e| HttpError::fatal(format!("bad request: {e}")))?;

        let resp = if https {
            let name = self.tls_name(bare_host)?;
            let tls = self
                .tls
                .connect(name, tcp)
                .await
                .map_err(|e| HttpError::retry(format!("TLS with {bare_host}: {e}")))?;
            send(TokioIo::new(tls), req).await?
        } else {
            send(TokioIo::new(tcp), req).await?
        };

        let status = resp.status();
        let header = |name| {
            resp.headers()
                .get(name)
                .and_then(|v: &http::HeaderValue| v.to_str().ok())
                .map(str::to_owned)
        };
        if status == StatusCode::NOT_MODIFIED {
            return Ok(Step::Done(Response::NotModified));
        }
        if status.is_redirection() {
            return header(LOCATION)
                .map(Step::Redirect)
                .ok_or_else(|| HttpError::fatal(format!("{status} without a Location header")));
        }
        if !status.is_success() {
            let msg = format!("HTTP {status}");
            let retryable = status.is_server_error()
                || status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::REQUEST_TIMEOUT;
            return Err(HttpError {
                message: msg,
                retryable,
            });
        }
        refuse_compressed(header(http::header::CONTENT_ENCODING))?;
        let (etag, last_modified) = (header(ETAG), header(LAST_MODIFIED));
        if let Some(len) = resp
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            && len > max_bytes
        {
            return Err(HttpError::fatal(too_big(max_bytes)));
        }
        let mut body = resp.into_body();
        let mut data = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| HttpError::retry(format!("reading body: {e}")))?;
            if let Some(chunk) = frame.data_ref() {
                if data.len() as u64 + chunk.len() as u64 > max_bytes {
                    return Err(HttpError::fatal(too_big(max_bytes)));
                }
                data.extend_from_slice(chunk);
            }
        }
        Ok(Step::Done(Response::Body {
            data,
            etag,
            last_modified,
        }))
    }

    /// Sends one request as is (no redirects followed: OAuth endpoints must not redirect)
    /// and returns the whole response, failing past `max_bytes`. Used by OIDC sign-in
    /// (API-004) for discovery, keys, and the token exchange. The caller applies a timeout.
    pub async fn request(
        &self,
        req: http::Request<Vec<u8>>,
        max_bytes: u64,
    ) -> Result<http::Response<Vec<u8>>, HttpError> {
        let (parts, mut body) = self.request_stream(req).await?;
        let mut data = Vec::new();
        while let Some(chunk) = body.next_chunk().await {
            let chunk = chunk?;
            if data.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(HttpError::fatal(format!(
                    "response larger than {max_bytes} bytes"
                )));
            }
            data.extend_from_slice(&chunk);
        }
        Ok(http::Response::from_parts(parts, data))
    }

    /// REQ: FLT-017 — sends one request as [`Client::request`] does and returns the response
    /// head and its body to read as it arrives (a Kubernetes watch). The caller bounds each
    /// read with a timeout.
    pub async fn request_stream(
        &self,
        req: http::Request<Vec<u8>>,
    ) -> Result<(http::response::Parts, BodyStream), HttpError> {
        let (parts, body) = req.into_parts();
        let uri = parts.uri.clone();
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            other => {
                return Err(HttpError::fatal(format!(
                    "unsupported scheme {}",
                    other.unwrap_or("(none)")
                )));
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| HttpError::fatal("URL has no host"))?;
        let bare_host = host.trim_start_matches('[').trim_end_matches(']');
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let tcp = self.connect(bare_host, port).await?;
        let path = uri.path_and_query().map_or("/", |p| p.as_str());
        let authority = uri.authority().map_or(host, |a| a.as_str()).to_owned();
        let mut out = Request::builder().method(parts.method).uri(path);
        for (k, v) in &parts.headers {
            out = out.header(k, v);
        }
        let req = out
            .header(HOST, authority)
            .header(USER_AGENT, &self.user_agent)
            .body(http_body_util::Full::new(Bytes::from(body)))
            .map_err(|e| HttpError::fatal(format!("bad request: {e}")))?;
        let resp = if https {
            let name = self.tls_name(bare_host)?;
            let tls = self
                .tls
                .connect(name, tcp)
                .await
                .map_err(|e| HttpError::retry(format!("TLS with {bare_host}: {e}")))?;
            send(TokioIo::new(tls), req).await?
        } else {
            send(TokioIo::new(tcp), req).await?
        };
        let (parts, body) = resp.into_parts();
        Ok((parts, BodyStream(body)))
    }

    async fn connect(&self, host: &str, port: u16) -> Result<TcpStream, HttpError> {
        // REQ: OPS-004 (ADR-240) — through the configured proxy, which resolves a destination
        // name itself (so no lookup of it leaks here). A literal link-local target is still
        // refused; a name is left to the proxy, as a SOCKS5 proxy may resolve what this host
        // cannot.
        let proxy = self
            .proxy
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(proxy) = proxy {
            if !self.link_local && host.parse::<IpAddr>().is_ok_and(link_local) {
                return Err(HttpError::fatal(format!(
                    "{host} is a link-local or cloud-metadata address: refused (set [filter] allow_link_local_urls = true for a list hosted there)"
                )));
            }
            let tcp = self
                .connect_direct(proxy.host(), proxy.port(), false)
                .await?;
            return match tokio::time::timeout(CONNECT_TIMEOUT, proxy.tunnel(tcp, host, port)).await
            {
                Ok(Ok(s)) => Ok(s),
                Ok(Err(e)) => Err(HttpError::retry(format!(
                    "proxy {}: {e}",
                    proxy_debug_host(&proxy)
                ))),
                Err(_) => Err(HttpError::retry(format!(
                    "proxy {}: the tunnel timed out",
                    proxy_debug_host(&proxy)
                ))),
            };
        }
        self.connect_direct(host, port, !self.link_local).await
    }

    /// Connects to `host:port` directly, resolving it here. `guard_link_local`: refuse the
    /// link-local and cloud-metadata addresses of [`link_local`] (not for the proxy itself,
    /// which the operator chose).
    async fn connect_direct(
        &self,
        host: &str,
        port: u16,
        guard_link_local: bool,
    ) -> Result<TcpStream, HttpError> {
        let mut ips = match host.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => self
                .resolver
                .resolve(host)
                .await
                .map_err(HttpError::retry)?,
        };
        if ips.is_empty() {
            return Err(HttpError::retry(format!("{host} has no addresses")));
        }
        // REQ: API-002, AGT-009 (review 06 q5) — checked on the resolved address, at every
        // redirect hop, so neither a name nor a redirect gets around it.
        if guard_link_local {
            ips.retain(|ip| !link_local(*ip));
            if ips.is_empty() {
                return Err(HttpError::fatal(format!(
                    "{host} is a link-local or cloud-metadata address: refused (set [filter] allow_link_local_urls = true for a list hosted there)"
                )));
            }
        }
        let mut last = String::new();
        for ip in ips {
            let addr = SocketAddr::new(ip, port);
            match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(Ok(s)) => return Ok(s),
                Ok(Err(e)) => last = format!("connect {addr}: {e}"),
                Err(_) => last = format!("connect {addr}: timed out"),
            }
        }
        Err(HttpError::retry(last))
    }
}

enum Step {
    Done(Response),
    Redirect(String),
}

/// A response body read as it arrives ([`Client::request_stream`]).
#[derive(Debug)]
pub struct BodyStream(hyper::body::Incoming);

impl BodyStream {
    /// The next piece of the body; `None` at its end.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, HttpError>> {
        loop {
            match self.0.frame().await? {
                Ok(f) => {
                    if let Ok(d) = f.into_data() {
                        return Some(Ok(d));
                    }
                }
                Err(e) => return Some(Err(HttpError::retry(format!("reading body: {e}")))),
            }
        }
    }
}

async fn send<I, B>(
    io: I,
    req: Request<B>,
) -> Result<http::Response<hyper::body::Incoming>, HttpError>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| HttpError::retry(format!("HTTP handshake: {e}")))?;
    // The connection task ends when the response body is consumed or dropped.
    tokio::spawn(async move {
        let _ = conn.await;
    });
    sender
        .send_request(req)
        .await
        .map_err(|e| HttpError::retry(format!("request: {e}")))
}

/// REQ: FLT-004 — a server that ignores `Accept-Encoding: identity` and compresses anyway
/// would hand the parser a binary blob (and make the size cap meaningless): refused, so the
/// last good copy stays.
fn refuse_compressed(encoding: Option<String>) -> Result<(), HttpError> {
    match encoding {
        Some(enc) if !enc.trim().eq_ignore_ascii_case("identity") => Err(HttpError::fatal(
            format!("compressed response (Content-Encoding: {enc}); lists must be sent as is"),
        )),
        _ => Ok(()),
    }
}

/// `proxy` for an error message: its host and port, never its credentials.
fn proxy_debug_host(proxy: &super::proxy::Proxy) -> String {
    if proxy.host().parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{}]:{}", proxy.host(), proxy.port())
    } else {
        format!("{}:{}", proxy.host(), proxy.port())
    }
}

fn too_big(max: u64) -> String {
    format!("larger than the {max}-byte limit (raise max_bytes for this list)")
}

/// Absolute or relative `Location` against the current URI.
fn resolve_location(base: &Uri, location: &str) -> Result<Uri, HttpError> {
    let bad =
        |e: &dyn std::fmt::Display| HttpError::fatal(format!("bad redirect `{location}`: {e}"));
    if location.contains("://") {
        return location.parse().map_err(|e| bad(&e));
    }
    let scheme = base.scheme_str().unwrap_or("https");
    let authority = base.authority().map_or("", |a| a.as_str());
    let path = if location.starts_with("//") {
        return format!("{scheme}:{location}").parse().map_err(|e| bad(&e));
    } else if location.starts_with('/') {
        location.to_owned()
    } else {
        let dir = base.path().rsplit_once('/').map_or("", |(d, _)| d);
        format!("{dir}/{location}")
    };
    format!("{scheme}://{authority}{path}")
        .parse()
        .map_err(|e| bad(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A resolver that sends every name to the cloud metadata address.
    struct Metadata;

    impl Resolve for Metadata {
        fn resolve<'a>(
            &'a self,
            _host: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>,
        > {
            Box::pin(async { Ok(vec![IpAddr::from([169, 254, 169, 254])]) })
        }
    }

    // REQ: API-002, AGT-009 (review 06 q5) — link-local and metadata addresses are refused by
    // address, whatever name leads there, unless allowed.
    #[tokio::test]
    async fn api_002_link_local_addresses_are_refused() {
        assert!(link_local(IpAddr::from([169, 254, 169, 254])));
        assert!(link_local("fe80::1".parse().unwrap()));
        assert!(link_local("fd00:ec2::254".parse().unwrap()));
        assert!(link_local("::ffff:169.254.1.1".parse().unwrap()));
        assert!(
            !link_local(IpAddr::from([192, 168, 1, 5])),
            "a LAN list is fine"
        );
        assert!(!link_local("fd00::5".parse().unwrap()));
        // The public name of the same test (a mail client uses it): the same class, no wider.
        assert!(is_link_local_or_metadata(
            "169.254.169.254".parse().unwrap()
        ));
        assert!(is_link_local_or_metadata(
            "::ffff:169.254.169.254".parse().unwrap()
        ));
        assert!(!is_link_local_or_metadata("127.0.0.1".parse().unwrap()));
        assert!(!is_link_local_or_metadata("10.0.0.5".parse().unwrap()));
        assert!(!is_link_local_or_metadata("::1".parse().unwrap()));
        let client = Client::new(Arc::new(Metadata), &[]).unwrap();
        let e = client
            .get(
                "http://metadata.example/latest",
                &Conditional::default(),
                1024,
            )
            .await
            .unwrap_err();
        assert!(format!("{e:?}").contains("link-local"), "{e:?}");
    }

    #[test]
    fn redirect_locations() {
        let base: Uri = "https://lists.example.com/a/b/list.txt?x=1"
            .parse()
            .unwrap();
        let r = |l| resolve_location(&base, l).unwrap().to_string();
        assert_eq!(
            r("https://cdn.example.net/l.txt"),
            "https://cdn.example.net/l.txt"
        );
        assert_eq!(r("/other.txt"), "https://lists.example.com/other.txt");
        assert_eq!(r("next.txt"), "https://lists.example.com/a/b/next.txt");
        assert_eq!(r("//mirror.example.org/l"), "https://mirror.example.org/l");
    }

    /// REQ: T8.2 (ADR-208) — a self-signed certificate marked as a CA (a FRITZ!Box's) fails the
    /// chain check as the server's own, and passes as an exact copy of a pinned one that names
    /// the server; another such certificate, or another name, still fails.
    #[test]
    fn t8_2_a_pinned_ca_certificate_is_accepted_as_the_server_s_own() {
        use rustls::client::danger::ServerCertVerifier as _;
        let ca_cert = || {
            let mut params = rcgen::CertificateParams::new(vec!["fritz.box".to_owned()]).unwrap();
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().clone()
        };
        let (pinned, other) = (ca_cert(), ca_cert());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        roots.add(pinned.clone()).unwrap();
        let chain =
            rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
        let name = ServerName::try_from("fritz.box").unwrap();
        let now = rustls::pki_types::UnixTime::now();
        let check = |v: &dyn rustls::client::danger::ServerCertVerifier,
                     cert: &CertificateDer<'_>| {
            v.verify_server_cert(cert, &[], &name, &[], now).is_ok()
        };
        assert!(
            !check(chain.as_ref(), &pinned),
            "webpki refuses a CA as the server's own"
        );
        let verifier = Pinned {
            chain,
            pins: vec![pinned.clone()],
        };
        assert!(check(&verifier, &pinned));
        assert!(!check(&verifier, &other));
        let elsewhere = ServerName::try_from("other.test").unwrap();
        assert!(
            verifier
                .verify_server_cert(&pinned, &[], &elsewhere, &[], now)
                .is_err(),
            "a pinned certificate still has to name the server"
        );
    }
}

/// REQ: T8.2 (ADR-208) — the chain check, or an exact copy of a pinned certificate.
#[derive(Debug)]
struct Pinned {
    chain: Arc<rustls::client::WebPkiServerVerifier>,
    pins: Vec<CertificateDer<'static>>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        match self
            .chain
            .verify_server_cert(end_entity, intermediates, server_name, ocsp, now)
        {
            // The pin stands in for the chain, not for the name: it must still name the server.
            Err(_) if self.pins.iter().any(|p| p.as_ref() == end_entity.as_ref()) => {
                let cert = rustls::server::ParsedCertificate::try_from(end_entity)?;
                rustls::client::verify_server_name(&cert, server_name)?;
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
            other => other,
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.chain.supported_verify_schemes()
    }
}

/// Accepts any server certificate (see [`Client::insecure`]).
#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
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
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
