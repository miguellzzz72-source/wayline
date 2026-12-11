// REQ: API-014, CLU-003, AGT-004 (ADR-268, ADR-243; GitHub issue #196) — reading a settings file
// back. The node is the real backend over a real state database with the real planners and a
// reload that runs the real `replication::effective`; the file's own types are `settings_file`'s
// tests. What this pins: every outcome an entry can have, that nothing is ever replaced or read from
// a path, that a preview stores nothing, that an apply is one change and one reload or none, and
// that a replica never imports.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::json;
use wayline_api::Backend as _;
use wayline_api::auth::{self, Auth};
use wayline_api::model::{SettingsImport, SettingsImportRequest};
use wayline_api::problem::{Code, Problem};
use wayline_config::Config;
use wayline_store::state::State;

use super::{ApiBackend, Sources, settings_import};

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
/// are `inherited`'s.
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
    /// How many reloads the node was asked for by an apply.
    reloads: Arc<AtomicU32>,
    dir: tempfile::TempDir,
}

impl Node {
    fn standalone(own: &str) -> Self {
        Self::new(config(own), None, true)
    }

    fn promoted(own: &str, inherited: &str) -> Self {
        Self::new(config(own), Some(&config(inherited)), true)
    }

    /// A node whose reload always fails (what a change that doesn't apply looks like).
    fn failing_reload(own: &str) -> Self {
        Self::new(config(own), None, false)
    }

    /// The primary of a cluster that is pinned to an earlier version: the pin is the one
    /// `rollout::surface::pinned_problem` reads from the cluster directory.
    fn pinned(own: &str) -> Self {
        Self::build(config(own), None, true, true)
    }

    /// Removes the pin (what `DELETE /api/v1/cluster/pin` does on the primary).
    fn unpin(&self) {
        let cdir = wayline_cluster::node::dir_of(self.dir.path());
        crate::rollout::State::default().save(&cdir).unwrap();
    }

    fn new(own: Config, inherited: Option<&Config>, reload_ok: bool) -> Self {
        Self::build(own, inherited, reload_ok, false)
    }

    fn build(mut own: Config, inherited: Option<&Config>, reload_ok: bool, pinned: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        own.node.data_dir = wayline_config::SafeString::new(dir.path().to_str().unwrap()).unwrap();
        if let Some(inherited) = inherited {
            promote(dir.path(), inherited);
        }
        let mut s = crate::http::tests::sources_in(dir.path());
        if pinned {
            use wayline_cluster::node::{Identity, Role};
            let mut id = Identity::init(
                dir.path(),
                "home",
                vec!["https://node.example.test:8443".into()],
                "home",
            )
            .unwrap();
            id.save_role(Role::Primary, 1).unwrap();
            s.cluster = Some(wayline_cluster::net::Cluster::new(id, "0.11.0"));
            crate::rollout::State {
                active: None,
                pinned: Some(wayline_cluster::sync::PinInfo {
                    to: (1, 1),
                    since_ms: 1_700_000_000_000,
                    by: "ops".to_owned(),
                    reason: "freeze before the upgrade".to_owned(),
                }),
            }
            .save(&wayline_cluster::node::dir_of(dir.path()))
            .unwrap();
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<tokio::sync::oneshot::Sender<bool>>(4);
        s.reload = tx;
        let state = Arc::new(State::open(&dir.path().join("state.db")).unwrap());
        let auth = Arc::new(Auth::new(state, auth::Settings::default()));
        let src = Arc::new(s);
        let _ = src.auth.set(Arc::clone(&auth));
        src.store_files(own);
        reload(&src);
        let reloads = Arc::new(AtomicU32::new(0));
        let (applier, count) = (Arc::clone(&src), Arc::clone(&reloads));
        tokio::spawn(async move {
            while let Some(done) = rx.recv().await {
                count.fetch_add(1, Ordering::SeqCst);
                if reload_ok {
                    reload(&applier);
                }
                let _ = done.send(reload_ok);
            }
        });
        Self {
            api: ApiBackend {
                src: Arc::clone(&src),
            },
            src,
            auth,
            reloads,
            dir,
        }
    }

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

    fn version(&self) -> u64 {
        self.auth.state().config_version().unwrap()
    }

    fn stored(&self, kind: &str) -> Vec<String> {
        self.auth
            .state()
            .managed(kind)
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect()
    }

    /// Every stored row, to compare before and after.
    fn rows(&self) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for kind in [
            "client",
            "record",
            "forward",
            "rule",
            "upstream",
            "upstream_group",
            "list",
            "group",
            "schedule",
            "anomaly_mute",
        ] {
            for m in self.auth.state().managed(kind).unwrap() {
                out.push((m.kind, m.name, m.body));
            }
        }
        out
    }

    async fn import(
        &self,
        text: &str,
        kinds: &[&str],
        apply: bool,
        expect: Option<u64>,
    ) -> Result<SettingsImport, Problem> {
        self.api
            .settings_import(SettingsImportRequest {
                text: text.to_owned(),
                kinds: kinds.iter().map(|k| (*k).to_owned()).collect(),
                apply,
                expect,
                by: "tester".to_owned(),
            })
            .await
    }

    async fn preview(&self, text: &str) -> SettingsImport {
        self.import(text, &[], false, None).await.unwrap()
    }

    /// An apply, as the route does it: the preview's version in hand.
    async fn apply(&self, text: &str, kinds: &[&str]) -> Result<SettingsImport, Problem> {
        let v = self.version();
        self.import(text, kinds, true, Some(v)).await
    }
}

/// A settings file: the header and `body`.
fn file(body: &str) -> String {
    format!(
        "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T00:00:00Z\"\nfrom = \"0.11.0\"\nkinds = []\n{body}"
    )
}

/// A settings file whose header also says which values were taken out.
fn file_with_removed(removed: &str, body: &str) -> String {
    format!(
        "[wayline_settings]\nformat = 1\ncreated = \"2026-12-10T00:00:00Z\"\nfrom = \"0.11.0\"\nkinds = []\n{removed}\n{body}"
    )
}

fn outcome<'a>(
    out: &'a SettingsImport,
    kind: &str,
    name: &str,
) -> &'a wayline_api::model::SettingsImportEntry {
    out.entries
        .iter()
        .find(|e| e.kind == kind && e.name == name)
        .unwrap_or_else(|| panic!("no {kind} {name} in {:#?}", out.entries))
}

const OWN: &str = r#"
[[client]]
name = "homeassistant"
match = ["192.168.0.5"]

[[list]]
name = "file-list"
url = "https://lists.example/file.txt"

[[group]]
name = "kids"
"#;

const INHERITED: &str = r#"
[[upstream]]
name = "cloudflare"
url = "udp://192.0.2.53:53"

[[upstream_group]]
name = "default"
members = ["cloudflare"]

[[record]]
name = "printer.lan"
type = "A"
value = "192.168.0.7"

[[route]]
match_suffix = ["corp.example"]
upstream_group = "default"
"#;

// ---- path-valued fields are never imported

/// A file with one entry that names a path: refused whatever the role of whoever asks; nothing is
/// stored by a preview or by an apply, and the apply says which entry stopped it.
async fn refused_for_a_path(entry: &str, kind: &str, name: &str, field: &str) {
    let n = Node::standalone(OWN);
    let text = file(entry);
    let before = n.rows();
    let out = n.preview(&text).await;
    let e = outcome(&out, kind, name);
    assert_eq!(e.outcome, "refused", "{e:?}");
    let why = e.reason.clone().unwrap_or_default();
    assert!(why.contains(field), "{why}");
    assert!(why.contains("path"), "{why}");
    // The importer's own reason, not the planner's: the check does not rest on the planner.
    assert!(why.contains("never imported"), "{why}");
    let stop = n.apply(&text, &[]).await.unwrap_err();
    assert_eq!(stop.code, Code::InvalidConfig, "{stop:?}");
    assert!(stop.detail.contains(name), "{}", stop.detail);
    assert_eq!(n.rows(), before, "nothing is stored");
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0, "and nothing reloads");
}

/// REQ: API-014 (ADR-268, owner) — a list's `path` is never imported.
#[tokio::test]
async fn api_014_import_refuses_a_lists_path() {
    refused_for_a_path(
        "[[list]]\nname = \"mine\"\npath = \"/etc/shadow\"\n",
        "list",
        "mine",
        "path",
    )
    .await;
}

/// REQ: API-014 (ADR-268, owner) — an upstream's `tls_ca` is never imported.
#[tokio::test]
async fn api_014_import_refuses_an_upstreams_tls_ca() {
    refused_for_a_path(
        "[[upstream]]\nname = \"corp\"\nurl = \"tls://dns.example\"\ntls_ca = \"/etc/ssl/ca.pem\"\n",
        "upstream",
        "corp",
        "tls_ca",
    )
    .await;
}

/// REQ: API-014 (ADR-268, owner) — an upstream's `tls_client_cert` is never imported.
#[tokio::test]
async fn api_014_import_refuses_an_upstreams_tls_client_cert() {
    refused_for_a_path(
        "[[upstream]]\nname = \"corp\"\nurl = \"tls://dns.example\"\ntls_client_cert = \"/etc/ssl/c.pem\"\n",
        "upstream",
        "corp",
        "tls_client_cert",
    )
    .await;
}

/// REQ: API-014 (ADR-268, owner) — an upstream's `tls_client_key` is never imported.
#[tokio::test]
async fn api_014_import_refuses_an_upstreams_tls_client_key() {
    refused_for_a_path(
        "[[upstream]]\nname = \"corp\"\nurl = \"tls://dns.example\"\ntls_client_key = \"/etc/ssl/k.pem\"\n",
        "upstream",
        "corp",
        "tls_client_key",
    )
    .await;
}

/// REQ: API-014 (ADR-268) — a list whose address is not http(s) (a `file:` address names a path)
/// is refused; a program or socket upstream and a forward with such a server are refused as the
/// export leaves them out (plugins are the config file's: ADR-180).
#[tokio::test]
async fn api_014_import_refuses_plugins_and_file_addresses() {
    let n = Node::standalone(OWN);
    let text = file(
        r#"
[[upstream]]
name = "tool"
url = "exec://resolver"

[[upstream]]
name = "sock"
url = "unix:///run/dns.sock"

[[upstream]]
name = "withargs"
url = "udp://192.0.2.1:53"
args = ["--x"]

[[list]]
name = "local"
url = "file:///etc/passwd"

[[forward]]
domain = "corp.example"
servers = ["exec://x"]
"#,
    );
    let out = n.preview(&text).await;
    // The importer's own reason, not the validator's or a planner's: each entry is refused by the
    // importer before any planner is asked (review of T47.2, finding 5), so the check does not rest
    // on a second line that may change.
    for (kind, name, reason) in [
        ("upstream", "tool", "a program or socket upstream"),
        ("upstream", "sock", "a program or socket upstream"),
        ("upstream", "withargs", "a program or socket upstream"),
        (
            "list",
            "local",
            "a list's `url` is an http:// or https:// address",
        ),
        ("forward", "corp.example", "a program or socket server"),
    ] {
        let e = outcome(&out, kind, name);
        assert_eq!(e.outcome, "refused", "{kind} {name}");
        let why = e.reason.clone().unwrap_or_default();
        assert!(why.contains(reason), "{kind} {name}: {why}");
    }
    assert_eq!(n.rows(), Vec::new());
}

/// REQ: API-014 (ADR-268, review of T47.2) — a schedule's `tz` is looked up by name in the time
/// zone database: a path (`../../../../dev/null`, `/etc/localtime`) is refused as the entry, and
/// nothing is stored; a name that is no zone is refused too. (The importer hands `tz` to the
/// schedule's planner as it is; this pins what the planner does with a path.)
#[tokio::test]
async fn api_014_import_a_schedules_zone_is_a_name_never_a_path() {
    let n = Node::standalone(OWN);
    for tz in [
        "../../../../dev/null",
        "/etc/localtime",
        "/dev/null",
        "Europe/../../etc/passwd",
        "Mars/Olympus_Mons",
    ] {
        let text = file(&format!(
            "[[schedule]]\nname = \"s\"\naction = \"block_all\"\ntz = \"{tz}\"\n\n[[schedule.window]]\ndays = [\"daily\"]\nstart = \"21:00\"\nend = \"07:00\"\n"
        ));
        let out = n.preview(&text).await;
        let e = outcome(&out, "schedule", "s");
        assert_eq!(e.outcome, "refused", "{tz}: {e:?}");
        assert!(
            e.reason.clone().unwrap_or_default().contains("zone"),
            "{tz}: {e:?}"
        );
        let stop = n.apply(&text, &[]).await.unwrap_err();
        assert_eq!(stop.code, Code::InvalidConfig, "{tz}: {stop:?}");
    }
    assert_eq!(n.rows(), Vec::new());
    assert_eq!(n.version(), 0);
}

// ---- conflicts: never replaced

/// REQ: API-014, API-002 (ADR-268, review condition 5) — a name a config file defines is a
/// conflict, whatever the file holds (the planner's override of a file's entry is never reached), a
/// stored entry that differs is a conflict, the same one is unchanged, and the entries around them
/// are added in the same apply.
#[tokio::test]
async fn api_014_import_never_replaces_an_entry_and_adds_the_rest() {
    let n = Node::standalone(OWN);
    n.store(
        "client",
        "tv",
        &json!({"name": "tv", "match": ["10.0.0.9"]}),
    );
    n.store(
        "client",
        "tablet",
        &json!({"name": "tablet", "match": ["10.0.0.10"]}),
    );
    let text = file(
        r#"
[[list]]
name = "file-list"
url = "https://elsewhere.example/other.txt"

[[group]]
name = "kids"

[[client]]
name = "tv"
match = ["10.0.0.9"]

[[client]]
name = "tablet"
match = ["10.0.0.99"]

[[client]]
name = "phone"
match = ["10.0.0.11"]
"#,
    );
    let out = n.preview(&text).await;
    let list = outcome(&out, "list", "file-list");
    assert_eq!(
        (list.outcome.as_str(), list.origin.as_deref()),
        ("conflict", Some("file"))
    );
    let group = outcome(&out, "group", "kids");
    assert_eq!(
        (group.outcome.as_str(), group.origin.as_deref()),
        ("conflict", Some("file"))
    );
    let same = outcome(&out, "client", "tv");
    assert_eq!(
        (same.outcome.as_str(), same.origin.as_deref()),
        ("unchanged", Some("stored"))
    );
    let differs = outcome(&out, "client", "tablet");
    assert_eq!(
        (differs.outcome.as_str(), differs.origin.as_deref()),
        ("conflict", Some("stored"))
    );
    assert_eq!(outcome(&out, "client", "phone").outcome, "add");
    assert_eq!(out.summary["add"], 1);
    assert_eq!(out.summary["conflict"], 3);
    assert_eq!(out.summary["unchanged"], 1);
    let before_tablet = n.auth.state().managed("client").unwrap();
    let done = n.apply(&text, &[]).await.unwrap();
    assert!(done.applied && !done.dry_run, "{done:?}");
    assert_eq!(n.stored("client"), ["phone", "tablet", "tv"]);
    assert_eq!(
        n.stored("list"),
        Vec::<String>::new(),
        "no override of a file's list"
    );
    assert_eq!(n.stored("group"), Vec::<String>::new());
    let after = n.auth.state().managed("client").unwrap();
    for old in &before_tablet {
        let now = after.iter().find(|m| m.name == old.name).unwrap();
        assert_eq!(now.body, old.body, "{} is not replaced", old.name);
    }
}

/// REQ: API-014, CLU-003 (ADR-268, ADR-243, review condition 5) — on a primary promoted from a
/// replica, a name the cluster version it builds on defines is a conflict of origin `inherited`
/// (the planner would store an override of it): nothing is stored for it.
#[tokio::test]
async fn api_014_import_a_record_named_like_an_inherited_one_is_a_conflict() {
    let n = Node::promoted(OWN, INHERITED);
    let text = file(
        r#"
[[record]]
name = "printer.lan"
type = "A"
value = "10.9.9.9"

[[forward]]
domain = "corp.example"
servers = ["10.0.0.53"]

[[upstream]]
name = "cloudflare"
url = "udp://198.51.100.1:53"

[[record]]
name = "nas.lan"
type = "A"
value = "10.0.0.8"
"#,
    );
    let out = n.preview(&text).await;
    for (kind, name) in [
        ("record", "printer.lan"),
        ("forward", "corp.example"),
        ("upstream", "cloudflare"),
    ] {
        let e = outcome(&out, kind, name);
        assert_eq!(
            (e.outcome.as_str(), e.origin.as_deref()),
            ("conflict", Some("inherited")),
            "{kind} {name}"
        );
    }
    assert_eq!(outcome(&out, "record", "nas.lan").outcome, "add");
    n.apply(&text, &[]).await.unwrap();
    assert_eq!(
        n.stored("record"),
        ["nas.lan"],
        "nothing stored for the inherited name"
    );
    assert_eq!(n.stored("forward"), Vec::<String>::new());
    assert_eq!(n.stored("upstream"), Vec::<String>::new());
}

/// REQ: API-014 (ADR-268, review condition 7) — an entry already stored is `unchanged` after
/// normalisation, compared with the credentials left out of both sides: the file never holds them,
/// and the stored upstream, list and forwarded domain still do.
#[tokio::test]
async fn api_014_import_unchanged_with_the_stored_credentials_restored() {
    let n = Node::standalone(OWN);
    n.store(
        "upstream",
        "corp",
        &json!({"name": "corp", "url": "https://user:SECRET@dns.example/q?key=SECRET2",
            "headers": {"Authorization": "Bearer SECRET3"}}),
    );
    n.store(
        "list",
        "ads",
        &json!({"name": "ads", "url": "https://u:SECRET@lists.example/ads.txt?token=SECRET2"}),
    );
    n.store(
        "forward",
        "Corp.Example.",
        &json!({"servers": ["https://dns.corp.example/q?t=SECRET4"]}),
    );
    n.store(
        "rule",
        "Block.Example",
        &json!({"id": "Block.Example", "action": "block", "domain": "block.example",
        "created_by": "somebody", "created": "2026-01-01T00:00:00Z"}),
    );
    n.store(
        "record",
        "nas.lan",
        &json!([{"type": "a", "value": "10.0.0.8", "ttl": 300}, {"type": "AAAA", "value": "fd00::8"}]),
    );
    // The export of this node is the file an install would carry over.
    let text = n.api.settings_export(&[]).unwrap().text;
    assert!(!text.contains("SECRET"), "{text}");
    let out = n.preview(&text).await;
    for e in &out.entries {
        assert_eq!(e.outcome, "unchanged", "{e:?}");
        assert_eq!(e.origin.as_deref(), Some("stored"), "{e:?}");
    }
    assert_eq!(out.entries.len(), 5, "{:#?}", out.entries);
    // Nothing to add: an apply stores and reloads nothing.
    let done = n.apply(&text, &[]).await.unwrap();
    assert!(!done.applied, "{done:?}");
    assert_eq!(n.version(), 5);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
}

/// A file of the three kinds that carry a credential in an address or a header (an upstream, a list
/// and a forwarded domain), the same entries as the stored ones of `node_with_credentials` but for
/// the credentials, which are the arguments: an empty one leaves its part out, as the export does.
fn with_credentials(
    up_user: &str,
    up_key: &str,
    up_header: &str,
    list_user: &str,
    list_token: &str,
    fwd_token: &str,
    up_weight: u32,
) -> String {
    let at = |u: &str| {
        if u.is_empty() {
            String::new()
        } else {
            format!("{u}@")
        }
    };
    file(&format!(
        "[[upstream]]\nname = \"corp\"\nurl = \"https://{}dns.example/q?key={up_key}\"\nweight = {up_weight}\n[upstream.headers]\nAuthorization = \"{up_header}\"\n\n[[list]]\nname = \"ads\"\nurl = \"https://{}lists.example/ads.txt?token={list_token}\"\n\n[[forward]]\ndomain = \"Corp.Example.\"\nservers = [\"https://dns.corp.example/q?t={fwd_token}\"]\n",
        at(up_user),
        at(list_user),
    ))
}

/// Where a credential can be in a file of the three kinds, as (the upstream's user part, its query
/// value, its header value, the list's user part, its query value, the forwarded domain's query
/// value). The stored entries of [`node_with_credentials`] hold the first row; each of the others is
/// wrong in the place its name says, and the last has credentials the stored entries have not.
#[rustfmt::skip]
const CREDENTIAL_ROWS: [(&str, [&str; 6]); 10] = [
    ("every credential right",                ["user:SECRET",  "SECRET2", "Bearer SECRET3", "u:SECRET", "SECRET2", "SECRET4"]),
    ("every credential wrong",                ["x:WRONG",      "WRONG",   "Bearer WRONG",   "x:WRONG",  "WRONG",   "WRONG"]),
    ("only the upstream's user part wrong",   ["user:WRONG",   "SECRET2", "Bearer SECRET3", "u:SECRET", "SECRET2", "SECRET4"]),
    ("only the upstream's user NAME wrong",   ["other:SECRET", "SECRET2", "Bearer SECRET3", "u:SECRET", "SECRET2", "SECRET4"]),
    ("only the upstream's query value wrong", ["user:SECRET",  "WRONG",   "Bearer SECRET3", "u:SECRET", "SECRET2", "SECRET4"]),
    ("only the header value wrong",           ["user:SECRET",  "SECRET2", "Bearer WRONG",   "u:SECRET", "SECRET2", "SECRET4"]),
    ("only the list's user part wrong",       ["user:SECRET",  "SECRET2", "Bearer SECRET3", "u:WRONG",  "SECRET2", "SECRET4"]),
    ("only the list's query value wrong",     ["user:SECRET",  "SECRET2", "Bearer SECRET3", "u:SECRET", "WRONG",   "SECRET4"]),
    ("only the forward's query value wrong",  ["user:SECRET",  "SECRET2", "Bearer SECRET3", "u:SECRET", "SECRET2", "WRONG"]),
    ("a credential the stored entry has not", ["a:b",          "k",       "Bearer K",       "c:d",      "k",       "k"]),
];

/// A file with no credential at all, as the export writes it.
const NO_CREDENTIALS: [&str; 6] = [""; 6];

/// A node that stores an upstream, a list and a forwarded domain with the credentials of the first
/// row of [`CREDENTIAL_ROWS`].
fn node_with_credentials() -> Node {
    let n = Node::standalone(OWN);
    n.store(
        "upstream",
        "corp",
        &json!({"name": "corp", "url": "https://user:SECRET@dns.example/q?key=SECRET2",
            "weight": 1, "headers": {"Authorization": "Bearer SECRET3"}}),
    );
    n.store(
        "list",
        "ads",
        &json!({"name": "ads", "url": "https://u:SECRET@lists.example/ads.txt?token=SECRET2"}),
    );
    n.store(
        "forward",
        "Corp.Example.",
        &json!({"servers": ["https://dns.corp.example/q?t=SECRET4"]}),
    );
    n
}

/// The entries of a preview of the file of [`with_credentials`] with `c` (a row of
/// [`CREDENTIAL_ROWS`]) and `weight`.
async fn credential_entries(
    n: &Node,
    c: &[&str; 6],
    weight: u32,
) -> Vec<wayline_api::model::SettingsImportEntry> {
    let text = with_credentials(c[0], c[1], c[2], c[3], c[4], c[5], weight);
    n.preview(&text).await.entries
}

/// REQ: API-014, API-002 (ADR-261, ADR-268; review of T47.2, finding 1) — a preview never tells a
/// caller whether a guessed credential is the stored one: the stored credentials are hidden from
/// every caller (ADR-261), and an answer that says `unchanged` for the right one and `conflict` for
/// a wrong one would be an oracle for them. A credential in the file (the user part of an address,
/// a query value, a header value, in an upstream, a list and a forwarded domain) is not compared:
/// the right guess, a wrong one in each place, and none at all give the same outcome and the same
/// text, for entries that are the stored ones.
#[tokio::test]
async fn api_014_import_a_credential_in_the_file_never_changes_the_outcome() {
    let n = node_with_credentials();
    // The same as stored: all three are unchanged, whatever the credentials in the file say.
    let first = credential_entries(&n, &CREDENTIAL_ROWS[0].1, 1).await;
    assert_eq!(first.len(), 3, "{first:#?}");
    for e in &first {
        assert_eq!(e.outcome, "unchanged", "{e:?}");
        assert_eq!(e.origin.as_deref(), Some("stored"), "{e:?}");
        assert!(e.reason.is_none(), "{e:?}");
    }
    for (what, c) in &CREDENTIAL_ROWS {
        assert_eq!(
            credential_entries(&n, c, 1).await,
            first,
            "{what}: the answer, text and all, is the one of the right credentials"
        );
    }
    // A file that holds no credential (as the export writes it) reads as the same entries; it has
    // nothing to say about a credential, so the entries carry no such note.
    let none = credential_entries(&n, &NO_CREDENTIALS, 1).await;
    assert_eq!(none.len(), 3);
    for (e, f) in none.iter().zip(&first) {
        assert_eq!(
            (&e.kind, &e.name, &e.outcome, &e.origin, &e.reason),
            (&f.kind, &f.name, &f.outcome, &f.origin, &f.reason)
        );
        assert!(e.warnings.is_empty(), "{e:?}");
    }
    // The note says that a credential in the file is not compared and never changes an entry that
    // is stored here; it depends on the file only, so it is the same for the right and a wrong one.
    for e in &first {
        assert!(
            e.warnings
                .iter()
                .any(|w| w.contains("credential") && w.contains("not imported")),
            "{e:?}"
        );
    }
}

/// REQ: API-014, API-002 (ADR-261, ADR-268; review of T47.2, finding 1) — an entry that differs in
/// something that is no credential (the weight) is a `conflict` with the same text for the right
/// credentials, a wrong one in each place and none, and applying such a file stores nothing: the
/// stored credentials are as they were.
#[tokio::test]
async fn api_014_import_a_real_difference_reads_the_same_whatever_the_credentials() {
    let n = node_with_credentials();
    let differs = credential_entries(&n, &CREDENTIAL_ROWS[0].1, 7).await;
    let up = differs.iter().find(|e| e.kind == "upstream").unwrap();
    assert_eq!(up.outcome, "conflict", "{up:?}");
    assert_eq!(up.origin.as_deref(), Some("stored"), "{up:?}");
    for (what, c) in &CREDENTIAL_ROWS {
        assert_eq!(credential_entries(&n, c, 7).await, differs, "{what}");
    }
    let differs_none = credential_entries(&n, &NO_CREDENTIALS, 7).await;
    let up_none = differs_none.iter().find(|e| e.kind == "upstream").unwrap();
    assert_eq!(
        (&up_none.outcome, &up_none.reason),
        (&up.outcome, &up.reason)
    );
    // Applying it stores nothing: the stored credentials are as they were.
    let before = n.rows();
    let wrong = &CREDENTIAL_ROWS[1].1;
    let text = with_credentials(
        wrong[0], wrong[1], wrong[2], wrong[3], wrong[4], wrong[5], 1,
    );
    let done = n.apply(&text, &[]).await.unwrap();
    assert!(!done.applied, "{done:?}");
    assert_eq!(n.rows(), before);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
}

/// REQ: API-014 (ADR-268) — a name already stored and a credential in the file: the credential is
/// not imported over it, and a NEW name with a credential in the file is created with it (an import
/// takes what the file holds; the export never wrote one, so only a person who typed it back has one).
#[tokio::test]
async fn api_014_import_a_credential_for_a_new_name_is_taken_and_for_a_stored_one_is_not() {
    let n = Node::standalone(OWN);
    n.store(
        "list",
        "ads",
        &json!({"name": "ads", "url": "https://u:SECRET@lists.example/ads.txt"}),
    );
    let text = file(
        "[[list]]\nname = \"ads\"\nurl = \"https://u:OTHER@lists.example/ads.txt\"\n\n[[list]]\nname = \"fresh\"\nurl = \"https://v:TYPED@lists.example/fresh.txt\"\n",
    );
    let out = n.preview(&text).await;
    assert_eq!(outcome(&out, "list", "ads").outcome, "unchanged");
    assert_eq!(outcome(&out, "list", "fresh").outcome, "add");
    n.apply(&text, &[]).await.unwrap();
    let rows = n.auth.state().managed("list").unwrap();
    let ads = rows.iter().find(|m| m.name == "ads").unwrap();
    assert!(
        ads.body.contains("SECRET") && !ads.body.contains("OTHER"),
        "{}",
        ads.body
    );
    let fresh = rows.iter().find(|m| m.name == "fresh").unwrap();
    assert!(fresh.body.contains("TYPED"), "{}", fresh.body);
}

/// REQ: API-014 (ADR-268; review of T47.2, finding 1) — an address in which a credential cannot be
/// told from the rest (a host that ends in a colon) is compared with nothing: the same text in the
/// file as stored is a `conflict`, never `unchanged`, and says what any other difference says, so
/// no outcome can depend on what such an address holds.
#[tokio::test]
async fn api_014_import_an_address_that_cannot_be_read_is_never_the_same() {
    let n = Node::standalone(OWN);
    n.store(
        "upstream",
        "odd",
        &json!({"name": "odd", "url": "https://dns.example:/q?k=SECRET"}),
    );
    n.store(
        "upstream",
        "plain",
        &json!({"name": "plain", "url": "https://dns.example/q", "weight": 1}),
    );
    let text = file(
        "[[upstream]]\nname = \"odd\"\nurl = \"https://dns.example:/q?k=SECRET\"\n\n[[upstream]]\nname = \"plain\"\nurl = \"https://dns.example/q\"\nweight = 2\n",
    );
    let out = n.preview(&text).await;
    let odd = outcome(&out, "upstream", "odd");
    let plain = outcome(&out, "upstream", "plain");
    assert_eq!(odd.outcome, "conflict", "{odd:?}");
    assert_eq!(plain.outcome, "conflict", "{plain:?}");
    assert_eq!(odd.reason, plain.reason);
    assert_eq!(odd.origin, plain.origin);
}

/// REQ: API-014 (ADR-268, review condition 7) — the same name twice is refused after the
/// normalisation the planners apply (case, a trailing dot): the whole file, before anything is read.
#[tokio::test]
async fn api_014_import_refuses_a_name_twice_after_normalisation() {
    let n = Node::standalone(OWN);
    for text in [
        file(
            "[[rule]]\nid = \"Block.Example.\"\naction = \"block\"\ndomain = \"a.example\"\n\n[[rule]]\nid = \"block.example\"\naction = \"block\"\ndomain = \"b.example\"\n",
        ),
        file(
            "[[forward]]\ndomain = \"Corp.Example\"\nservers = [\"10.0.0.1\"]\n\n[[forward]]\ndomain = \"corp.example.\"\nservers = [\"10.0.0.2\"]\n",
        ),
        file(
            "[[client]]\nname = \"TV\"\nmatch = [\"10.0.0.1\"]\n\n[[client]]\nname = \"tv\"\nmatch = [\"10.0.0.2\"]\n",
        ),
    ] {
        let e = n.import(&text, &[], false, None).await.unwrap_err();
        assert_eq!(e.code, Code::InvalidConfig, "{e:?}");
        assert!(e.detail.contains("twice"), "{}", e.detail);
    }
}

// ---- values the file cannot carry

/// REQ: API-014 (ADR-268, review condition 7, owner) — an entry the header says a value was taken
/// out of is `needs_value` and is not created, until the value is put back in the field; a
/// credential typed into the field makes it an ordinary entry. The stored row keeps what was typed.
#[tokio::test]
async fn api_014_import_an_entry_that_lost_a_value_is_not_created() {
    let n = Node::standalone(OWN);
    let removed = "[[wayline_settings.values_removed]]\nkind = \"upstream\"\nname = \"corp\"\nfields = [\"url\", \"headers.Authorization\"]\n";
    let body = |url: &str, header: &str| {
        format!(
            "[[upstream]]\nname = \"corp\"\nurl = \"{url}\"\n[upstream.headers]\nAuthorization = \"{header}\"\n"
        )
    };
    // Nothing put back.
    let text = file_with_removed(removed, &body("https://dns.example/q", ""));
    let out = n.preview(&text).await;
    let e = outcome(&out, "upstream", "corp");
    assert_eq!(e.outcome, "needs_value", "{e:?}");
    assert_eq!(e.fields, ["url", "headers.Authorization"]);
    let done = n.apply(&text, &[]).await.unwrap();
    assert!(!done.applied);
    assert_eq!(n.stored("upstream"), Vec::<String>::new());
    // Only the header put back: the url still holds none.
    let text = file_with_removed(removed, &body("https://dns.example/q", "Bearer TYPED"));
    let e = outcome(&n.preview(&text).await, "upstream", "corp").clone();
    assert_eq!(
        (e.outcome.as_str(), e.fields.clone()),
        ("needs_value", vec!["url".to_owned()])
    );
    // Both put back: it is created, with what was typed.
    let text = file_with_removed(
        removed,
        &body("https://u:TYPED@dns.example/q", "Bearer TYPED"),
    );
    let out = n.preview(&text).await;
    assert_eq!(outcome(&out, "upstream", "corp").outcome, "add");
    n.apply(&text, &[]).await.unwrap();
    let row = n.auth.state().managed("upstream").unwrap().remove(0);
    assert!(row.body.contains("TYPED"), "{}", row.body);
    // And a field the header never listed is not looked at: a file that names no removal is plain.
    let n2 = Node::standalone(OWN);
    let text = file(&body("https://dns.example/q", ""));
    assert_eq!(
        outcome(&n2.preview(&text).await, "upstream", "corp").outcome,
        "add"
    );
}

/// REQ: API-014 (ADR-268, review condition 7) — an `expires` written as a bare TOML datetime is read
/// as the time it says; one without an offset is not an RFC 3339 time and the entry is refused; an
/// expired one is left out, never refused (condition 12); a rule that names who made it is refused.
#[tokio::test]
async fn api_014_import_expiries_datetimes_and_who_made_a_rule() {
    let n = Node::standalone(OWN);
    let text = file(
        r#"
[[rule]]
id = "bare.example"
action = "block"
domain = "bare.example"
expires = 2099-01-01T00:00:00Z

[[rule]]
id = "local.example"
action = "block"
domain = "local.example"
expires = 2099-01-01T00:00:00

[[rule]]
id = "old.example"
action = "allow"
domain = "old.example"
expires = "2001-01-01T00:00:00Z"

[[rule]]
id = "made.example"
action = "allow"
domain = "made.example"
created_by = "mallory"

[[anomaly_mute]]
name = "oldmute"
kinds = ["rate_spike"]
expires = "2001-01-01T00:00:00Z"
"#,
    );
    let out = n
        .import(&text, &["rule", "anomaly_mute"], false, None)
        .await
        .unwrap();
    assert_eq!(outcome(&out, "rule", "bare.example").outcome, "add");
    assert_eq!(outcome(&out, "rule", "local.example").outcome, "refused");
    assert_eq!(outcome(&out, "rule", "old.example").outcome, "left_out");
    assert_eq!(outcome(&out, "rule", "made.example").outcome, "refused");
    assert_eq!(outcome(&out, "anomaly_mute", "oldmute").outcome, "left_out");
    // The expired ones do not stop an apply; the refused ones do.
    let stop = n.apply(&text, &["rule", "anomaly_mute"]).await.unwrap_err();
    assert!(
        stop.detail.contains("local.example") && stop.detail.contains("made.example"),
        "{}",
        stop.detail
    );
    assert!(!stop.detail.contains("old.example"), "{}", stop.detail);
    // With only the good ones, the bare datetime is stored as the time it was.
    let good = file(
        "[[rule]]\nid = \"bare.example\"\naction = \"block\"\ndomain = \"bare.example\"\nexpires = 2099-01-01T00:00:00Z\n\n[[rule]]\nid = \"old.example\"\naction = \"allow\"\ndomain = \"old.example\"\nexpires = \"2001-01-01T00:00:00Z\"\n",
    );
    n.apply(&good, &[]).await.unwrap();
    assert_eq!(n.stored("rule"), ["bare.example"]);
    let row = n.auth.state().managed("rule").unwrap().remove(0);
    assert!(row.body.contains("2099-01-01T00:00:00"), "{}", row.body);
    assert!(
        row.body.contains("tester"),
        "the rule is made by whoever imported it: {}",
        row.body
    );
}

// ---- one change, in order, or none

const WHOLE: &str = r#"
[[upstream]]
name = "up1"
url = "udp://192.0.2.1:53"

[[upstream_group]]
name = "ug1"
members = ["up1"]

[[list]]
name = "l1"
url = "https://lists.example/l1.txt"

[[schedule]]
name = "s1"
action = "block_all"
lists = ["l1"]

[[schedule.window]]
days = ["daily"]
start = "21:00"
end = "07:00"

[[group]]
name = "g1"
lists = ["l1"]
schedules = ["s1"]

[[client]]
name = "c1"
match = ["10.1.1.1"]
groups = ["g1"]

[[record]]
name = "r.lan"
type = "A"
value = "10.1.1.2"

[[record]]
name = "r.lan"
type = "AAAA"
value = "fd00::2"

[[forward]]
domain = "fwd.example"
servers = ["10.1.1.53"]

[[rule]]
id = "ru1"
action = "block"
domain = "ads.example"
groups = ["g1"]

[[anomaly_mute]]
name = "m1"
kinds = ["rate_spike"]
groups = ["g1"]
"#;

/// REQ: API-014 (ADR-268, review condition 9) — an apply stores every new entry of the file in ONE
/// change (one version bump) and reloads ONCE; the kinds come in the order they depend on each other
/// (the preview lists them so); a preview before it stored nothing.
#[tokio::test]
async fn api_014_import_applies_everything_in_one_change_and_one_reload_in_order() {
    let n = Node::standalone(OWN);
    let text = file(WHOLE);
    let out = n
        .import(
            &text,
            &[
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
            ],
            false,
            None,
        )
        .await
        .unwrap();
    assert!(out.dry_run && !out.applied);
    assert_eq!(n.rows(), Vec::new(), "a preview stores nothing");
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
    let order: Vec<&str> = out.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        order,
        [
            "upstream",
            "upstream_group",
            "list",
            "schedule",
            "group",
            "client",
            "record",
            "forward",
            "rule",
            "anomaly_mute"
        ]
    );
    assert!(
        out.entries.iter().all(|e| e.outcome == "add"),
        "{:#?}",
        out.entries
    );
    assert_eq!(out.summary["add"], 10);
    assert!(out.impact.contains("backup"), "{}", out.impact);
    assert!(out.impact.contains("undone"), "{}", out.impact);
    let done = n
        .import(
            &text,
            &[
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
            ],
            true,
            Some(0),
        )
        .await
        .unwrap();
    assert!(done.applied && !done.dry_run && !done.saved, "{done:?}");
    assert_eq!(done.config_version, 1, "one version bump for ten entries");
    assert_eq!(n.version(), 1);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 1, "one reload");
    assert_eq!(n.stored("record"), ["r.lan"]);
    let rec = n.auth.state().managed("record").unwrap().remove(0);
    assert!(
        rec.body.contains("AAAA") && rec.body.contains("10.1.1.2"),
        "{}",
        rec.body
    );
    // The reload applied it.
    let running = n.src.config.load();
    assert!(running.group.iter().any(|g| g.name.as_str() == "g1"));
    assert!(running.client.iter().any(|c| c.name.as_str() == "c1"));
    // A second import of the same file is all `unchanged`, and stores nothing.
    let again = n.preview(&text).await;
    assert!(
        again.entries.iter().all(|e| e.outcome == "unchanged"),
        "{:#?}",
        again.entries
    );
}

/// REQ: API-014 (ADR-268) — an entry that cannot be imported stops the whole apply: the good
/// entries around it are not stored, the version does not move and nothing reloads. A reference to
/// a name that exists nowhere is such an entry, and the preview says why.
#[tokio::test]
async fn api_014_import_one_failing_entry_stores_nothing() {
    let n = Node::standalone(OWN);
    let text = file(
        r#"
[[group]]
name = "good"

[[group]]
name = "bad"
lists = ["a-list-nobody-has"]

[[client]]
name = "fine"
match = ["10.1.1.1"]
"#,
    );
    let out = n.preview(&text).await;
    assert_eq!(outcome(&out, "group", "good").outcome, "add");
    let bad = outcome(&out, "group", "bad");
    assert_eq!(bad.outcome, "refused");
    assert!(
        bad.reason
            .clone()
            .unwrap_or_default()
            .contains("a-list-nobody-has"),
        "{bad:?}"
    );
    let stop = n.apply(&text, &[]).await.unwrap_err();
    assert_eq!(stop.code, Code::InvalidConfig);
    assert_eq!(n.rows(), Vec::new());
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
}

/// REQ: API-014 (ADR-268, ADR open item) — an entry that refers to something only a config file
/// defines stays an `add`, with a warning that names the reference; one that refers to something
/// that exists nowhere is refused (above).
#[tokio::test]
async fn api_014_import_a_reference_to_what_a_file_defines_is_a_warning() {
    let n = Node::standalone(OWN);
    let text = file(
        "[[client]]\nname = \"phone\"\nmatch = [\"10.1.1.1\"]\ngroups = [\"kids\"]\n\n[[group]]\nname = \"mine\"\nlists = [\"file-list\"]\n",
    );
    let out = n.preview(&text).await;
    let client = outcome(&out, "client", "phone");
    assert_eq!(client.outcome, "add", "{client:?}");
    assert!(
        client
            .warnings
            .iter()
            .any(|w| w.contains("kids") && w.contains("config file")),
        "{client:?}"
    );
    let group = outcome(&out, "group", "mine");
    assert_eq!(group.outcome, "add");
    assert!(
        group.warnings.iter().any(|w| w.contains("file-list")),
        "{group:?}"
    );
}

/// REQ: API-014 (ADR-268) — an apply needs the version the preview was made at: a change made since
/// stores nothing (a stale `If-Match` is a `version_conflict`).
#[tokio::test]
async fn api_014_import_a_change_since_the_preview_stores_nothing() {
    let n = Node::standalone(OWN);
    let text = file("[[group]]\nname = \"g\"\n");
    let seen = n.preview(&text).await.config_version;
    n.store(
        "client",
        "tv",
        &json!({"name": "tv", "match": ["10.0.0.9"]}),
    );
    let e = n.import(&text, &[], true, Some(seen)).await.unwrap_err();
    assert_eq!(e.code, Code::VersionConflict, "{e:?}");
    assert_eq!(n.stored("group"), Vec::<String>::new());
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
}

/// REQ: API-014 (ADR-268, review condition 9) — a reload that fails after the change was stored
/// leaves the rows saved: the answer says `saved`, not `applied`, and names them.
#[tokio::test]
async fn api_014_import_a_failed_reload_after_the_store_says_saved() {
    let n = Node::failing_reload(OWN);
    let text =
        file("[[group]]\nname = \"g\"\n\n[[client]]\nname = \"c\"\nmatch = [\"10.1.1.1\"]\n");
    let out = n.apply(&text, &[]).await.unwrap();
    assert!(out.saved && !out.applied, "{out:?}");
    assert_eq!(out.config_version, 1);
    assert_eq!(out.entries.iter().filter(|e| e.outcome == "add").count(), 2);
    assert_eq!(n.stored("group"), ["g"]);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 1);
}

// ---- who may import, and where

/// REQ: API-014, CLU-003 (ADR-268, review condition 2) — a replica answers with the existing
/// refusal that names the primary, for a preview and for an apply, and stores nothing; the same node
/// imports once it is the primary again. A cluster whose configuration comes from Git refuses too.
#[tokio::test]
async fn api_014_import_on_a_replica_is_refused_in_both_modes() {
    let n = Node::promoted(OWN, INHERITED);
    n.save_role(wayline_cluster::node::Role::Replica, 3);
    reload(&n.src);
    let text = file("[[group]]\nname = \"g\"\n");
    for apply in [false, true] {
        let e = n.import(&text, &[], apply, Some(0)).await.unwrap_err();
        assert_eq!(e.code, Code::Conflict, "{e:?}");
        assert!(e.detail.contains("replica"), "{}", e.detail);
        assert!(e.hint.clone().unwrap_or_default().contains("primary"));
    }
    assert_eq!(n.rows(), Vec::new());
    n.save_role(wayline_cluster::node::Role::Primary, 4);
    reload(&n.src);
    n.apply(&text, &[]).await.unwrap();
    assert_eq!(n.stored("group"), ["g"]);
}

/// REQ: API-014, CLU-013 (ADR-268, review of T47.2, finding 4) — the apply goes through the same two
/// checks a configuration write does: the replica refusal, and the pin of a pinned cluster. A preview
/// is allowed on a pinned cluster (it changes nothing); an apply is refused with the pin's own
/// answer (`409 cluster_pinned`, with the version and the reason), stores nothing and reloads
/// nothing; the same node imports once the pin is removed. Tested on a real pinned primary, not on
/// the text of the code.
#[tokio::test]
async fn api_014_import_on_a_pinned_cluster_refuses_an_apply_and_allows_a_preview() {
    let n = Node::pinned(OWN);
    let text = file("[[group]]\nname = \"g\"\n");
    // The refusal itself: none for a preview, the pin's for an apply.
    assert!(n.api.import_refusal(false).is_none());
    let pin = n.api.import_refusal(true).expect("an apply is refused");
    assert_eq!(pin.code, Code::ClusterPinned, "{pin:?}");
    // Through the whole call.
    let out = n.import(&text, &[], false, None).await.unwrap();
    assert!(out.dry_run && out.summary["add"] == 1, "{out:?}");
    let e = n.import(&text, &[], true, Some(0)).await.unwrap_err();
    assert_eq!(e.code, Code::ClusterPinned, "{e:?}");
    assert!(
        e.detail.contains("pinned") && e.detail.contains("freeze before the upgrade"),
        "{}",
        e.detail
    );
    assert_eq!(n.rows(), Vec::new());
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
    // Unpinned, the same call imports.
    n.unpin();
    assert!(n.api.import_refusal(true).is_none());
    let done = n.import(&text, &[], true, Some(0)).await.unwrap();
    assert!(done.applied, "{done:?}");
    assert_eq!(n.stored("group"), ["g"]);
}

/// REQ: API-014, CLU-003 (ADR-268, review of T47.2, finding 4) — both refusals come from one
/// function the preview and the apply share: a replica refuses both modes with the hint that names
/// the primary, a pinned primary refuses only an apply (the test above), and a standalone node
/// refuses neither.
#[tokio::test]
async fn api_014_import_refusal_is_one_function_for_a_preview_and_an_apply() {
    let standalone = Node::standalone(OWN);
    assert!(standalone.api.import_refusal(false).is_none());
    assert!(standalone.api.import_refusal(true).is_none());
    let replica = Node::promoted(OWN, INHERITED);
    replica.save_role(wayline_cluster::node::Role::Replica, 3);
    reload(&replica.src);
    for apply in [false, true] {
        let p = replica
            .api
            .import_refusal(apply)
            .expect("a replica refuses both modes");
        assert_eq!(p.code, Code::Conflict, "{p:?}");
        assert!(p.detail.contains("replica"), "{}", p.detail);
        assert!(p.hint.clone().unwrap_or_default().contains("primary"));
    }
}

// ---- bounds

/// REQ: API-014 (ADR-268, review condition 6) — a file of more than 500 entries is refused with a
/// word to split it; checking takes at most the budget, checked between entries.
#[tokio::test]
async fn api_014_import_is_bounded_in_entries_and_time() {
    use std::fmt::Write as _;
    let n = Node::standalone(OWN);
    let mut many = String::new();
    for i in 0..=settings_import::MAX_ENTRIES {
        let _ = write!(many, "[[group]]\nname = \"g{i}\"\n");
    }
    let e = n.import(&file(&many), &[], false, None).await.unwrap_err();
    assert_eq!(e.code, Code::InvalidConfig, "{e:?}");
    assert!(
        e.detail.contains("501") && e.hint.clone().unwrap_or_default().contains("Split"),
        "{e:?}"
    );
    // The budget: none left, so the first entry is over it.
    let req = SettingsImportRequest {
        text: file("[[group]]\nname = \"g\"\n"),
        kinds: Vec::new(),
        apply: false,
        expect: None,
        by: "tester".into(),
    };
    let e = settings_import::run(Arc::clone(&n.src), req, 1_800_000_000, Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable, "{e:?}");
    assert!(e.hint.unwrap_or_default().contains("Split"));
    assert_eq!(n.rows(), Vec::new());
}

/// REQ: API-014 (ADR-268, review condition 6) — the planning is not under the configuration lock: a
/// preview answers while a change holds it, and an apply waits for it only to store and reload.
#[tokio::test]
async fn api_014_import_plans_outside_the_configuration_lock() {
    let n = Node::standalone(OWN);
    let text = file("[[group]]\nname = \"g\"\n");
    let guard = n.src.config_writes.lock().await;
    let out = tokio::time::timeout(Duration::from_secs(30), n.import(&text, &[], false, None))
        .await
        .expect("the preview waited for the configuration lock")
        .unwrap();
    assert_eq!(out.summary["add"], 1);
    // An apply waits for the lock to store: it has planned already.
    let mut apply = Box::pin(n.import(&text, &[], true, Some(0)));
    let waited = tokio::time::timeout(Duration::from_millis(300), &mut apply).await;
    assert!(waited.is_err(), "the apply took the lock held by a change");
    drop(guard);
    let done = tokio::time::timeout(Duration::from_secs(30), apply)
        .await
        .unwrap()
        .unwrap();
    assert!(done.applied);
}

/// REQ: API-014 (ADR-268) — kinds not asked for are not read (mutes are not by default), and are
/// counted; asking for an unknown or later kind is refused.
#[tokio::test]
async fn api_014_import_reads_the_kinds_asked_for_and_mutes_only_when_named() {
    let n = Node::standalone(OWN);
    let text = file(
        "[[group]]\nname = \"g\"\n\n[[anomaly_mute]]\nname = \"m\"\nkinds = [\"rate_spike\"]\n\n[[client]]\nname = \"c\"\nmatch = [\"10.1.1.1\"]\n",
    );
    let out = n.preview(&text).await;
    assert_eq!(out.entries.len(), 2, "{:#?}", out.entries);
    assert_eq!(out.summary["not_selected"], 1);
    assert!(!out.kinds.contains(&"anomaly_mute".to_owned()));
    let out = n
        .import(&text, &["anomaly_mute"], false, None)
        .await
        .unwrap();
    assert_eq!(out.entries.len(), 1);
    assert_eq!(out.entries[0].kind, "anomaly_mute");
    assert_eq!(out.summary["not_selected"], 2);
    for bad in ["router", "alert_rule", "nope"] {
        let e = n.import(&text, &[bad], false, None).await.unwrap_err();
        assert_eq!(e.code, Code::InvalidParameter, "{bad}: {e:?}");
    }
}

// ---- the file itself

/// REQ: API-014 (ADR-268) — a newer format is refused whole, with a word to upgrade; so is a file
/// that is not a settings file; nothing hostile reaches the answer as it is.
#[tokio::test]
async fn api_014_import_refuses_a_newer_format_and_a_stranger() {
    let n = Node::standalone(OWN);
    let newer = "[wayline_settings]\nformat = 2\ncreated = \"x\"\nfrom = \"9\"\nkinds = []\n[[group]]\nname = \"g\"\nfuture = true\n";
    let e = n.import(newer, &[], false, None).await.unwrap_err();
    assert_eq!(e.code, Code::InvalidParameter);
    assert!(
        e.detail.contains("newer") && e.detail.contains("upgrade"),
        "{}",
        e.detail
    );
    let e = n
        .import("[[group]]\nname = \"g\"\n", &[], false, None)
        .await
        .unwrap_err();
    assert!(e.detail.contains("[wayline_settings]"), "{}", e.detail);
    // A body that is not TOML, with control characters and a text-direction override in it.
    let e = n
        .import("\u{1b}[2J \u{202e} = =\nname", &[], false, None)
        .await
        .unwrap_err();
    assert!(
        !e.detail.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{:?}",
        e.detail
    );
    let big = format!("# {}\n", "x".repeat(crate::settings_file::MAX_BYTES));
    let e = n.import(&big, &[], false, None).await.unwrap_err();
    assert!(e.detail.contains("at most"), "{}", e.detail);
}

/// REQ: API-014 (ADR-268) — names and reasons in an answer carry no control character or
/// text-direction control, and are cut when long.
#[tokio::test]
async fn api_014_import_answers_cannot_drive_a_terminal() {
    let n = Node::standalone(OWN);
    let name = format!("tv\u{202e}evil\u{2066}{}", "n".repeat(400));
    let text = file(&format!(
        "[[client]]\nname = \"{name}\"\nmatch = [\"10.1.1.1\"]\n\n[[client]]\nname = \"dup\"\nmatch = [\"10.1.1.1\"]\n"
    ));
    let out = n.preview(&text).await;
    for e in &out.entries {
        let all = format!(
            "{} {} {}",
            e.name,
            e.reason.clone().unwrap_or_default(),
            e.warnings.join(" ")
        );
        assert!(
            !all.chars().any(|c| c.is_control()
                || ('\u{2066}'..='\u{2069}').contains(&c)
                || c == '\u{202e}'),
            "{all:?}"
        );
        assert!(e.name.chars().count() <= 161, "{}", e.name.len());
    }
    assert!(
        out.entries[0].name.starts_with("tv?evil?"),
        "{}",
        out.entries[0].name
    );
    // And the second device, which takes the first's match key, is the one refused.
    assert_eq!(out.entries[1].outcome, "refused", "{:#?}", out.entries[1]);
}

/// REQ: API-014 (ADR-268, review condition 6) — hostile text: very deep nesting and a very large
/// number of tables are refused or read in bounded time and memory, on a thread with the stack the
/// runtime's blocking threads have (toml 1.2.x's own limit is what keeps it from overflowing).
#[test]
fn api_014_import_hostile_text_is_refused_not_crashed() {
    let run = |text: String| {
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || crate::settings_file::parse(&text).map(|f| f.group.len()))
            .unwrap()
            .join()
            .expect("the parse did not crash")
    };
    let header = "[wayline_settings]\nformat = 1\ncreated = \"x\"\nfrom = \"x\"\nkinds = []\n";
    // Deep arrays and inline tables in a value.
    let deep = format!(
        "{header}[[group]]\nname = {}0{}\n",
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    assert!(run(deep).is_err());
    let deep = format!(
        "{header}[[group]]\nname = {}0{}\n",
        "{a=".repeat(50_000),
        "}".repeat(50_000)
    );
    assert!(run(deep).is_err());
    // A dotted table name nested without end.
    let dotted = format!("{header}[{}]\n", vec!["a"; 100_000].join("."));
    assert!(run(dotted).is_err());
    // As many tables as 2 MiB hold: read (they are valid), bounded by the file size, and the
    // importer's own cap then refuses them.
    let mut many = String::from(header);
    while many.len() < (2 << 20) - 64 {
        many.push_str("[[group]]\nname = \"g\"\n");
    }
    let n = run(many).unwrap();
    assert!(n > super::settings_import::MAX_ENTRIES);
}

/// REQ: API-014 (ADR-268, owner) — nothing here ever reads a path: no field of the planners'
/// input is a path the file chose (the four path-valued fields are refused above), and the
/// importer asks the planners as no administrator, so the list guard of `path` is a second line.
#[test]
fn api_014_import_never_asks_as_an_administrator() {
    let src = include_str!("settings_import.rs");
    assert!(src.contains("by_admin: false"));
    assert!(!src.contains("by_admin: true"));
}

// ---- every field of what the import reads is placed

/// Every field of the typed entries the import reads (the config's own types, reused as they are, and
/// the file's `RecordEntry` and `ForwardEntry`), as `Type.field`, by the serialised name: from the
/// JSON Schema of the configuration for the config's types, and from a value with every optional
/// field set for the file's own. The types reached from the importable ones through a field are
/// included (a schedule's windows, a group's rewrites, an upstream's recursive settings).
fn importable_fields() -> std::collections::BTreeSet<String> {
    use serde_json::Value;
    use std::collections::BTreeSet;
    fn props(v: &Value, f: &mut impl FnMut(&str)) {
        if let Some(p) = v.get("properties").and_then(Value::as_object) {
            for k in p.keys() {
                f(k);
            }
        }
        for key in ["oneOf", "anyOf", "allOf"] {
            if let Some(branches) = v.get(key).and_then(Value::as_array) {
                for b in branches {
                    props(b, f);
                }
            }
        }
    }
    fn refs(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                for (k, x) in o {
                    match (k.as_str(), x.as_str()) {
                        ("$ref", Some(r)) => {
                            if let Some(name) = r.strip_prefix("#/$defs/") {
                                out.push(name.to_owned());
                            }
                        }
                        _ => refs(x, out),
                    }
                }
            }
            Value::Array(a) => {
                for x in a {
                    refs(x, out);
                }
            }
            _ => {}
        }
    }
    let schema = serde_json::to_value(wayline_config::json_schema()).unwrap();
    let defs = schema.get("$defs").expect("the schema has definitions");
    let mut todo: Vec<String> = [
        "Upstream",
        "UpstreamGroup",
        "FilterList",
        "ScheduleConfig",
        "GroupConfig",
        "ClientConfig",
        "RuleConfig",
        "AnomalyMuteConfig",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let (mut seen, mut out) = (BTreeSet::new(), BTreeSet::new());
    while let Some(name) = todo.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let def = defs
            .get(&name)
            .unwrap_or_else(|| panic!("no {name} in the schema"));
        props(def, &mut |f| {
            out.insert(format!("{name}.{f}"));
        });
        refs(def, &mut todo);
    }
    let safe = |s: &str| wayline_config::SafeString::new(s).unwrap();
    let record = crate::settings_file::RecordEntry {
        name: safe("a.lan"),
        rtype: safe("A"),
        value: safe("10.0.0.1"),
        ttl: Some(60),
    };
    let forward = crate::settings_file::ForwardEntry {
        domain: safe("corp.example"),
        servers: vec![safe("10.0.0.53")],
        stub: true,
    };
    for (name, v) in [
        ("RecordEntry", serde_json::to_value(&record).unwrap()),
        ("ForwardEntry", serde_json::to_value(&forward).unwrap()),
    ] {
        for k in v.as_object().expect("an object").keys() {
            out.insert(format!("{name}.{k}"));
        }
    }
    out
}

/// The fields of what the import reads that hold a path, or a text a path can be made of, and the
/// test that pins how each is kept from being read: refused by the importer, or looked up as a name.
const PATH_VALUED: &[(&str, &str)] = &[
    // An address that may be `exec://` (a program) or `unix://` (a socket), and the program's
    // arguments: defined in a config file only (ADR-180).
    (
        "Upstream.url",
        "api_014_import_refuses_plugins_and_file_addresses",
    ),
    (
        "Upstream.args",
        "api_014_import_refuses_plugins_and_file_addresses",
    ),
    // Files on this machine.
    (
        "Upstream.tls_ca",
        "api_014_import_refuses_an_upstreams_tls_ca",
    ),
    (
        "Upstream.tls_client_cert",
        "api_014_import_refuses_an_upstreams_tls_client_cert",
    ),
    (
        "Upstream.tls_client_key",
        "api_014_import_refuses_an_upstreams_tls_client_key",
    ),
    ("FilterList.path", "api_014_import_refuses_a_lists_path"),
    // An address that must be http:// or https:// (a `file:` address names a path).
    (
        "FilterList.url",
        "api_014_import_refuses_plugins_and_file_addresses",
    ),
    // Servers of a forwarded domain: `exec://` and `unix://` as above.
    (
        "ForwardEntry.servers",
        "api_014_import_refuses_plugins_and_file_addresses",
    ),
    // A time zone name, looked up in a database of files by name: a path is not one.
    (
        "ScheduleConfig.tz",
        "api_014_import_a_schedules_zone_is_a_name_never_a_path",
    ),
];

/// The rest: names, numbers, switches, references to other entries, addresses of hosts and networks,
/// domains, free text. Placing a field here says "no part of it names a file, a program or a socket
/// on this machine", for the person who adds it to answer.
const NOT_PATH_VALUED: &[&str] = &[
    "Upstream.name",
    "Upstream.tls_server_name",
    "Upstream.bootstrap",
    "Upstream.weight",
    "Upstream.timeout_ms",
    "Upstream.http_version",
    "Upstream.doh_method",
    "Upstream.headers",
    "Upstream.pool_size",
    "Upstream.idle_timeout_ms",
    "Upstream.spki_pins",
    "Upstream.tls_insecure_skip_verify",
    "Upstream.proxy",
    "Upstream.relay",
    "Upstream.ecs",
    "Upstream.loop_tag",
    "Upstream.labels",
    "Upstream.recursive",
    "Upstream.node_only",
    "RecursiveConfig.qname_minimization",
    "RecursiveConfig.case_randomization",
    "RecursiveConfig.ipv6",
    "RecursiveConfig.stub_zone",
    "RecursiveConfig.stub_servers",
    "UpstreamGroup.name",
    "UpstreamGroup.members",
    // Names of upstreams (UPS-013, ADR-264), validated like `members`: a group is not an upstream and
    // a path is not an upstream's name.
    "UpstreamGroup.backup",
    "UpstreamGroup.strategy",
    "UpstreamGroup.parallel_fanout",
    "UpstreamGroup.node_only",
    "FilterList.name",
    "FilterList.rules",
    "FilterList.kind",
    "FilterList.match",
    "FilterList.enabled",
    "FilterList.mode",
    "FilterList.refresh_secs",
    "FilterList.max_bytes",
    "FilterList.stale_after_days",
    "ScheduleConfig.name",
    "ScheduleConfig.action",
    "ScheduleConfig.lists",
    "ScheduleConfig.services",
    "ScheduleConfig.window",
    "ScheduleWindow.days",
    "ScheduleWindow.start",
    "ScheduleWindow.end",
    "GroupConfig.name",
    "GroupConfig.lists",
    "GroupConfig.priority",
    "GroupConfig.block_mode",
    "GroupConfig.block_ips",
    "GroupConfig.block_ttl",
    "GroupConfig.ede",
    "GroupConfig.ede_text",
    "GroupConfig.networks",
    "GroupConfig.nodes",
    "GroupConfig.color",
    "GroupConfig.blocked_services",
    "GroupConfig.schedules",
    "GroupConfig.safe_search",
    "GroupConfig.youtube_restrict",
    "GroupConfig.rebinding_protection",
    "GroupConfig.rebinding_allow",
    "GroupConfig.block_answer_ips",
    "GroupConfig.rewrite",
    "GroupConfig.dns64",
    "GroupConfig.dns64_prefix",
    "GroupConfig.dns64_exclude",
    "GroupConfig.filter_aaaa",
    "GroupConfig.upstreams",
    "GroupConfig.device_classes",
    "RewriteConfig.domain",
    "RewriteConfig.answer",
    "ClientConfig.name",
    "ClientConfig.match",
    "ClientConfig.groups",
    "ClientConfig.kind",
    "RuleConfig.id",
    "RuleConfig.action",
    "RuleConfig.domain",
    "RuleConfig.devices",
    "RuleConfig.groups",
    "RuleConfig.expires",
    "RuleConfig.note",
    "RuleConfig.created_by",
    "RuleConfig.created",
    "AnomalyMuteConfig.name",
    "AnomalyMuteConfig.devices",
    "AnomalyMuteConfig.groups",
    "AnomalyMuteConfig.kinds",
    "AnomalyMuteConfig.expires",
    "AnomalyMuteConfig.note",
    "RecordEntry.name",
    "RecordEntry.type",
    "RecordEntry.value",
    "RecordEntry.ttl",
    "ForwardEntry.domain",
    "ForwardEntry.stub",
];

/// REQ: API-014 (ADR-268; review of T47.2, finding 3) — the import reads the config's own types as
/// they are, so a field added to one of them is imported by default. This test names every field of
/// every type the import reads, split into the fields that hold a path (or a text a path can be made
/// of), each with the test that pins how it is kept from being read, and the fields that do not:
/// a field that is in neither list fails it until someone places it, and so does an entry for a
/// field that is gone, a field in both lists, and a path-valued field whose test does not exist.
#[test]
fn api_014_every_field_of_an_importable_type_is_placed_as_a_path_or_not() {
    use std::collections::BTreeSet;
    let found = importable_fields();
    let paths: BTreeSet<String> = PATH_VALUED.iter().map(|(f, _)| (*f).to_owned()).collect();
    let others: BTreeSet<String> = NOT_PATH_VALUED.iter().map(|f| (*f).to_owned()).collect();
    assert_eq!(
        PATH_VALUED.len(),
        paths.len(),
        "a path-valued field is listed once"
    );
    assert_eq!(
        NOT_PATH_VALUED.len(),
        others.len(),
        "a field is listed once"
    );
    let both: Vec<_> = paths.intersection(&others).collect();
    assert!(both.is_empty(), "in both lists: {both:?}");
    let placed: BTreeSet<String> = paths.union(&others).cloned().collect();
    let unplaced: Vec<_> = found.difference(&placed).collect();
    let stale: Vec<_> = placed.difference(&found).collect();
    assert!(
        unplaced.is_empty() && stale.is_empty(),
        "these fields of an importable type are in neither PATH_VALUED nor NOT_PATH_VALUED: decide \
         whether each can hold a path (or a program or a socket on this machine); if it can, the \
         importer must refuse it (and a test must pin that) before it is placed: {unplaced:?}; \
         these are placed but no type has the field any more: {stale:?}"
    );
    let tests = include_str!("api_backend_settings_import_tests.rs");
    for (field, test) in PATH_VALUED {
        assert!(
            tests.contains(&format!("fn {test}(")),
            "{field} names the test `{test}`, which does not exist"
        );
    }
}

// ---- Git

/// REQ: API-014 (ADR-268, review condition 8) — on a node whose configuration comes from Git
/// (`config_source = "gitops"`) an apply answers with what to add to Git to keep what was imported:
/// the concatenation of what each added entry would give by itself, one block per entry, with no
/// credential in it; a preview, and a node that is not under Git, answer without it. The import is
/// not refused there: it changes only the stored rows, as any change does.
#[tokio::test]
async fn api_014_import_on_a_git_node_answers_with_what_to_keep_in_git() {
    let mut c = config(OWN);
    c.cluster.config_source = wayline_config::SafeString::from("gitops");
    let n = Node::new(c, None, true);
    let text = file(
        "[[group]]\nname = \"guests\"\n\n[[client]]\nname = \"tv\"\nmatch = [\"10.9.9.9\"]\ngroups = [\"guests\"]\n\n[[forward]]\ndomain = \"git.example\"\nservers = [\"10.9.9.53\"]\n",
    );
    let out = n.preview(&text).await;
    assert!(
        out.keep_in_git.is_none(),
        "a preview says nothing of Git yet"
    );
    let out = n.apply(&text, &[]).await.unwrap();
    assert!(out.applied, "{out:#?}");
    let git = out
        .keep_in_git
        .clone()
        .expect("a Git node is told what to add");
    for needle in ["guests", "tv", "10.9.9.9", "git.example", "10.9.9.53"] {
        assert!(git.contains(needle), "{needle} in {git}");
    }
    // One block per added entry: the three entries, not more.
    assert_eq!(git.matches("[[client]]").count(), 1, "{git}");
    assert_eq!(git.matches("[[group]]").count(), 1, "{git}");

    // Not under Git: no such text.
    let plain = Node::standalone(OWN);
    let out = plain.apply(&text, &[]).await.unwrap();
    assert!(out.applied && out.keep_in_git.is_none(), "{out:#?}");
}

// ---- backup members of an upstream group (UPS-013, ADR-264) meet the import

/// Two upstreams a file can bring (and `up3`, for a list of two backups).
const UP123: &str = r#"
[[upstream]]
name = "up1"
url = "udp://192.0.2.1:53"

[[upstream]]
name = "up2"
url = "udp://192.0.2.2:53"

[[upstream]]
name = "up3"
url = "udp://192.0.2.3:53"
"#;

/// A node's own config file that defines the three upstreams of [`UP123`] and one group with a backup.
fn own_with_upstreams() -> String {
    format!(
        "{OWN}{UP123}\n[[upstream_group]]\nname = \"filepool\"\nmembers = [\"up1\"]\nbackup = [\"up2\"]\n"
    )
}

/// The group's `backup` names, as the running configuration holds them.
fn running_backup(n: &Node, group: &str) -> Vec<String> {
    n.src
        .config
        .load()
        .upstream_group
        .iter()
        .find(|g| g.name.as_str() == group)
        .map(|g| g.backup.iter().map(ToString::to_string).collect())
        .unwrap_or_default()
}

/// REQ: API-014, UPS-013 (ADR-268, ADR-264) — a group's `backup` list travels: the export writes it
/// (in its order), a clean node adds the group with the list intact (stored, and in the running
/// configuration after the reload), and a second preview of the same file calls every entry
/// unchanged, so the list is part of what "the same entry" means.
#[tokio::test]
async fn api_014_a_group_with_backup_members_round_trips_through_an_export() {
    let from = Node::standalone(OWN);
    for (name, addr) in [
        ("up1", "192.0.2.1"),
        ("up2", "192.0.2.2"),
        ("up3", "192.0.2.3"),
    ] {
        from.store(
            "upstream",
            name,
            &json!({"name": name, "url": format!("udp://{addr}:53")}),
        );
    }
    // Not in name order: the order is the order the backups are asked in.
    from.store(
        "upstream_group",
        "pool",
        &json!({"name": "pool", "members": ["up1"], "backup": ["up3", "up2"]}),
    );
    let exported = from.api.settings_export(&[]).unwrap().text;
    assert!(
        exported.lines().any(|l| l.starts_with("backup = ")),
        "the export writes the key: {exported}"
    );
    let parsed = crate::settings_file::parse(&exported).unwrap();
    let group = parsed
        .upstream_group
        .iter()
        .find(|g| g.name.as_str() == "pool")
        .expect("the group is exported");
    assert_eq!(
        group
            .backup
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["up3", "up2"]
    );

    // An empty store, as a clean install has: everything is new.
    let to = Node::standalone(OWN);
    let out = to.preview(&exported).await;
    assert!(
        out.entries.iter().all(|e| e.outcome == "add"),
        "{:#?}",
        out.entries
    );
    assert_eq!(outcome(&out, "upstream_group", "pool").outcome, "add");
    assert_eq!(to.rows(), Vec::new(), "a preview stores nothing");
    let done = to.apply(&exported, &[]).await.unwrap();
    assert!(done.applied, "{done:?}");
    assert_eq!(to.stored("upstream_group"), ["pool"]);
    let row = to.auth.state().managed("upstream_group").unwrap().remove(0);
    let body: serde_json::Value = serde_json::from_str(&row.body).unwrap();
    assert_eq!(body["backup"], json!(["up3", "up2"]), "{}", row.body);
    assert_eq!(running_backup(&to, "pool"), ["up3", "up2"]);
    let again = to.preview(&exported).await;
    assert!(
        again.entries.iter().all(|e| e.outcome == "unchanged"),
        "{:#?}",
        again.entries
    );
}

/// REQ: API-014, UPS-013 (ADR-268, ADR-264) — a backup that names an upstream this node does not
/// have is refused with the planner's reason (the validator's, with the position in the list), and
/// an apply stores nothing; the same group listed before the upstreams in the file is found, because
/// upstreams are planned before groups; asked for without the upstreams, the group is refused.
#[tokio::test]
async fn api_014_import_a_backup_naming_an_upstream_that_is_not_here_is_refused() {
    let n = Node::standalone(OWN);
    let before = n.rows();
    let text = file(&format!(
        "{UP123}\n[[upstream_group]]\nname = \"pool\"\nmembers = [\"up1\"]\nbackup = [\"up2\", \"ghost\"]\n"
    ));
    let out = n.preview(&text).await;
    assert_eq!(outcome(&out, "upstream", "up1").outcome, "add");
    let pool = outcome(&out, "upstream_group", "pool");
    assert_eq!(pool.outcome, "refused", "{pool:?}");
    let why = pool.reason.clone().unwrap_or_default();
    assert!(
        why.contains("backup[1]") && why.contains("unknown upstream `ghost`"),
        "{why}"
    );
    let stop = n.apply(&text, &[]).await.unwrap_err();
    assert_eq!(stop.code, Code::InvalidConfig, "{stop:?}");
    assert!(stop.detail.contains("pool"), "{}", stop.detail);
    assert_eq!(n.rows(), before, "nothing is stored");
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);

    // The group before the upstreams it names: the order of the file does not matter.
    let text = file(&format!(
        "[[upstream_group]]\nname = \"pool\"\nmembers = [\"up1\"]\nbackup = [\"up2\", \"up3\"]\n{UP123}"
    ));
    let out = n.preview(&text).await;
    assert!(
        out.entries.iter().all(|e| e.outcome == "add"),
        "{:#?}",
        out.entries
    );
    let order: Vec<&str> = out.entries.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        order,
        ["upstream", "upstream", "upstream", "upstream_group"]
    );
    // Only the group asked for: the upstreams it names do not exist here (a kind that was not
    // selected counts as missing), and its backups are named as missing as its members are.
    let out = n
        .import(&text, &["upstream_group"], false, None)
        .await
        .unwrap();
    let pool = outcome(&out, "upstream_group", "pool");
    assert_eq!(pool.outcome, "refused", "{pool:?}");
    let why = pool.reason.clone().unwrap_or_default();
    assert!(
        why.contains("members[0]") && why.contains("backup[0]") && why.contains("backup[1]"),
        "{why}"
    );
    assert_eq!(n.rows(), before);
}

/// REQ: API-014, UPS-013 (ADR-268, ADR-264) — a group a config file defines is a `conflict` of
/// origin `file` whatever its `backup` says, even when the file's text is the same as the config
/// file's; a stored group of the same name and the same `backup` is `unchanged`, and one that
/// differs only in its `backup` (a different list, none, or the same names in another order) is a
/// `conflict`. An import never replaces any of them.
#[tokio::test]
async fn api_014_import_a_groups_backup_is_part_of_whether_it_is_the_same_entry() {
    let n = Node::standalone(&own_with_upstreams());
    n.store(
        "upstream_group",
        "same",
        &json!({"name": "same", "members": ["up1"], "backup": ["up2", "up3"]}),
    );
    n.store(
        "upstream_group",
        "shorter",
        &json!({"name": "shorter", "members": ["up1"], "backup": ["up2"]}),
    );
    n.store(
        "upstream_group",
        "ordered",
        &json!({"name": "ordered", "members": ["up1"], "backup": ["up2", "up3"]}),
    );
    n.store(
        "upstream_group",
        "plain",
        &json!({"name": "plain", "members": ["up1"], "backup": ["up2"]}),
    );
    let text = file(
        r#"
[[upstream_group]]
name = "filepool"
members = ["up1"]
backup = ["up2"]

[[upstream_group]]
name = "same"
members = ["up1"]
backup = ["up2", "up3"]

[[upstream_group]]
name = "shorter"
members = ["up1"]
backup = ["up2", "up3"]

[[upstream_group]]
name = "ordered"
members = ["up1"]
backup = ["up3", "up2"]

[[upstream_group]]
name = "plain"
members = ["up1"]
"#,
    );
    let out = n.preview(&text).await;
    let got = |name: &str| {
        let e = outcome(&out, "upstream_group", name);
        (e.outcome.clone(), e.origin.clone().unwrap_or_default())
    };
    let want = |o: &str, from: &str| (o.to_owned(), from.to_owned());
    assert_eq!(got("filepool"), want("conflict", "file"), "{out:#?}");
    assert_eq!(got("same"), want("unchanged", "stored"));
    assert_eq!(got("shorter"), want("conflict", "stored"));
    assert_eq!(got("ordered"), want("conflict", "stored"));
    assert_eq!(got("plain"), want("conflict", "stored"));
    let before = n.rows();
    let done = n.apply(&text, &[]).await.unwrap();
    assert!(!done.applied, "nothing to add: {done:?}");
    assert_eq!(n.rows(), before, "nothing is replaced");
    assert_eq!(running_backup(&n, "ordered"), ["up2", "up3"]);
    assert_eq!(running_backup(&n, "filepool"), ["up2"]);
}

/// REQ: API-014, UPS-013 (ADR-268, ADR-264) — the rules of the validator that look at a group's
/// `backup` are the import's too, with its words: a backup that is a member of the same group, one
/// listed twice, the group's own name (a group is not an upstream) and an upstream that sends clients'
/// subnets (`ecs = "client"`) are each refused, and an apply stores nothing.
#[tokio::test]
async fn api_014_import_a_backup_the_validator_refuses_is_refused_the_same_way() {
    let n = Node::standalone(OWN);
    let text = file(&format!(
        r#"{UP123}
[[upstream]]
name = "subnets"
url = "udp://192.0.2.9:53"
ecs = "client"

[[upstream_group]]
name = "as_member"
members = ["up1", "up2"]
backup = ["up2"]

[[upstream_group]]
name = "twice"
members = ["up1"]
backup = ["up2", "up2"]

[[upstream_group]]
name = "itself"
members = ["up1"]
backup = ["itself"]

[[upstream_group]]
name = "client_subnets"
members = ["up1"]
backup = ["subnets"]
"#
    ));
    let before = n.rows();
    let out = n.preview(&text).await;
    for (group, words) in [
        ("as_member", "already a member of this group"),
        ("twice", "listed twice"),
        ("itself", "unknown upstream `itself`"),
        ("client_subnets", "can't be a backup"),
    ] {
        let e = outcome(&out, "upstream_group", group);
        assert_eq!(e.outcome, "refused", "{group}: {e:?}");
        let why = e.reason.clone().unwrap_or_default();
        assert!(
            why.contains("backup[") && why.contains(words),
            "{group}: {why}"
        );
    }
    assert_eq!(out.summary["refused"], 4, "{:#?}", out.summary);
    assert_eq!(outcome(&out, "upstream", "subnets").outcome, "add");
    let stop = n.apply(&text, &[]).await.unwrap_err();
    assert_eq!(stop.code, Code::InvalidConfig, "{stop:?}");
    assert_eq!(n.rows(), before, "nothing is stored");
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
}

/// REQ: API-014, UPS-013 (ADR-268, ADR-264) — a `backup` name that only a config file on this node
/// defines is a reference like a member's: the group stays an `add`, with a warning that names the
/// field and the upstream and says it relies on the file.
#[tokio::test]
async fn api_014_import_a_backup_that_only_a_config_file_defines_is_a_warning() {
    let n = Node::standalone(&own_with_upstreams());
    let text =
        file("[[upstream_group]]\nname = \"mine\"\nmembers = [\"up1\"]\nbackup = [\"up2\"]\n");
    let out = n.preview(&text).await;
    let group = outcome(&out, "upstream_group", "mine");
    assert_eq!(group.outcome, "add", "{group:?}");
    assert!(
        group
            .warnings
            .iter()
            .any(|w| w.contains("backup") && w.contains("up2") && w.contains("config file")),
        "{group:?}"
    );
    // The member is told the same way, as before: both fields are named.
    assert!(
        group
            .warnings
            .iter()
            .any(|w| w.contains("members") && w.contains("up1")),
        "{group:?}"
    );
    // A backup the file defines itself is not a reliance on a config file.
    let text = file(
        "[[upstream]]\nname = \"fresh\"\nurl = \"udp://192.0.2.77:53\"\n\n[[upstream_group]]\nname = \"mine\"\nmembers = [\"up1\"]\nbackup = [\"fresh\"]\n",
    );
    let out = n.preview(&text).await;
    let group = outcome(&out, "upstream_group", "mine");
    assert_eq!(group.outcome, "add", "{group:?}");
    assert!(
        group.warnings.iter().all(|w| !w.contains("fresh")),
        "{group:?}"
    );
}

// ---- `[[dnsmasq_leases]]` (FLT-006, ADR-267) is node-local: it is no part of a settings file

/// REQ: API-014, FLT-006, CLU-006 (ADR-268, ADR-267) — a settings file is not a place for a lease
/// file: a table `[[dnsmasq_leases]]` is an unknown table and the whole file is refused, in a preview
/// and in an apply, for every selection of kinds, and nothing is stored; and an import into a node
/// that has lease files configured leaves them as they are.
#[tokio::test]
async fn api_014_import_refuses_a_dnsmasq_leases_table_as_an_unknown_table() {
    let leases = "[[dnsmasq_leases]]\npath = \"/var/lib/misc/dnsmasq.leases\"\nname = \"lan\"\nidentify = true\n";
    let n = Node::standalone(&format!("{OWN}\n{leases}"));
    let before = n.rows();
    let text = file(&format!("[[group]]\nname = \"g\"\n\n{leases}"));
    for (kinds, apply) in [
        (Vec::<&str>::new(), false),
        (vec!["group"], false),
        (vec!["group"], true),
        (Vec::new(), true),
    ] {
        let e = n.import(&text, &kinds, apply, Some(0)).await.unwrap_err();
        assert!(
            e.detail.contains("dnsmasq_leases") && e.detail.contains("unknown"),
            "{kinds:?} {apply}: {}",
            e.detail
        );
    }
    assert_eq!(n.rows(), before, "nothing is stored");
    assert_eq!(n.version(), 0);
    assert_eq!(n.reloads.load(Ordering::SeqCst), 0);
    // The same file without the table imports, and the node keeps its lease files.
    let clean = file("[[group]]\nname = \"g\"\n");
    let done = n.apply(&clean, &[]).await.unwrap();
    assert!(done.applied, "{done:?}");
    let running = n.src.config.load();
    assert_eq!(running.dnsmasq_leases.len(), 1);
    assert_eq!(
        running.dnsmasq_leases[0].path.as_str(),
        "/var/lib/misc/dnsmasq.leases"
    );
    assert!(running.dnsmasq_leases[0].identify);
}

/// How long a preview of `text` takes: the least of three, with its answer.
async fn preview_time(n: &Node, text: &str, kinds: &[&str]) -> (Duration, SettingsImport) {
    let mut least: Option<(Duration, SettingsImport)> = None;
    for _ in 0..3 {
        let started = std::time::Instant::now();
        let out = n.import(text, kinds, false, None).await.unwrap();
        let took = started.elapsed();
        if least.as_ref().is_none_or(|(t, _)| took < *t) {
            least = Some((took, out));
        }
    }
    least.unwrap()
}

/// Eight times the file takes about eight times as long, not sixty-four.
fn about_in_proportion(what: &str, small: Duration, large: Duration) {
    let ratio = large.as_secs_f64() / small.as_secs_f64().max(1e-4);
    assert!(
        ratio < 24.0,
        "{what}: {small:?}, eight times as much: {large:?} ({ratio:.1} times)"
    );
}

/// REQ: API-014 (ADR-269) — looking for the values the header says were taken out costs in proportion
/// to the file: each address and each header of an entry is looked at once, however often the header
/// lists it.
#[tokio::test]
async fn api_014_the_cost_of_listed_values_grows_with_the_file() {
    use std::fmt::Write as _;
    let n = Node::standalone(OWN);
    let upstream = |size: usize| {
        let fields = vec!["\"url\""; size / 8].join(",");
        let removed = format!(
            "[[wayline_settings.values_removed]]\nkind = \"upstream\"\nname = \"corp\"\nfields = [{fields}]\n"
        );
        file_with_removed(
            &removed,
            &format!(
                "[[upstream]]\nname = \"corp\"\nurl = \"https://dns.example/{}\"\n",
                "p".repeat(size)
            ),
        )
    };
    let headers = |size: usize| {
        let (mut fields, mut table) = (Vec::new(), String::new());
        for i in 0..size / 16 {
            fields.push(format!("\"headers.absent{i}\""));
            let _ = writeln!(table, "h{i} = \"v\"");
        }
        let removed = format!(
            "[[wayline_settings.values_removed]]\nkind = \"upstream\"\nname = \"corp\"\nfields = [{}]\n",
            fields.join(",")
        );
        file_with_removed(
            &removed,
            &format!(
                "[[upstream]]\nname = \"corp\"\nurl = \"https://dns.example/q\"\n[upstream.headers]\n{table}"
            ),
        )
    };
    let (small, _) = preview_time(&n, &upstream(15_000), &[]).await;
    let (large, out) = preview_time(&n, &upstream(120_000), &[]).await;
    let e = outcome(&out, "upstream", "corp");
    assert_eq!(
        (e.outcome.as_str(), e.fields.len()),
        ("needs_value", 15_000)
    );
    about_in_proportion("one address listed many times", small, large);
    let (small, _) = preview_time(&n, &headers(40_000), &[]).await;
    let (large, out) = preview_time(&n, &headers(320_000), &[]).await;
    let e = outcome(&out, "upstream", "corp");
    assert_eq!(
        (e.outcome.as_str(), e.fields.len()),
        ("needs_value", 20_000)
    );
    about_in_proportion("many headers, each listed", small, large);
}

/// REQ: API-014 (ADR-269) — saying which of an entry's references only a config file defines costs in
/// proportion to the file, however many entries the file has.
#[tokio::test]
async fn api_014_the_cost_of_reference_notes_grows_with_the_file() {
    use std::fmt::Write as _;
    let n = Node::standalone(OWN);
    let text = |count: usize| {
        let refs = vec!["\"file-list\""; count].join(",");
        let mut body = format!("[[group]]\nname = \"mine\"\nlists = [{refs}]\n");
        for i in 0..count {
            let _ = write!(
                body,
                "[[list]]\nname = \"l{i}\"\nurl = \"https://lists.example/{i}\"\n"
            );
        }
        file(&body)
    };
    let (small, _) = preview_time(&n, &text(1_000), &["group"]).await;
    let (large, out) = preview_time(&n, &text(8_000), &["group"]).await;
    let e = outcome(&out, "group", "mine");
    assert_eq!(e.outcome, "add", "{:?}", e.reason);
    assert_eq!(e.warnings.len(), 8_000);
    about_in_proportion("a group's references beside many lists", small, large);
}
