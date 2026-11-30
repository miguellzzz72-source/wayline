// REQ: FLT-004, API-002, AGT-009 (ADR-206, ADR-180) — Check now and Refresh now of one configured
// list, driven through the real routes, sign-in and backend (the harness of `local_access_tests`),
// against a list server on loopback: a check changes nothing, a refresh is the fetcher's own, a
// node without a fetcher says so, and a local file's lines and errors stay an administrator's.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use wayline_filter::fetch::{
    Client, FetchSettings, Fetcher, ListMeta, Store, SystemResolver, content_hash, count_lines,
};
use tower::ServiceExt as _;

use super::local_access_tests::{Creds, Node};

/// A list server on loopback: `body` with `ETag: "v1"`, and 304 to a request that sends it back.
/// Returns the list's URL and every request's head (lowercase), in order.
async fn list_server(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    serve_lists(vec![body.to_owned()], true).await
}

/// A list server on loopback that answers the n-th request with `bodies[n]` (the last body after
/// them), with the `ETag` `"v<n+1>"`; with `conditional`, 304 to a request that sends back the
/// `ETag` of what it would get. Returns the URL and every request's head (lowercase), in order.
async fn serve_lists(bodies: Vec<String>, conditional: bool) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (heads, bodies) = (Arc::clone(&seen), Arc::new(bodies));
    tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = listener.accept().await else {
                return;
            };
            let (heads, bodies) = (Arc::clone(&heads), Arc::clone(&bodies));
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match conn.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_lowercase();
                let nth = {
                    let mut h = heads.lock().unwrap();
                    h.push(head.clone());
                    (h.len() - 1).min(bodies.len() - 1)
                };
                let etag = format!("\"v{}\"", nth + 1);
                let reply = if conditional && head.contains(&format!("if-none-match: {etag}")) {
                    "HTTP/1.1 304 Not Modified\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
                        .to_owned()
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nconnection: close\r\netag: {etag}\r\ncontent-length: {}\r\n\r\n{}",
                        bodies[nth].len(),
                        bodies[nth]
                    )
                };
                let _ = conn.write_all(reply.as_bytes()).await;
                let _ = conn.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{port}/list.txt"), seen)
}

/// `n` names under `tag`, one a line.
fn names(n: usize, tag: &str) -> String {
    (0..n).fold(String::new(), |mut s, i| {
        use std::fmt::Write as _;
        let _ = writeln!(s, "{tag}{i}.example.com");
        s
    })
}

/// REQ: FLT-004, API-002 (ADR-147, ADR-206) — a list held for shrinking says that Refresh now takes
/// it, and Refresh now through the API takes it while the source still serves the held content.
#[tokio::test]
async fn flt_004_refresh_now_takes_a_held_list_as_its_message_says() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = serve_lists(vec![names(2000, "a"), names(600, "b")], false).await;
    let (fetcher, _changed) =
        with_lists(&n, &format!("[[list]]\nname = \"big\"\nurl = \"{url}\"\n"));
    let spec = wayline_filter::fetch::ListSpec::from_config(&n.src.config.load())
        .pop()
        .unwrap();
    // The schedule's two refreshes: stored, then held.
    assert_eq!(
        fetcher.refresh_one(&spec).await,
        wayline_filter::fetch::Outcome::Updated
    );
    assert!(matches!(
        fetcher.refresh_one(&spec).await,
        wayline_filter::fetch::Outcome::Held(_)
    ));
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    let why = list_of(&page, "big")["error"].as_str().unwrap().to_owned();
    assert!(why.contains("Refresh now on the Lists page"), "{why}");
    let (s, _, v) = post(&n, "/api/v1/lists/big/refresh", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            v["outcome"].as_str(),
            v["lines"].as_u64(),
            v["state"].as_str()
        ),
        (Some("updated"), Some(600), Some("ok")),
        "{v}"
    );
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    assert!(list_of(&page, "big")["error"].is_null(), "{page}");
}

/// A loopback port nothing listens on: a download from it is refused.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The node's configuration is `toml` (its data directory added), and it downloads lists with a
/// fetcher of its own whose compiler signal is returned.
fn with_lists(n: &Node, toml: &str) -> (Arc<Fetcher>, tokio::sync::watch::Receiver<u64>) {
    let mut cfg: wayline_config::Config = toml::from_str(toml).unwrap();
    cfg.node.data_dir = wayline_config::SafeString::new(n.data()).unwrap();
    n.src.file_config.store(Arc::new(cfg.clone()));
    n.src.config.store(Arc::new(cfg.clone()));
    let fetcher = Arc::new(Fetcher::new(
        Store::open(std::path::Path::new(&n.data())).unwrap(),
        Client::new(Arc::new(SystemResolver), &[]).unwrap(),
        FetchSettings::from_config(&cfg),
    ));
    let (tx, rx) = tokio::sync::watch::channel(0);
    n.src
        .lists
        .store(Some(Arc::new(crate::lists::ListsShared::new(
            Arc::clone(&fetcher),
            tx,
        ))));
    (fetcher, rx)
}

/// Stores `body` as `name`'s copy from `source`, with these validators and state.
fn stored(fetcher: &Fetcher, name: &str, source: &str, body: &[u8], meta: ListMeta) -> ListMeta {
    fetcher.store().save_source(name, body).unwrap();
    let meta = ListMeta {
        source: source.to_owned(),
        content_hash: Some(content_hash(body)),
        bytes: body.len() as u64,
        lines: count_lines(body),
        ..meta
    };
    fetcher.store().save_meta(name, &meta).unwrap();
    meta
}

fn meta_of(fetcher: &Fetcher, name: &str) -> ListMeta {
    fetcher.store().load_meta(name)
}

/// What the fetch loop does first: read each configured list's stored state.
fn load(n: &Node, fetcher: &Fetcher) {
    let _ = fetcher.due(
        &wayline_filter::fetch::ListSpec::from_config(&n.src.config.load()),
        0,
    );
}

/// A POST with no body; the status, `Retry-After` and the answer.
async fn post(
    n: &Node,
    uri: &str,
    creds: &Creds,
) -> (StatusCode, Option<String>, serde_json::Value) {
    let mut req = Request::post(uri).header("x-wayline-reason", "list now tests");
    for (k, v) in creds {
        req = req.header(*k, v.as_str());
    }
    let resp = n
        .app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let retry = resp
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        retry,
        serde_json::from_slice(&bytes).unwrap_or_default(),
    )
}

fn list_of<'a>(v: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["name"] == name)
        .unwrap()
}

/// REQ: FLT-004, API-002 (ADR-206) — Check now of a list whose source can't be reached says so
/// (`ok` false, the error, on this node), and the list keeps its copy and its state: nothing is
/// stored or recorded. Refresh now may follow at once; a second check within 10 s is 429 with
/// `Retry-After`; an unknown list is 404; a viewer may not.
#[tokio::test]
async fn flt_004_check_now_of_a_failing_list_changes_nothing() {
    let n = Node::new(wayline_config::Config::default());
    let url = format!("http://127.0.0.1:{}/list.txt", closed_port());
    let (fetcher, changed) =
        with_lists(&n, &format!("[[list]]\nname = \"web\"\nurl = \"{url}\"\n"));
    let before = stored(
        &fetcher,
        "web",
        &url,
        b"ads.example.com\ntracker.example.net\n",
        ListMeta {
            last_attempt: Some(5_000),
            last_success: Some(5_000),
            ..ListMeta::default()
        },
    );
    load(&n, &fetcher);
    let refused = crate::list_now::counted("check", "refused");
    let failed = crate::list_now::counted("check", "failed");

    let (s, _, v) = post(&n, "/api/v1/lists/web/check", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["ok"].as_bool(), v["outcome"].as_str(), v["op"].as_str()),
        (Some(false), Some("failed"), Some("check")),
        "{v}"
    );
    assert_eq!(v["detail"], "not downloaded", "{v}");
    assert!(v["error"].as_str().is_some_and(|e| !e.is_empty()), "{v}");
    assert_eq!(v["node"], crate::http::node_name(&n.src.config.load()));
    assert_eq!(meta_of(&fetcher, "web"), before, "no state changed");
    assert_eq!(
        fetcher.store().read_source("web").unwrap(),
        b"ads.example.com\ntracker.example.net\n",
        "the copy stays"
    );
    assert!(!changed.has_changed().unwrap(), "nothing for the compiler");
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    assert_eq!(list_of(&page, "web")["state"], "ok", "{page}");
    assert!(list_of(&page, "web")["error"].is_null(), "{page}");
    assert!(crate::list_now::counted("check", "failed") > failed);

    // A check doesn't hold back the refresh it suggests. The refresh fails too: it shows why at
    // once, and leaves the failure count and the schedule as they were.
    let (s, _, v) = post(&n, "/api/v1/lists/web/refresh", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["outcome"], "failed", "{v}");
    let pressed = meta_of(&fetcher, "web");
    assert!(pressed.last_error.is_some(), "{pressed:?}");
    assert_eq!(
        (
            pressed.consecutive_failures,
            pressed.last_attempt,
            pressed.content_hash.clone()
        ),
        (0, before.last_attempt, before.content_hash.clone()),
        "no failure counted, no attempt moved"
    );
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    assert!(list_of(&page, "web")["error"].is_string(), "{page}");
    // The limit: one check of a list every 10 s.
    let (s, retry, v) = post(&n, "/api/v1/lists/web/check", &n.operator).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")),
        "{v}"
    );
    let retry: u64 = retry.unwrap().parse().unwrap();
    assert!((1..=10).contains(&retry), "{retry}");
    assert!(crate::list_now::counted("check", "refused") > refused);

    let (s, _, v) = post(&n, "/api/v1/lists/nothing-here/check", &n.operator).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("not_found")),
        "{v}"
    );
    let (s, _, _) = post(&n, "/api/v1/lists/web/check", &n.viewer).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a viewer can't");
}

/// REQ: FLT-004 (ADR-206) — Refresh now of a failed list whose source works again stores it, tells
/// the compiler, and clears the failure (the Lists page shows it `ok`, without the error); Refresh
/// now of an unchanged list is one conditional request and changes no content; Check now of the
/// stored list says it is the same as the stored copy, with its rules.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one flow: a failed list, an unchanged one, a check
async fn flt_004_refresh_now_clears_a_failed_list_and_an_unchanged_one_costs_one_request() {
    let n = Node::new(wayline_config::Config::default());
    let (url, heads) = list_server("ads.example.com\ntracker.example.net\n").await;
    let (fetcher, mut changed) = with_lists(
        &n,
        &format!(
            "[[list]]\nname = \"broken\"\nurl = \"{url}\"\n[[list]]\nname = \"current\"\nurl = \"{url}\"\n"
        ),
    );
    fetcher
        .store()
        .save_meta(
            "broken",
            &ListMeta {
                source: url.clone(),
                last_attempt: Some(5_000),
                last_error: Some("network is unreachable".into()),
                consecutive_failures: 2,
                ..ListMeta::default()
            },
        )
        .unwrap();
    let body = b"ads.example.com\ntracker.example.net\n";
    let current = stored(
        &fetcher,
        "current",
        &url,
        body,
        ListMeta {
            etag: Some("\"v1\"".into()),
            last_attempt: Some(5_000),
            last_success: Some(5_000),
            last_changed: Some(5_000),
            ..ListMeta::default()
        },
    );
    load(&n, &fetcher);
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    assert_eq!(list_of(&page, "broken")["state"], "failed", "{page}");

    let (s, _, v) = post(&n, "/api/v1/lists/broken/refresh", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            v["ok"].as_bool(),
            v["outcome"].as_str(),
            v["state"].as_str()
        ),
        (Some(true), Some("updated"), Some("ok")),
        "{v}"
    );
    assert_eq!(
        (v["lines"].as_u64(), v["bytes"].as_u64()),
        (Some(2), Some(36)),
        "{v}"
    );
    let meta = meta_of(&fetcher, "broken");
    assert!(
        meta.last_error.is_none() && meta.consecutive_failures == 0 && meta.has_content(),
        "{meta:?}"
    );
    assert!(changed.has_changed().unwrap(), "the compiler is told");
    changed.borrow_and_update();
    let (_, page) = n.send("GET", "/api/v1/lists", &n.viewer, None).await;
    assert_eq!(list_of(&page, "broken")["state"], "ok", "{page}");
    assert!(list_of(&page, "broken")["error"].is_null(), "{page}");

    let asked = heads.lock().unwrap().len();
    let (s, _, v) = post(&n, "/api/v1/lists/current/refresh", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["outcome"].as_str(), v["ok"].as_bool()),
        (Some("unchanged"), Some(true)),
        "{v}"
    );
    let heads_now = heads.lock().unwrap().clone();
    assert_eq!(heads_now.len(), asked + 1, "one request");
    assert!(
        heads_now[asked].contains("if-none-match: \"v1\""),
        "a conditional one: {}",
        heads_now[asked]
    );
    let after = meta_of(&fetcher, "current");
    assert_eq!(
        (after.content_hash, after.last_changed, after.bytes),
        (current.content_hash, current.last_changed, current.bytes),
        "no content changed"
    );
    assert!(!changed.has_changed().unwrap(), "nothing for the compiler");

    // Check now of another name of the same source: what a refresh would do, with its rules.
    let mut cfg = (*n.src.config.load_full()).clone();
    let mut third = cfg.list[0].clone();
    third.name = wayline_config::SafeString::new("third").unwrap();
    cfg.list.push(third);
    n.src.config.store(Arc::new(cfg));
    let (s, _, v) = post(&n, "/api/v1/lists/third/check", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (
            v["ok"].as_bool(),
            v["outcome"].as_str(),
            v["rules"].as_u64(),
            v["invalidLines"].as_u64()
        ),
        (Some(true), Some("updated"), Some(2), Some(0)),
        "{v}"
    );
    assert!(
        v["detail"]
            .as_str()
            .unwrap()
            .contains("no copy is stored yet"),
        "{v}"
    );
    assert!(
        meta_of(&fetcher, "third").content_hash.is_none(),
        "the check stored nothing"
    );
}

/// REQ: FLT-004 (ADR-206) — inline rules are checked and refreshed as they are; a list that is off
/// is checked too and the answer says it is off; a node that downloads no lists says so (503).
#[tokio::test]
async fn flt_004_inline_and_disabled_lists_and_a_node_without_lists() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = list_server("ads.example.com\n").await;
    let (_f, _changed) = with_lists(
        &n,
        &format!(
            "[[list]]\nname = \"manual\"\nrules = [\"||ads.example^\", \"tracker.example\", \"||odd.example^$frobnicate\"]\n\
             [[list]]\nname = \"off\"\nurl = \"{url}\"\nenabled = false\n"
        ),
    );
    let (s, _, v) = post(&n, "/api/v1/lists/manual/check", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["ok"].as_bool(), v["rules"].as_u64()),
        (Some(true), Some(2)),
        "{v}"
    );
    assert_eq!(
        v["unsupportedLines"].as_u64().unwrap() + v["invalidLines"].as_u64().unwrap(),
        1,
        "the rule with an unknown modifier: {v}"
    );
    assert_eq!(v["warnings"].as_array().unwrap().len(), 1, "named: {v}");
    let (s, _, v) = post(&n, "/api/v1/lists/off/refresh", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        (v["enabled"].as_bool(), v["outcome"].as_str()),
        (Some(false), Some("updated")),
        "{v}"
    );
    assert!(
        v["detail"].as_str().unwrap().contains("the list is off"),
        "{v}"
    );

    n.src.lists.store(None);
    let (s, _, v) = post(&n, "/api/v1/lists/manual/refresh", &n.operator).await;
    assert_eq!(
        (s, v["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")),
        "{v}"
    );
}

/// REQ: FLT-004, API-002, AGT-009 (ADR-180, ADR-206) — Check now of a list read from a local file
/// that doesn't work: an operator and an agent are told only that, with the Lists page's generic
/// reason (no detail, no counts, no lines); an administrator sees the lines and the parser's own
/// message.
#[tokio::test]
async fn flt_004_a_local_files_lines_are_an_administrators() {
    let n = Node::new(wayline_config::Config::default());
    let mark = format!("marker{}", wayline_api::auth::crypto::random_id());
    let file = format!("{}/mine.txt", n.data());
    std::fs::write(
        &file,
        format!("{{\"{mark}\": 1}}\n{{\"{mark}\": 2}}\n{{\"{mark}\": 3}}\n"),
    )
    .unwrap();
    let (_f, _changed) = with_lists(
        &n,
        &format!(
            "[[list]]\nname = \"by-operator\"\npath = \"{file}\"\n[[list]]\nname = \"by-agent\"\npath = \"{file}\"\n\
             [[list]]\nname = \"by-admin\"\npath = \"{file}\"\n"
        ),
    );
    for (name, creds) in [
        ("by-operator", &n.operator),
        ("by-agent", &n.operator_agent),
    ] {
        let (s, _, v) = post(&n, &format!("/api/v1/lists/{name}/check"), creds).await;
        assert_eq!(s, StatusCode::OK, "{name}: {v}");
        let text = v.to_string();
        assert!(!text.contains(&mark), "{name}: {v}");
        assert_eq!(
            (v["ok"].as_bool(), v["outcome"].as_str()),
            (Some(false), Some("failed")),
            "{name}: {v}"
        );
        assert_eq!(
            v["error"].as_str(),
            Some(wayline_api::LOCAL_LIST_ERROR),
            "{name}: {v}"
        );
        assert_eq!(
            (
                v["detail"].as_str(),
                v["lines"].is_null(),
                v["warnings"].as_array().map(Vec::len)
            ),
            (Some(""), true, Some(0)),
            "{name}: only whether it worked: {v}"
        );
    }
    let (s, _, v) = post(&n, "/api/v1/lists/by-admin/check", &n.admin_session).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v["warnings"].to_string().contains(&mark), "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("not a usable list"),
        "{v}"
    );
}

/// Lines a parser can't use whose reason quotes them (a hosts line's name).
const SECRET_LINES: &str = "0.0.0.0 secret_x!.example\n0.0.0.0 secret_x!.other\n";

/// REQ: FLT-004, API-002, AGT-009 (ADR-180, ADR-206) — no text of a list's lines reaches a caller
/// who may not read them, though the parser's reasons quote them: (a) the check of a local file
/// by an operator; an administrator still sees them.
#[tokio::test]
async fn flt_004_no_line_text_a_local_files_check_by_an_operator() {
    let n = Node::new(wayline_config::Config::default());
    let file = format!("{}/hosts.txt", n.data());
    std::fs::write(&file, SECRET_LINES).unwrap();
    let (_f, _changed) = with_lists(
        &n,
        &format!(
            "[[list]]\nname = \"local\"\npath = \"{file}\"\n[[list]]\nname = \"local-admin\"\npath = \"{file}\"\n"
        ),
    );
    let (s, _, v) = post(&n, "/api/v1/lists/local/check", &n.operator).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(!v.to_string().contains("secret_x"), "{v}");
    let (s, _, v) = post(&n, "/api/v1/lists/local-admin/check", &n.admin_session).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.to_string().contains("secret_x"), "an administrator: {v}");
}

/// REQ: FLT-004, API-002, AGT-009 (ADR-206) — (b) the check of a URL list by an agent: how many
/// lines couldn't be used and why, and why the body was refused, with no text of the lines.
#[tokio::test]
async fn flt_004_no_line_text_a_url_lists_check_by_an_agent() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = list_server(SECRET_LINES).await;
    let (_f, _changed) = with_lists(&n, &format!("[[list]]\nname = \"web\"\nurl = \"{url}\"\n"));
    let (s, _, v) = post(&n, "/api/v1/lists/web/check", &n.operator_agent).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(!text.contains("secret_x"), "{v}");
    assert!(
        text.contains("2 line(s) couldn't be used (invalid character in name)"),
        "how many and why: {v}"
    );
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .ends_with("(first: invalid character in name)"),
        "why the body was refused: {v}"
    );
}

/// REQ: API-002, AGT-009 (T9.12) — (c) the pre-save check of a draft list by an agent: how many
/// lines couldn't be used and why, with no text of the lines.
#[tokio::test]
async fn flt_004_no_line_text_a_drafts_check_by_an_agent() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = list_server(SECRET_LINES).await;
    let (s, v) = n
        .send(
            "POST",
            "/api/v1/checks/list",
            &n.operator_agent,
            Some(serde_json::json!({ "url": url })),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(!text.contains("secret_x"), "{v}");
    assert!(
        text.contains("2 line(s) couldn't be used (invalid character in name)"),
        "{v}"
    );
}

/// REQ: FLT-004, AGT-009 (ADR-206) — an agent with only `config:read` reads a URL list's error,
/// from `GET /api/v1/lists` and through the MCP tool that reads it, without the text of the line
/// its reason quotes; people (a viewer, an operator, an administrator) read the whole message.
#[tokio::test]
async fn flt_004_an_agents_view_of_a_lists_error_carries_no_line_text() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = list_server(SECRET_LINES).await;
    let (fetcher, _changed) =
        with_lists(&n, &format!("[[list]]\nname = \"web\"\nurl = \"{url}\"\n"));
    let spec = wayline_filter::fetch::ListSpec::from_config(&n.src.config.load())
        .pop()
        .unwrap();
    assert!(matches!(
        fetcher.refresh_one(&spec).await,
        wayline_filter::fetch::Outcome::Failed(_)
    ));
    let reader = n.agent("config:read", None);
    let (s, page) = n.send("GET", "/api/v1/lists", &reader, None).await;
    assert_eq!(s, StatusCode::OK, "{page}");
    let error = list_of(&page, "web")["error"].as_str().unwrap().to_owned();
    assert!(!error.contains("secret_x"), "{error}");
    assert!(
        error.starts_with("not a usable list")
            && error.ends_with("(first: invalid character in name)"),
        "why, without the line: {error}"
    );
    // The MCP tool reads the same route, as the agent.
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &reader,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "list_effectiveness", "arguments": {}}}),
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(
        text.contains("(first: invalid character in name)") && !text.contains("secret_x"),
        "{v}"
    );
    for (who, creds) in [
        ("a viewer", &n.viewer),
        ("an operator", &n.operator),
        ("an administrator", &n.admin_session),
    ] {
        let (s, page) = n.send("GET", "/api/v1/lists", creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {page}");
        assert!(
            list_of(&page, "web")["error"]
                .as_str()
                .unwrap()
                .contains("(first: `secret_x!.example`: invalid character in name)"),
            "{who} reads the whole message: {page}"
        );
    }
}

/// REQ: FLT-004, AGT-009 (ADR-206) — a failing list's health reason and alert carry its error: an
/// agent reads them (`GET /api/v1/system/health`, the MCP tool `health`, `GET /api/v1/alerts`)
/// without the text of the line the reason quotes; people (a viewer, an operator, an
/// administrator) read them whole.
#[tokio::test]
async fn flt_004_an_agents_view_of_a_lists_health_reason_and_alert_carries_no_line_text() {
    let n = Node::new(wayline_config::Config::default());
    let (url, _) = list_server(SECRET_LINES).await;
    let (fetcher, _changed) =
        with_lists(&n, &format!("[[list]]\nname = \"web\"\nurl = \"{url}\"\n"));
    let spec = wayline_filter::fetch::ListSpec::from_config(&n.src.config.load())
        .pop()
        .unwrap();
    assert!(matches!(
        fetcher.refresh_one(&spec).await,
        wayline_filter::fetch::Outcome::Failed(_)
    ));
    // The alert as the engine keeps it once `list_failing` fires: the list's summary.
    let backend = super::ApiBackend {
        src: Arc::clone(&n.src),
    };
    let info = wayline_api::Backend::lists(&backend)
        .into_iter()
        .find(|l| l.name == "web")
        .unwrap();
    {
        let mut alerts = n.src.alerts.lock().unwrap();
        alerts.evaluating = true;
        alerts.firing = vec![wayline_api::model::FiringAlert {
            rule: "lists".into(),
            subject: "web".into(),
            summary: crate::health::list_failing_summary(&info),
        }];
    }
    let reason = |health: &serde_json::Value| -> String {
        health["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == "list_failing")
            .and_then(|r| r["summary"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let without = "(first: invalid character in name)";
    let whole = "(first: `secret_x!.example`: invalid character in name)";

    let reader = n.agent("analytics:read config:read", None);
    let (s, health) = n.send("GET", "/api/v1/system/health", &reader, None).await;
    assert_eq!(s, StatusCode::OK, "{health}");
    let why = reason(&health);
    assert!(
        why.starts_with("list web fails to update: not a usable list") && why.ends_with(without),
        "{health}"
    );
    assert!(!health.to_string().contains("secret_x"), "{health}");
    let (s, alerts) = n.send("GET", "/api/v1/alerts", &reader, None).await;
    assert_eq!(s, StatusCode::OK, "{alerts}");
    assert!(
        alerts["firing"][0]["summary"]
            .as_str()
            .unwrap()
            .ends_with(without),
        "{alerts}"
    );
    assert!(!alerts.to_string().contains("secret_x"), "{alerts}");
    // The MCP tool reads the same route, as the agent.
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &reader,
            Some(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "health", "arguments": {}}}),
            ),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let text = v.to_string();
    assert!(text.contains(without) && !text.contains("secret_x"), "{v}");

    for (who, creds) in [
        ("a viewer", &n.viewer),
        ("an operator", &n.operator),
        ("an administrator", &n.admin_session),
    ] {
        let (s, health) = n.send("GET", "/api/v1/system/health", creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {health}");
        assert!(reason(&health).ends_with(whole), "{who}: {health}");
        let (s, alerts) = n.send("GET", "/api/v1/alerts", creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {alerts}");
        assert!(
            alerts["firing"][0]["summary"]
                .as_str()
                .unwrap()
                .ends_with(whole),
            "{who}: {alerts}"
        );
    }
}
