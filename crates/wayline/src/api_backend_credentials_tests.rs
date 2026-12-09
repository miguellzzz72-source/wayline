// REQ: API-002, FLT-004, UPS-011 (ADR-261) — credentials in an upstream's, a list's or a forwarded
// domain's definition are not shown back, and a definition read and written back keeps them.
// Driven through the real routes, sign-in and backend, with `local_access_tests`' harness.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::local_access_tests::{Creds, Node};

/// What a hidden value says when it can't be saved.
const CANT_SAVE: &str =
    "a hidden value can't be saved: write the new value, or leave the field out";

/// The planted secrets: none may be in what a caller reads.
const SECRETS: &[&str] = &[
    "SECRET1",
    "SECRET2",
    "SECRET3",
    "SECRET4",
    "SECRET5",
    "SECRET6",
    "SECRET7",
    "SECRET8",
    "SECRET9",
    "SECRET_F1",
    "SECRET_F2",
    "SECRET_F3",
    "SECRET_G1",
    "SECRET_G2",
    "SECRET_G3",
    "SECRET_G4",
    "SECRET_G5",
    "SECRET_G6",
    "SECRET_P1",
    "SECRET_P2",
    "SECRET_P3",
    "SECRET_P4",
    "SECRET_P5",
    "SECRET_P6",
    "SECRET_A1",
    "SECRET_A2",
    "SECRET_B1",
    "SECRET_B2",
    "SECRET_B3",
];

/// The files' definitions: an upstream with a token in its address, a header and a proxy login, one
/// with a user part in its address (which the router would not build: the pre-save check says so,
/// quoting the address), a list with a login and a key in its address.
fn file() -> wayline_config::Config {
    toml::from_str(
        r#"
        [[upstream]]
        name = "filedoh"
        url = "https://dns2.example/dns-query?token=SECRET_F1"
        headers = { Authorization = "Bearer SECRET_F2" }
        proxy = "socks5://fu:SECRET_F3@h.example:1080"
        [[upstream]]
        name = "userdoh"
        url = "https://gu:SECRET_G1@dns3.example/dns-query?token=SECRET_G2"
        [[upstream_group]]
        name = "default"
        members = ["filedoh"]
        [[list]]
        name = "filelist"
        url = "https://fl:SECRET_F3@lists.example/f.txt?key=SECRET_F1"
        "#,
    )
    .unwrap()
}

/// Fails when `text` has a planted secret.
fn assert_clean(what: &str, text: &str) {
    for s in SECRETS {
        assert!(!text.contains(s), "{what} shows {s}: {text}");
    }
}

/// `name`'s definition of `kind` as `creds` read it from `GET /config/entries`.
async fn read_entry(n: &Node, creds: &Creds, kind: &str, name: &str) -> Value {
    let (s, v) = n
        .send(
            "GET",
            &format!("/api/v1/config/entries?kind={kind}"),
            creds,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name)
        .unwrap_or_else(|| panic!("no {kind} `{name}`: {v}"))["definition"]
        .clone()
}

/// What the state database holds for `name`: the entry as stored, with its real values.
fn stored(n: &Node, kind: &str, name: &str) -> Option<Value> {
    use crate::managed::Ovr;
    let e = crate::managed::entries(n.auth.state());
    match kind {
        "upstream" => e
            .upstreams
            .iter()
            .find(|(x, _)| x == name)
            .and_then(|(_, o)| match o {
                Ovr::Set(u) => serde_json::to_value(u).ok(),
                Ovr::Hidden => None,
            }),
        "list" => e
            .lists
            .iter()
            .find(|(x, _)| x == name)
            .and_then(|(_, o)| match o {
                Ovr::Set(l) => serde_json::to_value(l).ok(),
                Ovr::Hidden => None,
            }),
        "alert_destination" => e
            .alert_destinations
            .iter()
            .find(|(x, _)| x == name)
            .and_then(|(_, o)| match o {
                Ovr::Set(d) => serde_json::to_value(d).ok(),
                Ovr::Hidden => None,
            }),
        _ => e
            .forwards
            .iter()
            .find(|(x, _)| x == name)
            .and_then(|(_, o)| match o {
                Ovr::Set(f) => serde_json::to_value(f).ok(),
                Ovr::Hidden => None,
            }),
    }
}

/// The upstream the tests change: a token in the address, a header, a proxy login.
fn ext_body() -> Value {
    json!({
        "url": "https://dns.example/dns-query?token=SECRET5",
        "headers": {"Authorization": "Bearer SECRET1", "X-Other": "SECRET9"},
        "proxy": "socks5://u:SECRET3@h.example:1080",
        "timeout_ms": 2000,
    })
}

/// REQ: API-002, UPS-011 (ADR-261) — what every writer reads of an upstream made through the API
/// and of one the files define, and what it gets from writing that definition back: the stored
/// values are kept (a changed timeout is the only change), for an operator, an administrator's
/// token and session, and agent tokens; a dry run too.
#[tokio::test]
async fn api_002_an_upstream_read_and_written_back_keeps_its_credentials() {
    let n = Node::new(file());
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.admin, false, ext_body())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the answer to the first write", &v.to_string());
    let real = stored(&n, "upstream", "ext").expect("stored");
    assert!(real.to_string().contains("SECRET5") && real.to_string().contains("SECRET1"));
    for (i, (who, creds)) in n.writers().into_iter().enumerate() {
        let mut def = read_entry(&n, creds, "upstream", "ext").await;
        assert_clean(&format!("{who}'s read"), &def.to_string());
        assert_eq!(def["headers"]["Authorization"], "(hidden)", "{who}");
        assert!(
            def["url"]
                .as_str()
                .is_some_and(|u| u.contains("token=(hidden)")),
            "{who}: {def}"
        );
        assert_eq!(
            def["proxy"], "socks5://u:(hidden)@h.example:1080",
            "{who}: {def}"
        );
        def["timeout_ms"] = json!(1000 + i);
        // A dry run changes nothing.
        let timeout_before = stored(&n, "upstream", "ext").unwrap()["timeout_ms"].clone();
        let (s, v) = n
            .put("/api/v1/upstreams/ext", creds, true, def.clone())
            .await;
        assert_eq!(s, StatusCode::OK, "{who} dry: {v}");
        assert_clean(&format!("{who}'s dry run"), &v.to_string());
        assert_eq!(
            stored(&n, "upstream", "ext").unwrap()["timeout_ms"],
            timeout_before,
            "{who}: a dry run stores nothing"
        );
        let (s, v) = n.put("/api/v1/upstreams/ext", creds, false, def).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_clean(&format!("{who}'s answer"), &v.to_string());
        let now = stored(&n, "upstream", "ext").unwrap();
        assert_eq!(now["timeout_ms"], 1000 + i, "{who}");
        for key in ["url", "headers", "proxy"] {
            assert_eq!(now[key], real[key], "{who}: `{key}` was kept");
        }
    }
    // The audit log has the change, without the values.
    let (s, v) = n
        .send("GET", "/api/v1/audit?limit=50", &n.admin, None)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.to_string().contains("upstream.put"), "{v}");
    assert_clean("the audit log", &v.to_string());
}

/// REQ: API-002, UPS-011 (ADR-261) — an upstream the config files define is overridden through the
/// API by writing back what was read: the override holds the file's values (a header, the token in
/// the address, the proxy login), and the file's own entry is as it was.
#[tokio::test]
async fn api_002_overriding_a_file_upstream_keeps_the_files_credentials() {
    let n = Node::new(file());
    let mut def = read_entry(&n, &n.admin, "upstream", "filedoh").await;
    assert_clean("the read", &def.to_string());
    assert_eq!(def["headers"]["Authorization"], "(hidden)");
    def["timeout_ms"] = json!(777);
    let (s, v) = n
        .put("/api/v1/upstreams/filedoh", &n.admin, false, def)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the answer", &v.to_string());
    let now = stored(&n, "upstream", "filedoh").expect("the override is stored");
    assert_eq!(now["timeout_ms"], 777);
    assert_eq!(now["url"], "https://dns2.example/dns-query?token=SECRET_F1");
    assert_eq!(now["headers"]["Authorization"], "Bearer SECRET_F2");
    assert_eq!(now["proxy"], "socks5://fu:SECRET_F3@h.example:1080");
    // The same read now comes from the override, and is just as hidden.
    let again = read_entry(&n, &n.viewer, "upstream", "filedoh").await;
    assert_clean("the read after", &again.to_string());
    assert_eq!(again["timeout_ms"], 777);
}

/// REQ: API-002, UPS-011 (ADR-261) — a hidden value with nothing to keep is refused, for everyone
/// who writes, dry run or not, with the sentence the API gives and the field named, and nothing is
/// stored: a new name, a header that was renamed (its old value isn't carried to the new name), a
/// query value of another name, and a stored value that would go to another address.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one table of refusals
async fn api_002_a_hidden_value_with_nothing_to_keep_is_refused() {
    let n = Node::new(file());
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.admin, false, ext_body())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = stored(&n, "upstream", "ext").unwrap();
    let cases = [
        (
            "a new name",
            "/api/v1/upstreams/brandnew",
            json!({"url": "https://dns.example/dns-query?token=(hidden)"}),
            "`url`",
        ),
        (
            "a renamed header",
            "/api/v1/upstreams/ext",
            json!({"url": "https://dns.example/dns-query?token=SECRET5",
                "headers": {"Renamed": "(hidden)"}}),
            "headers.Renamed",
        ),
        (
            "a query value of another name",
            "/api/v1/upstreams/ext",
            json!({"url": "https://dns.example/dns-query?other=(hidden)"}),
            "`url`",
        ),
        (
            "the address changed, the token kept",
            "/api/v1/upstreams/ext",
            json!({"url": "https://elsewhere.example/dns-query?token=(hidden)"}),
            "`url`",
        ),
        (
            "the address changed, the header kept",
            "/api/v1/upstreams/ext",
            json!({"url": "https://elsewhere.example/dns-query",
                "headers": {"Authorization": "(hidden)"}}),
            "headers.Authorization",
        ),
        (
            "the proxy's user changed",
            "/api/v1/upstreams/ext",
            json!({"url": "https://dns.example/dns-query?token=SECRET5",
                "proxy": "socks5://other:(hidden)@h.example:1080"}),
            "`proxy`",
        ),
        (
            "a file upstream's value kept for another name",
            "/api/v1/upstreams/copy-of-filedoh",
            json!({"url": "https://dns2.example/dns-query?token=(hidden)"}),
            "`url`",
        ),
    ];
    for (who, creds) in n.writers() {
        for (what, path, body, field) in &cases {
            for dry in [true, false] {
                let (s, v) = n.put(path, creds, dry, body.clone()).await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{who}, {what}, dry={dry}: {v}"
                );
                let detail = v["detail"].as_str().unwrap_or("");
                assert!(
                    detail.contains(CANT_SAVE) && detail.contains(field),
                    "{who}, {what}: {v}"
                );
                assert_clean(&format!("{who}, {what}"), &v.to_string());
            }
        }
    }
    assert!(stored(&n, "upstream", "brandnew").is_none());
    assert!(stored(&n, "upstream", "copy-of-filedoh").is_none());
    assert_eq!(stored(&n, "upstream", "ext").unwrap(), before, "unchanged");
    // Leaving the field out is a write like any other: the header is gone, the rest as written.
    let (s, v) = n
        .put(
            "/api/v1/upstreams/ext",
            &n.admin,
            false,
            json!({"url": "https://dns.example/dns-query?token=new", "timeout_ms": 2000}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = stored(&n, "upstream", "ext").unwrap();
    assert!(
        now.get("headers").is_none() && now.get("proxy").is_none(),
        "{now}"
    );
    assert_eq!(now["url"], "https://dns.example/dns-query?token=new");
}

/// REQ: API-002, FLT-004 (ADR-261) — a list: its address with a login and a key is read without
/// them, writing the read definition back keeps them (an API list, and a file's list overridden),
/// and a hidden value for a list that has none stored is refused.
#[tokio::test]
async fn api_002_a_list_read_and_written_back_keeps_its_credentials() {
    let n = Node::new(file());
    let body = json!({"url": "https://u:SECRET4@lists.example/x.txt?key=SECRET7", "enabled": true});
    let (s, v) = n.put("/api/v1/lists/ext", &n.admin, false, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the answer", &v.to_string());
    let real = stored(&n, "list", "ext").unwrap();
    assert!(real["url"].as_str().unwrap().contains("SECRET7"));
    for name in ["ext", "filelist"] {
        for (who, creds) in n.writers() {
            let mut def = read_entry(&n, creds, "list", name).await;
            assert_clean(&format!("{who}'s read of {name}"), &def.to_string());
            assert!(
                def["url"].as_str().unwrap().contains("(hidden)"),
                "{who}: {def}"
            );
            def["enabled"] = json!(false);
            let (s, v) = n
                .put(&format!("/api/v1/lists/{name}"), creds, false, def)
                .await;
            assert_eq!(s, StatusCode::OK, "{who}, {name}: {v}");
            assert_clean(&format!("{who}'s answer for {name}"), &v.to_string());
            let now = stored(&n, "list", name).unwrap();
            assert_eq!(now["enabled"], false, "{who}, {name}");
            assert_eq!(
                now["url"],
                if name == "ext" {
                    real["url"].clone()
                } else {
                    json!("https://fl:SECRET_F3@lists.example/f.txt?key=SECRET_F1")
                },
                "{who}, {name}: the address was kept"
            );
        }
    }
    let (s, v) = n
        .put(
            "/api/v1/lists/none",
            &n.admin,
            false,
            json!({"url": "https://u:(hidden)@lists.example/x.txt?key=(hidden)"}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(
        v["detail"].as_str().unwrap_or("").contains(CANT_SAVE),
        "{v}"
    );
    let (s, v) = n
        .put(
            "/api/v1/lists/ext",
            &n.admin,
            false,
            json!({"url": "https://u:(hidden)@other.example/x.txt?key=(hidden)"}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert!(stored(&n, "list", "none").is_none());
}

/// REQ: API-002, UPS-011 (ADR-261) — a forwarded domain: a server's token is read as the marker,
/// writing the read servers back keeps it (moved servers are matched by address), and a hidden
/// value for a server that was not stored is refused.
#[tokio::test]
async fn api_002_a_forward_read_and_written_back_keeps_its_servers_credentials() {
    let n = Node::new(file());
    let body =
        json!({"servers": ["10.0.0.53", "https://dns.corp.example/dns-query?token=SECRET8"]});
    let (s, v) = n
        .put("/api/v1/forwards/corp.example", &n.admin, false, body)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the answer", &v.to_string());
    let real = stored(&n, "forward", "corp.example").unwrap();
    for (who, creds) in n.writers() {
        let (s, v) = n.send("GET", "/api/v1/forwards", creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_clean(&format!("{who}'s read"), &v.to_string());
        let item = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["domain"] == "corp.example")
            .unwrap()
            .clone();
        assert!(
            item["servers"]
                .to_string()
                .contains("dns.corp.example/dns-query?token=(hidden)"),
            "{who}: {item}"
        );
        // Written back in another order.
        let mut servers = item["servers"].as_array().unwrap().clone();
        servers.reverse();
        let (s, v) = n
            .put(
                "/api/v1/forwards/corp.example",
                creds,
                false,
                json!({"servers": servers}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_clean(&format!("{who}'s answer"), &v.to_string());
        // The plain server is shown (and so written back) in its long form, `udp://10.0.0.53`: only
        // the one with the token has a value to keep.
        let now = stored(&n, "forward", "corp.example").unwrap();
        let got: Vec<String> = serde_json::from_value(now["servers"].clone()).unwrap();
        assert_eq!(got.len(), 2, "{who}: {now}");
        assert!(
            got.iter()
                .any(|s| s == "https://dns.corp.example/dns-query?token=SECRET8"),
            "{who}: the server kept its token: {now}"
        );
        assert!(real.to_string().contains("SECRET8"));
    }
    for servers in [
        json!(["https://dns.other.example/dns-query?token=(hidden)"]),
        json!(["https://dns.corp.example/dns-query?other=(hidden)"]),
    ] {
        let (s, v) = n
            .put(
                "/api/v1/forwards/corp.example",
                &n.admin,
                false,
                json!({ "servers": servers }),
            )
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{servers}: {v}");
        assert!(
            v["detail"].as_str().unwrap_or("").contains(CANT_SAVE),
            "{v}"
        );
        assert!(
            v["detail"].as_str().unwrap_or("").contains("servers"),
            "the field is named: {v}"
        );
    }
}

/// REQ: API-002 (ADR-261, as ADR-240) — on a node whose configuration comes from Git, the TOML a
/// change says to add to the repository has the marker where the credentials are, and the answer
/// has no value of them.
#[tokio::test]
async fn api_002_keep_in_git_shows_no_credentials() {
    let mut f = file();
    f.cluster.config_source = wayline_config::SafeString::from("gitops");
    let n = Node::new(f);
    for (path, body, kept) in [
        ("/api/v1/upstreams/ext", ext_body(), "dns.example"),
        (
            "/api/v1/lists/ext",
            json!({"url": "https://u:SECRET4@lists.example/x.txt?key=SECRET7"}),
            "lists.example",
        ),
        (
            "/api/v1/forwards/corp.example",
            json!({"servers": ["https://dns.corp.example/dns-query?token=SECRET8"]}),
            "dns.corp.example",
        ),
    ] {
        for dry in [true, false] {
            let (s, v) = n.put(path, &n.admin, dry, body.clone()).await;
            assert_eq!(s, StatusCode::OK, "{path}: {v}");
            let toml = v["keepInGit"].as_str().unwrap_or_default();
            assert!(
                toml.contains(kept) && toml.contains("(hidden)"),
                "{path}: {v}"
            );
            assert_clean(&format!("{path} dry={dry}"), &v.to_string());
        }
    }
}

/// REQ: API-002, AGT-007 (ADR-261) — an agent's plan to change an upstream: the definition it merges
/// in carries the markers, applying the plan keeps the stored values, and the plan's own listing
/// (`GET /api/v1/plans`, and the MCP tools) shows none.
#[tokio::test]
async fn api_002_a_plan_over_an_upstream_keeps_its_credentials() {
    let n = Node::new(file());
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.admin, false, ext_body())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let call = |name: &'static str, args: Value| {
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}})
    };
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &n.operator_agent,
            Some(call(
                "plan_update_upstreams",
                json!({"kind": "upstream", "name": "ext",
                    "url": "https://dns.example/dns-query?token=(hidden)&mode=fast",
                    "reason": "a test of the merge"}),
            )),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the plan", &v.to_string());
    let id = v["result"]["structuredContent"]["planId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(!id.is_empty(), "{v}");
    let (s, plans) = n.send("GET", "/api/v1/plans", &n.admin, None).await;
    assert_eq!(s, StatusCode::OK, "{plans}");
    assert_clean("the plans", &plans.to_string());
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &n.operator_agent,
            Some(call("apply_plan", json!({ "planId": id }))),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the applied plan", &v.to_string());
    let now = stored(&n, "upstream", "ext").unwrap();
    assert_eq!(
        now["url"], "https://dns.example/dns-query?token=SECRET5&mode=fast",
        "the token was kept, the rest changed: {now}"
    );
    assert_eq!(now["headers"]["Authorization"], "Bearer SECRET1");
    assert_eq!(now["proxy"], "socks5://u:SECRET3@h.example:1080");
}

/// REQ: API-002, FLT-004 (ADR-261) — "Test it" in the editor sends the definition it read: a check
/// of an upstream or a list takes the values in effect under its name for each `(hidden)`, and
/// refuses one that has nothing to take, as a write does.
#[test]
fn api_002_a_check_of_a_read_definition_uses_the_values_in_effect() {
    use super::restore_for_check;
    use wayline_api::ManagedKind;
    let cfg = file();
    let up = json!({"name": "filedoh",
        "url": "https://dns2.example/dns-query?token=(hidden)",
        "headers": {"Authorization": "(hidden)"},
        "proxy": "socks5://fu:(hidden)@h.example:1080"});
    let (got, put_back) = restore_for_check(ManagedKind::Upstream, &cfg, &up).unwrap();
    assert!(!put_back.is_empty());
    assert_eq!(got["url"], "https://dns2.example/dns-query?token=SECRET_F1");
    assert_eq!(got["headers"]["Authorization"], "Bearer SECRET_F2");
    assert_eq!(got["proxy"], "socks5://fu:SECRET_F3@h.example:1080");
    let list = json!({"name": "filelist",
        "url": "https://fl:(hidden)@lists.example/f.txt?key=(hidden)"});
    let (got, _) = restore_for_check(ManagedKind::List, &cfg, &list).unwrap();
    assert_eq!(
        got["url"],
        "https://fl:SECRET_F3@lists.example/f.txt?key=SECRET_F1"
    );
    // A name nothing is in effect under, no name, and another address: refused, with the sentence.
    for body in [
        json!({"name": "nope", "url": "https://dns2.example/dns-query?token=(hidden)"}),
        json!({"url": "https://dns2.example/dns-query?token=(hidden)"}),
        json!({"name": "filedoh", "url": "https://elsewhere.example/dns-query?token=(hidden)"}),
    ] {
        let e = restore_for_check(ManagedKind::Upstream, &cfg, &body).unwrap_err();
        assert!(e.detail.contains(CANT_SAVE), "{body}: {}", e.detail);
    }
    // A draft with no marker is checked as it is, whatever its name.
    let draft = json!({"name": "nope", "url": "https://dns.example/dns-query?token=new"});
    let (got, put_back) = restore_for_check(ManagedKind::Upstream, &cfg, &draft).unwrap();
    assert_eq!(got, draft);
    assert!(put_back.is_empty());
}

/// REQ: OPS-011, API-002 (ADR-156, ADR-261) — the support package's classification is the source
/// of truth for which fields of an upstream or a list hold a credential: every field it classes
/// `Secret` or `Url` under `upstream[]` or `list[]` is hidden by `hide_credentials`, so a field
/// added to the table cannot be left out. A field that is a map, a list or a string is probed in
/// that form.
#[test]
fn api_002_every_secret_or_url_field_in_the_support_classification_is_hidden() {
    use wayline_support::classify::{Class, class_of, table_paths};
    let probe = "PROBE_VALUE";
    let url = format!("https://u:{probe}@h.example/p?k={probe}");
    let mut checked = Vec::new();
    for path in table_paths() {
        let (kind, field) = match path.split_once("[].") {
            Some(("upstream", f)) => ("upstream", f),
            Some(("list", f)) => ("list", f),
            // A destination's `username` and `chat_id` are classed as secrets by the support package;
            // an account name and a chat's id are identifiers and are shown, as before: its address
            // is what carries a login and a key.
            Some(("alerts.destination", "url")) => ("alert_destination", "url"),
            _ => continue,
        };
        let class = class_of(path).unwrap();
        if !matches!(class, Class::Secret | Class::Url) {
            continue;
        }
        // `args[]` is the list's elements: the field is `args`.
        let (name, as_list) = field
            .strip_suffix("[]")
            .map_or((field, false), |f| (f, true));
        assert!(
            !name.contains('.'),
            "{path}: a nested field needs its own probe"
        );
        // An address is a string, in the shapes a user part and a query can take (a web address's,
        // and one the proxy parser reads, whose password may hold `/`, `?` and `#`); a list is a
        // list of strings; any other secret is a map of them.
        let proxy_shaped = format!("socks5://u:{probe}/x#y?z@h.example:1080");
        let query_only = format!("https://h.example/p?a=b&k={probe}");
        let shapes: Vec<Value> = match (class, as_list) {
            (Class::Url, _) => vec![json!(&url), json!(&proxy_shaped), json!(&query_only)],
            (_, true) => vec![json!([probe, &url])],
            (_, false) => vec![json!({"k": probe, "other": &url})],
        };
        for shape in shapes {
            let mut def = json!({ "name": "x", name: shape });
            hide_probe(kind, &mut def);
            assert!(
                !def.to_string().contains(probe),
                "`{path}` ({class:?}) is not hidden by hide_credentials(\"{kind}\"): {def}"
            );
        }
        checked.push(path);
    }
    // The fields this change knew of are in the table, and covered.
    for want in [
        "upstream[].args[]",
        "upstream[].headers",
        "upstream[].proxy",
        "upstream[].relay",
        "upstream[].url",
        "list[].url",
        "alerts.destination[].url",
    ] {
        assert!(
            checked.contains(&want),
            "{want} is in the table: {checked:?}"
        );
    }
}

fn hide_probe(kind: &str, def: &mut Value) {
    wayline_api::secret_fields::hide_credentials(kind, def);
}

/// REQ: API-002, UPS-011 (ADR-261) — the rule that a stored value is put back only into a
/// definition that routes as the stored one did names every field of an upstream and of a list: as
/// tuning (may change), as a carrier of a credential (put back place by place), or as routing (must be
/// as stored). A field added to either type is in none of the three until someone decides, and this
/// fails until they do; a field the support package classes as a secret or an address is a carrier.
#[test]
fn api_002_every_field_of_an_upstream_and_a_list_is_placed_by_the_routing_rule() {
    use wayline_support::classify::{Class, class_of, table_paths};
    let schema = serde_json::to_value(wayline_config::json_schema()).unwrap();
    for (kind, def) in [
        ("upstream", "Upstream"),
        ("list", "FilterList"),
        ("alert_destination", "AlertDestination"),
    ] {
        let props: Vec<String> = schema
            .pointer(&format!("/$defs/{def}/properties"))
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("no properties for {def} in the schema"))
            .keys()
            .cloned()
            .collect();
        assert!(props.len() > 8, "{def}: {props:?}");
        let refs: Vec<&str> = props.iter().map(String::as_str).collect();
        let unplaced = wayline_api::secret_fields::unplaced_fields(kind, &refs);
        assert!(
            unplaced.is_empty(),
            "{def}: decide where each of these goes in secret_fields' tuning, carrier or routing list \
             (a `-` entry names a field the type no longer has): {unplaced:?}"
        );
    }
    let carriers = |kind: &str| -> &[&str] {
        match kind {
            "upstream" => &wayline_api::secret_fields::UPSTREAM_CARRIERS,
            "list" => &wayline_api::secret_fields::LIST_CARRIERS,
            _ => &wayline_api::secret_fields::ALERT_DESTINATION_CARRIERS,
        }
    };
    for path in table_paths() {
        let Some((kind @ ("upstream" | "list"), field)) = path.split_once("[].") else {
            continue;
        };
        if !matches!(class_of(path), Some(Class::Secret | Class::Url)) {
            continue;
        }
        let field = field.strip_suffix("[]").unwrap_or(field);
        assert!(
            carriers(kind).contains(&field),
            "`{path}` is a secret or an address in the support package's table, and not a carrier here"
        );
    }
    // The rule itself is not a no-op for any routing field: with the carriers and tuning removed from a
    // type's fields, what is left is exactly the routing list (a field in two lists would be a mistake).
    for (kind, def) in [
        ("upstream", "Upstream"),
        ("list", "FilterList"),
        ("alert_destination", "AlertDestination"),
    ] {
        let props: Vec<&str> = schema
            .pointer(&format!("/$defs/{def}/properties"))
            .and_then(Value::as_object)
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let (tuning, routing): (&[&str], &[&str]) = match kind {
            "upstream" => (
                &wayline_api::secret_fields::UPSTREAM_TUNING,
                &wayline_api::secret_fields::UPSTREAM_ROUTING,
            ),
            "list" => (
                &wayline_api::secret_fields::LIST_TUNING,
                &wayline_api::secret_fields::LIST_ROUTING,
            ),
            _ => (
                &wayline_api::secret_fields::ALERT_DESTINATION_TUNING,
                &wayline_api::secret_fields::ALERT_DESTINATION_ROUTING,
            ),
        };
        for f in &props {
            let lists = [
                tuning.contains(f),
                carriers(kind).contains(f),
                routing.contains(f),
            ];
            assert_eq!(
                lists.iter().filter(|x| **x).count(),
                1,
                "{def}.{f} is in exactly one list: {lists:?}"
            );
        }
    }
}

/// An MCP `tools/call` request.
fn mcp_call(name: &str, args: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": args}})
}

/// The audit entries (newest first) whose action starts with `prefix`, as text.
async fn audit_text(n: &Node, prefix: &str) -> String {
    let (s, v) = n
        .send(
            "GET",
            &format!("/api/v1/audit?limit=200&action={prefix}"),
            &n.admin,
            None,
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// REQ: API-002, FLT-004 (ADR-261) — what a refused write says about a definition it restored a
/// stored value into: a stub write over a stored token is refused for its shape, and the answer (a
/// dry run's too, and the MCP plan tool's) is the text the caller wrote, not the stored value.
#[tokio::test]
async fn api_002_a_refused_write_after_a_restore_quotes_no_stored_value() {
    let n = Node::new(file());
    let (s, v) = n
        .put(
            "/api/v1/forwards/corp.example",
            &n.admin,
            false,
            json!({"servers": ["10.0.0.53", "https://dns.corp.example/dns-query?token=SECRET8"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let stub = json!({"stub": true,
        "servers": ["https://dns.corp.example/dns-query?token=(hidden)"]});
    for (who, creds) in n.writers() {
        for dry in [true, false] {
            let (s, v) = n
                .put("/api/v1/forwards/corp.example", creds, dry, stub.clone())
                .await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{who}, dry={dry}: {v}");
            assert_clean(&format!("{who}, dry={dry}"), &v.to_string());
            assert!(
                v["detail"].as_str().unwrap_or("").contains("IP address"),
                "it says what is wrong: {v}"
            );
        }
    }
    let (s, v) = n
        .send(
            "POST",
            "/mcp",
            &n.operator_agent,
            Some(mcp_call(
                "plan_forward_domain",
                &json!({"domain": "corp.example", "stub": true, "reason": "a test",
                    "servers": ["https://dns.corp.example/dns-query?token=(hidden)"]}),
            )),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the MCP plan tool", &v.to_string());
    assert!(
        v.to_string().contains("IP address"),
        "it was refused for its shape: {v}"
    );
    assert!(
        stored(&n, "forward", "corp.example")
            .unwrap()
            .to_string()
            .contains("SECRET8"),
        "nothing was changed"
    );
}

/// The pin the routing tests give an upstream.
const PIN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// REQ: API-002, UPS-011 (ADR-261) — a stored header, token or password is put back only into a
/// definition that reaches the server as the stored one did: a changed resolver (`bootstrap`),
/// `proxy`, `relay`, TLS name, CA, pin or client certificate, or `recursive` refuses the write (a
/// dry run, and the pre-save check, too) with the field named, for every writer; the tuning fields
/// don't. Every address here is a loopback one: nothing leaves the machine.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one table of refusals, for a write and for a check
async fn api_002_a_stored_value_is_restored_only_into_a_definition_that_routes_as_before() {
    let n = Node::new(file());
    let mut body = ext_body();
    body["bootstrap"] = json!(["127.0.0.1"]);
    body["tls_server_name"] = json!("dns.example");
    body["spki_pins"] = json!([PIN]);
    let (s, v) = n.put("/api/v1/upstreams/ext", &n.admin, false, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = stored(&n, "upstream", "ext").unwrap();
    let read = read_entry(&n, &n.admin, "upstream", "ext").await;
    assert_eq!(read["headers"]["Authorization"], "(hidden)", "{read}");
    let with = |field: &str, value: &Value| {
        let mut d = read.clone();
        match value {
            Value::Null => {
                d.as_object_mut().unwrap().remove(field);
            }
            v => d[field] = v.clone(),
        }
        d
    };
    let moved = [
        ("bootstrap", json!(["127.0.0.2"])),
        ("bootstrap", Value::Null),
        ("proxy", json!("socks5://127.0.0.1:1")),
        ("relay", json!("127.0.0.1:443")),
        ("tls_ca", json!("/tmp/mine.pem")),
        ("tls_insecure_skip_verify", json!(true)),
        ("tls_server_name", json!("other.example")),
        ("spki_pins", Value::Null),
        ("tls_client_cert", json!("/tmp/cert.pem")),
        ("tls_client_key", json!("/tmp/key.pem")),
        ("recursive", json!({"ipv6": true})),
    ];
    for (who, creds) in n.writers() {
        for (field, value) in &moved {
            for dry in [true, false] {
                let (s, v) = n
                    .put("/api/v1/upstreams/ext", creds, dry, with(field, value))
                    .await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{who}, `{field}` changed, dry={dry}: {v}"
                );
                let detail = v["detail"].as_str().unwrap_or("");
                assert!(
                    detail.contains(CANT_SAVE) && detail.contains(&format!("`{field}`")),
                    "{who}, `{field}`: {v}"
                );
                assert_clean(&format!("{who}, `{field}`"), &v.to_string());
            }
        }
    }
    assert_eq!(
        stored(&n, "upstream", "ext").unwrap(),
        before,
        "nothing was stored"
    );
    // The pre-save check connects with what it is given: the same rule.
    for (who, creds) in [("operator", &n.operator), ("agent", &n.operator_agent)] {
        for (field, value) in &moved {
            let (s, v) = n
                .send(
                    "POST",
                    "/api/v1/checks/upstream",
                    creds,
                    Some(with(field, value)),
                )
                .await;
            assert_eq!(
                s,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{who}'s check, `{field}` changed: {v}"
            );
            assert!(
                v["detail"].as_str().unwrap_or("").contains(CANT_SAVE),
                "{who}, `{field}`: {v}"
            );
            assert_clean(&format!("{who}'s check, `{field}`"), &v.to_string());
        }
    }
    // Tuning is not routing: the values are kept beside a changed weight, timeout, pool, labels.
    let mut tuned = read.clone();
    for (field, value) in [
        ("weight", json!(5)),
        ("timeout_ms", json!(900)),
        ("pool_size", json!(8)),
        ("idle_timeout_ms", json!(1000)),
        ("labels", json!(["x"])),
        ("doh_method", json!("get")),
        ("http_version", json!("2")),
    ] {
        tuned[field] = value;
    }
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.operator, false, tuned)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = stored(&n, "upstream", "ext").unwrap();
    assert_eq!(now["weight"], 5);
    for key in ["url", "headers", "proxy", "bootstrap", "spki_pins"] {
        assert_eq!(now[key], before[key], "`{key}` was kept");
    }
}

/// REQ: API-002 (ADR-261) — a proxy's password is whatever the proxy's parser takes before the last
/// `@`: with `/`, `#`, `?`, `%2F`, `+`, `=` or `@` in it, it is not in a read, in a write's answer or
/// in the audit log, and written back as read it is kept.
#[tokio::test]
async fn api_002_a_proxy_password_with_reserved_characters_is_not_shown_and_is_kept() {
    let n = Node::new(file());
    let passwords = [
        "SECRET_P1/a",
        "SECRET_P2#a",
        "SECRET_P3?a",
        "SECRET_P4%2Fa",
        "SECRET_P5+a==",
        "SECRET_P6@a",
    ];
    for (i, pw) in passwords.iter().enumerate() {
        let name = format!("px{i}");
        let path = format!("/api/v1/upstreams/{name}");
        let proxy = format!("socks5://u:{pw}@h.example:1080");
        let (s, v) = n
            .put(
                &path,
                &n.admin,
                false,
                json!({"url": "https://dns.example/dns-query", "proxy": proxy}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{pw}: {v}");
        assert_clean(&format!("the answer for {pw}"), &v.to_string());
        for (who, creds) in [("viewer", &n.viewer), ("operator", &n.operator)] {
            let mut def = read_entry(&n, creds, "upstream", &name).await;
            assert_clean(&format!("{who}'s read for {pw}"), &def.to_string());
            assert_eq!(
                def["proxy"], "socks5://u:(hidden)@h.example:1080",
                "{who}, {pw}"
            );
            if who == "operator" {
                def["timeout_ms"] = json!(1234);
                let (s, v) = n.put(&path, creds, false, def).await;
                assert_eq!(s, StatusCode::OK, "{pw}: {v}");
                assert_clean(&format!("the write-back for {pw}"), &v.to_string());
                let now = stored(&n, "upstream", &name).unwrap();
                assert_eq!(now["proxy"], proxy, "kept: {pw}");
                assert_eq!(now["timeout_ms"], 1234);
            }
        }
    }
    assert_clean("the audit log", &audit_text(&n, "upstream.").await);
}

/// REQ: API-002, FLT-004 (ADR-261) — a failed pre-save check leaves no address text in the audit
/// log: the target and the error it quotes are the address with its credentials hidden; and a check
/// of a definition whose hidden values were restored answers (and is audited) without them.
#[tokio::test]
async fn api_002_a_failed_check_leaves_no_credentials_in_the_answer_or_the_audit_log() {
    let n = Node::new(file());
    // An address the router doesn't build, typed by the writer: the error quotes the address.
    let (s, v) = n
        .send(
            "POST",
            "/api/v1/checks/upstream",
            &n.admin,
            Some(json!({"name": "c", "url": "https://dns.example:99999/dns-query?token=SECRET5"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["detail"], "not built", "{v}");
    let (s, v) = n
        .send(
            "POST",
            "/api/v1/checks/list",
            &n.admin,
            Some(json!({"name": "c", "url": "http://127.0.0.1:9/x.txt?key=SECRET7"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let audit = audit_text(&n, "check.").await;
    assert_clean("the audit entries of the checks", &audit);
    assert!(
        audit.contains("dns.example:99999") && audit.contains("(hidden)"),
        "the entry still says where: {audit}"
    );
    // A stored address with a user part, which the router doesn't build either: the pre-save check
    // of what a client read takes the stored values, and its answer and entry don't repeat them.
    for (who, creds) in [("admin", &n.admin), ("operator", &n.operator)] {
        let (s, v) = n
            .send(
                "POST",
                "/api/v1/checks/upstream",
                creds,
                Some(json!({"name": "userdoh",
                    "url": "https://gu:(hidden)@dns3.example/dns-query?token=(hidden)"})),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_eq!(v["detail"], "not built", "{who}: {v}");
        assert!(
            v["error"].as_str().unwrap_or("").contains("dns3.example"),
            "{who}: the error says which address: {v}"
        );
        assert_clean(&format!("{who}'s check"), &v.to_string());
    }
    assert_clean("the audit log", &audit_text(&n, "check.").await);
}

/// Fails when `text` holds a part of a stored token (a token is split at `:` and `@`).
fn assert_no_part_of(what: &str, text: &str, tokens: &[(&str, &str)]) {
    for (_, token) in tokens {
        for piece in token.split([':', '@']) {
            assert!(!text.contains(piece), "{what} holds `{piece}`: {text}");
        }
    }
}

/// REQ: API-002, FLT-004 (ADR-261) — a stored query token is put back only into an address with the
/// same scheme, host, port and path: an address that leaves the path out, or changes it, is refused
/// (a write, a dry run, a pre-save check; an operator, an agent, an administrator), and what the
/// refusal and the audit entries say holds no part of the token, whether it holds no colon, one,
/// two or an `@`. Nothing is stored.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one table of refusals, for a write and for a check
async fn api_002_a_moved_path_takes_no_stored_token_and_none_of_its_parts_is_quoted() {
    let n = Node::new(file());
    let tokens = [
        ("t0", "SECRETX0"),
        ("t1", "AAA1:SECRETX1"),
        ("t2", "AAA2:BBB2:SECRETX2"),
        ("t3", "AAA3@SECRETX3"),
        ("t4", "AAA4@BBB4:SECRETX4"),
    ];
    for (name, token) in tokens {
        let (s, v) = n
            .put(
                &format!("/api/v1/upstreams/{name}"),
                &n.admin,
                false,
                json!({"url": format!("https://dns.example/dns-query?token={token}")}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{name}: {v}");
    }
    for (name, token) in tokens {
        let path = format!("/api/v1/upstreams/{name}");
        let before = stored(&n, "upstream", name).unwrap();
        for written in [
            "https://dns.example?token=(hidden)",
            "https://dns.example/?token=(hidden)",
            "https://dns.example/x?token=(hidden)",
        ] {
            for (who, creds) in [
                ("operator", &n.operator),
                ("operator's agent", &n.operator_agent),
                ("admin", &n.admin),
            ] {
                let (s, v) = n
                    .send(
                        "POST",
                        "/api/v1/checks/upstream",
                        creds,
                        Some(json!({"name": name, "url": written})),
                    )
                    .await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{who}'s check of {written} for {token}: {v}"
                );
                let detail = v["detail"].as_str().unwrap_or("");
                assert!(
                    detail.contains(CANT_SAVE) && detail.contains("`url`"),
                    "{who}: {v}"
                );
                assert_no_part_of(&format!("{who}'s check"), &v.to_string(), &tokens);
            }
            for (who, creds) in n.writers() {
                for dry in [true, false] {
                    let (s, v) = n.put(&path, creds, dry, json!({"url": written})).await;
                    assert_eq!(
                        s,
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "{who}, dry={dry}, {written} for {token}: {v}"
                    );
                    assert_no_part_of(&format!("{who}'s refusal"), &v.to_string(), &tokens);
                }
            }
        }
        assert_eq!(stored(&n, "upstream", name).unwrap(), before, "{name}");
    }
    assert_no_part_of(
        "the audit entries of the checks",
        &audit_text(&n, "check.").await,
        &tokens,
    );
    assert_no_part_of(
        "the audit entries of the writes",
        &audit_text(&n, "upstream.").await,
        &tokens,
    );
}

/// REQ: API-002, UPS-011 (ADR-261) — a header is added beside a hidden one, or one is renamed, only
/// by writing the hidden values again; a header that names the site on a server (`Host`,
/// `X-Forwarded-Host`, ...) is the stored one or is refused with the header named; another stored
/// header's value can change. Written, dry run and pre-save check alike, for every writer.
#[tokio::test]
async fn api_002_a_header_that_names_another_site_is_not_added_beside_a_hidden_one() {
    let n = Node::new(file());
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.admin, false, ext_body())
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = stored(&n, "upstream", "ext").unwrap();
    let read = read_entry(&n, &n.admin, "upstream", "ext").await;
    assert_eq!(read["headers"]["Authorization"], "(hidden)", "{read}");
    let added = [
        ("Host", "other.example"),
        ("x-forwarded-host", "other.example"),
        ("Forwarded", "host=other.example"),
        ("X-New", "v"),
    ];
    for (who, creds) in n.writers() {
        for (name, value) in added {
            let mut def = read.clone();
            def["headers"][name] = json!(value);
            for dry in [true, false] {
                let (s, v) = n
                    .put("/api/v1/upstreams/ext", creds, dry, def.clone())
                    .await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{who}, `{name}` added, dry={dry}: {v}"
                );
                let detail = v["detail"].as_str().unwrap_or("");
                assert!(
                    detail.contains(CANT_SAVE) && detail.contains(&format!("`headers.{name}`")),
                    "{who}, `{name}`: {v}"
                );
                assert_clean(&format!("{who}'s refusal for `{name}`"), &v.to_string());
            }
        }
    }
    for (who, creds) in [("operator", &n.operator), ("agent", &n.operator_agent)] {
        let mut def = read.clone();
        def["headers"]["Host"] = json!("other.example");
        let (s, v) = n
            .send("POST", "/api/v1/checks/upstream", creds, Some(def))
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{who}'s check: {v}");
        assert_clean(&format!("{who}'s check"), &v.to_string());
    }
    assert_eq!(
        stored(&n, "upstream", "ext").unwrap(),
        before,
        "nothing was stored"
    );
    // Another stored header's value changes; the hidden one is kept.
    let mut def = read.clone();
    def["headers"]["X-Other"] = json!("changed");
    let (s, v) = n
        .put("/api/v1/upstreams/ext", &n.operator, false, def)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = stored(&n, "upstream", "ext").unwrap();
    assert_eq!(now["headers"]["Authorization"], "Bearer SECRET1");
    assert_eq!(now["headers"]["X-Other"], "changed");
}

/// REQ: API-002 (ADR-261) — forwarded servers on one host that differ in their path keep their own
/// token when written back in another order; two stored servers that can't be told apart (the same
/// host, path and query names) are refused for a hidden value.
#[tokio::test]
async fn api_002_forward_servers_on_one_host_keep_their_own_token_over_the_api() {
    let n = Node::new(file());
    let (s, v) = n
        .put(
            "/api/v1/forwards/two.example",
            &n.admin,
            false,
            json!({"servers": ["https://h.example/a?token=SECRET_G3", "https://h.example/b?token=SECRET_G4"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let mut want: Vec<String> = vec![
        "https://h.example/a?token=SECRET_G3".into(),
        "https://h.example/b?token=SECRET_G4".into(),
    ];
    for (who, creds) in [("operator", &n.operator), ("admin", &n.admin)] {
        let (s, v) = n.send("GET", "/api/v1/forwards", creds, None).await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_clean(&format!("{who}'s read"), &v.to_string());
        let mut servers = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["domain"] == "two.example")
            .unwrap()["servers"]
            .as_array()
            .unwrap()
            .clone();
        servers.reverse();
        want.reverse();
        let (s, v) = n
            .put(
                "/api/v1/forwards/two.example",
                creds,
                false,
                json!({"servers": servers}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        let now: Vec<String> = serde_json::from_value(
            stored(&n, "forward", "two.example").unwrap()["servers"].clone(),
        )
        .unwrap();
        assert_eq!(now, want, "{who}: each server kept its own token");
    }
    let (s, v) = n
        .put(
            "/api/v1/forwards/twin.example",
            &n.admin,
            false,
            json!({"servers": ["https://h.example/a?token=SECRET_G3", "https://h.example/a?token=SECRET_G4"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = n
        .put(
            "/api/v1/forwards/twin.example",
            &n.admin,
            false,
            json!({"servers": ["https://h.example/a?token=(hidden)"]}),
        )
        .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    let detail = v["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains(CANT_SAVE) && detail.contains("servers[0]"),
        "{v}"
    );
}

/// REQ: API-002, UPS-011 (ADR-261) — an upstream whose address holds a user part and a token (the
/// configuration accepts it; the router doesn't build it): hidden in every read, kept by a
/// write-back, and a replayed `Idempotency-Key` gets the first answer, which holds neither.
#[tokio::test]
async fn api_002_an_upstream_address_with_a_user_part_is_hidden_kept_and_replayed_alike() {
    let n = Node::new(file());
    let body = json!({"url": "https://gu:SECRET_G5@dns.example/dns-query?token=SECRET_G6",
        "headers": {"X-Key": "SECRET9"}, "timeout_ms": 2000});
    let mut keyed = n.admin.clone();
    keyed.push(("idempotency-key", "b15-user-part".to_owned()));
    let (s1, _, first) = n
        .send_full("PUT", "/api/v1/upstreams/up", &keyed, Some(body.clone()))
        .await;
    assert_eq!(s1, StatusCode::OK, "{first}");
    assert_clean("the first answer", &first.to_string());
    let (s2, _, again) = n
        .send_full("PUT", "/api/v1/upstreams/up", &keyed, Some(body))
        .await;
    assert_eq!(s2, s1, "{again}");
    assert_eq!(again, first, "the replay is the first answer");
    assert_clean("the replay", &again.to_string());
    let real = stored(&n, "upstream", "up").unwrap();
    for (who, creds) in [("viewer", &n.viewer), ("operator", &n.operator)] {
        let mut def = read_entry(&n, creds, "upstream", "up").await;
        assert_clean(&format!("{who}'s read"), &def.to_string());
        assert_eq!(
            def["url"], "https://gu:(hidden)@dns.example/dns-query?token=(hidden)",
            "{who}"
        );
        if who == "operator" {
            def["timeout_ms"] = json!(1500);
            let (s, v) = n.put("/api/v1/upstreams/up", creds, false, def).await;
            assert_eq!(s, StatusCode::OK, "{v}");
            let now = stored(&n, "upstream", "up").unwrap();
            assert_eq!(now["url"], real["url"], "kept");
            assert_eq!(now["headers"], real["headers"], "kept");
            assert_eq!(now["timeout_ms"], 1500);
        }
    }
    assert_clean("the audit log", &audit_text(&n, "upstream.").await);
}

/// REQ: API-002, OBS-010 (ADR-261) — an alert destination's address: the password of its user part
/// and the values of its query are not shown to any reader and are kept when the definition is
/// written back; a changed kind of destination (or any field but the name) with a `(hidden)` in the
/// address is refused; a token that stands in the path is part of the address as before. The audit
/// log holds none of them.
#[tokio::test]
async fn api_002_an_alert_destination_address_is_hidden_kept_and_audited_clean() {
    let n = Node::new(file());
    let body = json!({"type": "webhook",
        "url": "https://hk:SECRET_A1@hooks.example/notify/room?key=SECRET_A2"});
    let (s, v) = n
        .put("/api/v1/alerts/destinations/hook", &n.admin, false, body)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the answer", &v.to_string());
    let want = "https://hk:(hidden)@hooks.example/notify/room?key=(hidden)";
    for (who, creds) in [
        ("viewer", &n.viewer),
        ("operator", &n.operator),
        ("admin", &n.admin),
    ] {
        let mut def = read_entry(&n, creds, "alert_destination", "hook").await;
        assert_clean(&format!("{who}'s read"), &def.to_string());
        assert_eq!(def["url"], want, "{who}");
        if who == "viewer" {
            continue;
        }
        let before = stored(&n, "alert_destination", "hook").unwrap();
        // Written back as read: kept.
        let (s, v) = n
            .put(
                "/api/v1/alerts/destinations/hook",
                creds,
                false,
                def.clone(),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{who}: {v}");
        assert_clean(&format!("{who}'s write-back"), &v.to_string());
        assert_eq!(stored(&n, "alert_destination", "hook").unwrap(), before);
        // Another kind of destination: the stored values are not put into it.
        def["type"] = json!("slack");
        for dry in [true, false] {
            let (s, v) = n
                .put("/api/v1/alerts/destinations/hook", creds, dry, def.clone())
                .await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{who}, dry={dry}: {v}");
            let detail = v["detail"].as_str().unwrap_or("");
            assert!(
                detail.contains(CANT_SAVE) && detail.contains("`type` changed"),
                "{who}: {v}"
            );
            assert_clean(&format!("{who}'s refusal"), &v.to_string());
        }
        assert_eq!(stored(&n, "alert_destination", "hook").unwrap(), before);
    }
    assert_clean("the audit log", &audit_text(&n, "alert_destination.").await);
}

/// REQ: API-002 (ADR-261) — a forwarded domain's write restores no more than is stored: one stored
/// server with a long token and hundreds of hidden servers written for it is a `422` naming the
/// second one, quickly, for a dry run and a write, and nothing is stored; the stored server written
/// back as it was read is kept.
#[tokio::test]
async fn api_002_a_forward_write_restores_no_more_than_is_stored() {
    let n = Node::new(file());
    let token = "Q".repeat(50_000);
    let (s, v) = n
        .put(
            "/api/v1/forwards/amp.example",
            &n.admin,
            false,
            json!({"servers": [format!("https://h.example/p?t={token}")]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = stored(&n, "forward", "amp.example").unwrap();
    let hidden = "https://h.example/p?t=(hidden)";
    for (who, creds) in [
        ("operator", &n.operator),
        ("operator's agent", &n.operator_agent),
    ] {
        for dry in [true, false] {
            let t = std::time::Instant::now();
            let (s, v) = n
                .put(
                    "/api/v1/forwards/amp.example",
                    creds,
                    dry,
                    json!({"servers": vec![hidden; 500]}),
                )
                .await;
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{who}, dry={dry}: {v}");
            assert!(
                t.elapsed() < std::time::Duration::from_secs(2),
                "{who}, dry={dry}: {:?}",
                t.elapsed()
            );
            let detail = v["detail"].as_str().unwrap_or("");
            assert!(
                detail.contains(CANT_SAVE) && detail.contains("servers[1]"),
                "{who}, dry={dry}: {v}"
            );
            assert!(
                !v.to_string().contains(&token[..100]) && v.to_string().len() < 20_000,
                "{who}, dry={dry}: a small answer without the stored value"
            );
        }
    }
    assert_eq!(stored(&n, "forward", "amp.example").unwrap(), before);
    // As read, the one server is kept.
    let (s, v) = n.send("GET", "/api/v1/forwards", &n.operator, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let read = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["domain"] == "amp.example")
        .unwrap()["servers"]
        .clone();
    assert_eq!(read, json!([hidden]));
    let (s, v) = n
        .put(
            "/api/v1/forwards/amp.example",
            &n.operator,
            false,
            json!({"servers": read}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(stored(&n, "forward", "amp.example").unwrap(), before);
}

/// REQ: API-002, UPS-011 (ADR-261) — a proxy login with a backslash (`DOMAIN\user`) is stored by the
/// write route, read hidden, and written back with only a new timeout (a dry run and a write, for
/// every writer): the stored login is kept. A host with a backslash that holds the marker is refused
/// as before.
#[tokio::test]
async fn api_002_a_proxy_login_with_a_backslash_is_kept_over_the_api() {
    let n = Node::new(file());
    let proxy = "http://corp\\alice:SECRET_B1@10.0.0.1:3128";
    let (s, v) = n
        .put(
            "/api/v1/upstreams/corp",
            &n.admin,
            false,
            json!({"url": "https://dns.example/dns-query", "proxy": proxy,
                "headers": {"Authorization": "Bearer SECRET_B2"}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_clean("the first answer", &v.to_string());
    for (i, (who, creds)) in n.writers().into_iter().enumerate() {
        let mut def = read_entry(&n, creds, "upstream", "corp").await;
        assert_clean(&format!("{who}'s read"), &def.to_string());
        assert_eq!(
            def["proxy"], "http://corp\\alice:(hidden)@10.0.0.1:3128",
            "{who}: {def}"
        );
        def["timeout_ms"] = json!(1500 + i);
        for dry in [true, false] {
            let (s, v) = n
                .put("/api/v1/upstreams/corp", creds, dry, def.clone())
                .await;
            assert_eq!(s, StatusCode::OK, "{who}, dry={dry}: {v}");
            assert_clean(&format!("{who}'s answer"), &v.to_string());
        }
        let now = stored(&n, "upstream", "corp").unwrap();
        assert_eq!(now["proxy"], proxy, "{who}: the login was kept");
        assert_eq!(now["headers"]["Authorization"], "Bearer SECRET_B2", "{who}");
        assert_eq!(now["timeout_ms"], 1500 + i, "{who}");
    }
    // The login typed again in full beside a header that is still hidden is allowed.
    let mut typed = read_entry(&n, &n.operator, "upstream", "corp").await;
    typed["proxy"] = json!("http://corp\\bob:SECRET_B3@10.0.0.1:3128");
    let (s, v) = n
        .put("/api/v1/upstreams/corp", &n.operator, false, typed)
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let now = stored(&n, "upstream", "corp").unwrap();
    assert_eq!(now["proxy"], "http://corp\\bob:SECRET_B3@10.0.0.1:3128");
    assert_eq!(now["headers"]["Authorization"], "Bearer SECRET_B2");
    // A host with a backslash, with the marker in the login: refused, naming the field.
    let mut moved = read_entry(&n, &n.operator, "upstream", "corp").await;
    moved["proxy"] = json!("http://corp\\bob:(hidden)@10.0.0.1\\x:3128");
    for dry in [true, false] {
        let (s, v) = n
            .put("/api/v1/upstreams/corp", &n.operator, dry, moved.clone())
            .await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "dry={dry}: {v}");
        let detail = v["detail"].as_str().unwrap_or("");
        assert!(
            detail.contains(CANT_SAVE) && detail.contains("`proxy`"),
            "{v}"
        );
        assert_clean("the refusal", &v.to_string());
    }
    assert_clean("the audit log", &audit_text(&n, "upstream.").await);
}

/// REQ: API-002, FLT-004 (ADR-261) — a check of a definition that failed to build is told as the
/// caller wrote it (with `(hidden)`), not as it reads with the stored values put back: for an
/// address that has no path and a token with no colon, one, two, an `@`, no part of the token is in
/// the answer or in the audit entry, and the status and the answer's shape are as for any address
/// that does not build; the 422 of a write that restored the same values quotes none of them either.
#[tokio::test]
async fn api_002_a_failed_check_quotes_no_piece_of_a_restored_value() {
    let n = Node::new(file());
    let tokens = [
        ("c0", "SECRETY0"),
        ("c1", "AAA1:SECRETY1"),
        ("c2", "AAA2:BBB2:SECRETY2"),
        ("c3", "AAA3@SECRETY3"),
        ("c4", "AAA4@BBB4:SECRETY4"),
    ];
    for (name, token) in tokens {
        let (s, v) = n
            .put(
                &format!("/api/v1/upstreams/{name}"),
                &n.admin,
                false,
                json!({"url": format!("https://dns.example?token={token}")}),
            )
            .await;
        assert_eq!(s, StatusCode::OK, "{name}: {v}");
    }
    let written = "https://dns.example?token=(hidden)";
    for (name, token) in tokens {
        for (who, creds) in [
            ("operator", &n.operator),
            ("operator's agent", &n.operator_agent),
            ("admin", &n.admin),
        ] {
            let (s, v) = n
                .send(
                    "POST",
                    "/api/v1/checks/upstream",
                    creds,
                    Some(json!({"name": name, "url": written})),
                )
                .await;
            assert_eq!(s, StatusCode::OK, "{who}'s check for {token}: {v}");
            assert_eq!(v["ok"], false, "{who}: {v}");
            assert_eq!(v["detail"], "not built", "{who}: {v}");
            let error = v["error"].as_str().unwrap_or("");
            assert!(
                error.contains("dns.example"),
                "{who}: the error still says which address: {v}"
            );
            assert_no_part_of(
                &format!("{who}'s check for {token}"),
                &v.to_string(),
                &tokens,
            );
        }
        // The same stored values restored for a write that is refused for another reason.
        let mut def = read_entry(&n, &n.operator, "upstream", name).await;
        assert_eq!(def["url"], written, "{name}");
        def["timeout_ms"] = json!(0);
        for dry in [true, false] {
            for (who, creds) in n.writers() {
                let (s, v) = n
                    .put(
                        &format!("/api/v1/upstreams/{name}"),
                        creds,
                        dry,
                        def.clone(),
                    )
                    .await;
                assert_eq!(
                    s,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "{who}, dry={dry}, {token}: {v}"
                );
                assert_no_part_of(&format!("{who}'s refusal"), &v.to_string(), &tokens);
            }
        }
    }
    assert_no_part_of(
        "the audit entries of the checks",
        &audit_text(&n, "check.").await,
        &tokens,
    );
    assert_no_part_of(
        "the audit entries of the writes",
        &audit_text(&n, "upstream.").await,
        &tokens,
    );
}

/// REQ: API-002 (ADR-261) — an upstream's write restores no more than is stored: one stored header
/// of 100 KB and hundreds of header names that differ only in letter case, all hidden, is a `422`
/// naming a header, quickly, for a dry run and a write, and nothing is stored; the header written back
/// as it was read, in another single spelling too, is kept.
#[tokio::test]
async fn api_002_a_header_write_restores_no_more_than_is_stored() {
    let n = Node::new(file());
    let value = format!("Bearer {}", "Q".repeat(100_000));
    let url = "https://dns.example/dns-query";
    let (s, v) = n
        .put(
            "/api/v1/upstreams/amp",
            &n.admin,
            false,
            json!({"url": url, "headers": {"Authorization": value}}),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let before = stored(&n, "upstream", "amp").unwrap();
    // 500 spellings of the one name, each hidden.
    let spellings: serde_json::Map<String, Value> = (0..500_usize)
        .map(|bits| {
            let name: String = "Authorization"
                .chars()
                .enumerate()
                .map(|(k, c)| {
                    if (bits >> k) & 1 == 1 {
                        c.to_ascii_uppercase()
                    } else {
                        c.to_ascii_lowercase()
                    }
                })
                .collect();
            (name, json!("(hidden)"))
        })
        .collect();
    assert_eq!(spellings.len(), 500, "500 different names");
    for (who, creds) in [
        ("operator", &n.operator),
        ("operator's agent", &n.operator_agent),
    ] {
        for dry in [true, false] {
            let t = std::time::Instant::now();
            let (s, v) = n
                .put(
                    "/api/v1/upstreams/amp",
                    creds,
                    dry,
                    json!({"url": url, "headers": spellings}),
                )
                .await;
            let said: String = v.to_string().chars().take(300).collect();
            assert_eq!(
                s,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{who}, dry={dry}: {said}"
            );
            assert!(
                t.elapsed() < std::time::Duration::from_secs(2),
                "{who}, dry={dry}: {:?}",
                t.elapsed()
            );
            let detail = v["detail"].as_str().unwrap_or("");
            assert!(
                detail.contains(CANT_SAVE) && detail.contains("headers."),
                "{who}, dry={dry}: {v}"
            );
            assert!(
                !v.to_string().contains(&value[..100]) && v.to_string().len() < 20_000,
                "{who}, dry={dry}: a small answer without the stored value"
            );
        }
    }
    assert_eq!(stored(&n, "upstream", "amp").unwrap(), before);
    // As read, the header is kept; so it is in another single spelling of its name.
    let read = read_entry(&n, &n.operator, "upstream", "amp").await;
    assert_eq!(read["headers"], json!({"Authorization": "(hidden)"}));
    for name in ["Authorization", "AUTHORIZATION", "authorization"] {
        let mut def = read.clone();
        def["headers"] = json!({ name: "(hidden)" });
        def["timeout_ms"] = json!(1234);
        let (s, v) = n
            .put("/api/v1/upstreams/amp", &n.operator, false, def)
            .await;
        assert_eq!(s, StatusCode::OK, "{name}: {v}");
        let now = stored(&n, "upstream", "amp").unwrap();
        assert_eq!(now["headers"], json!({ name: value }), "{name}");
        assert_eq!(now["timeout_ms"], 1234, "{name}");
    }
}

/// REQ: API-002, UPS-011 (ADR-261) — the lines logged for an upstream that does not build quote its
/// address whole (hidden as an address) or not at all, and no piece of it: not its host, its port nor
/// what stands after an IPv6 address; each line still says which upstream and what is wrong.
#[test]
#[allow(clippy::too_many_lines)] // one table of cases
fn api_002_an_upstream_that_does_not_build_logs_no_piece_of_its_address() {
    let secrets = [
        "SECRET_G1",
        "SECRET_G2",
        "SECRET_G4",
        "SECRET_G5",
        "SECRET_G6",
        "SECRET_G7",
        "SECRET_G8",
        "SECRET_G9",
        "SECRET_T",
        "TOKEN_G3",
    ];
    // The files' own upstream with a user part in its address, then one case for each message that
    // names a part of an address, and for each that quotes the text before a `://` (which is quoted
    // only when it is a scheme name: a mistyped scheme still gets its address back).
    let mut cases: Vec<(wayline_config::Config, &str, &str)> =
        vec![(file(), "userdoh", "invalid port")];
    for (url, extra, wants) in [
        ("https://TOKEN_G3@dns3.example/", "", "invalid host"),
        (
            "https://gu:SECRET_G4@dns3.example:443/dns-query",
            "",
            "invalid host",
        ),
        (
            "tcp://[::1]x:SECRET_G5@dns3.example",
            "",
            "after the IPv6 address",
        ),
        (
            "https//gu:SECRET_G6@dns3.example/dns-query?token=SECRET_G7",
            "",
            "missing scheme",
        ),
        (
            "udp://9.9.9.9",
            "relay = 'gu:SECRET_G8@10.0.0.1:443'",
            "not ip:port",
        ),
        // The text before the first `://` holds a login or a query: it is no scheme.
        (
            "gu:SECRET_G9@dns3.example://dns-query",
            "",
            "scheme is not supported",
        ),
        (
            "dns.example/dns-query?token=SECRET_T&next=https://x.example",
            "",
            "scheme is not supported",
        ),
        (
            "udp://9.9.9.9",
            "proxy = 'gu:SECRET_G9@10.0.0.1:1080://x'",
            "use an IP address and port",
        ),
        (
            "udp://9.9.9.9",
            "proxy = 'gu:SECRET_G9@h://u:p@localhost:x'",
            "bad port",
        ),
        (
            "tcp://9.9.9.9",
            "proxy = 'gu:SECRET_G9@h://127.0.0.1:1080'",
            "isn't supported",
        ),
        // A scheme: named in the line.
        (
            "htps://dns.example/x",
            "",
            "`htps://dns.example/x`: this scheme is not supported yet (use udp, tcp, tls, https, quic or h3)",
        ),
        ("ftp://x", "", "`ftp://x`: this scheme is not supported yet"),
        (
            "udp://9.9.9.9",
            "proxy = 'socks4://1.2.3.4:x'",
            "proxy `socks4://…`: use an IP address and port",
        ),
        (
            "tcp://9.9.9.9",
            "proxy = 'ftp://127.0.0.1:1080'",
            "proxy scheme `ftp://` isn't supported",
        ),
    ] {
        let cfg: wayline_config::Config = toml::from_str(&format!(
            "[[upstream]]\nname = \"bad\"\nurl = '{url}'\n{extra}\n"
        ))
        .unwrap();
        cases.push((cfg, "bad", wants));
    }
    for (cfg, name, wants) in &cases {
        let built = wayline_upstream::Router::from_config(cfg);
        assert!(built.is_err(), "`{name}` builds");
        let errors = built.err().unwrap_or_default();
        let ((), lines) = crate::test_log::said(|| {
            crate::server::log_config_errors("config: ", &errors);
        });
        let all: String = lines
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        for secret in secrets {
            assert!(
                !all.contains(secret),
                "`{name}`: the log shows {secret}: {all}"
            );
        }
        assert!(
            all.contains(&format!("upstream `{name}`")) && all.contains(wants),
            "`{name}`: the line says which upstream and what is wrong ({wants}): {all}"
        );
    }
}

/// REQ: API-002, UPS-011 (ADR-261) — the configuration check's reason for an upstream whose scheme
/// is not supported, as the log lines carry it, quotes the text before `://` only when it is a
/// scheme name: a mistyped scheme still gets its text back, and a text with a login or a query
/// before a later `://` is not quoted, so no line shows it.
#[test]
fn api_002_the_config_check_reason_for_a_scheme_logs_no_login() {
    for (url, wants, quoted) in [
        (
            "gu:SECRET_G9@dns3.example://dns-query",
            "upstream[0].url: unsupported scheme (expected one of: ",
            false,
        ),
        (
            "dns.example/dns-query?token=SECRET_T&next=https://x.example",
            "upstream[0].url: unsupported scheme (expected one of: ",
            false,
        ),
        (
            "ftp://x",
            "upstream[0].url: unsupported scheme `ftp://` (expected one of: ",
            true,
        ),
        (
            "htps://dns.example/x",
            "upstream[0].url: unsupported scheme `htps://` (expected one of: ",
            true,
        ),
    ] {
        let cfg: wayline_config::Config =
            toml::from_str(&format!("[[upstream]]\nname = \"bad\"\nurl = '{url}'\n")).unwrap();
        let errors = wayline_config::validate_config(&cfg).unwrap_err();
        let ((), lines) = crate::test_log::said(|| {
            crate::server::log_config_errors("config made in the UI/API: ", &errors);
        });
        let all: String = lines
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains(wants), "{url}: {all}");
        assert_eq!(all.contains("://` "), quoted, "{url}: {all}");
        assert!(
            !all.contains("SECRET") && !all.contains("dns3.example"),
            "{url}: the log shows a piece of the text: {all}"
        );
    }
}
