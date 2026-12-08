use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wayline_config::{Config, KubernetesConfig};
use wayline_policy::{GroupOrigin, Workloads};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

const PODS: &str = include_str!("fixtures/pods.json");

fn fixture() -> Vec<PodObject> {
    serde_json::from_str::<List<PodObject>>(PODS).unwrap().items
}

fn ns(name: &str, labels: &[(&str, &str)]) -> NamespaceObject {
    NamespaceObject {
        metadata: ObjectMeta {
            name: name.into(),
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            ..ObjectMeta::default()
        },
    }
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

// REQ: FLT-017 (AC 1) — the fixture pods map to their workloads; the host-network pod and the
// terminating pod are left out; a pod with two addresses maps both.
#[test]
fn flt_017_parser_maps_fixture_pods() {
    let parsed: Vec<Parsed> = fixture().iter().map(parse_pod).collect();
    let texts: Vec<String> = parsed
        .iter()
        .filter_map(|p| match p {
            Parsed::Pod(i) => Some(i.text()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        [
            "media/deploy/jellyfin",
            "db/sts/postgres",
            "kube-system/ds/cilium",
            "jobs/cronjob/backup",
            "tools/job/once",
            "tools/pod/debug",
        ]
    );
    assert_eq!(parsed[6], Parsed::Skip, "host network");
    assert_eq!(parsed[7], Parsed::Gone, "terminating");
    let Parsed::Pod(jellyfin) = &parsed[0] else {
        panic!("jellyfin")
    };
    assert_eq!(jellyfin.ips, [ip("10.42.0.15"), ip("fd00:42::f")]);
    assert_eq!(jellyfin.name, "jellyfin-7d9f4c8b6-x2k1q");
    assert!(jellyfin.created_s > 0);
    // A ReplicaSet without the template-hash label stays a ReplicaSet; an unknown owner is the
    // workload (ADR-150's gap).
    let mut m = ObjectMeta {
        name: "x-1".into(),
        owner_references: vec![OwnerRef {
            kind: "ReplicaSet".into(),
            name: "legacy-abc".into(),
            controller: Some(true),
        }],
        ..ObjectMeta::default()
    };
    assert_eq!(workload_of(&m), ("rs".into(), "legacy-abc".into()));
    m.owner_references[0].kind = "Cluster".into();
    m.owner_references[0].name = "pg-main".into();
    assert_eq!(workload_of(&m), ("cluster".into(), "pg-main".into()));
}

fn kcfg(toml: &str) -> Config {
    wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .unwrap()
        .config
}

const GROUPS: &str = r#"
[[group]]
name = "media"
[[group]]
name = "servers"
[[group]]
name = "infra"
[[group]]
name = "lab"
[[group]]
name = "podnet"
networks = ["10.42.0.40/29"]

[kubernetes]
enabled = true
default_group = "lab"

[[kubernetes.map]]
namespace = "kube-*"
group = "infra"

[[kubernetes.map]]
namespace = "media*"
group = "servers"
"#;

fn built(cfg: &KubernetesConfig, groups: &[&str], namespaces: &[NamespaceObject]) -> Built {
    let mut m = Model::default();
    m.pod_list(None, &fixture(), 1_000);
    m.namespace_list(namespaces);
    let exists = |g: &str| groups.contains(&g) || g == "default";
    m.build(cfg, &exists, &mut HashSet::new(), 1_000)
}

fn group_of_text(b: &Built, text: &str) -> (Option<String>, GroupOrigin) {
    let w = b.table.by_text(text).unwrap();
    (w.group.as_deref().map(str::to_owned), w.origin)
}

// REQ: FLT-017 (AC 2) — pod label > namespace label > map rule > default_group; a label
// naming no group is treated as unset.
#[test]
fn flt_017_group_precedence() {
    let cfg = kcfg(GROUPS);
    let groups = ["media", "servers", "infra", "lab", "podnet"];
    let namespaces = [
        ns("media", &[("wayline.io/group", "media")]),
        ns("db", &[("wayline.io/group", "media")]),
        ns("tools", &[("wayline.io/group", "no-such-group")]),
    ];
    let b = built(&cfg.kubernetes, &groups, &namespaces);
    assert_eq!(b.workloads, 6);
    assert_eq!(
        b.pods, 6,
        "a pod first seen terminating is never added (no queries of its own to attribute)"
    );
    let g = |t| group_of_text(&b, t);
    assert_eq!(
        g("db/sts/postgres"),
        (Some("servers".into()), GroupOrigin::PodLabel)
    );
    assert_eq!(
        g("media/deploy/jellyfin"),
        (Some("media".into()), GroupOrigin::NamespaceLabel),
        "the namespace label beats the media* map rule"
    );
    assert_eq!(
        g("kube-system/ds/cilium"),
        (Some("infra".into()), GroupOrigin::Map)
    );
    assert_eq!(
        g("tools/pod/debug"),
        (Some("lab".into()), GroupOrigin::Default),
        "a label naming no group is unset"
    );
    // Without a default group, a workload no rule places has no group of its own.
    let mut k = cfg.kubernetes.clone();
    k.default_group = wayline_config::SafeString::default();
    let b = built(&k, &groups, &namespaces);
    assert_eq!(
        group_of_text(&b, "tools/pod/debug"),
        (None, GroupOrigin::None)
    );
    // Namespace scope and exclusions.
    k.exclude_namespaces = vec!["tools".into()];
    let b = built(&k, &groups, &namespaces);
    assert!(b.table.by_text("tools/pod/debug").is_none());
    assert!(b.table.by_text("db/sts/postgres").is_some());
    k.namespaces = vec!["db".into()];
    let b = built(&k, &groups, &namespaces);
    assert_eq!(b.workloads, 1);
}

// REQ: FLT-017 — a deleted pod keeps its address for the grace period, then leaves for the
// history; an address another workload takes later is named by whoever held it then.
#[test]
fn flt_017_grace_period_and_history() {
    let k = KubernetesConfig::default();
    let exists = |_: &str| true;
    let mut warned = HashSet::new();
    let mut m = Model::default();
    let pods = fixture();
    m.pod_list(None, &pods[..1], 1_000); // jellyfin
    let t = m.build(&k, &exists, &mut warned, 1_000).table;
    assert!(t.get(ip("10.42.0.15")).is_some());
    // Rolled out: the old pod is deleted, a new one (another workload) takes its address.
    m.pod_deleted(&pods[0], 2_000);
    let mut other = pods[1].clone(); // postgres-0
    other.status.pod_ips = vec![PodIp {
        ip: "10.42.0.15".into(),
    }];
    m.pod_event(&other, 2_000);
    let t = m.build(&k, &exists, &mut warned, 2_000).table;
    let hit = t.get(ip("10.42.0.15")).unwrap();
    assert_eq!(
        &*hit.workload.text, "db/sts/postgres",
        "the live pod wins the address"
    );
    assert!(
        t.get(ip("fd00:42::f")).is_some(),
        "the old pod's other address stays for the grace period"
    );
    m.sweep(2_000 + GRACE_S - 1);
    assert!(
        m.build(&k, &exists, &mut warned, 2_029)
            .table
            .get(ip("fd00:42::f"))
            .is_some()
    );
    m.sweep(2_000 + GRACE_S);
    let t = m.build(&k, &exists, &mut warned, 2_030).table;
    assert!(
        t.get(ip("fd00:42::f")).is_none(),
        "gone after the grace period"
    );
    assert_eq!(
        t.name_at(ip("10.42.0.15"), 1_500),
        Some("media/deploy/jellyfin")
    );
    assert_eq!(t.name_at(ip("10.42.0.15"), 2_500), Some("db/sts/postgres"));
    assert_eq!(
        t.name_at(ip("fd00:42::f"), 1_500),
        Some("media/deploy/jellyfin")
    );
    assert_eq!(
        t.key_name(&wayline_telemetry::workload::key("media/deploy/jellyfin")),
        Some("media/deploy/jellyfin"),
        "a gone workload's key is still named"
    );
    // The wire form (peers, workloads.json) round-trips.
    let w = to_wire(&t, 2_030, "ctrl");
    let back =
        from_wire(serde_json::from_slice(&serde_json::to_vec(&w).unwrap()).unwrap()).unwrap();
    assert_eq!(to_wire(&back, 2_030, "ctrl"), w);
    assert_eq!(
        back.name_at(ip("10.42.0.15"), 1_500),
        Some("media/deploy/jellyfin")
    );
}

// REQ: FLT-017 — a restart of Wayline itself: the saved history keys the replayed query
// log by the workload that held each address then, and each workload's 24-hour counts carry on.
#[test]
fn flt_017_a_restart_keeps_workload_analytics() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().to_str().unwrap();
    let k = KubernetesConfig::default();
    let exists = |_: &str| true;
    let mut warned = HashSet::new();
    let mut m = Model::default();
    let pods = fixture();
    m.pod_list(None, &pods[..1], 1_000); // jellyfin on 10.42.0.15
    m.build(&k, &exists, &mut warned, 1_000);
    m.pod_deleted(&pods[0], 2_000);
    let mut other = pods[1].clone(); // postgres-0 takes the address
    other.status.pod_ips = vec![PodIp {
        ip: "10.42.0.15".into(),
    }];
    m.pod_event(&other, 2_000);
    let t = m.build(&k, &exists, &mut warned, 2_000).table;
    save(data_dir, &to_wire(&t, 2_000, "ctrl"));
    let back = persisted(data_dir).expect("saved table");
    let addr = mapped(ip("10.42.0.15"));
    let jellyfin = wayline_telemetry::workload::key("media/deploy/jellyfin");
    let postgres = wayline_telemetry::workload::key("db/sts/postgres");
    assert_eq!(key_at(&back, addr, 1_500), Some(jellyfin));
    assert_eq!(key_at(&back, addr, 2_500), Some(postgres));
    assert_eq!(key_at(&back, mapped(ip("192.168.1.50")), 1_500), None);

    // Counts: saved from one hub, restored into the next one's (on top of what it saw since).
    let now = now_s();
    let name = wayline_telemetry::event::Name::from_wire(b"\x07example\x03com\x00");
    let keyed = |ts: u64, i: u64| {
        let mut e = event("10.42.0.15", ts, i);
        e.client_ip = jellyfin;
        wayline_telemetry::event::Record::Query(e, name)
    };
    let before = wayline_telemetry::Hub::new(1 << 16);
    for i in 0..30 {
        before.aggregates().record(&keyed(now - 7_200 + i, i));
    }
    save_counts(data_dir, &counts_of(&before));
    let after = wayline_telemetry::Hub::new(1 << 16);
    after.aggregates().record(&keyed(now, 1));
    assert_eq!(restore_counts(data_dir, &after), 1);
    let agg = after.aggregates();
    let c = &agg.workload_counts()[&jellyfin];
    assert_eq!(
        c.day(now),
        (31, 3),
        "30 saved (every tenth blocked) and 1 since"
    );
    assert_eq!(c.last_seen_s, now);
}

#[test]
fn flt_017_workload_refs() {
    let mut m = Model::default();
    m.pod_list(None, &fixture(), 1_000);
    let t = m
        .build(
            &KubernetesConfig::default(),
            &|_: &str| true,
            &mut HashSet::new(),
            1_000,
        )
        .table;
    assert_eq!(
        workload_ref("media/deploy/jellyfin", &t).as_deref(),
        Some("media/deploy/jellyfin")
    );
    let key = wayline_telemetry::workload::key("db/sts/postgres");
    let key_text = std::net::Ipv6Addr::from(key).to_string();
    assert_eq!(
        workload_ref(&key_text, &t).as_deref(),
        Some("db/sts/postgres")
    );
    assert_eq!(
        workload_ref("10.42.0.15", &t),
        None,
        "a pod address is an address"
    );
    assert_eq!(workload_ref("living-room-tv", &t), None);
    assert_eq!(workload_ref("a/b", &t), None);
}

// REQ: FLT-017, OBS-001 (ADR-218, condition 8) — only a workload's key names a workload: a
// client-ID device's key and the fixed value for sources inside the key prefixes never do, in a
// table that has workloads. The code before ADR-218 answered the same (neither is in `100::/64`),
// so this can't fail there: it keeps the site on the one shared check if a prefix ever moves.
#[test]
fn flt_017_client_id_key_is_not_a_workload() {
    let mut m = Model::default();
    m.pod_list(None, &fixture(), 1_000);
    let t = m
        .build(
            &KubernetesConfig::default(),
            &|_: &str| true,
            &mut HashSet::new(),
            1_000,
        )
        .table;
    for k in [
        wayline_telemetry::client_id::key("db/sts/postgres"),
        wayline_telemetry::client_id::key("phone-a"),
        wayline_telemetry::client_id::FORGED,
    ] {
        let text = std::net::Ipv6Addr::from(k).to_string();
        assert_eq!(workload_ref(&text, &t), None, "{text}");
    }
}

// ---- A fake API server ----

#[derive(Default)]
struct FakeState {
    pods: Mutex<String>,
    /// Requests seen: (path, bearer token).
    hits: Mutex<Vec<(String, String)>>,
    /// The next lists that fail with 500.
    fail_lists: AtomicUsize,
}

/// Serves `/api/v1/pods` and `/api/v1/namespaces` (lists and watches) from `state`; a pods
/// watch streams the lines sent on `events` until a line `CLOSE`.
async fn fake_api(
    state: Arc<FakeState>,
    events: tokio::sync::mpsc::UnboundedReceiver<String>,
) -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let events = Arc::new(tokio::sync::Mutex::new(events));
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            let (state, events) = (Arc::clone(&state), Arc::clone(&events));
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut b = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut b).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&b[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let path = head.split(' ').nth(1).unwrap_or("").to_owned();
                let token = head
                    .lines()
                    .find_map(|l| l.strip_prefix("authorization: Bearer "))
                    .or_else(|| {
                        head.lines()
                            .find_map(|l| l.strip_prefix("Authorization: Bearer "))
                    })
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                state.hits.lock().unwrap().push((path.clone(), token));
                let watch = path.contains("watch=1");
                if path.starts_with("/api/v1/pods") && !watch {
                    if state.fail_lists.load(Ordering::SeqCst) > 0 {
                        state.fail_lists.fetch_sub(1, Ordering::SeqCst);
                        let _ = s
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                            .await;
                        return;
                    }
                    let body = state.pods.lock().unwrap().clone();
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                } else if path.starts_with("/api/v1/pods") {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n")
                        .await;
                    let mut rx = events.lock().await;
                    while let Some(line) = rx.recv().await {
                        if line == "CLOSE" {
                            break;
                        }
                        if s.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                } else if path.starts_with("/api/v1/namespaces") && !watch {
                    let body = r#"{"metadata":{"resourceVersion":"5"},"items":[{"metadata":{"name":"media","labels":{"wayline.io/group":"media"}}}]}"#;
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                } else {
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n")
                        .await;
                    tokio::time::sleep(Duration::from_secs(120)).await;
                }
            });
        }
    });
    addr
}

fn pod_json(name: &str, ns: &str, rs: &str, hash: &str, ip: &str, rv: &str) -> String {
    format!(
        r#"{{"metadata":{{"name":"{name}","namespace":"{ns}","resourceVersion":"{rv}","labels":{{"pod-template-hash":"{hash}"}},"ownerReferences":[{{"kind":"ReplicaSet","name":"{rs}","controller":true}}]}},"spec":{{}},"status":{{"phase":"Running","podIPs":[{{"ip":"{ip}"}}]}}}}"#
    )
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

fn texts(m: &Mutex<Model>) -> Vec<String> {
    let mut m = m.lock().unwrap();
    m.build(
        &KubernetesConfig::default(),
        &|_: &str| true,
        &mut HashSet::new(),
        now_s(),
    )
    .table
    .workloads()
    .iter()
    .map(|w| w.text.to_string())
    .collect()
}

// REQ: FLT-017 (AC 5) — against a fake API server: the first list, an ADDED and a DELETED
// event, a 410 that makes it list again, a rotated token, and failed lists counted.
#[tokio::test]
#[allow(clippy::too_many_lines)] // one scripted conversation with the fake server
async fn flt_017_watcher_against_a_fake_api_server() {
    let state = Arc::new(FakeState::default());
    *state.pods.lock().unwrap() = format!(
        r#"{{"metadata":{{"resourceVersion":"10"}},"items":[{}]}}"#,
        pod_json(
            "web-abc12-x1",
            "shop",
            "web-abc12",
            "abc12",
            "10.42.1.1",
            "9"
        )
    );
    state.fail_lists.store(2, Ordering::SeqCst);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let addr = fake_api(Arc::clone(&state), rx).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "first\n").unwrap();
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .unwrap();
    let api = Arc::new(Api::new(
        format!("http://{addr}"),
        token.clone(),
        Duration::ZERO,
        client,
    ));
    let model = Arc::new(Mutex::new(Model::default()));
    let kube = Arc::new(Kube::default());
    let changed = Arc::new(tokio::sync::Notify::new());
    let task = tokio::spawn(pods_loop(
        Arc::clone(&api),
        None,
        Arc::clone(&model),
        Arc::clone(&kube),
        Arc::clone(&changed),
    ));
    // Two failed lists are counted (and back off), then the list arrives.
    until("the first list", || texts(&model) == ["shop/deploy/web"]).await;
    assert!(kube.watch_errors.load(Ordering::Relaxed) >= 2);
    assert!(kube.sync_failed.load(Ordering::Relaxed) >= 2);
    assert!(kube.state().last_sync_s > 0);
    // The token rotates; the next request carries the new one.
    std::fs::write(&token, "second\n").unwrap();
    let added = pod_json(
        "api-def34-y2",
        "shop",
        "api-def34",
        "def34",
        "10.42.1.2",
        "11",
    );
    tx.send(format!(r#"{{"type":"ADDED","object":{added}}}"#))
        .unwrap();
    until("ADDED", || texts(&model).len() == 2).await;
    let deleted = pod_json(
        "web-abc12-x1",
        "shop",
        "web-abc12",
        "abc12",
        "10.42.1.1",
        "12",
    );
    tx.send(format!(r#"{{"type":"DELETED","object":{deleted}}}"#))
        .unwrap();
    until("DELETED (in its grace period)", || {
        model
            .lock()
            .unwrap()
            .pods
            .values()
            .any(|t| t.info.name == "web-abc12-x1" && t.deleted_s.is_some())
    })
    .await;
    // A bookmark only moves the resource version; a 410 makes it list again.
    tx.send(r#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"13"}}}"#.into())
        .unwrap();
    let lists_before = state
        .hits
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| !p.contains("watch=1"))
        .count();
    *state.pods.lock().unwrap() =
        format!(r#"{{"metadata":{{"resourceVersion":"20"}},"items":[{added}]}}"#);
    tx.send(r#"{"type":"ERROR","object":{"kind":"Status","code":410,"reason":"Expired"}}"#.into())
        .unwrap();
    until("a list after 410", || {
        state
            .hits
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| !p.contains("watch=1"))
            .count()
            > lists_before
    })
    .await;
    let hits = state.hits.lock().unwrap().clone();
    assert!(hits.iter().any(|(_, t)| t == "first"));
    assert!(
        hits.iter().any(|(_, t)| t == "second"),
        "the new token: {hits:?}"
    );
    assert!(
        hits.iter()
            .any(|(p, _)| p.contains("fieldSelector=status.phase%21%3DSucceeded")),
        "finished pods aren't listed: {hits:?}"
    );
    assert!(
        hits.iter().any(|(p, _)| p.contains("resourceVersion=10")),
        "watched from the list's version"
    );
    task.abort();
}

// REQ: FLT-017 (AC 5), CLU-004 — a watcher failing against an unreachable API server never
// touches answering: a query is answered while it fails, and the errors are counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flt_017_dns_answers_under_a_failing_watcher() {
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = dead.local_addr().unwrap();
    drop(dead); // nothing listens: every request fails at once
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "t").unwrap();
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .unwrap();
    let api = Arc::new(Api::new(
        format!("http://{addr}"),
        token,
        Duration::ZERO,
        client,
    ));
    let src = Arc::new(crate::http::tests::sources());
    let mut cfg = Config::default();
    cfg.kubernetes.enabled = true;
    src.config.store(Arc::new(cfg));
    let stop = Arc::new(AtomicBool::new(false));
    let h = spawn_watcher(
        Arc::clone(&src),
        Source::Api(api),
        HashMap::new(),
        Arc::clone(&stop),
    )
    .unwrap();
    let kube = Arc::clone(&src.pipeline.kube);
    until("failed lists", || {
        kube.watch_errors.load(Ordering::Relaxed) >= 2
    })
    .await;
    let answered = crate::pipeline::tests_support::answer(&src.pipeline, "localhost", "10.42.9.9");
    assert!(answered, "DNS answered while the watcher fails");
    assert!(kube.state().last_error.is_some());
    assert!(!src.pipeline.workloads.is_active(), "no table, no lookups");
    stop.store(true, Ordering::Relaxed);
    let _ = tokio::task::spawn_blocking(move || h.join()).await;
}

// REQ: FLT-017 (AC 2) — a pod address is recognized as its workload in the pipeline: the
// workload's group decides, explain says so, a `[[client]]` keyed by the pod's address loses,
// and `$client` rules match the workload by its text form.
#[test]
#[allow(clippy::many_single_char_names)]
fn flt_017_identification_in_the_pipeline() {
    let cfg = kcfg(&format!(
        "{GROUPS}
[[client]]
name = \"old-postgres-entry\"
match = [\"10.42.0.21\"]
groups = [\"media\"]
"
    ));
    let p = crate::pipeline::tests_support::pipeline_from(&cfg);
    let mut m = Model::default();
    m.pod_list(None, &fixture(), now_s());
    m.namespace_list(&[ns("media", &[("wayline.io/group", "media")])]);
    let groups: Vec<String> = cfg.group.iter().map(|g| g.name.to_string()).collect();
    let exists = |g: &str| groups.iter().any(|x| x == g) || g == "default";
    let t = m
        .build(&cfg.kubernetes, &exists, &mut HashSet::new(), now_s())
        .table;
    install(&p, t);
    let explain = |client: &str| {
        p.explain(
            &crate::explain::Request {
                name: "example.org",
                qtype: wayline_proto::rtype::A,
                client: client.parse().unwrap(),
                mac: None,
                client_id: None,
                site: None,
            },
            |_| None,
        )
        .unwrap()
    };
    let e = explain("10.42.0.15");
    assert_eq!(e.client.identified_by, "kubernetes");
    assert_eq!(e.client.device.as_deref(), Some("media/deploy/jellyfin"));
    assert_eq!(e.client.groups, ["media"]);
    let w = e.client.workload.as_ref().unwrap();
    assert_eq!(
        (w.pod.as_str(), w.group_from),
        ("jellyfin-7d9f4c8b6-x2k1q", "namespace_label")
    );
    assert!(
        e.notes.iter().any(|n| n
            == "recognized as Kubernetes workload media/deploy/jellyfin (pod jellyfin-7d9f4c8b6-x2k1q), group media from the namespace label"),
        "{:?}",
        e.notes
    );
    // The [[client]] keyed by postgres-0's address is stale: the workload wins.
    let e = explain("10.42.0.21");
    assert_eq!(e.client.identified_by, "kubernetes");
    assert_eq!(e.client.groups, ["servers"]);
    // The IPv6 address of the two-address pod too.
    assert_eq!(explain("fd00:42::f").client.groups, ["media"]);
    // No group of its own falls to the network group, like any device.
    let mut k = cfg.kubernetes.clone();
    k.default_group = wayline_config::SafeString::default();
    let t = m.build(&k, &exists, &mut HashSet::new(), now_s()).table;
    install(&p, t);
    let e = explain("10.42.0.43");
    assert_eq!(e.client.identified_by, "kubernetes");
    assert_eq!(e.client.groups, ["podnet"], "the pod's network group");
    // Not a pod: the usual chain.
    let e = explain("192.168.1.50");
    assert_eq!(e.client.identified_by, "default");
    // An empty table: the existing path, unchanged.
    install(&p, WorkloadTable::default());
    let e = explain("10.42.0.21");
    assert_eq!(e.client.identified_by, "ip");
    assert_eq!(e.client.device.as_deref(), Some("old-postgres-entry"));
    assert!(!Workloads::none().is_active());
}

fn replica(name: &str, rs: &str, hash: &str, ip: &str) -> PodObject {
    serde_json::from_str(&pod_json(name, "media", rs, hash, ip, "1")).unwrap()
}

fn event(ip: &str, ts_s: u64, i: u64) -> wayline_telemetry::QueryEvent {
    let ip: std::net::Ipv4Addr = ip.parse().unwrap();
    wayline_telemetry::QueryEvent {
        ts_us: ts_s * 1_000_000 + i,
        client_ip: ip.to_ipv6_mapped().octets(),
        client_ref: 0,
        group: 0,
        qtype: wayline_proto::rtype::A,
        qclass: 1,
        rcode: Some(0),
        status: if i.is_multiple_of(10) {
            wayline_telemetry::Status::Blocked
        } else {
            wayline_telemetry::Status::Forwarded
        },
        proto: wayline_telemetry::Proto::Udp,
        flags: 0x8180,
        rule: None,
        upstream: 1,
        attempts: 1,
        t_total_us: 900,
        t_dnssec_us: 0,
        t_upstream_us: 800,
        resp_size: 64,
        answers: 1,
    }
}

async fn counted(src: &crate::http::Sources, text: &str, n: u64) {
    let key = wayline_telemetry::workload::key(text);
    until("the events drained", || {
        src.pipeline
            .telemetry
            .aggregates()
            .workload_counts()
            .get(&key)
            .is_some_and(|c| c.day(now_s()).0 >= n)
    })
    .await;
}

// REQ: FLT-017 (AC 3) — 1,000 queries from a Deployment's three pods are one device: one in
// top clients, one anomaly baseline, one new device, one identity (`workload`, certain); the
// query log keeps the pods' addresses and names them by the workload at read time; after a
// rollout reuses the addresses for another workload, old rows keep the old name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn flt_017_a_deployment_is_one_device() {
    use wayline_api::Backend;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::default();
    cfg.node.data_dir = wayline_config::SafeString::new(dir.path().to_str().unwrap()).unwrap();
    cfg.telemetry.qlog.enabled = true;
    cfg.telemetry.anomaly.enabled = true;
    cfg.kubernetes.enabled = true;
    let mut src = crate::http::tests::sources();
    src.config.store(Arc::new(cfg.clone()));
    let (qlog, stats) = crate::server::query_log(&cfg);
    src.qlog = stats;
    let anomalies = crate::anomaly::Anomalies::start(&cfg).unwrap();
    src.anomalies = Some(Arc::clone(&anomalies));
    let src = Arc::new(src);
    let sink = crate::tail::combine(
        qlog,
        None,
        Some(Box::new(crate::tail::Fanout(vec![Box::new(
            anomalies.sink(),
        )]))),
    );
    let aggregator = src
        .pipeline
        .telemetry
        .spawn_aggregator(Duration::from_millis(25), sink)
        .unwrap();
    let now = now_s();
    let (t0, t1) = (now - 1_200, now - 600);
    let ips = ["10.42.0.11", "10.42.0.12", "10.42.0.13"];
    let v1: Vec<PodObject> = ips
        .iter()
        .enumerate()
        .map(|(i, ip)| {
            replica(
                &format!("jellyfin-7d9f4c8b6-{i}"),
                "jellyfin-7d9f4c8b6",
                "7d9f4c8b6",
                ip,
            )
        })
        .collect();
    let mut m = Model::default();
    let all = |_: &str| true;
    m.pod_list(None, &v1, t0);
    install(
        &src.pipeline,
        m.build(&cfg.kubernetes, &all, &mut HashSet::new(), t0)
            .table,
    );
    let name = b"\x07example\x03com\x00";
    // A laptop the engine has known for two days: devices are "new" only after its first day.
    src.pipeline
        .telemetry
        .emit_query(&event("192.168.1.50", t0 - 2 * 86_400, 1), name);
    // No workload holds its address, so the analytics see it only after the hold
    // (`WORKLOAD_HOLD`); let it seed the engine before the pods ask.
    let seeded = tokio::time::Instant::now() + Duration::from_secs(10);
    while anomalies.counters().1 < 1 {
        assert!(
            tokio::time::Instant::now() < seeded,
            "the laptop never reached the engine"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for i in 0..1_000u64 {
        let ts = t0 + 10 + i * 500 / 1_000;
        src.pipeline
            .telemetry
            .emit_query(&event(ips[usize::try_from(i % 3).unwrap()], ts, i), name);
    }
    counted(&src, "media/deploy/jellyfin", 1_000).await;
    let api = crate::api_backend::ApiBackend {
        src: Arc::clone(&src),
    };
    let key = wayline_telemetry::workload::key("media/deploy/jellyfin");
    let key_text = std::net::Ipv6Addr::from(key).to_string();
    // One device in top clients, named by the workload.
    let top: Vec<_> = [
        wayline_api::model::Hour::Current,
        wayline_api::model::Hour::Previous,
    ]
    .into_iter()
    .flat_map(|h| api.top(wayline_api::model::TopKind::Clients, h, 10, None))
    .collect();
    let keys: HashSet<&str> = top.iter().map(|t| t.key.as_str()).collect();
    assert_eq!(keys, HashSet::from([key_text.as_str()]), "{top:?}");
    assert!(
        top.iter()
            .all(|t| t.name.as_deref() == Some("media/deploy/jellyfin"))
    );
    // REQ: OBS-004 (ADR-159) — and its queries split by status: every tenth is blocked.
    let split = top.iter().fold((0, 0, 0), |(b, c, f), t| {
        let s = t.by_status.unwrap_or_default();
        (b + s.blocked, c + s.cached, f + s.forwarded)
    });
    assert_eq!(split, (100, 0, 900), "{top:?}");
    // One anomaly baseline (beside the laptop's), one new device.
    assert_eq!(
        anomalies.counters().1,
        2,
        "the laptop and one for the three pods"
    );
    let new = api.new_devices(0);
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].client_name.as_deref(), Some("media/deploy/jellyfin"));
    // One identity: a workload, certain.
    src.identify.pass(&src, now_s());
    let ids: Vec<_> = api
        .identities()
        .into_iter()
        .filter(|i| i.available)
        .collect();
    assert_eq!(ids.len(), 1, "{ids:?}");
    assert_eq!(
        (ids[0].class.as_str(), ids[0].level.as_str()),
        ("workload", "certain")
    );
    assert_eq!(ids[0].product.as_deref(), Some("Deployment in media"));
    let id = api.identity("media/deploy/jellyfin").unwrap();
    let ev = id.evidence.unwrap().kubernetes.unwrap();
    assert_eq!(ev.pods.len(), 3);
    // The workload list counts it.
    let w = api.kubernetes_workloads().unwrap();
    assert_eq!(w.len(), 1);
    assert_eq!((w[0].queries_24h, w[0].blocked_24h), (1_000, 100));
    // A rollout: another workload's pods take the same addresses.
    let v2: Vec<PodObject> = ips
        .iter()
        .enumerate()
        .map(|(i, ip)| {
            replica(
                &format!("sonarr-5f6d7c9b8-{i}"),
                "sonarr-5f6d7c9b8",
                "5f6d7c9b8",
                ip,
            )
        })
        .collect();
    m.pod_list(None, &v2, t1);
    install(
        &src.pipeline,
        m.build(&cfg.kubernetes, &all, &mut HashSet::new(), t1)
            .table,
    );
    for i in 0..300u64 {
        let ts = t1 + 10 + i;
        src.pipeline
            .telemetry
            .emit_query(&event(ips[usize::try_from(i % 3).unwrap()], ts, i), name);
    }
    counted(&src, "media/deploy/sonarr", 300).await;
    drop(aggregator); // the final drain, and the query log's segment is finished
    let page = |client: &str| {
        api.queries(
            &wayline_api::model::QueryParams {
                client: Some(client.into()),
                ..wayline_api::model::QueryParams::default()
            },
            t0 * 1_000_000,
            0,
            2_000,
        )
        .unwrap()
    };
    let rows = page("10.42.0.11").items;
    assert_eq!(rows.len(), 334 + 100);
    for r in &rows {
        let expect = if r.ts_unix_micros / 1_000_000 < t1 {
            "media/deploy/jellyfin"
        } else {
            "media/deploy/sonarr"
        };
        assert_eq!(
            r.client.as_str(),
            "10.42.0.11",
            "the log keeps the pod's address"
        );
        assert_eq!(r.client_name.as_deref(), Some(expect), "named at read time");
    }
    // `client` may name the workload: its addresses while it held them.
    let old = page("media/deploy/jellyfin").items;
    assert_eq!(old.len(), 1_000);
    assert!(old.iter().all(|r| r.ts_unix_micros / 1_000_000 < t1));
    let new = page(
        &std::net::Ipv6Addr::from(wayline_telemetry::workload::key("media/deploy/sonarr"))
            .to_string(),
    )
    .items;
    assert_eq!(new.len(), 300);
}

/// A peer's table as the watcher sends it: the fixture's pods, built at `built_s`.
fn table_body(built_s: u64) -> Vec<u8> {
    let mut m = Model::default();
    m.pod_list(None, &fixture(), built_s);
    let t = m
        .build(
            &KubernetesConfig::default(),
            &|_: &str| true,
            &mut HashSet::new(),
            built_s,
        )
        .table;
    serde_json::to_vec(&to_wire(&t, built_s, "ctrl")).unwrap()
}

/// A node that watches (the controller), `watch_main`'s state at the start: nothing built.
fn watcher_sources() -> Arc<crate::http::Sources> {
    let src = peer_sources(true);
    src.pipeline.kube.update(|s| s.role = Role::Watching);
    src
}

/// The first pod list of `scope` as `pods_loop` leaves it: the pods in the model, the node
/// synced, the builder woken (and not yet run).
fn first_list(
    src: &crate::http::Sources,
    model: &Mutex<Model>,
    scope: Option<&str>,
    pods: &[PodObject],
    now: u64,
) {
    model.lock().unwrap().pod_list(scope, pods, now);
    src.pipeline.kube.synced(now);
}

/// A controller (a node that watches) as the real rebuild leaves it: its first build is done
/// (stamped 1999, from an empty model), and the first pod list has completed and been built
/// (`listed`, stamped 2000, which fills the table) or not.
fn controller_sources(listed: bool) -> Arc<crate::http::Sources> {
    let src = watcher_sources();
    let (model, mut last, mut warned) = (Mutex::new(Model::default()), None, HashSet::new());
    let cfg = src.config.load_full();
    let none = [None];
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_999);
    if listed {
        first_list(&src, &model, None, &fixture(), 1_999);
        rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 2_000);
    }
    src
}

/// What the controller answers a pull with, as the pod receives it.
fn controller_answer(controller: &crate::http::Sources) -> Vec<u8> {
    handle(controller, &[], true).unwrap()
}

fn built_s_of(body: &[u8]) -> u64 {
    serde_json::from_slice::<serde_json::Value>(body).unwrap()["built_s"]
        .as_u64()
        .unwrap()
}

/// A node with `[kubernetes]` on that takes the table from the cluster, listeners bound and
/// configuration applied.
fn peer_sources(enabled: bool) -> Arc<crate::http::Sources> {
    let src = Arc::new(crate::http::tests::sources());
    let mut cfg = Config::default();
    cfg.kubernetes.enabled = enabled;
    src.config.store(Arc::new(cfg));
    src.pipeline.kube.update(|s| s.role = Role::Peer);
    src
}

// REQ: FLT-017, CLU-009 (ADR-249) — a resolver pod with `[kubernetes]` on isn't ready until a
// table that names the pods arrives: a watcher's empty table (not listed yet) keeps it waiting,
// the first real one ends the wait; a node that has one already, or has `[kubernetes]` off,
// doesn't wait.
#[test]
fn flt_017_a_resolver_pod_is_ready_once_the_workload_table_arrives() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src), "waits");
    assert_eq!(
        (
            src.readiness.ready(),
            src.readiness.serving(),
            src.readiness.reason()
        ),
        (false, true, Some("workloads_pending"))
    );
    // What a controller answers before its first pod list (it has built, from nothing).
    let unlisted = controller_answer(&controller_sources(false));
    handle(&src, &unlisted, true).unwrap();
    assert_eq!(
        src.readiness.reason(),
        Some("workloads_pending"),
        "an empty table names nothing"
    );
    handle(&src, &controller_answer(&controller_sources(true)), true).unwrap();
    assert!(src.readiness.ready(), "the table is in");
    assert!(src.pipeline.workloads.is_active());
    assert!(!hold_for_table(&src), "a table in use: nothing to wait for");
    assert!(src.readiness.ready());
    let off = peer_sources(false);
    assert!(
        !hold_for_table(&off),
        "[kubernetes] off: no table to wait for"
    );
    assert!(off.readiness.ready());
}

// REQ: FLT-017, CLU-009 (ADR-249) — the wait is bounded: after `TABLE_WAIT` without a table the
// pod turns ready, with `table_missing` for health until a table comes.
#[tokio::test(start_paused = true)]
async fn flt_017_the_wait_for_the_workload_table_is_bounded() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let started = tokio::time::Instant::now();
    await_table(&src).await;
    assert!(started.elapsed() >= TABLE_WAIT);
    assert!(src.readiness.ready(), "ready without the table");
    let kube = &src.pipeline.kube;
    assert!(kube.missing_s(now_s()).is_some());
    handle(&src, &table_body(2_000), true).unwrap();
    assert_eq!(kube.missing_s(now_s()), None, "the table came");
    // A table before the deadline ends the wait at once, with nothing missing.
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let s = Arc::clone(&src);
    let wait = tokio::spawn(async move { await_table(&s).await });
    tokio::time::sleep(Duration::from_secs(3)).await;
    handle(&src, &table_body(2_000), true).unwrap();
    wait.await.unwrap();
    assert!(src.readiness.ready());
    assert_eq!(src.pipeline.kube.missing_s(now_s()), None);
}

// REQ: FLT-017, CLU-009 (ADR-249) — a controller that hasn't listed the pods yet says so: its
// first build is stamped, but it answers a pull with build time 0 (the same message, so an
// older receiver takes the empty table as before) until the first list completes.
#[test]
fn flt_017_a_controller_before_its_first_pod_list_answers_a_table_built_at_zero() {
    let before = controller_answer(&controller_sources(false));
    assert_eq!(built_s_of(&before), 0, "built, but not from a list");
    let after = controller_answer(&controller_sources(true));
    assert_eq!(built_s_of(&after), 2_000, "listed: the real build time");
    let w: Wire = serde_json::from_slice(&after).unwrap();
    assert!(!w.workloads.is_empty(), "and the pods");
}

// REQ: FLT-017, CLU-009 (ADR-249) — a controller that never lists the pods (no RBAC, the API
// server down at start) keeps the resolver pod waiting: the pod pulls every 2 s, gets an empty
// table each time, and after the bound turns ready with `kubernetes_table_missing`. When the
// controller finally lists, the next pull ends it.
#[tokio::test(start_paused = true)]
async fn flt_017_a_controller_without_a_first_list_keeps_the_resolver_waiting_until_the_bound() {
    let controller = controller_sources(false);
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let s = Arc::clone(&src);
    let wait = tokio::spawn(async move { await_table(&s).await });
    let started = tokio::time::Instant::now();
    while !wait.is_finished() {
        tokio::time::sleep(PENDING_PULL_EVERY).await;
        handle(&src, &controller_answer(&controller), true).unwrap();
        if !wait.is_finished() {
            assert_eq!(src.readiness.reason(), Some("workloads_pending"));
        }
    }
    wait.await.unwrap();
    assert!(started.elapsed() >= TABLE_WAIT, "waited the whole bound");
    assert!(src.readiness.ready(), "ready after the bound");
    let kube = &src.pipeline.kube;
    assert!(
        kube.missing_s(now_s()).is_some(),
        "and says it has no table"
    );
    // The controller's first list completes: the next pull has the real table.
    let listed = controller_sources(true);
    handle(&src, &controller_answer(&listed), true).unwrap();
    assert_eq!(kube.missing_s(now_s()), None, "the table came");
    assert!(src.pipeline.workloads.is_active());
}

// REQ: FLT-017, CLU-009 (ADR-249) — the pace of the pulls: every 2 s while a resolver pod waits
// for the table; after the wait ran out without one, 5 s, 10 s, 20 s, then 30 s for good; every
// minute once a table is in use, and the sequence starts over when it is missing again.
#[tokio::test(start_paused = true)]
async fn flt_017_the_pull_pace_backs_off_after_the_wait_and_resets_with_a_table() {
    let src = peer_sources(true);
    let mut pace = PullPace::default();
    let t0 = tokio::time::Instant::now();
    assert!(pace.due(&src, t0), "the first pull is at once");
    assert_eq!(pace.every(&src), PULL_EVERY, "nothing awaited");
    assert!(hold_for_table(&src));
    assert_eq!(pace.every(&src), PENDING_PULL_EVERY, "waiting");
    let mut at = t0;
    for _ in 0..14 {
        at += PENDING_PULL_EVERY;
        assert!(!pace.due(&src, at - Duration::from_millis(1)));
        assert!(pace.due(&src, at), "every 2 s while waiting");
    }
    await_table(&src).await;
    assert!(src.readiness.ready(), "the wait ran out");
    assert!(src.pipeline.kube.missing_s(now_s()).is_some());
    for secs in [5, 10, 20, 30, 30, 30] {
        let every = Duration::from_secs(secs);
        assert_eq!(pace.every(&src), every);
        assert!(!pace.due(&src, at + every - Duration::from_millis(1)));
        at += every;
        assert!(pace.due(&src, at), "{secs} s after the last pull");
    }
    // The table comes: the minute, and a later miss starts the sequence over.
    handle(&src, &table_body(2_000), true).unwrap();
    assert_eq!(pace.every(&src), PULL_EVERY);
    at += PULL_EVERY;
    assert!(pace.due(&src, at));
    src.pipeline.kube.missing_since_s.store(1, Ordering::SeqCst);
    assert_eq!(pace.every(&src), LATE_PULL_EVERY[0], "starts over");
}

// REQ: FLT-017, CLU-009 (ADR-249) — through the task that follows the configuration (the call
// site): a pod that waited for the table in vain asks 2 s apart for the 30 s of the wait, then
// less and less often, so a table that never arrives costs the controller a pull every 30 s
// from each pod; once it arrives the pace is the minute again.
#[tokio::test(start_paused = true)]
async fn flt_017_the_run_loop_asks_less_often_when_the_table_does_not_come() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let s = Arc::clone(&src);
    let wait = tokio::spawn(async move { await_table(&s).await });
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run(Arc::clone(&src), stop_rx));
    let kube = Arc::clone(&src.pipeline.kube);
    let started = tokio::time::Instant::now();
    // Read half a second after each tick of the task, so a pull is seen at its own second.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (mut seen, mut times) = (0, Vec::new());
    for _ in 0..400 {
        let n = kube.pulls.load(Ordering::Relaxed);
        if n > seen {
            seen = n;
            times.push(started.elapsed().as_secs());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    wait.await.unwrap();
    assert!(kube.missing_s(now_s()).is_some(), "no table in 400 s");
    let gaps: Vec<u64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    let first_late = gaps.iter().position(|g| *g > 2).expect("the pace changed");
    assert!(
        gaps[..first_late].iter().all(|g| *g == 2) && (28..=32).contains(&times[first_late]),
        "2 s apart while waiting (about 30 s): {times:?}"
    );
    assert!(
        (5..=6).contains(&gaps[first_late]),
        "then 5 s after the last pull: {times:?}"
    );
    assert_eq!(
        &gaps[first_late + 1..first_late + 5],
        &[10, 20, 30, 30],
        "and 10, 20, 30 s: {times:?}"
    );
    assert!(gaps[first_late + 5..].iter().all(|g| *g == 30), "{times:?}");
    assert!(
        times.len() < 40,
        "{} pulls in 400 s: {times:?}",
        times.len()
    );
    // The table arrives: from then on, a pull a minute.
    handle(&src, &table_body(2_000), true).unwrap();
    let before = kube.pulls.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_secs(200)).await;
    let after = kube.pulls.load(Ordering::Relaxed) - before;
    assert!((3..=4).contains(&after), "{after} pulls in 200 s");
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}

// REQ: FLT-017, CLU-009 (ADR-249) — `[kubernetes]` turned off by a reload while a pod waits: when
// the wait ends, no table is wanted, so none is missing (health says nothing about it).
#[tokio::test(start_paused = true)]
async fn flt_017_a_wait_that_ends_with_kubernetes_off_leaves_no_table_missing() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let mut cfg = Config::default();
    cfg.kubernetes.enabled = false;
    src.config.store(Arc::new(cfg));
    await_table(&src).await;
    assert!(src.readiness.ready());
    assert_eq!(src.pipeline.kube.missing_s(now_s()), None);
}

// REQ: FLT-017, CLU-009 (ADR-249) — `[kubernetes]` turned off by a reload ends the wait when it
// happens, not when the 30 s are up: the pod is ready and nothing is missing.
#[tokio::test(start_paused = true)]
async fn flt_017_turning_kubernetes_off_ends_the_wait_at_once() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let s = Arc::clone(&src);
    let started = tokio::time::Instant::now();
    let wait = tokio::spawn(async move { await_table(&s).await });
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!wait.is_finished(), "waiting for the table");
    assert!(src.readiness.workloads_pending());
    let mut cfg = Config::default();
    cfg.kubernetes.enabled = false;
    src.config.store(Arc::new(cfg));
    wait.await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "ended at the reload, not after {TABLE_WAIT:?}: {:?}",
        started.elapsed()
    );
    assert!(src.readiness.ready());
    assert_eq!(src.pipeline.kube.missing_s(now_s()), None);
}

// REQ: FLT-017, CLU-009 (ADR-249) — turning `[kubernetes]` off by a reload ends a resolver
// pod's wait and clears every mark of it (the wait, the missing-table condition, the table
// flag), through the task that follows the configuration.
#[tokio::test(start_paused = true)]
async fn flt_017_turning_kubernetes_off_by_a_reload_clears_the_wait_and_its_marks() {
    let src = peer_sources(true);
    assert!(hold_for_table(&src));
    let kube = Arc::clone(&src.pipeline.kube);
    kube.missing_since_s.store(5, Ordering::SeqCst);
    kube.has_table.store(true, Ordering::SeqCst);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run(Arc::clone(&src), stop_rx));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(kube.state().role, Role::Peer, "following the configuration");
    assert!(src.readiness.workloads_pending(), "still waiting");
    let mut cfg = Config::default();
    cfg.kubernetes.enabled = false;
    src.config.store(Arc::new(cfg));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(kube.state().role, Role::Off);
    assert!(!src.readiness.workloads_pending(), "no table to wait for");
    assert_eq!(kube.missing_since_s.load(Ordering::SeqCst), 0);
    assert!(!kube.has_table.load(Ordering::SeqCst));
    assert!(src.readiness.ready());
    stop_tx.send(true).unwrap();
    task.await.unwrap();
}

// REQ: FLT-017, CLU-009 (ADR-249) — a pull answered between the first pod list and the build
// that holds it reports build time 0: the table is still the one built from nothing. The
// build after the list (even a list of no pods, which changes nothing in the model) is the
// first to say its time.
#[test]
fn flt_017_a_pull_in_the_debounce_gap_after_the_first_list_reports_zero() {
    let src = watcher_sources();
    let (model, mut last, mut warned) = (Mutex::new(Model::default()), None, HashSet::new());
    let cfg = src.config.load_full();
    let none = [None];
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_000);
    assert_eq!(
        built_s_of(&controller_answer(&src)),
        0,
        "built from nothing"
    );
    // `pods_loop` has put the list in the model and woken the builder; its 50 ms debounce runs.
    first_list(&src, &model, None, &fixture(), 1_001);
    assert_eq!(
        built_s_of(&controller_answer(&src)),
        0,
        "the gap: the list is in the model, the build isn't made yet"
    );
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_002);
    let answer = controller_answer(&src);
    assert_eq!(built_s_of(&answer), 1_002, "the build after the list");
    let w: Wire = serde_json::from_slice(&answer).unwrap();
    assert!(!w.workloads.is_empty(), "and it holds the pods");
    // A cluster with no pods: the list changes nothing in the model, and still ends it.
    let src = watcher_sources();
    let (model, mut last) = (Mutex::new(Model::default()), None);
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_000);
    first_list(&src, &model, None, &[], 1_001);
    assert_eq!(built_s_of(&controller_answer(&src)), 0);
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_002);
    assert_eq!(
        built_s_of(&controller_answer(&src)),
        1_002,
        "an empty list counts"
    );
}

// REQ: FLT-017, CLU-009 (ADR-249) — with `[kubernetes] namespaces` set there is one pod list
// per namespace: the table counts once every one of them has listed.
#[test]
fn flt_017_a_table_counts_once_every_namespace_scope_has_listed() {
    let src = watcher_sources();
    let (model, mut last, mut warned) = (Mutex::new(Model::default()), None, HashSet::new());
    let cfg = src.config.load_full();
    let scopes = [Some("media".to_owned()), Some("shop".to_owned())];
    rebuild(&src, &model, &cfg, &scopes, &mut last, &mut warned, 1_000);
    first_list(&src, &model, Some("media"), &fixture(), 1_001);
    rebuild(&src, &model, &cfg, &scopes, &mut last, &mut warned, 1_002);
    assert_eq!(
        built_s_of(&controller_answer(&src)),
        0,
        "one of two scopes has listed"
    );
    first_list(&src, &model, Some("shop"), &[], 1_003);
    rebuild(&src, &model, &cfg, &scopes, &mut last, &mut warned, 1_004);
    assert_eq!(built_s_of(&controller_answer(&src)), 1_004, "both have");
}

// REQ: FLT-017, CLU-009 (ADR-249) — a node that is a resolver pod and also watches doesn't
// count its own first build, made before the first list, as the table: it waits for the build
// that holds the list. (The chart gives resolver pods no token; a setup that does reaches this.)
#[test]
fn flt_017_a_watching_resolver_pod_does_not_count_its_empty_first_build() {
    let src = watcher_sources();
    assert!(hold_for_table(&src), "waits");
    let (model, mut last, mut warned) = (Mutex::new(Model::default()), None, HashSet::new());
    let cfg = src.config.load_full();
    let none = [None];
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_000);
    assert_eq!(
        src.readiness.reason(),
        Some("workloads_pending"),
        "the empty first build names nothing"
    );
    assert!(!src.pipeline.kube.has_table.load(Ordering::SeqCst));
    first_list(&src, &model, None, &fixture(), 1_001);
    assert_eq!(
        src.readiness.reason(),
        Some("workloads_pending"),
        "the list isn't built yet"
    );
    // The normal path: the build after the list ends the wait.
    rebuild(&src, &model, &cfg, &none, &mut last, &mut warned, 1_002);
    assert!(src.readiness.ready(), "the listed build ends the wait");
    assert!(src.pipeline.kube.has_table.load(Ordering::SeqCst));
    assert!(src.pipeline.workloads.is_active());
}

// REQ: FLT-017, CLU-009 (ADR-249) — the whole watcher against a fake API server: its first
// build (from nothing) tells the peers build time 0 and doesn't end a wait; the build after the
// first list does both.
#[tokio::test]
async fn flt_017_the_watcher_ends_a_wait_with_its_build_after_the_first_list() {
    let state = Arc::new(FakeState::default());
    *state.pods.lock().unwrap() = format!(
        r#"{{"metadata":{{"resourceVersion":"10"}},"items":[{}]}}"#,
        pod_json(
            "web-abc12-x1",
            "shop",
            "web-abc12",
            "abc12",
            "10.42.1.1",
            "9"
        )
    );
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let addr = fake_api(Arc::clone(&state), rx).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "t\n").unwrap();
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .unwrap();
    let api = Arc::new(Api::new(
        format!("http://{addr}"),
        token,
        Duration::ZERO,
        client,
    ));
    let src = watcher_sources();
    assert!(hold_for_table(&src));
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = watch_main(
        Arc::clone(&src),
        Source::Api(api),
        HashMap::new(),
        Arc::clone(&stop),
    );
    tokio::pin!(watcher);
    tokio::select! {
        () = &mut watcher => panic!("the watcher ended"),
        () = until("the wait to end", || !src.readiness.workloads_pending()) => {}
    }
    stop.store(true, Ordering::Relaxed);
    let answer = controller_answer(&src);
    assert!(built_s_of(&answer) > 0, "a build after the list has a time");
    let w: Wire = serde_json::from_slice(&answer).unwrap();
    assert_eq!(w.workloads.len(), 1, "and holds the listed pod");
}
