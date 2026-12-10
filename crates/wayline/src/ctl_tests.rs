use super::*;

/// REQ: API-008 — paths, queries, IDs, and tables.
#[test]
fn api_008_helpers() {
    assert_eq!(
        query(&[("name", Some("a b&c".into())), ("x", None)]),
        "?name=a%20b%26c"
    );
    assert_eq!(
        rule_id("block", "Ads.Example.com."),
        "block-ads-example-com"
    );
    let t = table(&["A", "BB"], &[vec!["xyz".into(), "1".into()]]);
    assert_eq!(t, "A    BB\nxyz  1\n");
    let api = Api {
        client: wayline_filter::fetch::Client::new(
            Arc::new(wayline_filter::fetch::SystemResolver),
            &[],
        )
        .unwrap(),
        base: "http://127.0.0.1:8053/".into(),
        token: String::new(),
        reason: None,
    };
    assert_eq!(api.url("lists"), "http://127.0.0.1:8053/api/v1/lists");
    assert_eq!(
        api.url("/api/v1/stats/top?kind=blocked"),
        "http://127.0.0.1:8053/api/v1/stats/top?kind=blocked"
    );
}

/// REQ: FLT-004 (ADR-206) — `lists` alone lists them; `lists check <name>` and `lists refresh
/// <name>` act on one, and their answer is one line with what went wrong and the lines below.
#[test]
fn flt_004_ctl_lists_check_and_refresh() {
    use clap::Parser as _;
    #[derive(clap::Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCommand,
    }
    let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap().cmd;
    assert!(matches!(
        parse(&["ctl", "lists"]),
        CtlCommand::Lists { now: None }
    ));
    assert!(matches!(
        parse(&["ctl", "lists", "check", "ads"]),
        CtlCommand::Lists { now: Some(ListsCmd::Check { name }) } if name == "ads"
    ));
    assert!(matches!(
        parse(&["ctl", "lists", "refresh", "ads"]),
        CtlCommand::Lists { now: Some(ListsCmd::Refresh { name }) } if name == "ads"
    ));
    assert!(
        Cli::try_parse_from(["ctl", "lists", "check"]).is_err(),
        "a name is needed"
    );
    let line = list_now_line(&json!({
        "op": "refresh", "list": "ads", "outcome": "failed", "node": "home", "elapsedMs": 12,
        "detail": "nothing stored: the previous copy stays in use", "error": "HTTP 503",
        "warnings": []
    }));
    assert_eq!(
        line,
        "refresh ads: failed on home in 12 ms: nothing stored: the previous copy stays in use\n  HTTP 503\n"
    );
    // A line of the list (or any text the server sends) can't drive the terminal.
    let line = list_now_line(&json!({
        "op": "check", "list": "ads\u{1b}[2J", "outcome": "failed", "node": "home", "elapsedMs": 3,
        "detail": "", "error": "not a usable list\r\u{7}",
        "warnings": ["line 1: a\u{1b}]0;title\u{7}b (not a rule)"]
    }));
    assert_eq!(
        line,
        "check ads?[2J: failed on home in 3 ms: \n  not a usable list??\n  line 1: a?]0;title?b (not a rule)\n"
    );
}

/// REQ: OPS-010 — `--for` takes seconds or a unit; node names go into the path safely.
#[test]
fn ops_010_ctl_durations_and_node_paths() {
    assert_eq!(parse_duration("2h"), Ok(7200));
    assert_eq!(parse_duration("30m"), Ok(1800));
    assert_eq!(parse_duration("90s"), Ok(90));
    assert_eq!(parse_duration("1d"), Ok(86_400));
    assert_eq!(parse_duration("600"), Ok(600));
    assert!(parse_duration("2w").is_err() && parse_duration("h").is_err());
    assert_eq!(path_segment("wayline-0"), "wayline-0");
    assert_eq!(path_segment("a/b c"), "a%2Fb%20c");
}

fn node(id: &str, site: &str, role: &str, version: &str, up: bool, pod: Option<&str>) -> Value {
    json!({"nodeId": id, "site": site, "role": role, "version": version, "up": up,
               "ready": true, "configLag": 0, "ephemeral": false, "pod": pod})
}

/// REQ: OPS-014, CLU-010 — native replicas first (by site), the primary last; pods,
/// nodes already on the version, newer ones, and local builds are left alone; nodes that are
/// down are listed apart; `--node` keeps the ones named.
#[test]
fn ops_014_upgrade_order() {
    let view = json!({"enabled": true, "nodes": [
        node("c0", "k3s", "replica", "0.7.0", true, Some("wayline-0")),
        node("p1", "proxmox", "primary", "0.7.0", true, None),
        node("z9", "pi", "replica", "0.7.0", true, None),
        node("a1", "attic", "replica", "0.8.0", true, None),
        node("n2", "new", "replica", "0.9.0", true, None),
        node("d3", "dev", "replica", "dev", true, None),
        node("x4", "gone", "replica", "0.7.0", false, None),
    ]});
    let p = upgrade_plan(&view, "0.8.0", &[]);
    let order: Vec<(&str, bool)> = p.steps.iter().map(|s| (s.id.as_str(), s.primary)).collect();
    assert_eq!(order, vec![("z9", false), ("p1", true)]);
    assert_eq!(p.steps[0].label, "pi (z9)");
    assert_eq!(p.down, vec!["gone (x4)".to_owned()]);
    let why: Vec<&str> = p.skipped.iter().map(|(_, r)| r.as_str()).collect();
    assert_eq!(
        why,
        vec![
            "a Kubernetes pod: the chart upgrades it",
            "already on 0.8.0",
            "runs 0.9.0, newer than 0.8.0",
            "a local build (dev)",
        ]
    );
    let only = upgrade_plan(&view, "0.8.0", &["proxmox".into()]);
    assert_eq!(only.steps.len(), 1);
    assert!(only.down.is_empty() && only.skipped.is_empty());
    // An edge build sorts before its release.
    let p = upgrade_plan(&view, "0.8.0-edge.5", &[]);
    assert!(
        p.skipped
            .iter()
            .any(|(n, r)| n == "attic (a1)" && r.contains("newer"))
    );
    // REQ: OPS-014 (ADR-182) — a witness only votes (it would answer "a witness only votes"
    // and stop the run): left alone, to upgrade by hand. A member of the registry never heard
    // from (no version) is down, not "a local build".
    let mut witness = node("w5", "attic-witness", "replica", "0.7.0", true, None);
    witness["witness"] = json!(true);
    let mut unheard = node("u6", "shed", "replica", "", false, None);
    unheard["ready"] = json!(false);
    let view = json!({"enabled": true, "nodes": [
        node("p1", "proxmox", "primary", "0.7.0", true, None), witness, unheard,
    ]});
    let p = upgrade_plan(&view, "0.8.0", &[]);
    assert_eq!(p.steps.len(), 1, "{p:?}");
    assert_eq!(
        p.skipped,
        vec![(
            "attic-witness (w5)".to_owned(),
            "a witness: upgrade it by hand (wayline self-update)".to_owned()
        )]
    );
    assert_eq!(p.down, vec!["shed (u6)".to_owned()]);
}

/// REQ: OPS-014 (ADR-182) — what the pre-flight read says of a node: ready; a container left
/// alone; its update service off, a request waiting, a run under way (not one older than the
/// node's own lock), or a stable node asked for an edge build: the run stops first.
#[test]
fn ops_014_the_preflight_reads_each_node() {
    let now = 1_795_000_000_000;
    let at = |ms: u64| wayline_api::time::format_us(ms * 1000);
    let ok = json!({"node": "pi", "version": "0.7.0", "install": "native", "enabled": true});
    assert_eq!(preflight(&ok, "0.8.0", now), Preflight::Ready);
    let with = |k: &str, v: Value| {
        let mut u = ok.clone();
        u[k] = v;
        u
    };
    assert!(matches!(
        preflight(&with("install", json!("container")), "0.8.0", now),
        Preflight::Leave(_)
    ));
    for (u, why) in [
        (with("enabled", json!(false)), "update service is off"),
        (with("pending", json!({"to": "0.8.0"})), "already waiting"),
        (
            with(
                "last",
                json!({"state": "installing", "to": "0.8.0", "at": at(now - 60_000)}),
            ),
            "is running on it",
        ),
        // REQ: OPS-014 (ADR-182) — the node holds the version back (its build was installed
        // there and didn't come up, within the day): the run stops before any node is asked,
        // with the node's own words and time.
        (
            with(
                "held",
                json!({"to": "0.8.0", "until": "2026-11-21T10:00:00Z",
                           "why": "0.8.0 was installed here and didn't come up: run 1a-2b ended rolled_back"}),
            ),
            "holds 0.8.0 back until 2026-11-21T10:00:00Z: 0.8.0 was installed here",
        ),
    ] {
        match preflight(&u, "0.8.0", now) {
            Preflight::Block(w) => assert!(w.contains(why), "{w}"),
            other => panic!("{u}: {other:?}"),
        }
    }
    assert!(matches!(
        preflight(&ok, "0.8.0-edge.3", now),
        Preflight::Block(w) if w.contains("stable channel")
    ));
    // A run that says `installing` for longer than the node's lock is over (it died).
    let stale = with(
        "last",
        json!({"state": "installing", "to": "0.8.0", "at": at(now - INSTALLING_MS - 1)}),
    );
    assert_eq!(preflight(&stale, "0.8.0", now), Preflight::Ready);
    // A last run that failed (in the downloads, say) or was rolled back doesn't stop the run
    // by itself: only what the node says it holds back does, and only for that version.
    for last in [
        json!({"state": "failed", "to": "0.8.0", "at": at(now - 60_000)}),
        json!({"state": "rolled_back", "to": "0.8.0", "at": at(now - 60_000)}),
    ] {
        assert_eq!(
            preflight(&with("last", last.clone()), "0.8.0", now),
            Preflight::Ready,
            "{last}"
        );
    }
    let other = with("held", json!({"to": "0.8.1", "until": "x", "why": "y"}));
    assert_eq!(preflight(&other, "0.8.0", now), Preflight::Ready);
}

/// A fake API: `versions` per node; a POST "installs" by moving the node to the version
/// and its update service then says `updated` (or fails it when the node is in `fail`). A
/// node in `disabled` has its update service off; one in `down` is down in the cluster view.
/// A node in `rolled_back` shows the new version, up and ready, at once (the view before the
/// health gate is done), says `installing` at the first read and `rolled_back` after it.
/// `calls` has every request to a node's update route, in order.
#[derive(Default)]
struct FakeCluster {
    versions: std::sync::Mutex<Vec<(String, String)>>,
    asked: std::sync::Mutex<Vec<String>>,
    calls: std::sync::Mutex<Vec<String>>,
    fail: Vec<String>,
    disabled: Vec<String>,
    unavailable: Vec<String>,
    rolled_back: Vec<String>,
    down: Vec<String>,
}

#[allow(clippy::too_many_lines)] // one fake API: its three routes and their answers
async fn fake_api(f: Arc<FakeCluster>) -> String {
    use axum::extract::{Path as P, State};
    use axum::routing::get;
    let reply = |v: Value| {
        (
            http::StatusCode::OK,
            [(http::header::CONTENT_TYPE, "application/json")],
            v.to_string(),
        )
    };
    let cluster = move |State(f): State<Arc<FakeCluster>>| async move {
        let nodes: Vec<Value> = f
            .versions
            .lock()
            .unwrap()
            .iter()
            .map(|(id, v)| {
                let pod = (id == "c0").then_some("wayline-0");
                node(
                    id,
                    id,
                    if id == "c0" { "primary" } else { "replica" },
                    v,
                    !f.down.contains(id),
                    pod,
                )
            })
            .collect();
        reply(json!({"enabled": true, "nodes": nodes}))
    };
    let status = move |State(f): State<Arc<FakeCluster>>, P(id): P<String>| async move {
        f.calls.lock().unwrap().push(format!("GET {id}"));
        let asked = f.asked.lock().unwrap().contains(&id);
        // Reads of this node since it was asked (this one included).
        let reads = {
            let calls = f.calls.lock().unwrap();
            let (post, get) = (format!("POST {id}"), format!("GET {id}"));
            calls
                .iter()
                .rposition(|c| *c == post)
                .map_or(0, |i| calls[i..].iter().filter(|c| **c == get).count())
        };
        let last = if f.fail.contains(&id) && asked {
            json!({"id": "r-1", "state": "failed", "error": "checksum mismatch"})
        } else if f.unavailable.contains(&id) && asked {
            json!({"id": "r-1", "state": "unavailable",
                       "error": "the edge channel now serves 0.8.0-edge.9 (commit abc1234), not 0.8.0-edge.5"})
        } else if f.rolled_back.contains(&id) && asked {
            if reads <= 1 {
                json!({"id": "r-1", "state": "installing"})
            } else {
                json!({"id": "r-1", "state": "rolled_back",
                           "error": "0.8.0 wasn't healthy after the restart (status 503); 0.7.0 is back and running"})
            }
        } else if asked {
            json!({"id": "r-1", "state": "updated"})
        } else {
            Value::Null
        };
        let version = f
            .versions
            .lock()
            .unwrap()
            .iter()
            .find(|(n, _)| *n == id)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        reply(json!({"node": id, "version": version, "install": "native",
                         "enabled": !f.disabled.contains(&id), "last": last}))
    };
    let post = move |State(f): State<Arc<FakeCluster>>,
                     P(id): P<String>,
                     headers: http::HeaderMap,
                     body: String| async move {
        f.calls.lock().unwrap().push(format!("POST {id}"));
        // REQ: OPS-014, AGT-003 — as the API answers an agent token's change that doesn't
        // say why (the chart's hook holds one): 400, nothing asked.
        if headers
            .get("x-wayline-reason")
            .is_none_or(|r| r.as_bytes().trim_ascii().is_empty())
        {
            return (
                http::StatusCode::BAD_REQUEST,
                [(http::header::CONTENT_TYPE, "application/problem+json")],
                json!({"code": "invalid", "detail": "agents must say why they change something"})
                    .to_string(),
            );
        }
        let to = serde_json::from_str::<Value>(&body).unwrap()["to"]
            .as_str()
            .unwrap()
            .to_owned();
        f.asked.lock().unwrap().push(id.clone());
        if !f.fail.contains(&id) && !f.unavailable.contains(&id) {
            for (n, v) in f.versions.lock().unwrap().iter_mut() {
                if *n == id {
                    v.clone_from(&to);
                }
            }
        }
        reply(json!({"node": id, "state": "requested", "pending": {"id": "r-1", "to": to}}))
    };
    let app = axum::Router::new()
        .route("/api/v1/cluster", get(cluster))
        .route("/api/v1/nodes/{id}/update", get(status).post(post))
        .with_state(f);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

fn args(to: &str) -> UpgradeArgs {
    UpgradeArgs {
        to: Some(to.into()),
        to_self: false,
        nodes: Vec::new(),
        timeout: 30,
        skip_down: false,
        skip_unavailable: false,
        skip_if_unreachable: false,
        dry_run: false,
        reason: None,
    }
}

fn fake(nodes: &[&str], fail: &[&str]) -> Arc<FakeCluster> {
    Arc::new(FakeCluster {
        versions: std::sync::Mutex::new(
            nodes
                .iter()
                .map(|n| ((*n).to_owned(), "0.7.0".to_owned()))
                .collect(),
        ),
        asked: std::sync::Mutex::default(),
        calls: std::sync::Mutex::default(),
        fail: fail.iter().map(|n| (*n).to_owned()).collect(),
        ..FakeCluster::default()
    })
}

/// REQ: OPS-014, AGT-003 (ADR-182) — `ctl upgrade` with an agent token (as the chart's hook
/// runs it: `analytics:read` and `cluster:upgrade`) against the real API router: its reads
/// pass (the cluster, the node's info and update state: here the node has no update service,
/// so the pre-flight stops the run), a dry run works, and its request says why, so it isn't
/// refused as an agent's change without a reason (400). The audit keeps the reason.
#[tokio::test]
async fn ops_014_ctl_upgrade_works_with_an_agent_token() {
    use wayline_api::auth::{self, Auth, Role};
    let dir = tempfile::tempdir().unwrap();
    let mut sources = crate::http::tests::sources_in(dir.path());
    let mut file = wayline_config::Config::default();
    file.node.data_dir = wayline_config::SafeString::new(dir.path().to_str().unwrap()).unwrap();
    sources.file_config = arc_swap::ArcSwap::from_pointee(file.clone());
    sources.config = arc_swap::ArcSwap::from_pointee(file);
    let state = Arc::new(wayline_store::state::State::open(&dir.path().join("state.db")).unwrap());
    let auth = Arc::new(Auth::new(state, auth::Settings::default()));
    let src = Arc::new(sources);
    let _ = src.auth.set(Arc::clone(&auth));
    let now = crate::maintenance::now_ms() / 1000;
    let root = auth
        .create_user("root", "correct horse battery", Role::Admin, false, now)
        .unwrap();
    let (id, secret) = (auth::crypto::random_id(), auth::crypto::random_secret());
    auth.state()
        .create_token(
            &id,
            root.id,
            "hook",
            &auth::crypto::secret_hash(&secret),
            "admin",
            None,
            now,
        )
        .unwrap();
    auth.state()
        .set_token_agent(&id, "analytics:read cluster:upgrade", None, None)
        .unwrap();
    let token = format!("tt_{id}_{secret}");
    let app = wayline_api::router(
        Arc::new(crate::api_backend::ApiBackend {
            src: Arc::clone(&src),
        }),
        Arc::clone(&auth),
    );
    let addr = crate::http::serve("127.0.0.1:0".parse().unwrap(), app, std::future::pending())
        .await
        .unwrap();
    let base = format!("http://{addr}");
    // The reads: the run gets to the pre-flight, which finds the update service off.
    let e = run(
        &base,
        None,
        &token,
        CtlCommand::Upgrade(args("0.8.1")),
        false,
    )
    .await
    .unwrap_err();
    assert!(
        e.contains("nothing was asked") && e.contains("update service is off"),
        "{e}"
    );
    let mut dry = args("0.8.1");
    dry.dry_run = true;
    let out = run(&base, None, &token, CtlCommand::Upgrade(dry), false)
        .await
        .unwrap();
    assert!(out.contains("update service is off"), "{out}");
    // The request: with the reason the upgrade sends, the node answers (a local build here:
    // `update_unsupported`); without one, the API refuses the agent's change.
    let api = Api {
        client: client(None).unwrap(),
        base: base.clone(),
        token: token.clone(),
        reason: None,
    };
    let body = json!({"to": "0.8.1"});
    let (status, p) = api
        .call_raw(http::Method::POST, "nodes/local/update", Some(&body))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(status, http::StatusCode::BAD_REQUEST, "{p}");
    assert!(s(&p, "detail").contains("say why"), "{p}");
    let api = api.with_reason("wayline ctl upgrade --to 0.8.1".into());
    let (status, p) = api
        .call_raw(http::Method::POST, "nodes/local/update", Some(&body))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        (status, s(&p, "code").as_str()),
        (http::StatusCode::CONFLICT, "update_unsupported"),
        "{p}"
    );
    let audit = auth.state().audit_page(None, 100, None, None).unwrap();
    assert!(
        audit.iter().any(|e| e.action == "node.update.refused"
            && e.reason.as_deref() == Some("wayline ctl upgrade --to 0.8.1")),
        "{audit:?}"
    );
}

/// REQ: OPS-014 (ADR-182) — `--skip-if-unreachable` skips only a first install: a name that
/// doesn't exist, or every address refusing the connection. A lookup that failed another way,
/// a timeout, or an address that answers (the failure was TLS or HTTP) is no first install.
#[test]
fn ops_014_only_a_first_install_is_skipped() {
    use std::io::ErrorKind::{ConnectionRefused, TimedOut};
    assert!(first_install(true, &[]).is_some());
    assert!(first_install(false, &[Err(ConnectionRefused)]).is_some());
    assert!(first_install(false, &[Err(ConnectionRefused), Err(ConnectionRefused)]).is_some());
    assert!(
        first_install(false, &[]).is_none(),
        "a lookup that failed otherwise"
    );
    assert!(
        first_install(false, &[Err(TimedOut)]).is_none(),
        "a timeout or a drop"
    );
    assert!(first_install(false, &[Err(ConnectionRefused), Err(TimedOut)]).is_none());
    assert!(
        first_install(false, &[Ok(())]).is_none(),
        "it answers: TLS or HTTP failed"
    );
    for (m, nx) in [
        (
            "failed to lookup address information: Name or service not known",
            true,
        ),
        (
            "failed to lookup address information: Name does not resolve",
            true,
        ),
        (
            "failed to lookup address information: Temporary failure in name resolution",
            false,
        ),
        ("failed to lookup address information: Try again", false),
    ] {
        assert_eq!(no_such_name(&std::io::Error::other(m)), nx, "{m}");
    }
}

/// REQ: OPS-014 (ADR-182) — a node is done only once its update service has recorded
/// `updated` for this request, not as soon as the cluster view shows it on the version and
/// ready: the health gate runs after that, and a rollback inside it stops the run before the
/// next node is asked.
#[tokio::test]
async fn ops_014_ctl_waits_for_updated_and_stops_at_a_late_rollback() {
    let f = Arc::new(FakeCluster {
        rolled_back: vec!["dns-01".into()],
        ..Arc::into_inner(fake(&["c0", "dns-01", "dns-02"], &[])).unwrap()
    });
    let base = fake_api(Arc::clone(&f)).await;
    let e = run(&base, None, "t", CtlCommand::Upgrade(args("0.8.0")), false)
        .await
        .unwrap_err();
    assert!(
        e.contains("dns-01") && e.contains("rolled_back") && e.contains("status 503"),
        "{e}"
    );
    assert_eq!(
        *f.asked.lock().unwrap(),
        vec!["dns-01"],
        "dns-02 is never asked"
    );
}

/// REQ: OPS-014 (ADR-182) — a node behind a pinned edge build that can't be fetched any more
/// (main has published a newer one): without --skip-unavailable the run stops there and the
/// nodes after it aren't asked (the hook fails, the sync stays blocked); with it the node is
/// left on its version, said loudly, and the run goes on.
#[tokio::test]
async fn ops_014_ctl_upgrade_and_an_edge_build_no_longer_served() {
    let edge = |skip: bool| {
        let mut a = args("0.8.0-edge.5");
        a.skip_unavailable = skip;
        a
    };
    let unserved = || {
        let mut f = Arc::into_inner(fake(&["c0", "dns-01", "dns-02"], &[])).unwrap();
        for (_, v) in f.versions.get_mut().unwrap().iter_mut() {
            *v = "0.8.0-edge.1".into();
        }
        f.unavailable = vec!["dns-01".into()];
        Arc::new(f)
    };
    let f = unserved();
    let base = fake_api(Arc::clone(&f)).await;
    let e = run(&base, None, "t", CtlCommand::Upgrade(edge(false)), false)
        .await
        .unwrap_err();
    assert!(
        e.contains("dns-01") && e.contains("can't be fetched any more") && e.contains("skip"),
        "{e}"
    );
    assert_eq!(
        *f.asked.lock().unwrap(),
        vec!["dns-01"],
        "dns-02 isn't asked"
    );
    let f = unserved();
    let base = fake_api(Arc::clone(&f)).await;
    let out = run(&base, None, "t", CtlCommand::Upgrade(edge(true)), false)
        .await
        .unwrap();
    assert_eq!(*f.asked.lock().unwrap(), vec!["dns-01", "dns-02"]);
    assert!(
        out.contains("can't be fetched any more (--skip-unavailable)")
            && out.contains("Upgraded to 0.8.0-edge.5:"),
        "{out}"
    );
}

/// REQ: OPS-014 (ADR-182) — with every native node already on the version (a sync after the
/// bump, or any later one) no request is sent at all: no node is read for its update state,
/// none is asked, nothing is downloaded.
#[tokio::test]
async fn ops_014_nodes_on_the_version_are_not_asked() {
    let f = fake(&["c0", "dns-01", "dns-02"], &[]);
    for (_, v) in f.versions.lock().unwrap().iter_mut() {
        *v = "0.8.0".into();
    }
    let base = fake_api(Arc::clone(&f)).await;
    let out = run(&base, None, "t", CtlCommand::Upgrade(args("0.8.0")), false)
        .await
        .unwrap();
    assert!(
        f.calls.lock().unwrap().is_empty(),
        "{:?}",
        f.calls.lock().unwrap()
    );
    assert!(out.contains("No node needed 0.8.0."), "{out}");
}

/// REQ: OPS-014 (ADR-182) — pre-flight: every planned node is read before any is asked, and
/// one that can't take the request (here its update service is off) stops the run with
/// nothing asked, the error naming it, with `--skip-down` too: that skips only nodes that
/// are down, and a node set up wrong isn't one. A node that is down is left out with it.
#[tokio::test]
async fn ops_014_a_node_that_cant_take_the_upgrade_stops_the_run_before_any_is_asked() {
    let f = Arc::new(FakeCluster {
        disabled: vec!["dns-02".into()],
        ..Arc::into_inner(fake(&["c0", "dns-01", "dns-02"], &[])).unwrap()
    });
    let base = fake_api(Arc::clone(&f)).await;
    let e = run(&base, None, "t", CtlCommand::Upgrade(args("0.8.0")), false)
        .await
        .unwrap_err();
    assert!(
        e.contains("nothing was asked") && e.contains("dns-02") && e.contains("off"),
        "{e}"
    );
    assert!(f.asked.lock().unwrap().is_empty(), "no node was asked");
    assert_eq!(
        *f.calls.lock().unwrap(),
        vec!["GET dns-01", "GET dns-02"],
        "only the pre-flight reads"
    );
    // --skip-down doesn't skip it: its update service is off, it isn't down.
    let skip_down = || {
        let mut a = args("0.8.0");
        a.skip_down = true;
        a
    };
    let e = run(&base, None, "t", CtlCommand::Upgrade(skip_down()), false)
        .await
        .unwrap_err();
    assert!(
        e.contains("nothing was asked") && e.contains("dns-02") && e.contains("off"),
        "{e}"
    );
    assert!(f.asked.lock().unwrap().is_empty(), "no node was asked");
    // A node that is down: --skip-down leaves it out, and dns-01 is upgraded.
    let f = Arc::new(FakeCluster {
        down: vec!["dns-02".into()],
        ..Arc::into_inner(fake(&["c0", "dns-01", "dns-02"], &[])).unwrap()
    });
    let base = fake_api(Arc::clone(&f)).await;
    let out = run(&base, None, "t", CtlCommand::Upgrade(skip_down()), false)
        .await
        .unwrap();
    assert_eq!(*f.asked.lock().unwrap(), vec!["dns-01"]);
    assert!(out.contains("dns-02 (dns-02): down (--skip-down)"), "{out}");
}

/// REQ: OPS-014 — `ctl upgrade` asks one node at a time, waits for each to be back on the
/// version, never asks the pod, and stops at the first failure with the node's error.
#[tokio::test]
async fn ops_014_ctl_upgrade_goes_one_node_at_a_time_and_stops_on_failure() {
    let f = fake(&["c0", "dns-01", "dns-02"], &[]);
    let base = fake_api(Arc::clone(&f)).await;
    let out = run(&base, None, "t", CtlCommand::Upgrade(args("0.8.0")), false)
        .await
        .unwrap();
    assert_eq!(*f.asked.lock().unwrap(), vec!["dns-01", "dns-02"]);
    assert!(out.contains("Upgraded to 0.8.0:"), "{out}");
    assert!(
        out.contains("left alone: wayline-0: a Kubernetes pod"),
        "{out}"
    );

    let f = fake(&["c0", "dns-01", "dns-02"], &["dns-01"]);
    let base = fake_api(Arc::clone(&f)).await;
    let e = run(&base, None, "t", CtlCommand::Upgrade(args("0.8.0")), false)
        .await
        .unwrap_err();
    assert!(
        e.contains("dns-01") && e.contains("checksum mismatch"),
        "{e}"
    );
    assert_eq!(
        *f.asked.lock().unwrap(),
        vec!["dns-01"],
        "dns-02 is never asked"
    );

    // Nothing listening: an error, or "nothing to upgrade yet" for the chart's first install.
    let mut a = args("0.8.0");
    let e = run(
        "http://127.0.0.1:9",
        None,
        "t",
        CtlCommand::Upgrade(args("0.8.0")),
        false,
    )
    .await;
    assert!(e.is_err());
    a.skip_if_unreachable = true;
    let out = run(
        "http://127.0.0.1:9",
        None,
        "t",
        CtlCommand::Upgrade(a),
        false,
    )
    .await
    .unwrap();
    assert!(out.contains("Nothing to upgrade to 0.8.0"), "{out}");
}

// ---- API-014 (ADR-268; GitHub issue #196): `wayline ctl export-settings`.

/// A node with a real backend and API over a state database, a token of `scope` (`read`, `write`,
/// `admin`) made by an administrator, and the API served on a free port: its base address and
/// token, and what keeps the node alive.
async fn settings_node(
    stored: &[(&str, &str, Value)],
    scope: &str,
) -> (
    String,
    String,
    Arc<wayline_api::auth::Auth>,
    tempfile::TempDir,
) {
    use wayline_api::auth::{self, Auth, Role};
    let dir = tempfile::tempdir().unwrap();
    let mut sources = crate::http::tests::sources_in(dir.path());
    let mut file = wayline_config::Config::default();
    file.node.data_dir = wayline_config::SafeString::new(dir.path().to_str().unwrap()).unwrap();
    sources.file_config = arc_swap::ArcSwap::from_pointee(file.clone());
    sources.config = arc_swap::ArcSwap::from_pointee(file);
    // A reload that always succeeds (an import asks for one when it stores something).
    let (reload_tx, mut reload_rx) =
        tokio::sync::mpsc::channel::<tokio::sync::oneshot::Sender<bool>>(4);
    sources.reload = reload_tx;
    tokio::spawn(async move {
        while let Some(done) = reload_rx.recv().await {
            let _ = done.send(true);
        }
    });
    let state = Arc::new(wayline_store::state::State::open(&dir.path().join("state.db")).unwrap());
    let auth = Arc::new(Auth::new(state, auth::Settings::default()));
    let src = Arc::new(sources);
    let _ = src.auth.set(Arc::clone(&auth));
    for (kind, name, body) in stored {
        auth.state()
            .put_managed(kind, name, &body.to_string(), None, None, 0, "earlier")
            .unwrap();
    }
    let now = crate::maintenance::now_ms() / 1000;
    let root = auth
        .create_user("root", "correct horse battery", Role::Admin, false, now)
        .unwrap();
    let (id, secret) = (auth::crypto::random_id(), auth::crypto::random_secret());
    auth.state()
        .create_token(
            &id,
            root.id,
            "export",
            &auth::crypto::secret_hash(&secret),
            scope,
            None,
            now,
        )
        .unwrap();
    let app = wayline_api::router(
        Arc::new(crate::api_backend::ApiBackend {
            src: Arc::clone(&src),
        }),
        Arc::clone(&auth),
    );
    let addr = crate::http::serve("127.0.0.1:0".parse().unwrap(), app, std::future::pending())
        .await
        .unwrap();
    (
        format!("http://{addr}"),
        format!("tt_{id}_{secret}"),
        auth,
        dir,
    )
}

fn export_args(extra: &[&str]) -> settings::ExportSettingsArgs {
    use clap::Parser as _;
    #[derive(clap::Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCommand,
    }
    let mut argv = vec!["ctl", "export-settings"];
    argv.extend_from_slice(extra);
    match Cli::try_parse_from(argv).unwrap().cmd {
        CtlCommand::ExportSettings(a) => a,
        other => panic!("{other:?}"),
    }
}

/// REQ: API-014 — the command's arguments: kinds repeat, `--all-kinds` names every kind and can't be
/// combined with `--kind`, an output file is needed, and nothing asked for means the node's default.
#[test]
fn api_014_ctl_export_settings_arguments() {
    use clap::Parser as _;
    #[derive(clap::Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCommand,
    }
    let a = export_args(&["-o", "out.toml"]);
    assert_eq!(settings::kinds_asked(&a), None, "the node's default kinds");
    assert!(!a.force);
    let a = export_args(&[
        "--kind", "client", "--kind", "record", "-o", "out.toml", "--force",
    ]);
    assert_eq!(settings::kinds_asked(&a).as_deref(), Some("client,record"));
    assert!(a.force);
    let a = export_args(&["--all-kinds", "--output", "out.toml"]);
    assert_eq!(
        settings::kinds_asked(&a).as_deref(),
        Some("upstream,upstream_group,list,schedule,group,client,record,forward,rule,anomaly_mute")
    );
    let bad = |args: &[&str]| {
        let mut argv = vec!["ctl", "export-settings"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv).is_err()
    };
    assert!(bad(&["--all-kinds", "--kind", "client", "-o", "x"]));
    assert!(bad(&["--kind", "client"]), "an output file is needed");
}

/// REQ: API-014 — the whole path against a real node: the file is written owner-only, reads back
/// through the shared types, holds no credential and no `(hidden)`, and the command says what is in
/// it, what was left out and that it is sensitive; a second run won't replace it without `--force`,
/// `--force` does, a viewer's token is refused and leaves no file, and `--json` prints the summary.
#[tokio::test]
async fn api_014_ctl_export_settings_writes_an_owner_only_file_and_says_what_is_in_it() {
    let stored = [
        (
            "client",
            "tablet",
            json!({"name": "tablet", "match": ["aa:bb:cc:dd:ee:ff"]}),
        ),
        (
            "list",
            "ads",
            json!({"name": "ads", "url": "https://u:SECRET-PW@lists.example/ads.txt?token=SECRET-TOKEN"}),
        ),
        (
            "list",
            "local",
            json!({"name": "local", "path": "/etc/hosts.extra"}),
        ),
    ];
    let (base, token, _auth, dir) = settings_node(&stored, "admin").await;
    let out = dir.path().join("settings.toml");
    let args = |extra: &[&str]| {
        let mut v = vec!["-o", out.to_str().unwrap()];
        v.extend_from_slice(extra);
        export_args(&v)
    };
    let said = run(
        &base,
        None,
        &token,
        CtlCommand::ExportSettings(args(&[])),
        false,
    )
    .await
    .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    let file = crate::settings_file::parse(&text).unwrap();
    assert_eq!(file.client.len(), 1, "{text}");
    assert_eq!(file.list.len(), 1, "{text}");
    assert!(
        !text.contains("SECRET") && !text.contains("(hidden)"),
        "{text}"
    );
    assert!(!text.contains("hosts.extra"), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "owner-only");
    }
    assert!(
        said.contains("Wrote ") && said.contains("owner-only"),
        "{said}"
    );
    assert!(
        said.contains("client 1") && said.contains("list 1"),
        "{said}"
    );
    assert!(
        said.contains("list local: path"),
        "what was left out: {said}"
    );
    assert!(
        said.contains("list ads"),
        "what had values taken out: {said}"
    );
    assert!(said.contains("like a backup"), "{said}");
    assert!(!said.contains("SECRET"), "{said}");

    // A second run won't replace it; the file is unchanged.
    let e = run(
        &base,
        None,
        &token,
        CtlCommand::ExportSettings(args(&["--kind", "client"])),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("--force"), "{e}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), text);
    // With `--force` it is replaced, by the kinds asked for.
    let json_said = run(
        &base,
        None,
        &token,
        CtlCommand::ExportSettings(args(&["--kind", "client", "--force"])),
        true,
    )
    .await
    .unwrap();
    let summary: Value = serde_json::from_str(&json_said).unwrap();
    assert_eq!(summary["exported"]["client"], 1, "{summary}");
    assert!(
        summary
            .get("exported")
            .and_then(|e| e.get("list"))
            .is_none(),
        "{summary}"
    );
    let again = crate::settings_file::parse(&std::fs::read_to_string(&out).unwrap()).unwrap();
    assert!(again.list.is_empty() && again.client.len() == 1);
}

/// REQ: API-014 — a token that may not export gets the node's refusal and no file is left; a kind
/// the file doesn't have is the node's refusal too, and nothing is written for it.
#[tokio::test]
async fn api_014_ctl_export_settings_leaves_no_file_when_the_node_refuses() {
    let (base, viewer, auth, dir) = settings_node(&[], "read").await;
    let out = dir.path().join("viewer.toml");
    let e = run(
        &base,
        None,
        &viewer,
        CtlCommand::ExportSettings(export_args(&["-o", out.to_str().unwrap()])),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("HTTP 403"), "{e}");
    assert!(!out.exists(), "nothing is written when the node refuses");
    // An operator-level token, a kind that isn't in the file.
    let now = crate::maintenance::now_ms() / 1000;
    let user = auth
        .create_user(
            "olga",
            "correct horse battery",
            wayline_api::auth::Role::Operator,
            false,
            now,
        )
        .unwrap();
    let (id, secret) = (
        wayline_api::auth::crypto::random_id(),
        wayline_api::auth::crypto::random_secret(),
    );
    auth.state()
        .create_token(
            &id,
            user.id,
            "op",
            &wayline_api::auth::crypto::secret_hash(&secret),
            "write",
            None,
            now,
        )
        .unwrap();
    let operator = format!("tt_{id}_{secret}");
    let out = dir.path().join("operator.toml");
    let e = run(
        &base,
        None,
        &operator,
        CtlCommand::ExportSettings(export_args(&[
            "--kind",
            "router",
            "-o",
            out.to_str().unwrap(),
        ])),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("HTTP 400") && e.contains("never"), "{e}");
    assert!(!out.exists());
    // And the same token, a good request.
    let said = run(
        &base,
        None,
        &operator,
        CtlCommand::ExportSettings(export_args(&["-o", out.to_str().unwrap()])),
        false,
    )
    .await
    .unwrap();
    assert!(said.contains("Wrote "), "{said}");
    assert!(out.exists());
}

/// REQ: API-014 — names the node sends reach the terminal without their control characters.
#[test]
fn api_014_ctl_export_settings_summary_cannot_drive_the_terminal() {
    let v = json!({
        "output": "out\u{1b}[2J.toml", "bytes": 10,
        "exported": {"client\u{1b}[2J": 1},
        "leftOut": [{"kind": "list", "name": "a\u{1b}]0;x\u{7}b", "reason": "path"}],
        "valuesRemoved": [{"kind": "upstream", "name": "u\rv", "fields": ["url", "headers.X\u{1b}"]}],
    });
    let text = settings::export_text(&v);
    assert!(
        !text.contains('\u{1b}') && !text.contains('\u{7}') && !text.contains('\r'),
        "{text:?}"
    );
    assert!(text.contains("list a?]0;x?b: path"), "{text}");
    assert!(text.contains("upstream u?v: url, headers.X?"), "{text}");
}

/// REQ: API-014 — names the node sends reach the terminal without the characters that reorder or
/// hide text (the bidirectional overrides, embeddings and isolates, the direction marks and the line
/// and paragraph separators), which are not control characters: a name cannot make the summary
/// read differently from what it says.
#[test]
fn api_014_ctl_export_settings_summary_shows_no_bidi_control() {
    let v = json!({
        "output": "out\u{202e}.toml", "bytes": 10,
        "exported": {"client": 1},
        "leftOut": [{"kind": "list", "name": "a\u{2066}b\u{202a}c\u{200f}d\u{061c}e\u{2028}f", "reason": "path"}],
        "valuesRemoved": [{"kind": "upstream", "name": "u\u{202e}v", "fields": ["url"]}],
    });
    let text = settings::export_text(&v);
    for bad in [
        '\u{202e}', '\u{2066}', '\u{202a}', '\u{200f}', '\u{061c}', '\u{2028}',
    ] {
        assert!(!text.contains(bad), "U+{:04X} in {text:?}", u32::from(bad));
    }
    assert!(text.contains("list a?b?c?d?e?f: path"), "{text}");
    assert!(text.contains("upstream u?v: url"), "{text}");
    // Text that is only text is as it was.
    assert_eq!(printable("naïve café 日本語"), "naïve café 日本語");
}

/// The files in `dir`, by name.
fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// REQ: API-014 — `--force` over an existing file that anyone may read ends owner-only, with the new
/// content, and leaves nothing else in the directory (the replacement is a finished file renamed over
/// it).
#[cfg(unix)]
#[test]
fn api_014_ctl_export_settings_force_ends_owner_only_over_a_wider_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.toml");
    std::fs::write(&file, "old").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(mode_of(&file), 0o644);
    settings::write_private(&file, b"new", true).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"new");
    assert_eq!(mode_of(&file), 0o600, "owner-only, whatever the file was");
    assert_eq!(files_in(dir.path()), ["settings.toml"]);
}

/// REQ: API-014 — a symlink at the output path is replaced by the new file, never written through:
/// the file it pointed to is as it was. Without `--force` a symlink (dangling or not) is an existing
/// file: nothing is replaced and nothing is created behind it.
#[cfg(unix)]
#[test]
fn api_014_ctl_export_settings_replaces_a_symlink_and_never_writes_through_it() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.toml");
    std::fs::write(&real, "keep").unwrap();
    let link = dir.path().join("link.toml");
    symlink(&real, &link).unwrap();
    settings::write_private(&link, b"new", true).unwrap();
    assert_eq!(
        std::fs::read(&real).unwrap(),
        b"keep",
        "not written through"
    );
    assert!(
        !std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link is replaced by a file"
    );
    assert_eq!(std::fs::read(&link).unwrap(), b"new");
    assert_eq!(mode_of(&link), 0o600);
    assert_eq!(files_in(dir.path()), ["link.toml", "real.toml"]);

    // Without --force: nothing is replaced, and a dangling link creates nothing behind it.
    let elsewhere = dir.path().join("elsewhere.toml");
    let dangling = dir.path().join("dangling.toml");
    symlink(&elsewhere, &dangling).unwrap();
    assert!(settings::write_private(&dangling, b"new", false).is_err());
    assert!(!elsewhere.exists(), "nothing is created behind the link");
    assert!(settings::write_private(&real, b"new", false).is_err());
    assert_eq!(std::fs::read(&real).unwrap(), b"keep");
}

/// REQ: API-014 — a write that fails part way leaves what was there: the old file intact (a half
/// written replacement never reaches its name) and no stray file, whether the failure is in the
/// writing or in the rename (an output path that is a directory); and a new file that could not be
/// written is not left behind half made.
#[test]
fn api_014_ctl_export_settings_a_failed_write_leaves_the_old_file_and_no_temp_file() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.toml");
    std::fs::write(&file, "old").unwrap();
    let e = settings::write_private_with(&file, true, |f| {
        f.write_all(b"half of the new")?;
        Err(std::io::Error::other("the disk filled up"))
    })
    .unwrap_err();
    assert!(e.contains("the disk filled up"), "{e}");
    assert_eq!(std::fs::read(&file).unwrap(), b"old");
    assert_eq!(files_in(dir.path()), ["settings.toml"]);
    // The rename fails: the output path is a directory.
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    assert!(settings::write_private(&sub, b"new", true).is_err());
    assert_eq!(files_in(dir.path()), ["settings.toml", "sub"]);
    assert_eq!(files_in(&sub), Vec::<String>::new());
    // A new file that fails to be written is not left half made.
    let fresh = dir.path().join("fresh.toml");
    let e = settings::write_private_with(&fresh, false, |f| {
        f.write_all(b"half")?;
        Err(std::io::Error::other("the disk filled up"))
    })
    .unwrap_err();
    assert!(e.contains("the disk filled up"), "{e}");
    assert!(!fresh.exists());
    assert_eq!(files_in(dir.path()), ["settings.toml", "sub"]);
}

/// REQ: API-014 — what the file says of itself reaches the summary: when the header says entries
/// inherited from the cluster version are not in the file (a primary promoted from a replica), the
/// command says so; a file that does not say it, does not.
#[test]
fn api_014_ctl_export_settings_says_when_inherited_entries_are_not_in_the_file() {
    let head = "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T12:00:00Z\"\nfrom = \"0.0.0-test\"\nkinds = [\"client\"]\n";
    let say = |header: &str| {
        let file = crate::settings_file::parse(header).unwrap();
        let v = settings::summary(std::path::Path::new("out.toml"), header.len(), &file);
        settings::export_text(&v)
    };
    let promoted = say(&format!("{head}inherited_left_out = true\n"));
    assert!(
        promoted.contains("entries inherited from the cluster version are not in this file"),
        "{promoted}"
    );
    let alone = say(head);
    assert!(!alone.contains("inherited"), "{alone}");
}

fn import_args(extra: &[&str]) -> settings::ImportSettingsArgs {
    use clap::Parser as _;
    #[derive(clap::Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCommand,
    }
    let mut argv = vec!["ctl", "import-settings"];
    argv.extend_from_slice(extra);
    match Cli::try_parse_from(argv).unwrap().cmd {
        CtlCommand::ImportSettings(a) => a,
        other => panic!("{other:?}"),
    }
}

/// A settings file with `body` under a header.
fn settings_text(body: &str) -> String {
    format!(
        "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T00:00:00Z\"\nfrom = \"0.11.0\"\nkinds = []\n{body}"
    )
}

/// REQ: API-014 — the command's arguments: a file, `--apply` off by default (a dry run), kinds repeat.
#[test]
fn api_014_ctl_import_settings_arguments() {
    use clap::Parser as _;
    #[derive(clap::Parser, Debug)]
    struct Cli {
        #[command(subcommand)]
        cmd: CtlCommand,
    }
    let a = import_args(&["in.toml"]);
    assert_eq!(a.file, std::path::PathBuf::from("in.toml"));
    assert!(!a.apply, "a preview unless asked");
    assert_eq!(a.kinds, Vec::<String>::new());
    let a = import_args(&["in.toml", "--apply", "--kind", "client", "--kind", "group"]);
    assert!(a.apply);
    assert_eq!(a.kinds, ["client", "group"]);
    assert!(
        Cli::try_parse_from(["ctl", "import-settings"]).is_err(),
        "a file is needed"
    );
}

/// REQ: API-014 (ADR-268) — without `--apply` the command asks the node what an import would do,
/// says so, says how to import and that it cannot be undone, and changes nothing; `--json` prints
/// the node's own answer.
#[tokio::test]
async fn api_014_ctl_import_settings_previews_by_default_and_changes_nothing() {
    let (base, token, auth, dir) = settings_node(&[], "admin").await;
    let file = dir.path().join("in.toml");
    std::fs::write(
        &file,
        settings_text("[[group]]\nname = \"kids\"\n\n[[client]]\nname = \"tv\"\nmatch = [\"10.0.0.9\"]\ngroups = [\"kids\"]\n"),
    )
    .unwrap();
    let cmd = || CtlCommand::ImportSettings(import_args(&[file.to_str().unwrap()]));
    let said = run(&base, None, &token, cmd(), false).await.unwrap();
    assert!(said.contains("Add 2"), "{said}");
    assert!(
        said.contains("add group kids") && said.contains("add client tv"),
        "{said}"
    );
    assert!(said.contains("Nothing was changed"), "{said}");
    assert!(said.contains("--apply"), "{said}");
    assert!(
        said.contains("cannot be undone") && said.contains("wayline backup create"),
        "{said}"
    );
    assert_eq!(auth.state().config_version().unwrap(), 0);
    assert_eq!(auth.state().managed("group").unwrap().len(), 0);
    let json = run(&base, None, &token, cmd(), true).await.unwrap();
    let v: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["dryRun"], true, "{v}");
    assert_eq!(v["summary"]["add"], 2);
}

/// REQ: API-014 (ADR-268) — `--apply` imports every new entry in one change, with the preview's
/// version; a second run has nothing to add and is not an error.
#[tokio::test]
async fn api_014_ctl_import_settings_apply_imports_in_one_change() {
    let (base, token, auth, dir) = settings_node(&[], "admin").await;
    let file = dir.path().join("in.toml");
    std::fs::write(
        &file,
        settings_text("[[group]]\nname = \"kids\"\n\n[[client]]\nname = \"tv\"\nmatch = [\"10.0.0.9\"]\ngroups = [\"kids\"]\n"),
    )
    .unwrap();
    // `--yes`: these tests must not ask, whatever terminal `cargo test` runs in.
    let cmd =
        || CtlCommand::ImportSettings(import_args(&[file.to_str().unwrap(), "--apply", "--yes"]));
    let said = run(&base, None, &token, cmd(), false).await.unwrap();
    assert!(said.contains("Imported 2 entries in one change"), "{said}");
    assert!(said.contains("cannot be undone"), "{said}");
    assert_eq!(auth.state().config_version().unwrap(), 1, "one change");
    assert_eq!(auth.state().managed("group").unwrap().len(), 1);
    assert_eq!(auth.state().managed("client").unwrap().len(), 1);
    let said = run(&base, None, &token, cmd(), false).await.unwrap();
    assert!(said.contains("nothing to add"), "{said}");
    assert_eq!(
        auth.state().config_version().unwrap(),
        1,
        "nothing more was stored"
    );
}

/// REQ: API-014 (ADR-268) — an entry the node refuses is a failure (a non-zero exit), for a preview
/// and for `--apply`, and nothing is stored; the refusal says which entry and why.
#[tokio::test]
async fn api_014_ctl_import_settings_a_refused_entry_is_a_failure_and_stores_nothing() {
    let (base, token, auth, dir) = settings_node(&[], "admin").await;
    let file = dir.path().join("in.toml");
    std::fs::write(
        &file,
        settings_text(
            "[[group]]\nname = \"kids\"\n\n[[list]]\nname = \"mine\"\npath = \"/etc/hosts\"\n",
        ),
    )
    .unwrap();
    for extra in [&[][..], &["--apply", "--yes"][..]] {
        let mut argv = vec![file.to_str().unwrap()];
        argv.extend_from_slice(extra);
        let e = run(
            &base,
            None,
            &token,
            CtlCommand::ImportSettings(import_args(&argv)),
            false,
        )
        .await
        .unwrap_err();
        assert!(e.contains("refused list mine") && e.contains("path"), "{e}");
        assert!(e.contains("Nothing was imported"), "{e}");
    }
    assert_eq!(auth.state().config_version().unwrap(), 0);
    assert_eq!(auth.state().managed("group").unwrap().len(), 0);
    // Reading only the kinds that are fine imports them.
    let said = run(
        &base,
        None,
        &token,
        CtlCommand::ImportSettings(import_args(&[
            file.to_str().unwrap(),
            "--apply",
            "--yes",
            "--kind",
            "group",
        ])),
        false,
    )
    .await
    .unwrap();
    assert!(said.contains("Imported 1 entries"), "{said}");
}

/// REQ: API-014 (ADR-268) — a viewer's token is refused (an import needs the operator role), and
/// the node's refusal is the failure.
#[tokio::test]
async fn api_014_ctl_import_settings_a_viewer_token_is_refused() {
    let (base, token, auth, dir) = settings_node(&[], "read").await;
    let file = dir.path().join("in.toml");
    std::fs::write(&file, settings_text("[[group]]\nname = \"kids\"\n")).unwrap();
    let e = run(
        &base,
        None,
        &token,
        CtlCommand::ImportSettings(import_args(&[file.to_str().unwrap()])),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("403"), "{e}");
    assert_eq!(auth.state().config_version().unwrap(), 0);
}

/// REQ: API-014 (ADR-268, review condition 6) — the file is read at most 2 MiB, from a regular file
/// only, and as UTF-8: a directory, a file over the cap, and bytes that are not text are refused
/// before anything is sent.
#[test]
fn api_014_ctl_import_settings_reads_a_capped_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        settings::read_capped(dir.path())
            .unwrap_err()
            .contains("not a regular file")
    );
    assert!(settings::read_capped(&dir.path().join("none")).is_err());
    let big = dir.path().join("big.toml");
    std::fs::write(&big, vec![b'#'; crate::settings_file::MAX_BYTES + 1]).unwrap();
    assert!(settings::read_capped(&big).unwrap_err().contains("at most"));
    let bin = dir.path().join("bin.toml");
    std::fs::write(&bin, [0xff, 0xfe]).unwrap();
    assert!(settings::read_capped(&bin).unwrap_err().contains("UTF-8"));
    let ok = dir.path().join("ok.toml");
    std::fs::write(&ok, vec![b'#'; crate::settings_file::MAX_BYTES]).unwrap();
    assert_eq!(
        settings::read_capped(&ok).unwrap().len(),
        crate::settings_file::MAX_BYTES
    );
}

/// REQ: API-014 (ADR-268) — what the node says of entries reaches the terminal without control
/// characters or text-direction controls, in the preview, in a refusal and in the Git block.
#[test]
fn api_014_ctl_import_settings_output_cannot_drive_the_terminal() {
    let v = json!({
        "summary": {"add": 1, "conflict": 1},
        "entries": [
            {"kind": "client", "name": "tv\u{1b}[2J\u{202e}x", "outcome": "add",
             "warnings": ["a\u{7}b\u{2066}"]},
            {"kind": "list\u{1b}", "name": "n", "outcome": "conflict", "origin": "file\u{1b}",
             "reason": "r\u{200f}\n", "fields": ["url\u{1b}"]}
        ],
        "warnings": ["w\u{1b}"],
        "keepInGit": "[[client]]\u{1b}[31m",
        "configVersion": 3,
    });
    for text in [
        settings::import_text(&v),
        settings::preview_text(&v),
        settings::applied_text(&v),
    ] {
        let bad = text.chars().find(|c| {
            (c.is_control() && *c != '\n')
                || ('\u{2066}'..='\u{2069}').contains(c)
                || *c == '\u{202e}'
                || *c == '\u{200f}'
        });
        assert!(bad.is_none(), "{bad:?} in {text:?}");
    }
}

/// REQ: API-014 (ADR-268; review of T47.2, finding 1) — an entry that is the same here is not listed,
/// except when it carries a note (a credential in the file that is not imported): then the person
/// reading the preview sees it.
#[test]
fn api_014_ctl_import_settings_lists_an_unchanged_entry_only_when_it_has_a_note() {
    let v = json!({
        "summary": {"add": 0, "unchanged": 2},
        "entries": [
            {"kind": "upstream", "name": "plain", "outcome": "unchanged", "origin": "stored"},
            {"kind": "list", "name": "noted", "outcome": "unchanged", "origin": "stored",
             "warnings": ["a credential in the file is not compared and not imported"]},
        ],
    });
    let text = settings::import_text(&v);
    assert!(!text.contains("plain"), "{text}");
    assert!(text.contains("list noted"), "{text}");
    assert!(text.contains("warning: a credential in the file"), "{text}");
}

/// Characters that move the cursor, set a title, copy to the clipboard or reorder the text around
/// them on a terminal: controls (C0, DEL, C1: the escape, the bell, a NUL, U+009B), and the
/// text-direction controls.
fn drives_a_terminal(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// REQ: API-014 (ADR-268; review of T47.2, finding 2) — what a hostile FILE puts into an error
/// reaches the terminal without a control character: a TOML parse error quotes the line it fails
/// at, and a file name (a path) can hold any character. The escape, the C1 control sequence
/// introducer (U+009B), the bell, a NUL and the right-to-left override are replaced; the error still
/// says what is wrong and where (line breaks stay, so the quoted line and its marker read as they do).
#[tokio::test]
async fn api_014_ctl_import_settings_a_hostile_file_cannot_drive_the_terminal_through_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let hostile = ['\u{1b}', '\u{9b}', '\u{7}', '\u{0}', '\u{202e}'];
    let go = |path: std::path::PathBuf| async move {
        run(
            "http://127.0.0.1:1",
            None,
            "tt_x_y",
            CtlCommand::ImportSettings(import_args(&[path.to_str().unwrap()])),
            false,
        )
        .await
        .unwrap_err()
    };
    for c in hostile {
        // A syntax error quotes the line: the character is where no value may have it.
        let broken = dir.path().join("broken.toml");
        std::fs::write(
            &broken,
            settings_text(&format!(
                "[[group]]\nname = \"g\"\n{c}[2J]0;owned{c}x = 1\n"
            )),
        )
        .unwrap();
        let e = go(broken).await;
        assert!(
            e.contains("not a TOML file") || e.contains("not valid"),
            "{e:?}"
        );
        assert!(
            !e.chars().any(|x| drives_a_terminal(x) && x != '\n'),
            "U+{:04X} reached the error: {e:?}",
            c as u32
        );
        // An unknown field with the character in its name (a quoted key can hold it) is quoted by
        // the typed reading.
        let unknown = dir.path().join("unknown.toml");
        std::fs::write(
            &unknown,
            settings_text(&format!(
                "[[group]]\nname = \"g\"\n\"x\\u{:04X}[2Jy\" = 1\n",
                c as u32
            )),
        )
        .unwrap();
        let e = go(unknown).await;
        assert!(e.contains("unknown field"), "{e:?}");
        assert!(
            !e.chars().any(|x| drives_a_terminal(x) && x != '\n'),
            "U+{:04X} reached the error: {e:?}",
            c as u32
        );
    }
    // The path in an error (a file that is not there, a directory) is shown the same way.
    let name = "a\u{1b}[2J\u{9b}\u{202e}b.toml";
    let e = go(dir.path().join(name)).await;
    assert!(e.contains("b.toml"), "{e:?}");
    assert!(!e.chars().any(drives_a_terminal), "{e:?}");
    let sub = dir.path().join("d\u{1b}[31mir");
    std::fs::create_dir(&sub).unwrap();
    let e = go(sub).await;
    assert!(e.contains("not a regular file"), "{e:?}");
    assert!(!e.chars().any(drives_a_terminal), "{e:?}");
}

/// REQ: API-014 (ADR-268; review of T47.2, finding 2) — the same for the export's reading of what
/// the node sent back: a node's answer that is not a settings file says why without a control
/// character of its own text.
#[test]
fn api_014_ctl_settings_file_errors_are_safe_to_print() {
    let e =
        settings::file_error("not a TOML file: line 3\n  | \u{1b}]0;x\u{7}\r\u{9b}2J\u{202e}\n");
    assert!(
        !e.chars().any(|c| drives_a_terminal(c) && c != '\n'),
        "{e:?}"
    );
    assert!(e.contains("not a TOML file: line 3"), "{e:?}");
    assert_eq!(e.lines().count(), 2, "the line breaks stay: {e:?}");
}

/// REQ: API-014 (ADR-268; review of T47.2, finding 6) — a path that is not a regular file is
/// refused BEFORE it is opened: a FIFO nobody writes to would block an `open` for good (a script that
/// is given a named pipe, a typo that names one). A symlink to a regular file is read; one to a FIFO
/// is refused too.
#[cfg(unix)]
#[test]
fn api_014_ctl_import_settings_does_not_wait_on_a_fifo() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.toml");
    match std::process::Command::new("mkfifo").arg(&fifo).status() {
        Ok(s) if s.success() => {}
        other => {
            eprintln!("skipped: no mkfifo ({other:?})");
            return;
        }
    }
    let read_in_a_thread = |path: std::path::PathBuf| {
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let _ = tx.send(settings::read_capped(&path));
        });
        // The wait is only reached by a read that blocks for good: a failing test, not a race.
        let got = rx.recv_timeout(std::time::Duration::from_secs(10));
        (got, t)
    };
    for path in [fifo.clone(), {
        let link = dir.path().join("link-to-pipe.toml");
        symlink(&fifo, &link).unwrap();
        link
    }] {
        let (got, t) = read_in_a_thread(path.clone());
        let Ok(got) = got else {
            // Let the blocked reader go (a writer opens the pipe), then fail.
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
            let _ = t.join();
            panic!(
                "read_capped blocked on {} (a FIFO with no writer)",
                path.display()
            );
        };
        t.join().unwrap();
        assert!(
            got.as_ref().unwrap_err().contains("not a regular file"),
            "{got:?}"
        );
    }
    let real = dir.path().join("real.toml");
    std::fs::write(&real, "# fine\n").unwrap();
    let link = dir.path().join("link-to-file.toml");
    symlink(&real, &link).unwrap();
    assert_eq!(settings::read_capped(&link).unwrap(), "# fine\n");
}

/// REQ: API-014 (ADR-268; owner decision 2026-12-10, the review's compromise) — `--apply` asks
/// `[y/N]` only when a person can answer: standard input and standard error are both terminals, and
/// `--yes` is not given. A script or a CI job (either one is a pipe or a file) is never asked.
#[test]
fn api_014_ctl_import_settings_asks_only_a_person_at_a_terminal() {
    use settings::{Gate, gate, is_yes};
    // (yes, stdin is a terminal, stderr is a terminal)
    assert_eq!(gate(false, true, true), Gate::Ask, "a person at a terminal");
    assert_eq!(gate(true, true, true), Gate::Go, "--yes skips the question");
    assert_eq!(
        gate(false, false, true),
        Gate::Go,
        "input from a file or a pipe"
    );
    assert_eq!(
        gate(false, true, false),
        Gate::Go,
        "the error stream is redirected"
    );
    assert_eq!(gate(false, false, false), Gate::Go, "a script or a CI job");
    assert_eq!(gate(true, false, false), Gate::Go);
    for yes in ["y", "Y", "yes", "YES", "Yes\n", "  y  ", "\ty\r\n"] {
        assert!(is_yes(yes), "{yes:?}");
    }
    for no in [
        "",
        "\n",
        "n",
        "N",
        "no",
        "No",
        "yep",
        "ye",
        "yy",
        "y y",
        "yes please",
        "1",
        "true",
        "\u{1b}",
        "sure",
    ] {
        assert!(!is_yes(no), "{no:?}");
    }
    assert!(settings::QUESTION.contains(settings::CANNOT_UNDO));
    assert!(settings::QUESTION.contains("wayline backup create"));
    assert!(settings::QUESTION.trim_end().ends_with("[y/N]"));
}

/// REQ: API-014 (ADR-268) — `--yes` is an argument, off by default.
#[test]
fn api_014_ctl_import_settings_yes_argument() {
    assert!(!import_args(&["in.toml", "--apply"]).yes);
    assert!(import_args(&["in.toml", "--apply", "--yes"]).yes);
}

/// REQ: API-014 (ADR-268; the review's compromise) — the flow of `--apply`: asked and answered no,
/// nothing is stored and the command says so; asked and answered yes, it imports; with `--yes` or
/// where nobody can answer it is not asked at all and imports, as it did before the question
/// existed; and nothing to add, or a refused entry, never asks.
#[tokio::test]
async fn api_014_ctl_import_settings_apply_asks_a_person_and_nobody_else() {
    use settings::Gate;
    use std::cell::Cell;
    let (base, token, auth, dir) = settings_node(&[], "admin").await;
    let api = Api {
        client: client(None).unwrap(),
        base,
        token,
        reason: None,
    };
    let file = dir.path().join("in.toml");
    std::fs::write(
        &file,
        settings_text("[[group]]\nname = \"kids\"\n\n[[client]]\nname = \"tv\"\nmatch = [\"10.0.0.9\"]\ngroups = [\"kids\"]\n"),
    )
    .unwrap();
    let args = import_args(&[file.to_str().unwrap(), "--apply"]);
    let asked = Cell::new(0_u32);
    let answer = |yes: bool| {
        let asked = &asked;
        move || {
            asked.set(asked.get() + 1);
            yes
        }
    };
    let stored = || auth.state().managed("group").unwrap().len();

    // Asked, and the answer is no: nothing is stored.
    let (v, render) = settings::import_settings_with(&api, &args, Gate::Ask, answer(false))
        .await
        .unwrap();
    assert_eq!(asked.get(), 1);
    assert_eq!(v["applied"], false, "{v}");
    assert_eq!(v["declined"], true, "{v}");
    assert!(render.unwrap()(&v).contains("nothing was changed"));
    assert_eq!(stored(), 0);
    assert_eq!(auth.state().config_version().unwrap(), 0);

    // Asked, and the answer is yes: one change.
    let (v, _) = settings::import_settings_with(&api, &args, Gate::Ask, answer(true))
        .await
        .unwrap();
    assert_eq!(asked.get(), 2);
    assert_eq!(v["applied"], true, "{v}");
    assert_eq!(stored(), 1);
    assert_eq!(auth.state().config_version().unwrap(), 1);

    // Nothing left to add: not asked.
    let (v, _) = settings::import_settings_with(&api, &args, Gate::Ask, answer(true))
        .await
        .unwrap();
    assert_eq!(asked.get(), 2, "nothing to add, nothing to ask");
    assert_eq!(v["summary"]["add"], 0, "{v}");

    // Not a person (or --yes): imports without being asked.
    std::fs::write(&file, settings_text("[[group]]\nname = \"guests\"\n")).unwrap();
    let (v, _) = settings::import_settings_with(&api, &args, Gate::Go, answer(false))
        .await
        .unwrap();
    assert_eq!(asked.get(), 2, "a script is never asked");
    assert_eq!(v["applied"], true, "{v}");
    assert_eq!(stored(), 2);

    // A refused entry: the failure comes before any question.
    std::fs::write(
        &file,
        settings_text("[[list]]\nname = \"mine\"\npath = \"/etc/hosts\"\n"),
    )
    .unwrap();
    let e = settings::import_settings_with(&api, &args, Gate::Ask, answer(true))
        .await
        .err()
        .unwrap();
    assert!(e.contains("Nothing was imported"), "{e}");
    assert_eq!(asked.get(), 2);
    // A preview (no --apply) never asks either.
    let preview = import_args(&[file.to_str().unwrap()]);
    let _ = settings::import_settings_with(&api, &preview, Gate::Ask, answer(true)).await;
    assert_eq!(asked.get(), 2);
}

/// REQ: API-014 (ADR-268, review condition 9) — the line that says an import cannot be undone, and
/// to take a backup, is said before the import is asked of the node.
#[test]
fn api_014_ctl_import_settings_says_it_cannot_be_undone_before_it_applies() {
    assert!(settings::CANNOT_UNDO.contains("cannot be undone"));
    assert!(settings::CANNOT_UNDO.contains("wayline backup create"));
    let src = include_str!("ctl_settings.rs");
    let said = src.find("eprintln!(\"{CANNOT_UNDO}\")").expect("said");
    let applied = src.find("api.import_call(&apply_query").expect("applied");
    assert!(said < applied, "the warning comes first");
}
