// REQ: T8.2, FLT-006 — tests of `fritzbox.rs`, in a file of their own (CodeQL ignores test paths).
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Polls a fake box that reports `count` hosts and answers entry `i` with `entry(i)`.
async fn poll_fake(count: usize, entry: fn(usize) -> (u16, String)) -> Result<Polled, String> {
    poll_fake_with(advertised, count, entry)
        .await
        .map(|(polled, _)| polled)
        .map_err(|f| f.message)
}

/// What the fake box sends for `body`: its bytes, with each `%FF%` as the byte 0xFF (which is
/// never UTF-8).
fn wire(body: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    for (i, part) in body.split("%FF%").enumerate() {
        if i > 0 {
            out.push(0xFF);
        }
        out.extend_from_slice(part.as_bytes());
    }
    out
}

/// The fake box's description: the Hosts service at `/hosts`.
fn advertised() -> (u16, String) {
    (
        200,
        format!(
            "<root><device><serviceList><service><serviceType>{HOSTS}</serviceType><controlURL>/hosts</controlURL></service></serviceList></device></root>"
        ),
    )
}

/// [`poll_fake`], with the description `description` gives.
async fn poll_fake_with(
    description: fn() -> (u16, String),
    count: usize,
    entry: fn(usize) -> (u16, String),
) -> Result<(Polled, usize), Failed> {
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::sync::Arc;
    use wayline_filter::fetch::SystemResolver;

    let app = Router::new()
        .route("/tr64desc.xml", get(move || async move {
            let (status, body) = description();
            (StatusCode::from_u16(status).unwrap(), body)
        }))
        .route("/hosts", post(move |headers: HeaderMap, body: String| async move {
            let action = headers["soapaction"].to_str().unwrap();
            let envelope = |name: &str, output: &str| {
                format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:{name}Response xmlns:u=\"{HOSTS}\">{output}</u:{name}Response></s:Body></s:Envelope>")
            };
            if action == format!("\"{HOSTS}#GetHostNumberOfEntries\"") {
                let output = format!("<NewHostNumberOfEntries>{count}</NewHostNumberOfEntries>");
                return (StatusCode::OK, wire(&envelope("GetHostNumberOfEntries", &output)));
            }
            assert_eq!(action, format!("\"{HOSTS}#GetGenericHostEntry\""));
            let index = body.split("<NewIndex>").nth(1).and_then(|s| s.split('<').next());
            let (status, output) = entry(index.unwrap().parse().unwrap());
            let body = if status == 200 {
                envelope("GetGenericHostEntry", &output)
            } else {
                format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><s:Fault><detail><UPnPError xmlns=\"urn:dslforum-org:control-1-0\"><errorCode>{output}</errorCode></UPnPError></detail></s:Fault></s:Body></s:Envelope>")
            };
            (StatusCode::from_u16(status).unwrap(), wire(&body))
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let router: RouterConfig = serde_json::from_value(serde_json::json!({
        "name": "site-a",
        "type": "fritzbox",
        "url": format!("http://{}", listener.local_addr().unwrap()),
        "client_subnets": ["192.168.40.0/24"]
    }))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
    let result = poll(&client, &router).await;
    server.abort();
    result
}

fn tablet(_: usize) -> (u16, String) {
    (200, "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>Tablet</NewHostName><NewMACAddress>02:AA:BB:CC:DD:EE</NewMACAddress>".into())
}

#[tokio::test]
async fn flt_006_fritzbox_polls_the_advertised_hosts_service() {
    let result = poll_fake(1, tablet).await.unwrap();
    assert_eq!(
        result.now,
        [(
            "02:aa:bb:cc:dd:ee".into(),
            Ipv4Addr::new(192, 168, 40, 2),
            Some("Tablet".into())
        )]
    );
}

#[tokio::test]
async fn flt_006_fritzbox_ends_the_list_at_a_713_fault_and_fails_on_others() {
    let shrunk = |i| {
        if i < 2 {
            tablet(i)
        } else {
            (500, "713".into())
        }
    };
    assert_eq!(poll_fake(5, shrunk).await.unwrap().now.len(), 2);
    let broken = |i| {
        if i < 2 {
            tablet(i)
        } else {
            (500, "501".into())
        }
    };
    assert!(poll_fake(5, broken).await.is_err());
}

/// REQ: T8.2, FLT-006 (ADR-207) — a box that claims more than [`MAX_HOSTS`] hosts fails the
/// read before any entry is asked for (the fake counts the entry requests it answers).
#[tokio::test]
async fn flt_006_fritzbox_over_the_host_cap_fails_closed() {
    static READ: AtomicUsize = AtomicUsize::new(0);
    fn counted(i: usize) -> (u16, String) {
        READ.fetch_add(1, Ordering::SeqCst);
        tablet(i)
    }
    let err = poll_fake(MAX_HOSTS + 1, counted).await.unwrap_err();
    assert_eq!(READ.load(Ordering::SeqCst), 0, "no entry is read: {err}");
    assert!(err.contains("host count"), "{err}");
}

/// REQ: T8.2, FLT-006 (ADR-207) — an error names the step of the read it comes from (the
/// description, the count, or entry N), never what the box answered.
#[tokio::test]
async fn flt_006_fritzbox_errors_name_the_step() {
    fn missing() -> (u16, String) {
        (404, "no description here".into())
    }
    let err = poll_fake_with(missing, 1, tablet)
        .await
        .unwrap_err()
        .message;
    assert!(err.starts_with("tr64desc.xml: TR-064 HTTP 404"), "{err}");
    assert!(!err.contains("no description here"), "{err}");
    let err = poll_fake(MAX_HOSTS + 1, tablet).await.unwrap_err();
    assert!(
        err.starts_with("GetHostNumberOfEntries: invalid TR-064 host count"),
        "{err}"
    );
    let err = poll_fake(3, fault_on_1).await.unwrap_err();
    assert!(
        err.starts_with("GetGenericHostEntry 1: TR-064 HTTP 500"),
        "{err}"
    );
    assert!(!err.contains("UPnPError") && !err.contains("501"), "{err}");
}

/// Entry 0 is the tablet; every later entry faults with `UPnP` error 501.
fn fault_on_1(i: usize) -> (u16, String) {
    if i < 1 {
        tablet(i)
    } else {
        (500, "501".into())
    }
}

/// REQ: T8.2, FLT-006 (ADR-207) — a read that fails before the host entries (the description,
/// the count) is told apart from one that fails in them (an entry, or the whole read's
/// ceiling), which is asked again only after a backoff.
#[tokio::test]
async fn flt_006_fritzbox_tells_a_failure_in_the_entries_apart() {
    fn missing() -> (u16, String) {
        (404, String::new())
    }
    assert!(
        !poll_fake_with(missing, 1, tablet)
            .await
            .unwrap_err()
            .in_entries
    );
    assert!(
        !poll_fake_with(advertised, MAX_HOSTS + 1, tablet)
            .await
            .unwrap_err()
            .in_entries
    );
    assert!(
        poll_fake_with(advertised, 3, fault_on_1)
            .await
            .unwrap_err()
            .in_entries
    );
}

/// REQ: T8.2, FLT-006 (ADR-207) — a box with exactly [`MAX_HOSTS`] hosts is read in full.
#[tokio::test]
async fn flt_006_fritzbox_at_the_host_cap_is_read() {
    static READ: AtomicUsize = AtomicUsize::new(0);
    fn counted(i: usize) -> (u16, String) {
        READ.fetch_add(1, Ordering::SeqCst);
        tablet(i)
    }
    let polled = poll_fake(MAX_HOSTS, counted).await.unwrap();
    assert_eq!(polled.now.len(), MAX_HOSTS);
    assert_eq!(READ.load(Ordering::SeqCst), MAX_HOSTS);
}

/// RFC 2617 §3.5's example, and RFC 2069's form when the box offers no `qop`.
#[test]
fn t8_2_fritzbox_digest_answers_the_challenge() {
    let login = ("Mufasa".to_owned(), "Circle Of Life".to_owned());
    let digest = challenge(
        "Digest realm=\"testrealm@host.com\", qop=\"auth,auth-int\", nonce=\"dcd98b7102dd2f0e8b11d0f600bfb0c093\", opaque=\"5ccc069c403ebaf9f0171e9517f40e41\"",
    )
    .unwrap();
    let header = authorization(&login, "GET", "/dir/index.html", &digest, "0a4f113b").unwrap();
    assert!(
        header.contains("response=\"6629fae49393a05397450978507c4ef1\""),
        "{header}"
    );
    assert!(
        header.contains("qop=auth, nc=00000001, cnonce=\"0a4f113b\""),
        "{header}"
    );
    assert!(
        header.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""),
        "{header}"
    );
    let plain = challenge("Digest realm=\"r\", nonce=\"n\", algorithm=MD5").unwrap();
    let header = authorization(&login, "POST", "/x", &plain, "c").unwrap();
    let ha1 = md5_hex("Mufasa:r:Circle Of Life");
    let expected = md5_hex(&format!("{ha1}:n:{}", md5_hex("POST:/x")));
    assert!(
        header.contains(&format!("response=\"{expected}\"")),
        "{header}"
    );
    assert!(!header.contains("qop"), "{header}");
    let sha = challenge("Digest realm=\"r\", nonce=\"n\", algorithm=SHA-256").unwrap();
    assert!(authorization(&login, "POST", "/x", &sha, "c").is_err());
    assert!(challenge("Basic realm=\"r\"").is_none());
    let escaped = challenge(r#"Digest realm="a \"b\", c", nonce=n"#).unwrap();
    assert_eq!(escaped["realm"], "a \"b\", c");
    assert_eq!(escaped["nonce"], "n");
}

/// A signed-in box: the Hosts action answers 401 with a Digest challenge until signed in
/// with `secret`, then gives the host list's path, which needs no sign-in and answers `list`.
async fn poll_signed_in(password: &str, list: Vec<u8>) -> Result<(Polled, usize), Failed> {
    poll_signed_in_with(password, Signed::Path, move || {
        axum::body::Body::from(list.clone())
    })
    .await
}

/// What the fake box does with a good Digest answer.
#[derive(Debug, Clone)]
enum Signed {
    /// Gives the host list's path.
    Path,
    /// Answers this status and body.
    Answer(u16, &'static str),
    /// Cuts the connection.
    Cut,
    /// Says so on the channel, and never answers.
    Stall(tokio::sync::mpsc::UnboundedSender<()>),
}

/// A response body that fails at once: the box cuts the connection.
#[derive(Debug)]
struct Cut;

impl hyper::body::Body for Cut {
    type Data = bytes::Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, Self::Error>>> {
        std::task::Poll::Ready(Some(Err(std::io::Error::other("cut"))))
    }
}

/// [`poll_signed_in`], answering a good Digest answer as `signed` says, with the host list's body
/// from `list`, called when the box is asked for it.
async fn poll_signed_in_with(
    password: &str,
    signed: Signed,
    list: impl Fn() -> axum::body::Body + Clone + Send + Sync + 'static,
) -> Result<(Polled, usize), Failed> {
    use axum::{
        Router,
        extract::RawQuery,
        http::{HeaderMap, StatusCode, header},
        response::IntoResponse,
        routing::{get, post},
    };
    use std::sync::Arc;
    use wayline_filter::fetch::SystemResolver;

    let app = Router::new()
        .route("/tr64desc.xml", get(|| async {
            format!("<root><device><serviceList><service><serviceType>{HOSTS}</serviceType><controlURL>/upnp/control/hosts</controlURL></service></serviceList></device></root>")
        }))
        .route("/upnp/control/hosts", post(move |headers: HeaderMap| { let signed = signed.clone(); async move {
            let refuse = (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Digest realm=\"F!Box SOAP-Auth\", nonce=\"5E1F\", algorithm=MD5, qop=\"auth\"")],
            )
                .into_response();
            let Some(auth) = headers.get(header::AUTHORIZATION) else {
                return refuse;
            };
            let got = challenge(auth.to_str().unwrap()).unwrap();
            let ha1 = md5_hex("wayline:F!Box SOAP-Auth:secret");
            let ha2 = md5_hex("POST:/upnp/control/hosts");
            let want = md5_hex(&format!("{ha1}:5E1F:00000001:{}:auth:{ha2}", got["cnonce"]));
            if got["response"] != want || got["uri"] != "/upnp/control/hosts" {
                return refuse;
            }
            assert_eq!(headers["soapaction"], format!("\"{HOSTS}#X_AVM-DE_GetHostListPath\"").as_str());
            match signed {
                Signed::Path => format!("<s:Envelope xmlns:s=\"{SOAP}\"><s:Body><u:X_AVM-DE_GetHostListPathResponse xmlns:u=\"{HOSTS}\"><NewX_AVM-DE_HostListPath>/devicehostlist.lua?sid=0123</NewX_AVM-DE_HostListPath></u:X_AVM-DE_GetHostListPathResponse></s:Body></s:Envelope>").into_response(),
                Signed::Answer(status, body) => (StatusCode::from_u16(status).unwrap(), body).into_response(),
                Signed::Cut => axum::body::Body::new(Cut).into_response(),
                Signed::Stall(signed_in) => {
                    let _ = signed_in.send(());
                    std::future::pending::<axum::response::Response>().await
                }
            }
        }}))
        .route("/devicehostlist.lua", get(move |RawQuery(query): RawQuery| {
            let list = list.clone();
            async move {
                assert_eq!(query.as_deref(), Some("sid=0123"));
                list()
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = std::env::temp_dir().join(format!(
        "wayline-fritz-{}",
        crate::router_secrets::random_hex().unwrap()
    ));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("password");
    std::fs::write(&file, format!("{password}\n")).unwrap();
    let router: RouterConfig = serde_json::from_value(serde_json::json!({
        "name": "site-a",
        "type": "fritzbox",
        "url": format!("http://{}", listener.local_addr().unwrap()),
        "client_subnets": ["192.168.40.0/24"],
        "username": "wayline",
        "password_file": file.to_str().unwrap(),
    }))
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
    let result = poll(&client, &router).await;
    server.abort();
    std::fs::remove_dir_all(&dir).unwrap();
    result
}

/// The box closes the list's connection without ending it cleanly (TLS: no
/// `close_notify`): a whole document still counts, one cut short doesn't.
#[tokio::test]
async fn t8_2_fritzbox_host_list_ending_in_an_error_counts_only_whole() {
    use std::sync::Arc;
    use wayline_filter::fetch::SystemResolver;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for (body, whole) in [("<List><Item/></List>", true), ("<List><Item/>", false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            // The length promises more than is sent: the read ends in an error.
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len() + 10
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
        });
        let client = Client::new(Arc::new(SystemResolver), &[]).unwrap();
        let req = http::Request::get(format!("http://{addr}/devicehostlist.lua?sid=1"))
            .body(Vec::new())
            .unwrap();
        let got = list_body(&client, req).await;
        server.await.unwrap();
        assert_eq!(got.is_ok(), whole, "{body}: {got:?}");
    }
}

/// REQ: T8.2, FLT-006 (ADR-208) — a host list answer that is XML but not a host list (an error
/// document, a page) fails the read in the entries, so the box keeps its last list and backs off,
/// rather than an empty list replacing it; an empty `List` is still a list (a box with no hosts).
#[tokio::test]
async fn t8_2_fritzbox_a_host_list_that_isnt_a_list_fails() {
    for body in [
        "<Error>bad sid</Error>",
        "<html><body>Session expired</body></html>",
        "<?xml version=\"1.0\" ?>\n<Error><Item/></Error>",
    ] {
        let failed = poll_signed_in("secret", body.as_bytes().to_vec())
            .await
            .unwrap_err();
        assert!(failed.in_entries && !failed.sign_in, "{body}: {failed:?}");
        assert_eq!(
            failed.message, "host list: TR-064 answer is not a host list",
            "{body}"
        );
    }
    for empty in ["<List/>", "<?xml version=\"1.0\" ?>\n<List>\n</List>\n"] {
        let (polled, left_out) = poll_signed_in("secret", empty.as_bytes().to_vec())
            .await
            .unwrap();
        assert_eq!((polled.now.len(), left_out), (0, 0), "{empty}");
    }
}

/// A host list row at 192.168.`net`.`last`.
fn item(net: u8, last: u8, active: u8, name: &str) -> String {
    format!(
        "<Item><IPAddress>192.168.{net}.{last}</IPAddress><MACAddress>02:AA:BB:CC:DD:{last:02X}</MACAddress><Active>{active}</Active><HostName>{name}</HostName></Item>"
    )
}

fn list(rows: &[String]) -> Vec<u8> {
    wire(&format!("<List>\n{}\n</List>", rows.join("\n")))
}

#[tokio::test]
async fn t8_2_fritzbox_signed_in_reads_the_whole_host_list() {
    let rows = [
        item(40, 2, 1, "Tablet"),
        item(40, 3, 0, "Away"),
        item(50, 2, 1, "Elsewhere"),
    ];
    let (polled, left_out) = poll_signed_in("secret", list(&rows)).await.unwrap();
    assert_eq!(left_out, 0);
    assert_eq!(
        polled.now,
        [(
            "02:aa:bb:cc:dd:02".into(),
            Ipv4Addr::new(192, 168, 40, 2),
            Some("Tablet".into())
        )]
    );
    let refused = poll_signed_in("wrong", list(&rows)).await.unwrap_err();
    // It backs off (`t8_2_fritzbox_a_refused_sign_in_backs_off`).
    assert!(refused.in_entries, "{refused:?}");
    assert!(
        refused.message.starts_with("X_AVM-DE_GetHostListPath: ")
            && refused.message.contains("username and password"),
        "{refused:?}"
    );
}

/// REQ: T8.2, FLT-006 (ADR-208, ADR-207) — a sign-in the box refuses (HTTP 401 after the Digest
/// answer) backs off like a failure in the host list: on the routers' schedule (`simulate`, the
/// decisions of `run` on a monotonic clock) it is asked again after 15, 30, 60, 120, then every
/// 240 s, not every 15 s from every full member. Its error, which the log line shows next to
/// the router's name, names the step and never the password, the username or the password file.
#[tokio::test]
async fn t8_2_fritzbox_a_refused_sign_in_backs_off() {
    use crate::routers::tests::{Read, fritz, simulate};
    let rows = [item(40, 2, 1, "Tablet")];
    let (polled, _) = poll_signed_in("secret", list(&rows)).await.unwrap();
    assert_eq!(polled.now.len(), 1);
    let refused = poll_signed_in("wrong", list(&rows)).await.unwrap_err();
    assert_eq!(
        refused.message,
        "X_AVM-DE_GetHostListPath: TR-064 HTTP 401: the box refused the username and password"
    );
    let temp = std::env::temp_dir();
    for private in ["wrong", "wayline", "password_file", temp.to_str().unwrap()] {
        assert!(!refused.message.contains(private), "{private}: {refused:?}");
    }
    let ended = read_of(&refused);
    // Signed in at 0; from 600 s on, the box refuses the password.
    let reads = simulate(&[fritz("box", 600)], true, 1_800, &|_, now| {
        if now < 600 { Read::Ok } else { ended }
    });
    let gaps: Vec<u64> = reads["box"].windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(
        gaps,
        [600, 15, 30, 60, 120, 240, 240, 240, 240],
        "{reads:?}"
    );
}

/// How `run` counts a failed read on the routers' schedule (`simulate`).
fn read_of(failed: &Failed) -> crate::routers::tests::Read {
    use crate::routers::tests::Read;
    if failed.sign_in {
        Read::FailsSignIn
    } else if failed.in_entries {
        Read::FailsInEntries
    } else {
        Read::FailsBefore
    }
}

/// A `UPnP` fault 606, "Action Not Authorized" (a box user without the right), as a box sends it.
const FAULT_606: &str = "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:dslforum-org:control-1-0\"><errorCode>606</errorCode><errorDescription>Action Not Authorized</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>";

/// A SOAP answer without the host list's path.
const NO_PATH: &str =
    "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body/></s:Envelope>";

/// REQ: T8.2, FLT-006 (ADR-208) — once the box was sent the credentials (the Digest answer),
/// every failure of the read backs off, so the box isn't signed in to every 15 s from every full
/// member: a refused password, a 403, a `UPnP` 606 fault (a user without the right), a 503, an
/// answer without the path, a cut connection, and no answer in 5 s. On the routers' schedule
/// (`simulate`), a box read every 30 s is then asked again after 15, 30, 60, 120, then every
/// 240 s, never every 30 s. On tokio's paused clock, held still while the sockets work (see
/// `t8_2_fritzbox_host_list_has_its_own_time_budget`); only the stalled answer moves it.
#[tokio::test(start_paused = true)]
async fn t8_2_fritzbox_any_failure_after_the_sign_in_backs_off() {
    use crate::routers::tests::{Read, fritz, simulate};
    // Runs until `stop` is dropped (at the end, or when an assertion fails).
    let (stop, gate) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _ = gate.recv();
    });
    let one = || axum::body::Body::from(list(&[item(40, 2, 1, "Tablet")]));
    let mut failures = vec![(
        "a refused password",
        poll_signed_in_with("wrong", Signed::Path, one)
            .await
            .unwrap_err(),
    )];
    for (what, status, body) in [
        ("a 403", 403, ""),
        ("a UPnP 606 fault", 500, FAULT_606),
        ("a 503", 503, ""),
        ("an answer without the path", 200, NO_PATH),
    ] {
        let failed = poll_signed_in_with("secret", Signed::Answer(status, body), one)
            .await
            .unwrap_err();
        failures.push((what, failed));
    }
    let cut = poll_signed_in_with("secret", Signed::Cut, one)
        .await
        .unwrap_err();
    failures.push(("a cut connection", cut));
    let (signed_in, mut was_signed_in) = tokio::sync::mpsc::unbounded_channel();
    let stalled = tokio::spawn(poll_signed_in_with("secret", Signed::Stall(signed_in), one));
    was_signed_in.recv().await.unwrap();
    tokio::time::advance(Duration::from_secs(6)).await;
    failures.push(("no answer in 5 s", stalled.await.unwrap().unwrap_err()));
    for (what, failed) in &failures {
        eprintln!("{what}: {failed:?}");
    }
    let gaps = |at: &[u64]| at.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
    for (what, failed) in &failures {
        assert!(failed.in_entries && failed.sign_in, "{what}: {failed:?}");
        assert!(
            failed.message.starts_with("X_AVM-DE_GetHostListPath: "),
            "{what}: {failed:?}"
        );
        // Read every 30 s; from 60 s on, every read fails like this one.
        let ended = read_of(failed);
        let reads = simulate(&[fritz("box", 30)], false, 1_200, &|_, now| {
            if now < 60 { Read::Ok } else { ended }
        });
        assert_eq!(
            gaps(&reads["box"]),
            [30, 30, 15, 30, 60, 120, 240, 240, 240],
            "{what}: {failed:?}"
        );
    }
    drop(stop);
    holder.await.unwrap();
}

/// REQ: T8.2, FLT-006 (ADR-208, ADR-207) — the size limits hold for the signed-in list too: a
/// row over [`ANSWER_MAX`] bytes or not UTF-8 leaves out only that row, and a list that leaves
/// out every row, or is over the list's own limits, fails in the entries (so it backs off).
#[tokio::test]
async fn t8_2_fritzbox_signed_in_list_is_held_to_the_size_limits() {
    let long = "a".repeat(usize::try_from(ANSWER_MAX).unwrap());
    for bad in [long.as_str(), "Tablet%FF%"] {
        let rows = [item(40, 2, 1, bad), item(40, 3, 1, "Phone")];
        let (polled, left_out) = poll_signed_in("secret", list(&rows)).await.unwrap();
        assert_eq!((polled.now.len(), left_out), (1, 1));
        let failed = poll_signed_in("secret", list(&rows[..1]))
            .await
            .unwrap_err();
        assert!(failed.in_entries, "{failed:?}");
        assert!(
            failed.message.contains("no usable host entries"),
            "{failed:?}"
        );
    }
    let many = |n: usize| vec![item(40, 2, 1, "Tablet"); n];
    let (polled, _) = poll_signed_in("secret", list(&many(MAX_HOSTS)))
        .await
        .unwrap();
    assert_eq!(polled.now.len(), MAX_HOSTS);
    let nodes = "<a/>".repeat(usize::try_from(LIST_NODES_MAX).unwrap());
    let attributes = "=".repeat(LIST_ATTRIBUTES_MAX + 1);
    for (body, why) in [
        (list(&many(MAX_HOSTS + 1)), "host count"),
        (list(&[nodes]), "XML nodes"),
        (list(&[attributes]), "attributes"),
        (vec![b' '; LIST_MAX + 1], "bytes"),
    ] {
        let failed = poll_signed_in("secret", body).await.unwrap_err();
        assert!(failed.in_entries, "{failed:?}");
        assert!(
            failed.message.starts_with("host list: ") && failed.message.contains(why),
            "{failed:?}"
        );
    }
}

/// A host list of `n` rows shaped like the file `X_AVM-DE_GetHostListPath` names: the XML
/// declaration, one element a line, and every element of an item (AVM's TR-064 Hosts
/// documentation), with realistic values at the long end: names of 40 characters, a repeater's
/// model, URLs (one with a query, so an `=` counted against the attributes), two MACs in the list.
/// Row `i` is at 192.168.40.0 + i + 1 (so from 192.168.40.1 into 192.168.44.0), active.
fn real_shaped_list(n: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("<?xml version=\"1.0\" ?>\n<List>\n");
    for i in 0..n {
        let host = u32::try_from(i + 1).unwrap();
        let ip = Ipv4Addr::from(u32::from(Ipv4Addr::new(192, 168, 40, 0)) + host);
        let [_, _, c, d] = ip.octets();
        let mac = format!("3C:A6:2F:{:02X}:{c:02X}:{d:02X}", i % 251);
        let name = format!("Galaxy-S23-Ultra-von-Maximilian-{i:08}");
        let _ = write!(
            out,
            "<Item>\n<Index>{index}</Index>\n<IPAddress>{ip}</IPAddress>\n<MACAddress>{mac}</MACAddress>\n<Active>1</Active>\n<HostName>{name}</HostName>\n<InterfaceType>802.11</InterfaceType>\n<X_AVM-DE_Port>0</X_AVM-DE_Port>\n<X_AVM-DE_Speed>1201</X_AVM-DE_Speed>\n<X_AVM-DE_UpdateAvailable>0</X_AVM-DE_UpdateAvailable>\n<X_AVM-DE_UpdateSuccessful>unknown</X_AVM-DE_UpdateSuccessful>\n<X_AVM-DE_InfoURL>http://{ip}/?lp=overview</X_AVM-DE_InfoURL>\n<X_AVM-DE_MACAddressList>{mac},3C:A6:2F:00:{c:02X}:{d:02X}</X_AVM-DE_MACAddressList>\n<X_AVM-DE_Model>FRITZ!Repeater 6000</X_AVM-DE_Model>\n<X_AVM-DE_URL>http://{ip}</X_AVM-DE_URL>\n<X_AVM-DE_Guest>0</X_AVM-DE_Guest>\n<X_AVM-DE_RequestClient>0</X_AVM-DE_RequestClient>\n<X_AVM-DE_VPN>0</X_AVM-DE_VPN>\n<X_AVM-DE_WANAccess>granted</X_AVM-DE_WANAccess>\n<X_AVM-DE_Disallow>0</X_AVM-DE_Disallow>\n<X_AVM-DE_IsMeshable>1</X_AVM-DE_IsMeshable>\n<X_AVM-DE_Priority>0</X_AVM-DE_Priority>\n<X_AVM-DE_FriendlyName>{name}</X_AVM-DE_FriendlyName>\n<X_AVM-DE_FriendlyNameIsWriteable>1</X_AVM-DE_FriendlyNameIsWriteable>\n</Item>\n",
            index = i + 1,
        );
    }
    out + "</List>\n"
}

/// REQ: T8.2, FLT-006 (ADR-208) — the documented 1,024-host limit is the one that binds: a list
/// of 1,024 rows shaped like a real one is within the list's byte, node and attribute limits and
/// is read whole (its rows in `client_subnets` kept); one of 1,025 rows, still within those
/// limits, fails on the host count. Prints the counts against the limits.
#[tokio::test]
async fn t8_2_fritzbox_reads_1024_real_shaped_rows() {
    let full = real_shaped_list(MAX_HOSTS);
    let doc = list_xml(&full).unwrap();
    let nodes = doc.descendants().count();
    let equals = full.bytes().filter(|b| *b == b'=').count();
    eprintln!(
        "1,024 real-shaped rows: {} bytes of {LIST_MAX}, {nodes} nodes of {LIST_NODES_MAX}, {equals} attributes (each `=`) of {LIST_ATTRIBUTES_MAX}, the longest row {} bytes of {ANSWER_MAX}",
        full.len(),
        doc.root_element()
            .children()
            .filter(|n| n.has_tag_name("Item"))
            .map(|n| n.range().len())
            .max()
            .unwrap_or(0),
    );
    assert!(full.len() <= LIST_MAX);
    assert!(nodes <= usize::try_from(LIST_NODES_MAX).unwrap());
    assert!(equals <= LIST_ATTRIBUTES_MAX);
    // The rows in 192.168.40.0/24 (the fake's `client_subnets`): 192.168.40.1 to .255.
    let (polled, left_out) = poll_signed_in("secret", full.clone().into_bytes())
        .await
        .unwrap();
    assert_eq!((polled.now.len(), left_out), (255, 0));
    assert!(
        polled.now.iter().all(|(mac, ip, name)| ip.octets()[2] == 40
            && mac.len() == 17
            && name.as_deref().is_some_and(|n| n.len() == 40)),
        "{:?}",
        polled.now.first()
    );
    let over = real_shaped_list(MAX_HOSTS + 1);
    assert!(
        list_xml(&over).is_ok(),
        "1,025 rows are within the list's limits"
    );
    let failed = poll_signed_in("secret", over.into_bytes())
        .await
        .unwrap_err();
    assert!(failed.in_entries, "{failed:?}");
    assert_eq!(failed.message, "host list: invalid TR-064 host count");
}

/// REQ: T8.2, FLT-006 (ADR-208) — AVM documents the host list's root as `List`; a root named
/// otherwise is still a host list when its `Item` rows carry an address (`IPAddress` or
/// `MACAddress`), so a box that names it differently is read. An error document is not one (it
/// fails and keeps the last list), and an empty `List` is an empty list.
#[tokio::test]
async fn t8_2_fritzbox_a_host_list_under_another_root_is_read() {
    let other = real_shaped_list(3)
        .replace("<List>", "<HostList>")
        .replace("</List>", "</HostList>");
    let (polled, left_out) = poll_signed_in("secret", other.into_bytes()).await.unwrap();
    assert_eq!((polled.now.len(), left_out), (3, 0));
    let failed = poll_signed_in("secret", b"<Error>bad sid</Error>".to_vec())
        .await
        .unwrap_err();
    assert!(failed.in_entries && !failed.sign_in, "{failed:?}");
    assert_eq!(
        failed.message,
        "host list: TR-064 answer is not a host list"
    );
    let (polled, left_out) = poll_signed_in("secret", b"<List/>".to_vec()).await.unwrap();
    assert_eq!((polled.now.len(), left_out), (0, 0));
}

#[test]
fn flt_006_fritzbox_uses_only_active_hosts_in_the_configured_network() {
    let doc = xml("<rows>
        <row><NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>Tablet &amp; keyboard</NewHostName><NewMACAddress>02:AA:BB:CC:DD:EE</NewMACAddress></row>
        <row><NewIPAddress>192.168.40.3</NewIPAddress><NewActive>true</NewActive><NewHostName>Phone</NewHostName></row>
        <row><NewIPAddress>192.168.40.4</NewIPAddress><NewActive>0</NewActive></row>
        <row><NewIPAddress>192.168.50.2</NewIPAddress><NewActive>1</NewActive></row>
    </rows>").unwrap();
    let networks = [Cidr::parse("192.168.40.0/24").unwrap()];
    let rows: Vec<_> = doc
        .root_element()
        .children()
        .filter_map(|node| host(node, "New", &networks))
        .collect();
    assert_eq!(
        rows,
        [
            (
                "02:aa:bb:cc:dd:ee".into(),
                Ipv4Addr::new(192, 168, 40, 2),
                Some("Tablet & keyboard".into())
            ),
            (
                String::new(),
                Ipv4Addr::new(192, 168, 40, 3),
                Some("Phone".into())
            ),
        ]
    );
}

/// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document with more
/// than [`NAMESPACES_MAX`] namespace declarations is refused before it is parsed.
#[test]
fn flt_006_fritzbox_refuses_a_document_with_many_namespace_declarations() {
    use std::fmt::Write as _;
    let nested = |n: usize| {
        let mut doc = String::new();
        for i in 0..n {
            let _ = write!(doc, "<p{i}:e xmlns:p{i}=\"urn:example:{i}\">");
        }
        for i in (0..n).rev() {
            let _ = write!(doc, "</p{i}:e>");
        }
        doc
    };
    assert!(xml(&nested(NAMESPACES_MAX)).is_ok());
    let err = xml(&nested(NAMESPACES_MAX + 1)).unwrap_err();
    assert!(err.contains("namespace declarations"), "{err}");
}

/// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document with more than
/// [`ATTRIBUTES_MAX`] attributes is refused before it is parsed.
#[test]
fn flt_006_fritzbox_refuses_a_document_with_many_attributes() {
    use std::fmt::Write as _;
    let element = |n: usize| {
        let mut doc = String::from("<r");
        for i in 0..n {
            let _ = write!(doc, " a{i}=\"\"");
        }
        doc + "/>"
    };
    assert!(xml(&element(ATTRIBUTES_MAX)).is_ok());
    let err = xml(&element(ATTRIBUTES_MAX + 1)).unwrap_err();
    assert!(err.contains("attributes"), "{err}");
}

/// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a document of more than
/// [`NODES_MAX`] nodes is refused.
#[test]
fn flt_006_fritzbox_refuses_a_document_over_the_node_limit() {
    let doc = |n: usize| format!("<r>{}</r>", "<a/>".repeat(n));
    assert!(xml(&doc(1_000)).is_ok());
    let err = xml(&doc(usize::try_from(NODES_MAX).unwrap())).unwrap_err();
    assert!(err.contains("XML nodes"), "{err}");
}

/// An entry answer over [`ANSWER_MAX`] bytes.
fn padded(_: usize) -> (u16, String) {
    let pad = "x".repeat(usize::try_from(ANSWER_MAX).unwrap());
    (
        200,
        format!(
            "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewX>{pad}</NewX>"
        ),
    )
}

/// Entry 0 is over [`ANSWER_MAX`] bytes; the others are the tablet.
fn padded_first(i: usize) -> (u16, String) {
    if i == 0 { padded(i) } else { tablet(i) }
}

/// REQ: T8.2, FLT-006 (ADR-207) — size limits on what the box sends: a SOAP answer over
/// [`ANSWER_MAX`] bytes is refused (a host entry's leaves out only that entry), and a
/// description over [`DESCRIPTION_MAX`] fails the read.
#[tokio::test]
async fn flt_006_fritzbox_refuses_an_answer_over_16_kib() {
    fn huge() -> (u16, String) {
        let (status, body) = advertised();
        let pad = " ".repeat(usize::try_from(DESCRIPTION_MAX).unwrap());
        (status, body + &pad)
    }
    let (polled, left_out) = poll_fake_with(advertised, 2, padded_first).await.unwrap();
    assert_eq!((polled.now.len(), left_out), (1, 1));
    let err = poll_fake_with(huge, 1, tablet).await.unwrap_err().message;
    assert!(
        err.starts_with("tr64desc.xml: ")
            && err.contains(&format!(
                "over the size limits: more than {DESCRIPTION_MAX} bytes"
            )),
        "{err}"
    );
}

/// Entry 1 is over the size limits by its host name: 40 `xmlns`.
fn named_xmlns(i: usize) -> (u16, String) {
    named(i, &"xmlns".repeat(40))
}

/// Entry 1 is over the size limits by its host name: 300 `=`.
fn named_equals(i: usize) -> (u16, String) {
    named(i, &"=".repeat(300))
}

/// Entry `i` at 192.168.40.(10 + i), entry 1 named `name`, the others by their index.
fn named(i: usize, name: &str) -> (u16, String) {
    let name = if i == 1 {
        name.to_owned()
    } else {
        format!("host-{i}")
    };
    (
        200,
        format!(
            "<NewIPAddress>192.168.40.{}</NewIPAddress><NewActive>1</NewActive><NewHostName>{name}</NewHostName><NewMACAddress>02:00:00:00:00:{i:02x}</NewMACAddress>",
            10 + i
        ),
    )
}

/// REQ: T8.2, FLT-006 (ADR-207) — a host entry over the size limits leaves out only that entry:
/// the read succeeds with every other host, and says how many were left out.
#[tokio::test]
async fn flt_006_fritzbox_a_host_entry_over_the_limits_leaves_out_only_its_row() {
    let entries: [fn(usize) -> (u16, String); 2] = [named_xmlns, named_equals];
    for entry in entries {
        let (polled, left_out) = poll_fake_with(advertised, 3, entry).await.unwrap();
        let names: Vec<_> = polled.now.iter().map(|d| d.2.clone()).collect();
        assert_eq!(
            names,
            [Some("host-0".to_owned()), Some("host-2".to_owned())],
            "{polled:?}"
        );
        assert_eq!(left_out, 1);
    }
}

/// Every entry is inactive: read, with no row.
fn inactive(_: usize) -> (u16, String) {
    (
        200,
        "<NewIPAddress>192.168.40.2</NewIPAddress><NewActive>0</NewActive>".into(),
    )
}

/// REQ: T8.2, FLT-006 (ADR-207) — a read that leaves out every entry it asked for fails (in the
/// entries), so the box keeps its last list and the backoff applies; a box that reports no hosts,
/// or whose entries give no row (inactive), still reads as an empty list.
#[tokio::test]
async fn flt_006_fritzbox_a_read_that_leaves_out_every_entry_fails() {
    let failed = poll_fake_with(advertised, 2, padded).await.unwrap_err();
    assert!(failed.in_entries, "{failed:?}");
    assert!(
        failed.message.contains("no usable host entries"),
        "{failed:?}"
    );
    let (polled, left_out) = poll_fake_with(advertised, 0, padded).await.unwrap();
    assert_eq!((polled.now.len(), left_out), (0, 0));
    let (polled, left_out) = poll_fake_with(advertised, 2, inactive).await.unwrap();
    assert_eq!((polled.now.len(), left_out), (0, 0));
}

/// Entry 1's host name holds a raw control character, which XML doesn't allow.
fn named_control(i: usize) -> (u16, String) {
    named(i, "Tablet\u{1}")
}

/// Entry 1's host name holds a byte that is never UTF-8 (the fake sends `%FF%` as 0xFF).
fn named_not_utf8(i: usize) -> (u16, String) {
    named(i, "Tablet%FF%")
}

/// REQ: T8.2, FLT-006 (ADR-207) — a host entry whose answer can't be read (not XML, or not
/// UTF-8) leaves out only that entry, as one over the size limits does: the read succeeds with
/// every other host, and says how many were left out.
#[tokio::test]
async fn flt_006_fritzbox_an_unreadable_host_entry_leaves_out_only_its_row() {
    let entries: [fn(usize) -> (u16, String); 2] = [named_control, named_not_utf8];
    for entry in entries {
        let (polled, left_out) = poll_fake_with(advertised, 3, entry).await.unwrap();
        let names: Vec<_> = polled.now.iter().map(|d| d.2.clone()).collect();
        assert_eq!(
            names,
            [Some("host-0".to_owned()), Some("host-2".to_owned())],
            "{polled:?}"
        );
        assert_eq!(left_out, 1);
    }
}

/// REQ: T8.2, FLT-006 (ADR-207) — size limits on host names: a name of up to 253 bytes is kept,
/// a longer one (bytes, not characters) is not, and the row stays with its address and MAC; a
/// MAC field longer than [`MAC_MAX`] bytes is kept as no MAC.
#[test]
fn flt_006_fritzbox_host_name_is_bounded() {
    let networks = [Cidr::parse("192.168.40.0/24").unwrap()];
    let one = |name: &str, mac: &str| {
        let body = format!(
            "<row><NewIPAddress>192.168.40.2</NewIPAddress><NewActive>1</NewActive><NewHostName>{name}</NewHostName><NewMACAddress>{mac}</NewMACAddress></row>"
        );
        let doc = xml(&body).unwrap();
        host(doc.root_element(), "New", &networks).unwrap()
    };
    let mac = "02:AA:BB:CC:DD:EE";
    let longest = "a".repeat(HOST_NAME_MAX);
    assert_eq!(one(&longest, mac).2.as_deref(), Some(longest.as_str()));
    let row = one(&"a".repeat(HOST_NAME_MAX + 1), mac);
    assert_eq!(
        row,
        (
            "02:aa:bb:cc:dd:ee".into(),
            Ipv4Addr::new(192, 168, 40, 2),
            None
        )
    );
    // 127 two-byte characters are 254 bytes.
    assert_eq!(one(&"\u{e9}".repeat(127), mac).2, None);
    assert_eq!(one("Tablet", &"0".repeat(MAC_MAX)).0.len(), MAC_MAX);
    let row = one("Tablet", &"0".repeat(MAC_MAX + 1));
    assert_eq!((row.0.as_str(), row.2.as_deref()), ("", Some("Tablet")));
}

/// A response body sent piece by piece: each piece the test sends; the end when it drops the
/// sender.
#[derive(Debug)]
struct Pieces(tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>);

impl hyper::body::Body for Pieces {
    type Data = bytes::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<bytes::Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|piece| piece.map(|p| Ok(hyper::body::Frame::data(p.into()))))
    }
}

/// [`poll_streamed`]: the sender of the pieces, word when the box is asked for the list, and the
/// poll.
type Streamed = (
    tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    tokio::sync::mpsc::UnboundedReceiver<()>,
    tokio::task::JoinHandle<Result<(Polled, usize), Failed>>,
);

/// A signed-in poll of a fake box whose host list comes in pieces.
fn poll_streamed() -> Streamed {
    let (piece, pieces) = tokio::sync::mpsc::unbounded_channel();
    let (asked, was_asked) = tokio::sync::mpsc::unbounded_channel();
    let pieces = std::sync::Arc::new(std::sync::Mutex::new(Some(pieces)));
    let body = move || {
        let _ = asked.send(());
        axum::body::Body::new(Pieces(pieces.lock().unwrap().take().unwrap()))
    };
    (
        piece,
        was_asked,
        tokio::spawn(poll_signed_in_with("secret", Signed::Path, body)),
    )
}

/// REQ: T8.2, FLT-006 (ADR-208) — the host list file has a time of its own, 30 s (a large list
/// over a slow VPN), not one SOAP answer's 5 s, inside the whole read's 120 s: a list that comes
/// in over 10 s is read; one that stalls fails past 30 s, named by its step and in the entries
/// (so it backs off). On tokio's paused clock: a blocking task holds it still while the sockets
/// work (tokio doesn't move a paused clock by itself while one runs), and the test moves it once
/// the box is asked for the list, whose time has started by then.
#[tokio::test(start_paused = true)]
async fn t8_2_fritzbox_host_list_has_its_own_time_budget() {
    // Runs until `stop` is dropped (at the end, or when an assertion fails).
    let (stop, gate) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _ = gate.recv();
    });
    // Ten rows, a second apart.
    let (piece, mut was_asked, read) = poll_streamed();
    was_asked.recv().await.unwrap();
    let _ = piece.send(b"<List>\n".to_vec());
    for last in 2..12 {
        tokio::time::advance(Duration::from_secs(1)).await;
        let _ = piece.send(item(40, last, 1, "Tablet").into_bytes());
    }
    let _ = piece.send(b"\n</List>".to_vec());
    drop(piece);
    let (polled, left_out) = read.await.unwrap().unwrap();
    assert_eq!((polled.now.len(), left_out), (10, 0));
    // The start of a list, then nothing.
    let (piece, mut was_asked, read) = poll_streamed();
    was_asked.recv().await.unwrap();
    let _ = piece.send(b"<List>\n".to_vec());
    // Still waited for at 29 s.
    tokio::time::advance(Duration::from_secs(29)).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!read.is_finished(), "still read at 29 s");
    tokio::time::advance(Duration::from_secs(2)).await;
    let failed = read.await.unwrap().unwrap_err();
    assert!(failed.in_entries, "{failed:?}");
    assert_eq!(
        failed.message,
        "host list: TR-064 host list not read within 30 s"
    );
    drop((piece, stop));
    holder.await.unwrap();
}
