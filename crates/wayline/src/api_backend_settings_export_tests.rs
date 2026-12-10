// REQ: API-014, CLU-003 (ADR-268, ADR-243; GitHub issue #196) — the settings export reads the
// entries stored on this node, with what its config files (and, on a primary promoted from a
// replica, the cluster version it builds on) define set aside; a replica refuses; it is read-only.
// The node here is the real backend over a real state database; the file's content is
// `settings_file`'s own tests.

use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use wayline_api::Backend as _;
use wayline_api::auth::{self, Auth};
use wayline_api::problem::Code;
use wayline_config::Config;
use wayline_store::state::State;

use super::{ApiBackend, Sources};
use crate::settings_file::{self, Reason};

/// A configuration from TOML, as the loader reads the files.
fn config(toml: &str) -> Config {
    wayline_config::Loader::new()
        .toml_str("t.toml", toml)
        .env(Vec::<(String, String)>::new())
        .load()
        .map_err(|e| format!("{e:?}"))
        .unwrap()
        .config
}

/// A reload as the main loop runs one, without listeners and lists.
fn reload(src: &Sources) {
    let file = (*src.file_config.load_full()).clone();
    let (new, received) = crate::replication::effective_and_received(&file);
    src.store_files(file);
    src.set_running(Arc::new(new), received);
}

/// Makes `dir` a primary promoted from a replica that last applied a version whose shared sections
/// are `inherited`'s (as the managed-base tests do).
fn promote(dir: &Path, inherited: &Config) {
    use wayline_cluster::node::{Identity, Role};
    use wayline_cluster::sync::{BlobStore, ClusterManifest, SCHEMA, blob_ref};
    let mut id = Identity::init(
        dir,
        "home",
        vec!["https://node.example.test:8443".into()],
        "home",
    )
    .unwrap();
    id.save_role(Role::Replica, 1).unwrap();
    id.save_role(Role::Primary, 2).unwrap();
    let bytes = serde_json::to_vec(&wayline_config::shared::shared_part(inherited)).unwrap();
    let blob = blob_ref("config.json", &bytes);
    BlobStore::open(dir).unwrap().put(&blob, &bytes).unwrap();
    let applied = ClusterManifest {
        cluster_id: id.meta.cluster_id.clone(),
        epoch: 1,
        seq: 26,
        primary: "the-other-primary".into(),
        config: blob,
        authority: "api".into(),
        schema: SCHEMA,
        ..ClusterManifest::default()
    };
    std::fs::write(
        wayline_cluster::node::dir_of(dir).join("applied.json"),
        serde_json::to_vec_pretty(&applied).unwrap(),
    )
    .unwrap();
}

struct Node {
    src: Arc<Sources>,
    api: ApiBackend,
    auth: Arc<Auth>,
    dir: tempfile::TempDir,
}

impl Node {
    /// A node outside any cluster, with config files `own`.
    fn standalone(own: Config) -> Self {
        Self::new(own, None)
    }

    /// A primary promoted from a replica that last applied `inherited`.
    fn promoted(own: Config, inherited: &Config) -> Self {
        Self::new(own, Some(inherited))
    }

    fn new(mut own: Config, inherited: Option<&Config>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        own.node.data_dir = wayline_config::SafeString::new(dir.path().to_str().unwrap()).unwrap();
        if let Some(inherited) = inherited {
            promote(dir.path(), inherited);
        }
        let s = crate::http::tests::sources_in(dir.path());
        let state = Arc::new(State::open(&dir.path().join("state.db")).unwrap());
        let auth = Arc::new(Auth::new(state, auth::Settings::default()));
        let src = Arc::new(s);
        let _ = src.auth.set(Arc::clone(&auth));
        src.store_files(own);
        reload(&src);
        Self {
            api: ApiBackend {
                src: Arc::clone(&src),
            },
            src,
            auth,
            dir,
        }
    }

    /// Stores an entry as the UI did earlier, and reloads.
    fn store(&self, kind: &str, name: &str, body: &serde_json::Value) {
        self.auth
            .state()
            .put_managed(kind, name, &body.to_string(), None, None, 0, "earlier")
            .unwrap();
        reload(&self.src);
    }

    fn save_role(&self, role: wayline_cluster::node::Role, epoch: u64) {
        let mut id = wayline_cluster::node::Identity::load(self.dir.path())
            .unwrap()
            .unwrap();
        id.save_role(role, epoch).unwrap();
    }

    fn export(&self, kinds: &[&str]) -> settings_file::SettingsFile {
        let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_owned()).collect();
        let out = self.api.settings_export(&kinds).unwrap();
        settings_file::parse(&out.text).unwrap()
    }
}

/// The config file of the node.
const OWN: &str = r#"
[[client]]
name = "homeassistant"
match = ["192.168.0.5"]

[[list]]
name = "file-list"
url = "https://lists.example/file.txt"
"#;

/// The version the other primary published, which this node last applied as a replica.
const INHERITED: &str = r#"
[[upstream]]
name = "cloudflare"
url = "udp://192.0.2.53:53"

[[upstream_group]]
name = "default"
members = ["cloudflare"]

[[client]]
name = "homeassistant"
match = ["192.168.0.5"]

[[client]]
name = "Newt"
match = ["192.168.0.55"]

[[record]]
name = "printer.lan"
type = "A"
value = "192.168.0.7"

[[list]]
name = "inherited-list"
url = "https://lists.example/inherited.txt"

[[route]]
match_suffix = ["corp.example"]
upstream_group = "default"
"#;

fn device(name: &str, matches: &[&str]) -> serde_json::Value {
    json!({ "name": name, "match": matches })
}

fn names<T>(rows: &[T], name: impl Fn(&T) -> &str) -> Vec<String> {
    rows.iter().map(|r| name(r).to_owned()).collect()
}

/// REQ: API-014 — a standalone node exports what is stored, in the file's form, with the config
/// files' own entries left out of it: a stored row of a name a file defines (an override) is the
/// file's, and a device the files define is not exported either.
#[tokio::test]
async fn api_014_a_standalone_node_exports_what_is_stored() {
    let n = Node::standalone(config(OWN));
    n.store("client", "tablet", &device("tablet", &["id:tablet"]));
    n.store(
        "record",
        "nas.home.arpa",
        &json!([{"type": "A", "value": "192.168.1.5", "ttl": 300}]),
    );
    n.store(
        "forward",
        "corp.example",
        &json!({"servers": ["udp://10.0.0.53"]}),
    );
    n.store(
        "list",
        "ads",
        &json!({"name": "ads", "url": "https://lists.example/ads.txt"}),
    );
    // A UI override of a list the config file defines: the name belongs to the file.
    n.store(
        "list",
        "file-list",
        &json!({"name": "file-list", "url": "https://lists.example/other.txt"}),
    );
    let before = n.auth.state().config_version().unwrap();
    let out = n.api.settings_export(&[]).unwrap();
    let file = settings_file::parse(&out.text).unwrap();
    assert_eq!(names(&file.client, |c| c.name.as_str()), ["tablet"]);
    assert_eq!(names(&file.record, |r| r.name.as_str()), ["nas.home.arpa"]);
    assert_eq!(
        names(&file.forward, |f| f.domain.as_str()),
        ["corp.example"]
    );
    assert_eq!(names(&file.list, |l| l.name.as_str()), ["ads"]);
    assert_eq!(
        file.wayline_settings
            .left_out
            .iter()
            .map(|l| (l.kind.as_str(), l.name.as_str(), l.reason))
            .collect::<Vec<_>>(),
        [("list", "file-list", Reason::File)]
    );
    assert_eq!(out.exported.get("client"), Some(&1));
    assert_eq!(out.left_out.get("file"), Some(&1));
    // A standalone node has nothing inherited: its file's header says nothing of it.
    assert!(
        !out.text.contains("inherited_left_out"),
        "a standalone export's header is unchanged: {}",
        out.text
    );
    assert!(
        !out.kinds.contains(&"anomaly_mute".to_owned()),
        "mutes are not in the default: {:?}",
        out.kinds
    );
    // It is a read: nothing was stored or changed.
    assert_eq!(n.auth.state().config_version().unwrap(), before);
}

/// REQ: API-014 (review condition 1) — on a primary promoted from a replica, what it inherited from
/// the cluster's earlier version is not "made here": a stored row of a name the inherited version
/// defines (a device, a local name, a list, a forwarded domain) is left out as `file`, and what is
/// the node's own is exported. The export reads this node's rows, not the readers, which label
/// everything on such a node as `api`.
#[tokio::test]
async fn api_014_export_on_promoted_primary_omits_inherited() {
    let n = Node::promoted(config(OWN), &config(INHERITED));
    n.store("client", "Newt", &device("Newt", &["192.168.0.55"]));
    n.store("client", "tablet", &device("tablet", &["id:tablet"]));
    n.store(
        "record",
        "printer.lan",
        &json!([{"type": "A", "value": "192.168.0.8"}]),
    );
    n.store(
        "record",
        "own.lan",
        &json!([{"type": "A", "value": "192.168.0.9"}]),
    );
    n.store(
        "forward",
        "corp.example",
        &json!({"servers": ["udp://10.0.0.53"]}),
    );
    n.store(
        "list",
        "inherited-list",
        &json!({"name": "inherited-list", "url": "https://lists.example/mine.txt"}),
    );
    n.store(
        "list",
        "mine",
        &json!({"name": "mine", "url": "https://lists.example/mine.txt"}),
    );
    // Entries the cluster version defines and nothing stored here (the inherited upstream, upstream
    // group and device `homeassistant`) are not rows, so no row of theirs is left out by name: the
    // header says that the file is incomplete in this way.
    let text = n.api.settings_export(&[]).unwrap().text;
    assert!(
        text.contains("inherited_left_out = true"),
        "the header must say entries inherited from the cluster version are not in the file: {text}"
    );
    let file = n.export(&[]);
    assert!(file.wayline_settings.inherited_left_out);
    assert_eq!(names(&file.client, |c| c.name.as_str()), ["tablet"]);
    assert_eq!(names(&file.record, |r| r.name.as_str()), ["own.lan"]);
    assert!(file.forward.is_empty(), "{:?}", file.forward);
    assert_eq!(names(&file.list, |l| l.name.as_str()), ["mine"]);
    let mut left: Vec<(String, String)> = file
        .wayline_settings
        .left_out
        .iter()
        .map(|l| (l.kind.clone(), l.name.clone()))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            ("client".to_owned(), "Newt".to_owned()),
            ("forward".to_owned(), "corp.example".to_owned()),
            ("list".to_owned(), "inherited-list".to_owned()),
            ("record".to_owned(), "printer.lan".to_owned()),
        ]
    );
    assert!(
        file.wayline_settings
            .left_out
            .iter()
            .all(|l| l.reason == Reason::File)
    );
}

/// REQ: API-014 (review condition 2) — a cluster replica refuses: its configuration comes from the
/// primary, and what it stores is not what a person made here. The answer is a conflict that says it
/// is a replica and names where the primary is; nothing is exported.
#[tokio::test]
async fn api_014_export_on_replica_refused() {
    let n = Node::promoted(config(OWN), &config(INHERITED));
    n.store("client", "tablet", &device("tablet", &["id:tablet"]));
    n.save_role(wayline_cluster::node::Role::Replica, 3);
    reload(&n.src);
    let e = n.api.settings_export(&[]).unwrap_err();
    assert_eq!(e.code, Code::Conflict, "{e:?}");
    assert!(e.detail.contains("replica"), "{}", e.detail);
    let hint = e.hint.clone().unwrap_or_default();
    assert!(hint.contains("primary"), "{hint}");
    assert!(hint.contains("export"), "{hint}");
    // And it is the same node that answers once it is the primary again.
    n.save_role(wayline_cluster::node::Role::Primary, 4);
    reload(&n.src);
    assert_eq!(
        names(&n.export(&[]).client, |c| c.name.as_str()),
        ["tablet"]
    );
}

/// REQ: API-014 — a kind the file doesn't have is refused as an invalid parameter, with the reason,
/// before anything is read.
#[tokio::test]
async fn api_014_export_refuses_kinds_the_file_does_not_have() {
    let n = Node::standalone(config(OWN));
    for (kind, word) in [("router", "never"), ("alert_rule", "yet"), ("nope", "kind")] {
        let e = n.api.settings_export(&[kind.to_owned()]).unwrap_err();
        assert_eq!(e.code, Code::InvalidParameter, "{kind}: {e:?}");
        assert!(e.detail.contains(word), "{kind}: {}", e.detail);
    }
}

/// REQ: API-014 — an export reads and writes nothing under the configuration lock: it answers while
/// a configuration change holds it (it would otherwise wait for every change, and a long reload
/// would hold an export), and it starts no reload.
#[tokio::test]
async fn api_014_export_does_not_wait_for_the_configuration_lock() {
    let n = Node::standalone(config(OWN));
    n.store("client", "tablet", &device("tablet", &["id:tablet"]));
    let guard = n.src.config_writes.lock().await;
    let api = ApiBackend {
        src: Arc::clone(&n.src),
    };
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tokio::task::spawn_blocking(move || api.settings_export(&[])),
    )
    .await;
    drop(guard);
    let out = done
        .expect("the export waited for the configuration lock")
        .unwrap()
        .unwrap();
    assert!(out.text.contains("tablet"));
}

/// REQ: API-014, API-002 (ADR-261, ADR-268) — what the stored upstreams, lists and forwarded
/// domains hold as credentials is never in the export, nor the marker the readers show.
#[tokio::test]
async fn api_014_export_never_holds_what_the_readers_hide() {
    let n = Node::standalone(config(OWN));
    n.store(
        "upstream",
        "corp",
        &json!({"name": "corp", "url": "https://dns.example/q?key=SECRET-KEY",
            "headers": {"Authorization": "Bearer SECRET-HEADER"},
            "proxy": "socks5://bob:SECRET-PROXY@10.0.0.1:1080"}),
    );
    n.store(
        "list",
        "ads",
        &json!({"name": "ads", "url": "https://u:SECRET-USER@lists.example/ads.txt?token=SECRET-TOKEN"}),
    );
    n.store(
        "forward",
        "corp.example",
        &json!({"servers": ["https://dns.corp.example/q?t=SECRET-FWD"]}),
    );
    let out = n.api.settings_export(&[]).unwrap();
    assert!(!out.text.contains("SECRET"), "{}", out.text);
    assert!(!out.text.contains("(hidden)"), "{}", out.text);
    assert!(out.text.contains("dns.example/q?key="), "{}", out.text);
    let file = settings_file::parse(&out.text).unwrap();
    assert_eq!(file.wayline_settings.values_removed.len(), 3);
}

/// REQ: API-014, FLT-006, CLU-006 (ADR-268, ADR-267) — `[[dnsmasq_leases]]` names a file on this
/// node's own disk and is node-local (never shared, never in the API): an export holds neither its
/// path, its name nor its switch, whatever kinds are asked for, and a node that has lease files
/// exports exactly what the same node without them does (the `created` line aside).
#[tokio::test]
async fn api_014_export_never_holds_a_dnsmasq_lease_path_or_name() {
    const LEASES: &str = "\n[[dnsmasq_leases]]\npath = \"/run/lease-files/lanleases.db\"\nname = \"lan-source\"\nidentify = true\n";
    let with = Node::standalone(config(&format!("{OWN}{LEASES}")));
    let without = Node::standalone(config(OWN));
    for n in [&with, &without] {
        n.store("client", "tablet", &device("tablet", &["id:tablet"]));
        n.store(
            "upstream",
            "up1",
            &json!({"name": "up1", "url": "udp://192.0.2.1:53"}),
        );
        n.store(
            "upstream_group",
            "pool",
            &json!({"name": "pool", "members": ["up1"]}),
        );
    }
    // The node under test really has the lease file configured: a text that never could have held
    // it proves nothing.
    assert_eq!(with.src.config.load().dnsmasq_leases.len(), 1);
    let kinds: Vec<String> = [
        "upstream",
        "upstream_group",
        "list",
        "schedule",
        "group",
        "client",
        "record",
        "forward",
        "rule",
        "anomaly_mute",
    ]
    .iter()
    .map(|k| (*k).to_owned())
    .collect();
    let a = with.api.settings_export(&kinds).unwrap().text;
    let b = without.api.settings_export(&kinds).unwrap().text;
    for needle in [
        "lease-files",
        "lanleases",
        "lan-source",
        "dnsmasq",
        "identify",
    ] {
        assert!(!a.contains(needle), "{needle} in {a}");
    }
    let body = |t: &str| {
        t.lines()
            .filter(|l| !l.starts_with("created = "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(body(&a), body(&b));
    assert!(a.contains("tablet") && a.contains("pool"), "{a}");
}
