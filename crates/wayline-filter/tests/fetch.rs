//! REQ: FLT-004 — list fetcher against a scripted local HTTP(S) server.

#![allow(clippy::unwrap_used, clippy::format_push_string)]

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use wayline_filter::fetch::{
    Client, FetchSettings, Fetcher, ListMeta, ListSource, ListSpec, Outcome, Resolve, Store,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;

// ---------------------------------------------------------------- scripted server

#[derive(Debug, Clone)]
struct Req {
    path: String,
    headers: HashMap<String, String>,
}

#[derive(Clone, Default)]
struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    delay: Duration,
    /// Omit Content-Length and close after the body (forces streaming size checks).
    no_length: bool,
}

fn ok(body: &str) -> Reply {
    Reply {
        status: 200,
        body: body.as_bytes().to_vec(),
        ..Reply::default()
    }
}

fn status(code: u16) -> Reply {
    Reply {
        status: code,
        ..Reply::default()
    }
}

impl Reply {
    fn header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
}

type Handler = Arc<dyn Fn(&Req, usize) -> Reply + Send + Sync>;

struct Server {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Req>>>,
    max_in_flight: Arc<AtomicUsize>,
}

impl Server {
    fn url(&self, scheme: &str, host: &str, path: &str) -> String {
        format!("{scheme}://{host}:{}{path}", self.addr.port())
    }
    fn requests(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }
}

async fn serve(handler: Handler, tls: Option<tokio_rustls::TlsAcceptor>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let (reqs, inf, maxf) = (requests.clone(), in_flight, max_in_flight.clone());
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let (handler, reqs, inf, maxf, tls) = (
                handler.clone(),
                reqs.clone(),
                inf.clone(),
                maxf.clone(),
                tls.clone(),
            );
            tokio::spawn(async move {
                match tls {
                    Some(acceptor) => {
                        if let Ok(s) = acceptor.accept(sock).await {
                            handle(s, handler, reqs, inf, maxf).await;
                        }
                    }
                    None => handle(sock, handler, reqs, inf, maxf).await,
                }
            });
        }
    });
    Server {
        addr,
        requests,
        max_in_flight,
    }
}

async fn handle<S: AsyncRead + AsyncWrite + Unpin>(
    mut s: S,
    handler: Handler,
    reqs: Arc<Mutex<Vec<Req>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match s.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut lines = text.split("\r\n");
    let path = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or("/")
        .to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_owned()))
        .collect();
    let req = Req { path, headers };
    let n = {
        let mut r = reqs.lock().unwrap();
        r.push(req.clone());
        r.len()
    };
    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    max_in_flight.fetch_max(now, Ordering::SeqCst);
    let reply = handler(&req, n);
    tokio::time::sleep(reply.delay).await;
    in_flight.fetch_sub(1, Ordering::SeqCst);

    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", reply.status);
    if !reply.no_length {
        head.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
    }
    for (k, v) in &reply.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = s.write_all(head.as_bytes()).await;
    let _ = s.write_all(&reply.body).await;
    let _ = s.shutdown().await;
}

// ---------------------------------------------------------------- fetcher setup

/// Every name resolves to loopback.
struct Loopback;

impl Resolve for Loopback {
    fn resolve<'a>(
        &'a self,
        _host: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<IpAddr>, String>> + Send + 'a>> {
        Box::pin(async { Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]) })
    }
}

fn settings() -> FetchSettings {
    FetchSettings {
        concurrency: 4,
        timeout: Duration::from_secs(5),
        retries: 2,
        backoff: Duration::from_millis(10),
        settle: Duration::from_secs(10),
        max_invalid_percent: 50,
        max_shrink_percent: 50,
    }
}

fn fetcher(
    dir: &std::path::Path,
    settings: FetchSettings,
    roots: &[CertificateDer<'static>],
) -> Arc<Fetcher> {
    let client = Client::new(Arc::new(Loopback), roots).unwrap();
    Arc::new(Fetcher::new(Store::open(dir).unwrap(), client, settings))
}

fn spec(name: &str, url: String) -> ListSpec {
    ListSpec {
        name: name.into(),
        source: ListSource::Url(url),
        refresh: Duration::from_hours(24),
        max_bytes: 1024,
        enabled: true,
    }
}

fn handler(f: impl Fn(&Req, usize) -> Reply + Send + Sync + 'static) -> Handler {
    Arc::new(f)
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn flt_004_download_then_conditional_get() {
    let srv = serve(
        handler(|req, _| {
            if req.headers.get("if-none-match").map(String::as_str) == Some("\"v1\"") {
                status(304)
            } else {
                ok("ads.example.com\ntracker.example.net\n")
                    .header("ETag", "\"v1\"")
                    .header("Last-Modified", "Sat, 03 Oct 2026 00:00:00 GMT")
            }
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let s = spec("l", srv.url("http", "lists.test", "/l.txt"));

    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    assert_eq!(
        f.store().read_source("l").unwrap(),
        b"ads.example.com\ntracker.example.net\n"
    );
    assert_eq!(f.refresh_one(&s).await, Outcome::Unchanged);

    let reqs = srv.requests();
    assert_eq!(reqs.len(), 2);
    assert!(!reqs[0].headers.contains_key("if-none-match"));
    assert_eq!(reqs[1].headers["if-none-match"], "\"v1\"");
    assert_eq!(
        reqs[1].headers["if-modified-since"],
        "Sat, 03 Oct 2026 00:00:00 GMT"
    );
    assert_eq!(reqs[1].headers["accept-encoding"], "identity");
    assert!(reqs[1].headers["user-agent"].starts_with("Wayline/"));
    assert_eq!(
        reqs[1].headers["host"],
        format!("lists.test:{}", srv.addr.port())
    );

    let status = f.status();
    let meta = &status[0].1;
    assert_eq!((meta.bytes, meta.lines), (36, 2));
    assert!(meta.last_success.is_some() && meta.last_error.is_none());
}

#[tokio::test]
async fn flt_004_identical_content_without_validators_is_unchanged() {
    let srv = serve(
        handler(|_, n| ok(if n < 3 { "a.com\n" } else { "b.com\n" })),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let s = spec("l", srv.url("http", "lists.test", "/"));
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    assert_eq!(f.refresh_one(&s).await, Outcome::Unchanged);
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    assert_eq!(f.store().read_source("l").unwrap(), b"b.com\n");
}

#[tokio::test]
async fn flt_004_size_cap_keeps_last_good() {
    let big = "x".repeat(2000);
    let srv = serve(
        handler(move |req, _| match req.path.as_str() {
            "/small" => ok("a.com\n"),
            "/big" => ok(&big),
            _ => Reply {
                no_length: true,
                ..ok(&big)
            },
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    assert_eq!(
        f.refresh_one(&spec("l", srv.url("http", "h", "/small")))
            .await,
        Outcome::Updated
    );
    for path in ["/big", "/streamed"] {
        let Outcome::Failed(e) = f.refresh_one(&spec("l", srv.url("http", "h", path))).await else {
            panic!("{path}: oversized list accepted");
        };
        assert!(e.contains("1024-byte limit"), "{e}");
        assert_eq!(
            f.store().read_source("l").unwrap(),
            b"a.com\n",
            "last good kept"
        );
    }
    // Oversize isn't retried: one request per attempt.
    assert_eq!(srv.requests().len(), 3);
}

#[tokio::test]
async fn flt_004_retries_server_errors_not_client_errors() {
    let srv = serve(
        handler(|req, n| match req.path.as_str() {
            "/flaky" if n <= 2 => status(503),
            "/flaky" => ok("a.com\n"),
            _ => status(404),
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    assert_eq!(
        f.refresh_one(&spec("a", srv.url("http", "h", "/flaky")))
            .await,
        Outcome::Updated
    );
    assert_eq!(srv.requests().len(), 3, "two 503s, then success");

    let Outcome::Failed(e) = f
        .refresh_one(&spec("b", srv.url("http", "h", "/gone")))
        .await
    else {
        panic!("404 accepted");
    };
    assert!(e.contains("404"), "{e}");
    assert_eq!(srv.requests().len(), 4, "404 is not retried");
    let meta = f.status().into_iter().find(|(n, _)| n == "b").unwrap().1;
    assert_eq!(meta.consecutive_failures, 1);
    assert!(!meta.has_content());
}

#[tokio::test]
async fn flt_004_timeout_is_retried_then_fails() {
    let srv = serve(
        handler(|_, _| Reply {
            delay: Duration::from_secs(3),
            ..ok("a.com\n")
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp.path(),
        FetchSettings {
            timeout: Duration::from_millis(200),
            retries: 1,
            ..settings()
        },
        &[],
    );
    let Outcome::Failed(e) = f.refresh_one(&spec("l", srv.url("http", "h", "/"))).await else {
        panic!("slow server accepted");
    };
    assert!(e.contains("timed out"), "{e}");
    assert_eq!(srv.requests().len(), 2);
}

#[tokio::test]
async fn flt_004_redirects_and_html_rejection() {
    let srv = serve(
        handler(|req, _| match req.path.as_str() {
            "/old" => status(301).header("Location", "/new"),
            "/new" => ok("a.com\n"),
            "/portal" => ok("\n<!DOCTYPE html>\n<html><body>Please log in</body></html>"),
            _ => status(404),
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    assert_eq!(
        f.refresh_one(&spec("l", srv.url("http", "h", "/old")))
            .await,
        Outcome::Updated
    );
    let Outcome::Failed(e) = f
        .refresh_one(&spec("l", srv.url("http", "h", "/portal")))
        .await
    else {
        panic!("HTML accepted");
    };
    assert!(e.contains("HTML"), "{e}");
    assert_eq!(f.store().read_source("l").unwrap(), b"a.com\n");
}

fn tls_pair() -> (tokio_rustls::TlsAcceptor, CertificateDer<'static>) {
    let ck = rcgen::generate_simple_self_signed(vec!["lists.test".to_owned()]).unwrap();
    let cert = CertificateDer::from(ck.cert.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    (tokio_rustls::TlsAcceptor::from(Arc::new(cfg)), cert)
}

#[tokio::test]
async fn flt_004_https_verifies_and_refuses_downgrade() {
    let (acceptor, cert) = tls_pair();
    let plain = serve(handler(|_, _| ok("evil.com\n")), None).await;
    let plain_url = plain.url("http", "lists.test", "/l.txt");
    let srv = serve(
        handler(move |req, _| match req.path.as_str() {
            "/l.txt" => ok("a.com\n"),
            _ => status(302).header("Location", &plain_url),
        }),
        Some(acceptor),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();

    // Trusted via the extra root: works.
    let f = fetcher(tmp.path(), settings(), &[cert]);
    assert_eq!(
        f.refresh_one(&spec("l", srv.url("https", "lists.test", "/l.txt")))
            .await,
        Outcome::Updated
    );
    // https → http redirect: refused, previous copy kept.
    let Outcome::Failed(e) = f
        .refresh_one(&spec("l", srv.url("https", "lists.test", "/redirect")))
        .await
    else {
        panic!("downgrade followed");
    };
    assert!(e.contains("refusing redirect"), "{e}");
    assert!(plain.requests().is_empty());

    // Without the root: certificate rejected.
    let tmp2 = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp2.path(),
        FetchSettings {
            retries: 0,
            ..settings()
        },
        &[],
    );
    let Outcome::Failed(e) = f
        .refresh_one(&spec("l", srv.url("https", "lists.test", "/l.txt")))
        .await
    else {
        panic!("untrusted certificate accepted");
    };
    assert!(e.contains("TLS"), "{e}");
}

#[tokio::test]
async fn flt_004_concurrency_is_bounded() {
    let srv = serve(
        handler(|_, _| Reply {
            delay: Duration::from_millis(150),
            ..ok("a.com\n")
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp.path(),
        FetchSettings {
            concurrency: 2,
            ..settings()
        },
        &[],
    );
    let specs: Vec<_> = (0..6)
        .map(|i| spec(&format!("l{i}"), srv.url("http", "h", &format!("/{i}"))))
        .collect();
    let results = f.refresh(&specs).await;
    assert_eq!(results.len(), 6);
    assert!(results.iter().all(|(_, o)| *o == Outcome::Updated));
    assert_eq!(srv.max_in_flight.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn flt_004_file_and_inline_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("my.txt");
    std::fs::write(&file, "0.0.0.0 ads.example.com\n").unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let file_spec = ListSpec {
        source: ListSource::Path(file.clone()),
        ..spec("file", String::new())
    };
    assert_eq!(f.refresh_one(&file_spec).await, Outcome::Updated);
    assert_eq!(f.refresh_one(&file_spec).await, Outcome::Unchanged);
    std::fs::remove_file(&file).unwrap();
    assert!(matches!(
        f.refresh_one(&file_spec).await,
        Outcome::Failed(_)
    ));
    assert_eq!(
        f.store().read_source("file").unwrap(),
        b"0.0.0.0 ads.example.com\n"
    );

    let inline = ListSpec {
        source: ListSource::Inline(vec![
            "||ads.example.com^".into(),
            "@@||ok.example.com^".into(),
        ]),
        ..spec("manual", String::new())
    };
    assert_eq!(f.refresh_one(&inline).await, Outcome::Updated);
    assert_eq!(
        f.store().read_source("manual").unwrap(),
        b"||ads.example.com^\n@@||ok.example.com^\n"
    );
}

// ---------------------------------------------------------------- inline lists that are refused

fn inline(name: &str, rules: &[&str]) -> ListSpec {
    ListSpec {
        source: ListSource::Inline(rules.iter().map(|r| (*r).to_owned()).collect()),
        ..spec(name, String::new())
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn meta_of(f: &Fetcher, name: &str) -> ListMeta {
    f.status().into_iter().find(|(n, _)| n == name).unwrap().1
}

/// What `Fetcher::run` does between two sleeps: ask `due`, refresh what it names, and ask again
/// at once (`run` `continue`s after a round, without waiting). Returns the refreshes made before
/// `due` came back empty, the point where `run` would sleep; `max_rounds` stands for "never".
async fn refresh_until_idle(f: &Fetcher, specs: &[ListSpec], max_rounds: usize) -> usize {
    let mut refreshes = 0;
    for _ in 0..max_rounds {
        let (due, _) = f.due(specs, unix_now());
        if due.is_empty() {
            break;
        }
        for spec in &due {
            f.refresh_one(spec).await;
            refreshes += 1;
        }
    }
    refreshes
}

/// How long a test waits for an event before it gives up. Each step is a few fsynced writes, which
/// can take seconds on a busy or shared disk; the bound never delays a test that passes.
const EVENT_BOUND: Duration = Duration::from_secs(30);

/// The next "stored content changed" signal from `run`.
async fn changed(what: &str, rx: &mut watch::Receiver<u64>) {
    let signalled = tokio::time::timeout(EVENT_BOUND, rx.changed()).await;
    assert!(
        matches!(signalled, Ok(Ok(()))),
        "no change signal for {what} within {EVENT_BOUND:?}: {signalled:?}"
    );
}

/// Polls for up to `EVENT_BOUND`: a bound on a wait for an event, not a pause the test relies on.
async fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..3000 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(ok(), "timed out waiting for {what}");
}

/// REQ: FLT-004 — an inline list whose rules are refused (blank rules fail the sanity check,
/// mostly-invalid ones the usable-list check) has no copy to keep and a config that doesn't change
/// by itself, so retrying it can't help: `run` re-asks `due` straight after a round, and a list
/// that is "due" every time turns that into a loop (a synced meta-file write and a WARN per
/// pass). It's tried once, counted as failing, and waits for a change to its rules.
#[tokio::test]
async fn flt_004_a_failing_inline_list_waits_for_a_config_change() {
    let cases: [(&str, &[&str]); 2] = [
        ("blank rules", &[" ", "\t"]),
        (
            "mostly invalid rules",
            &["{\"error\": 1}", "{\"retry\": 2}"],
        ),
    ];
    for (what, rules) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let f = fetcher(tmp.path(), settings(), &[]);
        let bad = inline("l", rules);

        let refreshes = refresh_until_idle(&f, std::slice::from_ref(&bad), 1000).await;
        let m = meta_of(&f, "l");
        assert_eq!(
            refreshes, 1,
            "{what}: {refreshes} refreshes in 1000 rounds (failures {}); `run` would spin",
            m.consecutive_failures
        );
        // Still reported: the count and the error feed `wayline_list_fetch_consecutive_failures`
        // and the in-app `list_failing` rule.
        assert_eq!(m.consecutive_failures, 1, "{what}");
        assert!(m.last_error.is_some(), "{what}");
        assert!(!m.has_content(), "{what}");
        assert_eq!(
            refresh_until_idle(&f, std::slice::from_ref(&bad), 1000).await,
            0,
            "{what}: idle stays idle"
        );
        // Refused rules wait for a change, not for a timer: a month later it is still not due.
        let (later, _) = f.due(std::slice::from_ref(&bad), unix_now() + 30 * 86_400);
        assert!(later.is_empty(), "{what}: held until the rules change");

        // A change to the rules is a new list: tried at once, and counted again when refused.
        let mut more = rules.to_vec();
        more.push(rules[0]);
        let edited = inline("l", &more);
        assert_eq!(
            refresh_until_idle(&f, std::slice::from_ref(&edited), 1000).await,
            1,
            "{what}: an edit is tried at once, then waits again"
        );
        assert_eq!(meta_of(&f, "l").consecutive_failures, 2, "{what}");

        // Rules that work load, reset the count, and are never refreshed again.
        let good = inline("l", &["||ads.example.com^"]);
        assert_eq!(
            refresh_until_idle(&f, std::slice::from_ref(&good), 1000).await,
            1
        );
        let m = meta_of(&f, "l");
        assert!(m.has_content() && m.consecutive_failures == 0, "{what}");
        assert_eq!(
            refresh_until_idle(&f, std::slice::from_ref(&good), 1000).await,
            0,
            "{what}: a loaded inline list is left alone"
        );
    }
}

/// REQ: FLT-004 — what is allowed to bring a refused inline list back without an edit to its
/// rules: turning it off and on again, and a restart (changes to `[filter]`, such as
/// `max_invalid_percent`, are read at start, and they decide what "usable" means).
#[tokio::test]
async fn flt_004_a_refused_inline_list_is_retried_when_re_enabled_and_after_a_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let junk = inline(
        "l",
        &["a.com", "b.com", "{\"x\": 1}", "{\"y\": 2}", "{\"z\": 3}"],
    );
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 100).await,
        1,
        "refused once"
    );

    // Off: never due. On again: a new try.
    let off = ListSpec {
        enabled: false,
        ..junk.clone()
    };
    assert_eq!(refresh_until_idle(&f, &[off], 100).await, 0);
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 100).await,
        1,
        "re-enabling is a retry"
    );
    assert_eq!(meta_of(&f, "l").consecutive_failures, 2);
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 100).await,
        0
    );

    // A restart with a more lenient `max_invalid_percent` loads it: 3 of 5 lines invalid is
    // refused at 50 and accepted at 100.
    let restarted = fetcher(
        tmp.path(),
        FetchSettings {
            max_invalid_percent: 100,
            ..settings()
        },
        &[],
    );
    assert_eq!(
        refresh_until_idle(&restarted, std::slice::from_ref(&junk), 100).await,
        1,
        "a restart tries again"
    );
    let m = meta_of(&restarted, "l");
    assert!(m.has_content() && m.consecutive_failures == 0, "{m:?}");
    assert_eq!(
        refresh_until_idle(&restarted, std::slice::from_ref(&junk), 100).await,
        0
    );
}

/// REQ: FLT-004 — a failure the rules did not cause (the disk is full, the card is read-only) is
/// not held until the rules change: the list is retried on the usual ladder (5 minutes, then 10,
/// and so on), so it loads once storage works again instead of waiting for a restart.
#[tokio::test]
async fn flt_004_an_inline_list_that_cannot_be_stored_is_retried_on_the_ladder() {
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let list = inline("l", &["||ads.example.com^"]);
    let specs = std::slice::from_ref(&list);
    // A directory where the temporary file goes makes `File::create` fail, the way a full disk
    // does, every time and without depending on the machine.
    let blocker = f.store().dir().join("l.src.zst.tmp");
    std::fs::create_dir(&blocker).unwrap();

    let Outcome::Failed(e) = f.refresh_one(&list).await else {
        panic!("a list that can't be stored was accepted");
    };
    assert!(e.contains("cannot store source"), "{e}");
    let now = unix_now();
    assert!(f.due(specs, now).0.is_empty(), "not again at once");
    assert_eq!(
        f.due(specs, now + 301).0.len(),
        1,
        "first rung of the ladder: five minutes, not 'until the rules change'"
    );

    // Still failing: the second rung is ten minutes.
    assert!(matches!(f.refresh_one(&list).await, Outcome::Failed(_)));
    assert_eq!(meta_of(&f, "l").consecutive_failures, 2);
    let now = unix_now();
    assert!(f.due(specs, now + 301).0.is_empty(), "second rung: not yet");
    assert_eq!(
        f.due(specs, now + 601).0.len(),
        1,
        "second rung: ten minutes"
    );

    // Storage works again: the next try loads it, and it is then left alone.
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(f.refresh_one(&list).await, Outcome::Updated);
    let m = meta_of(&f, "l");
    assert!(m.has_content() && m.consecutive_failures == 0, "{m:?}");
    assert!(
        f.due(specs, now + 30 * 86_400).0.is_empty(),
        "a loaded inline list is left alone"
    );
}

/// REQ: FLT-004 — an inline list that loaded one set of rules and was then edited to rules that are
/// refused keeps serving the old copy; like a list that never loaded, it is tried once, and tried
/// again once after being switched off and on and after a restart (not in a loop).
#[tokio::test]
async fn flt_004_an_edited_inline_list_that_is_refused_is_retried_after_off_on_and_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let good = inline("l", &["||ads.example.com^"]);
    let junk = inline("l", &[" "]);
    let old_copy: &[u8] = b"||ads.example.com^\n";
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&good), 1000).await,
        1
    );

    // Edited to rules that are refused: one attempt in 1000 rounds, the old copy stays.
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 1000).await,
        1,
        "tried once, no loop"
    );
    let m = meta_of(&f, "l");
    assert!(m.has_content() && m.consecutive_failures == 1, "{m:?}");
    assert_eq!(f.store().read_source("l").unwrap(), old_copy);

    // Off and on again: one more attempt, then idle.
    let off = ListSpec {
        enabled: false,
        ..junk.clone()
    };
    assert_eq!(refresh_until_idle(&f, &[off], 1000).await, 0);
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 1000).await,
        1,
        "off and on is a retry, even though an older copy is stored"
    );
    assert_eq!(meta_of(&f, "l").consecutive_failures, 2);
    assert_eq!(
        refresh_until_idle(&f, std::slice::from_ref(&junk), 1000).await,
        0,
        "and then no loop"
    );

    // A restart: one more attempt, the old copy still serves, then idle.
    let restarted = fetcher(tmp.path(), settings(), &[]);
    assert_eq!(
        refresh_until_idle(&restarted, std::slice::from_ref(&junk), 1000).await,
        1,
        "a restart is a retry, even though an older copy is stored"
    );
    assert_eq!(restarted.store().read_source("l").unwrap(), old_copy);
    assert_eq!(meta_of(&restarted, "l").consecutive_failures, 3);
    assert_eq!(
        refresh_until_idle(&restarted, std::slice::from_ref(&junk), 1000).await,
        0
    );
}

/// REQ: FLT-004 — the same through the real `run` loop: a refused inline list is tried when it is
/// added, when someone asks for a refresh, when its rules change, and when it is switched off and
/// on again, and at no other time. A second inline list whose rules change in the same step is the
/// marker that `run` has handled the step (its arrival is signalled on `changed`).
#[tokio::test]
async fn flt_004_run_loop_retries_a_refused_inline_list_only_on_a_change() {
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let bad = inline("bad", &[" "]);
    let (specs_tx, specs_rx) = watch::channel(Arc::new(vec![
        bad.clone(),
        inline("marker", &["||one.example^"]),
    ]));
    let (changed_tx, mut changed_rx) = watch::channel(0u64);
    let task = tokio::spawn(Arc::clone(&f).run(specs_rx, changed_tx));
    let failures = |f: &Arc<Fetcher>| meta_of(f, "bad").consecutive_failures;

    // Added: tried once, in the round that loaded the marker.
    changed("the round that added both lists", &mut changed_rx).await;
    assert_eq!(failures(&f), 1, "tried when added");

    // A manual refresh (SIGUSR1) refreshes every enabled list, a refused one too.
    f.request_refresh();
    wait_until("the manual refresh", || failures(&f) >= 2).await;
    assert_eq!(failures(&f), 2, "tried when asked");

    // An edit to its rules is tried at once.
    let edited = inline("bad", &[" ", "\t"]);
    specs_tx
        .send(Arc::new(vec![
            edited.clone(),
            inline("marker", &["||one.example^"]),
        ]))
        .unwrap();
    wait_until("the edit", || failures(&f) >= 3).await;
    assert_eq!(failures(&f), 3, "tried when edited");

    // Switched off (with the marker's rules changing in the same step, so its arrival says `run`
    // has seen the disabled list) and on again.
    let off = ListSpec {
        enabled: false,
        ..edited.clone()
    };
    specs_tx
        .send(Arc::new(vec![off, inline("marker", &["||two.example^"])]))
        .unwrap();
    changed(
        "the marker in the step that switched the list off",
        &mut changed_rx,
    )
    .await;
    assert_eq!(failures(&f), 3, "off: not tried");
    specs_tx
        .send(Arc::new(vec![
            edited,
            inline("marker", &["||two.example^"]),
        ]))
        .unwrap();
    wait_until("the re-enable", || failures(&f) >= 4).await;
    assert_eq!(failures(&f), 4, "tried when switched on again");

    task.abort();
}

// REQ: FLT-004 — a slow or unreachable source doesn't hold back the lists that arrived: the
// compiler is told `settle` after the first update, not at the end of the round.
#[tokio::test]
async fn flt_004_a_slow_list_does_not_delay_the_others() {
    let srv = serve(
        handler(|r, _| {
            if r.path == "/slow" {
                Reply {
                    delay: Duration::from_secs(3),
                    ..ok("slow.com\n")
                }
            } else {
                ok("fast.com\n")
            }
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp.path(),
        FetchSettings {
            settle: Duration::from_millis(200),
            ..settings()
        },
        &[],
    );
    let specs = vec![
        spec("fast", srv.url("http", "h", "/fast")),
        spec("slow", srv.url("http", "h", "/slow")),
    ];
    let (_specs_tx, specs_rx) = watch::channel(Arc::new(specs));
    let (changed_tx, mut changed_rx) = watch::channel(0u64);
    let started = std::time::Instant::now();
    let task = tokio::spawn(Arc::clone(&f).run(specs_rx, changed_tx));
    tokio::time::timeout(Duration::from_secs(2), changed_rx.changed())
        .await
        .expect("signalled before the slow list finished")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(f.store().read_source("fast").is_ok());
    assert!(f.store().read_source("slow").is_err(), "still downloading");
    // The slow list's arrival is signalled too.
    tokio::time::timeout(Duration::from_secs(5), changed_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(f.store().read_source("slow").is_ok());
    task.abort();
}

#[tokio::test]
async fn flt_004_run_loop_signals_changes_and_prunes() {
    let srv = serve(handler(|_, _| ok("a.com\n")), None).await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let a = spec("a", srv.url("http", "h", "/a"));
    let b = spec("b", srv.url("http", "h", "/b"));
    let (specs_tx, specs_rx) = watch::channel(Arc::new(vec![a.clone(), b]));
    let (changed_tx, mut changed_rx) = watch::channel(0u64);
    let task = tokio::spawn(Arc::clone(&f).run(specs_rx, changed_tx));

    tokio::time::timeout(Duration::from_secs(5), changed_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.status().len(), 2);
    assert_eq!(
        srv.requests().len(),
        2,
        "both fetched once, then idle until due"
    );

    // Dropping `b` from the config deletes its stored copy and signals a change.
    specs_tx.send(Arc::new(vec![a])).unwrap();
    tokio::time::timeout(Duration::from_secs(5), changed_rx.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(f.store().read_source("b").is_err());
    assert!(f.store().read_source("a").is_ok());
    assert_eq!(f.status().len(), 1);

    // A manual refresh fetches again; content is identical, so no change signal.
    f.request_refresh();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(srv.requests().len(), 3);
    assert!(!changed_rx.has_changed().unwrap());

    drop(specs_tx);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
}

// ---------------------------------------------------------------- Client::request (T9.24)

/// A TLS acceptor for `lists.test` and its certificate as PEM (what `tls_ca` files hold).
fn tls_pem() -> (tokio_rustls::TlsAcceptor, String) {
    let ck = rcgen::generate_simple_self_signed(vec!["lists.test".to_owned()]).unwrap();
    let pem = ck.cert.pem();
    let cert = CertificateDer::from(ck.cert.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    (tokio_rustls::TlsAcceptor::from(Arc::new(cfg)), pem)
}

/// REQ: API-004, OBS-010 — `Client::request` (OIDC, alert webhooks, event sinks, checks): one
/// request as built, with our user agent; the status and body back; a cap on the body; no
/// unknown schemes.
#[tokio::test]
async fn flt_004_client_request() {
    let srv = serve(
        handler(|req, _| match req.path.as_str() {
            "/big" => ok(&"x".repeat(2000)),
            _ => status(201).header("x-reply", "yes"),
        }),
        None,
    )
    .await;
    let client = Client::new(Arc::new(Loopback), &[]).unwrap();
    let req = http::Request::post(srv.url("http", "hooks.test", "/ingest?k=1"))
        .header("x-test", "42")
        .body(b"{}".to_vec())
        .unwrap();
    let resp = client.request(req, 1024).await.unwrap();
    assert_eq!(resp.status(), 201);
    assert_eq!(resp.headers()["x-reply"], "yes");
    let seen = &srv.requests()[0];
    assert_eq!(seen.path, "/ingest?k=1");
    assert_eq!(seen.headers["x-test"], "42");
    assert!(
        seen.headers["user-agent"].starts_with("Wayline/"),
        "{:?}",
        seen.headers
    );
    assert!(seen.headers["host"].starts_with("hooks.test:"));

    let big = http::Request::get(srv.url("http", "hooks.test", "/big"))
        .body(Vec::new())
        .unwrap();
    let e = client.request(big, 1024).await.unwrap_err();
    assert!(e.message.contains("larger than 1024"), "{}", e.message);

    let ftp = http::Request::get("ftp://hooks.test/x")
        .body(Vec::new())
        .unwrap();
    let e = client.request(ftp, 1024).await.unwrap_err();
    assert!(e.message.contains("unsupported scheme"), "{}", e.message);
}

/// REQ: T8.2, OBS-010 — HTTPS to a self-signed server: refused by default, accepted with its
/// certificate as a CA file (`tls_ca`), or with verification off (`tls_insecure_skip_verify`);
/// a CA file that isn't there says so.
#[tokio::test]
async fn flt_004_client_tls_options() {
    let (acceptor, pem) = tls_pem();
    let srv = serve(handler(|_, _| ok("hello")), Some(acceptor)).await;
    let url = srv.url("https", "lists.test", "/x");
    let get = || http::Request::get(url.clone()).body(Vec::new()).unwrap();

    let e = Client::new(Arc::new(Loopback), &[])
        .unwrap()
        .request(get(), 1024)
        .await
        .unwrap_err();
    assert!(e.message.contains("TLS"), "{}", e.message);

    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &pem).unwrap();
    let with_ca = Client::with_ca_file(Arc::new(Loopback), ca.to_str().unwrap()).unwrap();
    assert_eq!(with_ca.request(get(), 1024).await.unwrap().body(), b"hello");

    let insecure = Client::insecure(Arc::new(Loopback)).unwrap();
    assert_eq!(
        insecure.request(get(), 1024).await.unwrap().body(),
        b"hello"
    );

    let missing = dir.path().join("nope.pem");
    let e = Client::with_ca_file(Arc::new(Loopback), missing.to_str().unwrap()).unwrap_err();
    assert!(e.contains("nope.pem"), "{e}");
}

/// REQ: T8.2 — a console reached by address whose certificate names something else (a UniFi
/// console's `unifi.local`): its certificate as the CA doesn't match the address, and does
/// with the name it holds as `tls_server_name`. A different name still fails.
#[tokio::test]
async fn t8_2_client_tls_server_name() {
    let (acceptor, pem) = tls_pem();
    let srv = serve(handler(|_, _| ok("hello")), Some(acceptor)).await;
    let url = srv.url("https", "127.0.0.1", "/x");
    let get = || http::Request::get(url.clone()).body(Vec::new()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &pem).unwrap();
    let with_ca = || Client::with_ca_file(Arc::new(Loopback), ca.to_str().unwrap()).unwrap();

    let e = with_ca().request(get(), 1024).await.unwrap_err();
    assert!(e.message.contains("TLS"), "{}", e.message);
    let named = with_ca().with_server_name(Some("lists.test"));
    assert_eq!(named.request(get(), 1024).await.unwrap().body(), b"hello");
    let wrong = with_ca().with_server_name(Some("other.test"));
    assert!(wrong.request(get(), 1024).await.is_err());
}

/// REQ: FLT-004 — the system resolver finds loopback for `localhost`.
#[tokio::test]
async fn flt_004_system_resolver() {
    let ips = wayline_filter::fetch::SystemResolver
        .resolve("localhost")
        .await
        .unwrap();
    assert!(ips.iter().any(IpAddr::is_loopback), "{ips:?}");
}

/// REQ: FLT-004 — a 200 that isn't a list (a JSON error, a compressed body, an HTML page
/// without the doctype prefix) never replaces the good copy.
#[tokio::test]
async fn flt_004_non_list_bodies_keep_the_last_good_copy() {
    let srv = serve(
        handler(|req, _| match req.path.as_str() {
            "/good" => ok("a.com\nb.com\n"),
            "/json" => ok("{\"error\": \"rate limited\", \"retry\": 30}"),
            "/head" => ok("<head><title>Sign in</title></head><body>portal</body>"),
            _ => Reply {
                status: 200,
                body: vec![0x1f, 0x8b, 0x08, 0x00, 0x61, 0x2e, 0x63, 0x6f, 0x6d, 0x0a],
                ..Reply::default()
            }
            .header("Content-Encoding", "gzip"),
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    assert_eq!(
        f.refresh_one(&spec("l", srv.url("http", "h", "/good")))
            .await,
        Outcome::Updated
    );
    for path in ["/json", "/head", "/gzip"] {
        let outcome = f.refresh_one(&spec("l", srv.url("http", "h", path))).await;
        assert!(matches!(outcome, Outcome::Failed(_)), "{path}: {outcome:?}");
        assert_eq!(
            f.store().read_source("l").unwrap(),
            b"a.com\nb.com\n",
            "{path}: last good kept"
        );
    }
}

/// REQ: FLT-004 — `[filter] max_invalid_percent` moves the line between "a few bad lines in a
/// real list" and "not a list": 40 % invalid passes at 50 and is refused at 30, and 100 turns
/// the check off.
#[tokio::test]
async fn flt_004_invalid_line_threshold_is_configurable() {
    let body = "a.com\nb.com\nc.com\n{\"x\": 1}\n{\"y\": 2}\n";
    let srv = serve(handler(move |_, _| ok(body)), None).await;
    let url = srv.url("http", "h", "/list");
    for (percent, accepted) in [(50u8, true), (30, false), (0, false), (100, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let f = fetcher(
            tmp.path(),
            FetchSettings {
                max_invalid_percent: percent,
                ..settings()
            },
            &[],
        );
        let outcome = f.refresh_one(&spec("l", url.clone())).await;
        assert_eq!(
            matches!(outcome, Outcome::Updated),
            accepted,
            "{percent} %: {outcome:?}"
        );
    }
    // A body that is nothing but invalid lines is refused at every setting below 100.
    let junk = serve(handler(|_, _| ok("{\"error\": 1}\n{\"retry\": 2}\n")), None).await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp.path(),
        FetchSettings {
            max_invalid_percent: 99,
            ..settings()
        },
        &[],
    );
    let outcome = f
        .refresh_one(&spec("l", junk.url("http", "h", "/list")))
        .await;
    assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
}

fn names(n: usize, tag: &str) -> String {
    let mut s = String::new();
    for i in 0..n {
        s.push_str(tag);
        s.push_str(&i.to_string());
        s.push_str(".example.com\n");
    }
    s
}

/// REQ: FLT-004 (ADR-147) — a URL list that suddenly lost more than `max_shrink_percent` of its
/// lines is held: the previous copy stays (and its validators, so the next GET isn't a 304) until
/// a later refresh brings the same content. Growth, a short list, and 100 aren't held.
#[tokio::test]
async fn flt_004_a_list_that_shrank_a_lot_is_held_until_seen_again() {
    // Requests (counted from 1) 1: 2,000 names; 2 and 3: 600 (lost 70 %); then 1,400.
    let srv = serve(
        handler(|_, n| {
            let body = match n {
                1 => names(2000, "a"),
                2 | 3 => names(600, "b"),
                _ => names(1400, "c"),
            };
            ok(&body).header("ETag", &format!("\"v{n}\""))
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let s = ListSpec {
        max_bytes: 1 << 20,
        ..spec("l", srv.url("http", "h", "/list"))
    };
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    let Outcome::Held(why) = f.refresh_one(&s).await else {
        panic!("a 70 % shrink was used at once");
    };
    assert!(why.contains("2000 to 600"), "{why}");
    let meta = f.status()[0].1.clone();
    assert_eq!(meta.lines, 2000, "the previous copy stays");
    assert_eq!(meta.consecutive_failures, 0, "held isn't failing");
    assert!(
        meta.last_error
            .as_deref()
            .is_some_and(|e| e.contains("max_shrink_percent"))
    );
    assert!(f.store().read_source("l").unwrap().starts_with(b"a0."));
    // The same content again: accepted.
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    let meta = f.status()[0].1.clone();
    assert_eq!(meta.lines, 600);
    assert!(meta.last_error.is_none() && meta.held_hash.is_none());
    // The held refresh sent the first copy's validator, not the held one's.
    assert_eq!(srv.requests()[2].headers["if-none-match"], "\"v1\"");
    // 600 → 1,400 grows.
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);

    // At 100 nothing is held.
    let srv = serve(
        handler(|_, n| {
            ok(&if n == 1 {
                names(2000, "a")
            } else {
                names(10, "b")
            })
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(
        tmp.path(),
        FetchSettings {
            max_shrink_percent: 100,
            ..settings()
        },
        &[],
    );
    let s = ListSpec {
        max_bytes: 1 << 20,
        ..spec("l", srv.url("http", "h", "/list"))
    };
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);

    // A short list (under 1,000 lines) isn't held either.
    let srv = serve(
        handler(|_, n| {
            ok(&if n == 1 {
                names(900, "a")
            } else {
                names(10, "b")
            })
        }),
        None,
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let s = ListSpec {
        max_bytes: 1 << 20,
        ..spec("l", srv.url("http", "h", "/list"))
    };
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
    assert_eq!(f.refresh_one(&s).await, Outcome::Updated);
}

/// REQ: FLT-004 — a disabled list is never fetched, not even by a manual refresh, and its
/// stored copy survives a prune; enabling it again needs no download.
#[tokio::test]
async fn flt_004_disabled_list_is_not_fetched_but_keeps_its_copy() {
    let srv = serve(handler(|_, _| ok("a.com\nb.com\n")), None).await;
    let tmp = tempfile::tempdir().unwrap();
    let f = fetcher(tmp.path(), settings(), &[]);
    let mut on = spec("on", srv.url("http", "h", "/on"));
    let mut off = spec("off", srv.url("http", "h", "/off"));
    let both = [on.clone(), off.clone()];
    let names: Vec<String> = f.refresh(&both).await.into_iter().map(|r| r.0).collect();
    assert_eq!(names, ["off", "on"]);
    // Disable `off`: it stays in the specs, marked, and the round skips it.
    off.enabled = false;
    on.refresh = Duration::from_secs(0);
    let names: Vec<String> = f
        .refresh(&[on, off])
        .await
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(names, ["on"], "only the enabled list is fetched");
    assert_eq!(f.store().read_source("off").unwrap(), b"a.com\nb.com\n");
}
