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
