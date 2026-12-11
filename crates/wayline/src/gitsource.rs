//! Git as the cluster's config source (REQ: CLU-003, OPS-005; T5.12, ADR-049).
//!
//! On the primary, when `[cluster.git]` is set, this polls the repository (or reacts to the
//! webhook) and keeps `<data_dir>/cluster/git-shared.toml`: the shared settings at the last
//! commit that passed every check. The primary's effective configuration uses that file, and
//! replication publishes it to every node, with the commit as provenance.
//!
//! A commit is used only if:
//! - it descends from the one in use (unless `allow_rewind`);
//! - it's signed by an allowed key (with `require_signed`);
//! - its file loads and validates merged with this node's own settings.
//!
//! Otherwise the cluster stays on the last good commit, and the refusal shows on the Cluster
//! page, in the event log and metrics, and as an alert. With the repository unreachable,
//! nothing changes: every node keeps serving (CLU-004).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wayline_cluster::net::Cluster;
use wayline_config::{Config, GitSourceConfig, Loader};
use tokio::sync::{Notify, watch};
use tracing::{info, warn};

const STATUS: &str = "git.json";
const SHARED: &str = "git-shared.toml";
const PIN: &str = "git-pin.json";
/// How long one poll may take.
const DEADLINE: Duration = Duration::from_secs(60);

fn cluster_dir(cfg: &Config) -> PathBuf {
    wayline_cluster::node::dir_of(Path::new(cfg.node.data_dir.as_str()))
}

/// What the Git source last did, as kept on disk.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Status {
    /// The commit in use (its file passed every check).
    pub(crate) commit: Option<String>,
    pub(crate) author: String,
    pub(crate) time: i64,
    pub(crate) subject: String,
    pub(crate) signed_by: Option<String>,
    /// When the ref was last checked (Unix ms).
    pub(crate) checked_ms: u64,
    /// The last poll's failure, if it failed.
    pub(crate) error: Option<String>,
    /// The repository answered, but the newest commit isn't acceptable.
    pub(crate) refused: bool,
    /// The commit that was refused.
    pub(crate) refused_commit: Option<String>,
}

pub(crate) fn status(cfg: &Config) -> Option<Status> {
    let b = std::fs::read(cluster_dir(cfg).join(STATUS)).ok()?;
    serde_json::from_slice(&b).ok()
}

fn save_status(cfg: &Config, s: &Status) {
    let path = cluster_dir(cfg).join(STATUS);
    if let Ok(b) = serde_json::to_vec_pretty(s)
        && let Err(e) = write_atomic(&path, &b)
    {
        warn!("cluster: can't store the Git source status: {e}");
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// The shared settings from the commit in use, as the JSON `with_shared` takes.
pub(crate) fn shared(cfg: &Config) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(cluster_dir(cfg).join(SHARED)).ok()?;
    parse(&text).ok()
}

/// Loads a commit's file as a Wayline configuration and returns its shared part.
fn parse(text: &str) -> Result<serde_json::Value, String> {
    let loaded = Loader::new().toml_str("git", text).load().map_err(|errs| {
        errs.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    Ok(wayline_config::shared::shared_part(&loaded.config))
}

/// Checks a commit's file: it must load, and the cluster's configuration it makes (merged
/// with this node's own settings) must validate.
fn check(file: &Config, text: &str) -> Result<(), String> {
    let shared = parse(text)?;
    let merged = wayline_config::shared::with_shared(file, &shared).map_err(|errs| {
        errs.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    })?;
    wayline_config::validate_config(&merged)
        .map(|_| ())
        .map_err(|errs| {
            errs.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        })
}

/// The source the cluster is pinned to (from the manifests this node applied or published).
pub(crate) fn pin(cfg: &Config) -> Option<(String, String, String)> {
    let b = std::fs::read(cluster_dir(cfg).join(PIN)).ok()?;
    serde_json::from_slice(&b).ok()
}

pub(crate) fn save_pin(cfg: &Config, repo: &str, git_ref: &str, path: &str) {
    let v = (repo, git_ref, path);
    if pin(cfg).is_some_and(|p| (p.0.as_str(), p.1.as_str(), p.2.as_str()) == v) {
        return;
    }
    if let Ok(b) = serde_json::to_vec(&v) {
        let _ = write_atomic(&cluster_dir(cfg).join(PIN), &b);
    }
}

/// The repository over HTTPS (smart HTTP, protocol v2).
struct Https {
    client: wayline_filter::fetch::Client,
    repo: String,
    auth: Option<String>,
    max: u64,
}

impl Https {
    async fn send(&self, req: http::request::Builder, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let mut req = req.header("Git-Protocol", "version=2");
        if let Some(a) = &self.auth {
            req = req.header("Authorization", a);
        }
        let req = req.body(body).map_err(|e| e.to_string())?;
        let resp = self
            .client
            .request(req, self.max)
            .await
            .map_err(|e| e.message)?;
        if !resp.status().is_success() {
            return Err(format!("{}: HTTP {}", self.repo, resp.status()));
        }
        Ok(resp.into_body())
    }
}

impl wayline_git::Transport for Https {
    fn advertise(&self) -> wayline_git::BoxFut<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let url = format!("{}/info/refs?service=git-upload-pack", self.repo);
            self.send(http::Request::get(url), Vec::new()).await
        })
    }
    fn upload_pack(&self, body: Vec<u8>) -> wayline_git::BoxFut<'_, Result<Vec<u8>, String>> {
        Box::pin(async move {
            let url = format!("{}/git-upload-pack", self.repo);
            let req = http::Request::post(url)
                .header("Content-Type", "application/x-git-upload-pack-request")
                .header("Accept", "application/x-git-upload-pack-result");
            self.send(req, body).await
        })
    }
    // REQ: CLU-003 (ADR-253) — inflating and resolving a pack is CPU work: it runs on a thread
    // for blocking work, so a large pack never holds up the tasks on a runtime worker.
    fn read_pack(
        &self,
        pack: Vec<u8>,
        budget: wayline_git::pack::Budget,
    ) -> wayline_git::BoxFut<
        '_,
        Result<std::collections::HashMap<String, wayline_git::pack::Object>, String>,
    > {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || wayline_git::pack::read_within(&pack, budget))
                .await
                .map_err(|e| format!("reading the pack failed: {e}"))?
        })
    }
}

/// `Authorization` from a credentials file: `user:password`, or a bare token (GitHub's
/// `x-access-token` user).
fn auth_header(path: &str) -> Result<String, String> {
    use base64::Engine as _;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let text = text.trim();
    let pair = if text.contains(':') {
        text.to_owned()
    } else {
        format!("x-access-token:{text}")
    };
    Ok(format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    ))
}

/// One poll: fetch, check, and keep the result. Returns whether the commit in use changed.
///
/// REQ: API-002, CLU-003 (ADR-261) — a failure's text names the repository (and the one the cluster
/// is pinned to) as the Cluster page shows it: with no login and no key in the address. It is hidden
/// here, where the text is made, so the status, the node's log, the cluster's event list and the page
/// all hold the hidden form.
async fn poll(cfg: &Config, g: &GitSourceConfig) -> Result<bool, (String, bool)> {
    fetch_and_keep(cfg, g)
        .await
        .map_err(|(text, refused)| (hide_failure(cfg, &text), refused))
}

/// REQ: API-002, CLU-003 (ADR-261) — a failure's text with the repository's address and the one the
/// cluster is pinned to, exactly as they are written (and without the `/` they may end in, which is
/// how the transport names the repository), replaced by how they read hidden, and then any other
/// address in the text hidden. The exact replacement comes first: the scan for addresses in a text
/// ends an address at a space, a quote, a backtick or an angle bracket, which a password may hold.
fn hide_failure(cfg: &Config, text: &str) -> String {
    let mut known: Vec<String> = cfg
        .cluster
        .git
        .iter()
        .map(|g| g.repo.as_str().to_owned())
        .chain(pin(cfg).map(|(repo, _, _)| repo))
        .filter(|r| !r.is_empty())
        .collect();
    // The form without the closing `/`, as the transport names the repository.
    let trimmed: Vec<String> = known
        .iter()
        .map(|r| r.trim_end_matches('/'))
        .filter(|r| !r.is_empty() && !known.iter().any(|k| k == r))
        .map(ToOwned::to_owned)
        .collect();
    known.extend(trimmed);
    // The longer first, so an address that holds another is replaced whole (the address as it is
    // configured goes before its form without the `/`).
    known.sort_by_key(|r| std::cmp::Reverse(r.len()));
    let mut out = text.to_owned();
    for repo in &known {
        let hidden = shown(repo);
        if hidden != *repo {
            out = out.replace(repo.as_str(), &hidden);
        }
    }
    wayline_api::secret_fields::hide_urls_in_text(&out)
}

/// [`poll`], with the failure text as it was made.
async fn fetch_and_keep(cfg: &Config, g: &GitSourceConfig) -> Result<bool, (String, bool)> {
    // A promoted node fetches only from the source the cluster is pinned to.
    if let Some((repo, git_ref, path)) = pin(cfg)
        && (repo.as_str(), git_ref.as_str(), path.as_str())
            != (g.repo.as_str(), g.git_ref.as_str(), g.path.as_str())
    {
        return Err((
            format!(
                "this node's [cluster.git] ({} {} {}) differs from the cluster's source ({repo} {git_ref} {path}): not fetching",
                g.repo, g.git_ref, g.path
            ),
            true,
        ));
    }
    let auth = g
        .credentials_file
        .as_ref()
        .map(|f| auth_header(f.as_str()))
        .transpose()
        .map_err(|e| (e, false))?;
    let signers = if g.require_signed {
        let file = g
            .allowed_signers_file
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let text = std::fs::read_to_string(&file).map_err(|e| (format!("{file}: {e}"), true))?;
        let s = wayline_git::AllowedSigners::parse(&text);
        if s.is_empty() {
            return Err((format!("{file} has no ssh-ed25519 keys"), true));
        }
        Some(s)
    } else {
        None
    };
    let client =
        wayline_filter::fetch::Client::new(Arc::new(wayline_filter::fetch::SystemResolver), &[])
            .map_err(|e| (e, false))?;
    let max_file = usize::try_from(g.max_bytes.bytes()).unwrap_or(usize::MAX);
    let t = Https {
        client,
        repo: g.repo.as_str().trim_end_matches('/').to_owned(),
        auth,
        // Pack responses carry more than the file: commits for the history check, trees.
        max: g.max_bytes.bytes().saturating_mul(16).max(64 << 20),
    };
    let mut st = status(cfg).unwrap_or_default();
    let req = wayline_git::Request {
        git_ref: g.git_ref.to_string(),
        path: g.path.to_string(),
        last: st.commit.clone(),
        allow_rewind: g.allow_rewind,
        signers,
        max_file,
    };
    let outcome = tokio::time::timeout(DEADLINE, wayline_git::fetch_file(&t, &req))
        .await
        .map_err(|_| {
            (
                format!("{} didn't answer within {DEADLINE:?}", g.repo),
                false,
            )
        })?
        .map_err(|e| (e.message, e.refused))?;
    st.checked_ms = now_ms();
    let changed = match outcome {
        wayline_git::Outcome::Unchanged(_) => false,
        wayline_git::Outcome::Changed(f) => {
            let text = String::from_utf8(f.content)
                .map_err(|_| (format!("{} isn't UTF-8", g.path), true))?;
            check(cfg, &text).map_err(|e| (format!("commit {}: {e}", short(&f.commit)), true))?;
            write_atomic(&cluster_dir(cfg).join(SHARED), text.as_bytes())
                .map_err(|e| (e.to_string(), false))?;
            info!(commit = %short(&f.commit), author = %f.author, "cluster configuration from Git: new commit");
            st.commit = Some(f.commit);
            st.author = f.author;
            st.time = f.time;
            st.subject = f.subject;
            st.signed_by = f.signed_by;
            true
        }
    };
    st.error = None;
    st.refused = false;
    st.refused_commit = None;
    save_status(cfg, &st);
    save_pin(cfg, g.repo.as_str(), g.git_ref.as_str(), g.path.as_str());
    Ok(changed)
}

pub(crate) fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The poll loop: on the primary only; `poke` (the webhook) checks at once.
pub(crate) async fn run(
    cluster: Arc<Cluster>,
    sources: Arc<crate::http::Sources>,
    poke: Arc<Notify>,
    mut stop: watch::Receiver<bool>,
) {
    let mut first = true;
    loop {
        let cfg = sources.config.load_full();
        let Some(g) = cfg.cluster.git.clone() else {
            return;
        };
        if !first {
            tokio::select! {
                _ = stop.changed() => return,
                () = poke.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(u64::from(g.poll_secs))) => {}
            }
        }
        first = false;
        if !cluster.is_primary() {
            continue;
        }
        match poll(&cfg, &g).await {
            Ok(true) => {
                cluster.event(
                    "git_commit",
                    &cluster.identity.meta.node_id,
                    status(&cfg)
                        .and_then(|s| s.commit)
                        .map(|c| format!("commit {}", short(&c)))
                        .unwrap_or_default(),
                );
                if let Some(a) = sources.auth.get()
                    && let Some(s) = status(&cfg)
                {
                    a.record(
                        &wayline_api::auth::Actor::system("git"),
                        "config.git",
                        s.commit.as_deref().unwrap_or(""),
                        &serde_json::json!({ "author": s.author, "subject": s.subject, "signedBy": s.signed_by, "repo": shown(g.repo.as_str()) }),
                    );
                }
                // REQ: OBS-033 — the marker says Git, and the commit's author.
                if let Some(a) = crate::annotations::get() {
                    a.set_provenance(crate::annotations::Provenance {
                        source: "gitops".into(),
                        actor: status(&cfg).map(|s| s.author).filter(|a| !a.is_empty()),
                        ..crate::annotations::Provenance::default()
                    });
                }
                // Apply: the effective configuration now uses the new commit's file.
                let (tx, rx) = tokio::sync::oneshot::channel();
                if sources.reload.send(tx).await.is_ok() && !rx.await.unwrap_or(false) {
                    warn!("cluster: the new Git commit's configuration didn't apply; see the log");
                }
            }
            Ok(false) => {}
            Err((e, refused)) => failed(&cfg, &cluster, e, refused),
        }
    }
}

/// What a failed poll leaves: the status keeps the failure's text, and when it is a new one the node
/// logs it and the cluster's event list gets it.
fn failed(cfg: &Config, cluster: &Cluster, e: String, refused: bool) {
    let mut st = status(cfg).unwrap_or_default();
    let fresh = st.error.as_deref() != Some(e.as_str());
    st.checked_ms = now_ms();
    st.error = Some(e.clone());
    st.refused = refused;
    save_status(cfg, &st);
    if fresh {
        warn!(refused, "cluster: Git source: {e}");
        cluster.event(
            if refused { "git_refused" } else { "git_failed" },
            &cluster.identity.meta.node_id,
            e,
        );
    }
}

/// REQ: API-002, CLU-003 (ADR-261) — the repository's address as the Cluster page, the audit log
/// and the API show it: the password of a user part and the values of a query are `(hidden)`.
fn shown(repo: &str) -> String {
    wayline_api::secret_fields::hide_url_credentials(repo)
}

/// The Git source as the Cluster page shows it: from this primary's polls, or from the
/// manifest a replica applied.
pub(crate) fn view(cfg: &Config, primary: bool) -> Option<wayline_api::model::ClusterSource> {
    use wayline_api::time::format_us;
    let at = |ms: u64| (ms > 0).then(|| format_us(ms.saturating_mul(1000)));
    let secs = |t: i64| {
        (t > 0).then(|| format_us(u64::try_from(t).unwrap_or(0).saturating_mul(1_000_000)))
    };
    if primary && let Some(g) = &cfg.cluster.git {
        let s = status(cfg).unwrap_or_default();
        return Some(wayline_api::model::ClusterSource {
            repo: shown(g.repo.as_str()),
            git_ref: g.git_ref.to_string(),
            path: g.path.to_string(),
            commit: s.commit.clone(),
            author: s.commit.as_ref().map(|_| s.author.clone()),
            committed_at: secs(s.time),
            subject: s.commit.as_ref().map(|_| s.subject.clone()),
            signed_by: s.signed_by,
            checked_at: at(s.checked_ms),
            error: s.error.map(|e| hide_failure(cfg, &e)),
            refused: s.refused,
        });
    }
    let m = crate::replication::last_applied(cfg)?.source?;
    Some(wayline_api::model::ClusterSource {
        repo: shown(&m.repo),
        git_ref: m.git_ref,
        path: m.path,
        commit: Some(m.commit),
        author: Some(m.author),
        committed_at: secs(m.time),
        subject: Some(m.subject),
        signed_by: m.signed_by,
        checked_at: None,
        error: None,
        refused: false,
    })
}

/// Checks a webhook's `X-Hub-Signature-256` (`sha256=<hex HMAC of the body>`).
pub(crate) fn webhook_ok(cfg: &Config, signature: Option<&str>, body: &[u8]) -> Result<(), String> {
    let g = cfg
        .cluster
        .git
        .as_ref()
        .ok_or("this node has no Git source")?;
    let file = g
        .webhook_secret_file
        .as_ref()
        .ok_or("no webhook_secret_file is set")?;
    let secret = std::fs::read_to_string(file.as_str()).map_err(|e| format!("{file}: {e}"))?;
    let sig = signature
        .and_then(|s| s.strip_prefix("sha256="))
        .ok_or("missing X-Hub-Signature-256")?;
    let mut want = vec![0u8; sig.len() / 2];
    for (i, b) in want.iter_mut().enumerate() {
        *b = u8::from_str_radix(sig.get(i * 2..i * 2 + 2).unwrap_or("zz"), 16)
            .map_err(|_| "bad signature")?;
    }
    let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, secret.trim().as_bytes());
    aws_lc_rs::hmac::verify(&key, body, &want).map_err(|_| "the signature doesn't match".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REQ: API-002, CLU-003 (ADR-261) — the repository's address as the Cluster page shows it: the
    /// password of a user part and the values of a query are `(hidden)`; the configuration holds the
    /// address as written.
    #[test]
    fn api_002_the_git_source_view_shows_no_credentials_of_its_address() {
        let mut cfg = Config::default();
        cfg.cluster.git = Some(GitSourceConfig {
            repo: "https://gu:SECRET_R1@git.example/r.git?token=SECRET_R2".into(),
            git_ref: "main".into(),
            path: "t.toml".into(),
            credentials_file: None,
            poll_secs: 60,
            require_signed: false,
            allowed_signers_file: None,
            allow_rewind: false,
            max_bytes: wayline_config::ByteSize::mib(1),
            webhook_secret_file: None,
        });
        let v = view(&cfg, true).expect("the source of a primary with a repository");
        assert_eq!(
            v.repo,
            "https://gu:(hidden)@git.example/r.git?token=(hidden)"
        );
        assert!(!format!("{v:?}").contains("SECRET_R"), "{v:?}");
        assert_eq!(
            shown("https://git.example/r.git"),
            "https://git.example/r.git"
        );
    }

    /// REQ: API-002, CLU-003 (ADR-261) — a poll that fails (here, as it does without a network: the
    /// cluster is pinned to another source) says so with the repository's addresses as the Cluster
    /// page shows them: the failure text, the status, the node's log line and the cluster's event
    /// list hold no login and no key.
    #[tokio::test]
    async fn api_002_a_failed_git_poll_leaves_no_credentials_in_the_status_the_log_or_the_events() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.node.data_dir =
            wayline_config::SafeString::new(tmp.path().to_string_lossy().into_owned()).unwrap();
        let git = GitSourceConfig {
            repo: "https://gu:SECRET_R1@git.example/r.git?token=SECRET_R2".into(),
            git_ref: "main".into(),
            path: "t.toml".into(),
            credentials_file: None,
            poll_secs: 60,
            require_signed: false,
            allowed_signers_file: None,
            allow_rewind: false,
            max_bytes: wayline_config::ByteSize::mib(1),
            webhook_secret_file: None,
        };
        cfg.cluster.git = Some(git.clone());
        std::fs::create_dir_all(cluster_dir(&cfg)).unwrap();
        save_pin(
            &cfg,
            "https://pu:SECRET_R3@git2.example/r.git?key=SECRET_R4",
            "main",
            "t.toml",
        );
        let clean = |what: &str, text: &str| {
            for secret in ["SECRET_R1", "SECRET_R2", "SECRET_R3", "SECRET_R4"] {
                assert!(!text.contains(secret), "{what} shows {secret}: {text}");
            }
        };
        let (e, refused) = poll(&cfg, &git).await.unwrap_err();
        assert!(refused && e.contains("not fetching"), "{e}");
        clean("the failure text", &e);
        assert!(
            e.contains("git.example/r.git?token=(hidden)")
                && e.contains("git2.example/r.git?key=(hidden)"),
            "it still says which addresses: {e}"
        );
        let id = wayline_cluster::node::Identity::init_with(
            tmp.path(),
            "home",
            vec!["https://p:8443".into()],
            "k8s",
            "gitops",
        )
        .unwrap();
        let cluster = Cluster::new(id, "0.1.0");
        let ((), log) = crate::test_log::said(|| failed(&cfg, &cluster, e.clone(), refused));
        let line = log
            .iter()
            .find(|(_, l)| l.contains("cluster: Git source"))
            .map(|(_, l)| l.clone())
            .expect("the failure is logged");
        clean("the log line", &line);
        let events = crate::cluster::events_view(&cluster);
        assert!(
            events.iter().any(|ev| ev.kind == "git_refused"),
            "{events:?}"
        );
        clean("the event list", &format!("{events:?}"));
        let st = status(&cfg).unwrap();
        clean("the status", &format!("{st:?}"));
        let shown = view(&cfg, true).unwrap();
        clean("the Cluster page's source", &format!("{shown:?}"));
        assert!(shown.error.is_some_and(|e| e.contains("not fetching")));
    }

    /// REQ: API-002, CLU-003 (ADR-261) — a repository address whose login holds a quote, a backtick or
    /// an angle bracket, or whose query value holds a `'`, is replaced as it is configured (and as
    /// the cluster is pinned to it), so a failure's text, the status and the Cluster page hold no part
    /// of the login or the key, even where a text's scan for addresses would end the address early.
    #[tokio::test]
    async fn api_002_a_git_failure_hides_an_address_whose_login_holds_a_quote() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.node.data_dir =
            wayline_config::SafeString::new(tmp.path().to_string_lossy().into_owned()).unwrap();
        let repo = "https://gu:pa\"ss_SECRET_R5@git.example/r.git?key=SEC'RET_R6";
        let git = GitSourceConfig {
            repo: wayline_config::SafeString::new(repo).unwrap(),
            git_ref: "main".into(),
            path: "t.toml".into(),
            credentials_file: None,
            poll_secs: 60,
            require_signed: false,
            allowed_signers_file: None,
            allow_rewind: false,
            max_bytes: wayline_config::ByteSize::mib(1),
            webhook_secret_file: None,
        };
        cfg.cluster.git = Some(git.clone());
        std::fs::create_dir_all(cluster_dir(&cfg)).unwrap();
        let pinned = "https://pu:pa`ss_SECRET_R7<SECRET_R8@git2.example/r.git?k=a<b>SECRET_R9";
        save_pin(&cfg, pinned, "main", "t.toml");
        let clean = |what: &str, text: &str| {
            for part in ["SECRET_R5", "RET_R6", "SECRET_R7", "SECRET_R8", "SECRET_R9"] {
                assert!(!text.contains(part), "{what} shows {part}: {text}");
            }
        };
        let (e, refused) = poll(&cfg, &git).await.unwrap_err();
        assert!(refused && e.contains("not fetching"), "{e}");
        clean("the failure text", &e);
        assert!(
            e.contains("git.example/r.git?key=(hidden)")
                && e.contains("git2.example/r.git?k=(hidden)"),
            "it still says which addresses: {e}"
        );
        // A status an earlier text was kept in, with the address as it is written, is shown hidden.
        let mut st = status(&cfg).unwrap_or_default();
        st.error = Some(format!("{repo}: HTTP 404"));
        save_status(&cfg, &st);
        let shown = view(&cfg, true).unwrap();
        clean("the Cluster page's source", &format!("{shown:?}"));
        let said = shown.error.expect("the status keeps the failure");
        assert!(
            said.contains("git.example/r.git?key=(hidden)") && said.contains("HTTP 404"),
            "{said}"
        );
        // A configured address that ends in `/`: the transport names the repository without it (the
        // request is made for the trimmed address), so the trimmed form is replaced as it is
        // configured too, whatever the login holds.
        let tmp = tempfile::tempdir().unwrap();
        for c in ['\'', '"', '`', '<', ' ', 'x'] {
            let slashed = format!("https://gu:pa{c}ss_SECRET_R10@git.example/r.git/");
            let trimmed = slashed.trim_end_matches('/');
            let mut cfg = Config::default();
            cfg.node.data_dir =
                wayline_config::SafeString::new(tmp.path().to_string_lossy().into_owned())
                    .unwrap();
            cfg.cluster.git = Some(GitSourceConfig {
                repo: wayline_config::SafeString::new(slashed.as_str()).unwrap(),
                ..git.clone()
            });
            for text in [
                format!("{trimmed}: HTTP 404"),
                format!("{slashed} didn't answer within 30s"),
                format!("{trimmed}/info/refs?service=git-upload-pack: HTTP 404"),
                format!("{slashed}: HTTP 404"),
            ] {
                let said = hide_failure(&cfg, &text);
                assert!(
                    !said.contains("SECRET_R10"),
                    "a login with {c:?}, `{text}` is said as `{said}`"
                );
                assert!(said.contains("git.example/r.git"), "{said}");
            }
        }
    }

    // REQ: CLU-003 — a commit's file must load and validate before it's used.
    #[test]
    fn clu_003_commits_are_checked_before_use() {
        let file = Config::default();
        assert!(
            check(
                &file,
                "[[record]]\nname = \"nas.home.arpa\"\ntype = \"A\"\nvalue = \"10.0.0.5\"\n"
            )
            .is_ok()
        );
        assert!(
            check(&file, "[[record]]\nname = \"x\"\nvalue = ").is_err(),
            "not TOML"
        );
        assert!(
            check(
                &file,
                "[[upstream_group]]\nname = \"default\"\nmembers = [\"no-such-upstream\"]\n"
            )
            .is_err(),
            "invalid"
        );
        assert!(
            check(&file, "[nonsense]\nx = 1\n").is_err(),
            "unknown section"
        );
    }

    // REQ: CLU-003 — a commit's file whose tables are nested beyond the limit is refused like any
    // other file that can't be read, on a thread with the stack a worker thread has.
    #[test]
    fn clu_003_a_commit_nested_beyond_the_limit_is_refused() {
        let open = format!("{{{}=", vec!["a"; 78].join("."));
        let text = format!("x={}1{}\n", open.repeat(40), "}".repeat(40));
        let said = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || check(&Config::default(), &text))
            .unwrap()
            .join()
            .expect("reading it ends with an answer")
            .expect_err("refused");
        assert!(said.contains("nested"), "{said}");
    }

    #[test]
    fn clu_003_webhooks_need_the_right_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("hook");
        std::fs::write(&secret, "s3cret\n").unwrap();
        let mut cfg = Config::default();
        cfg.cluster.git = Some(GitSourceConfig {
            repo: "https://example.com/r".into(),
            git_ref: "main".into(),
            path: "t.toml".into(),
            credentials_file: None,
            poll_secs: 60,
            require_signed: false,
            allowed_signers_file: None,
            allow_rewind: false,
            max_bytes: wayline_config::ByteSize::mib(1),
            webhook_secret_file: Some(
                wayline_config::SafeString::new(secret.to_string_lossy().into_owned()).unwrap(),
            ),
        });
        let key = aws_lc_rs::hmac::Key::new(aws_lc_rs::hmac::HMAC_SHA256, b"s3cret");
        let tag = aws_lc_rs::hmac::sign(&key, b"{}");
        let hex = tag.as_ref().iter().fold(String::new(), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        });
        assert!(webhook_ok(&cfg, Some(&format!("sha256={hex}")), b"{}").is_ok());
        assert!(webhook_ok(&cfg, Some(&format!("sha256={hex}")), b"{\"x\":1}").is_err());
        assert!(webhook_ok(&cfg, None, b"{}").is_err());
    }

    /// REQ: CLU-003, NFR-005 — known answer: the documented `X-Hub-Signature-256` example (secret
    /// `It's a Secret to Everybody`, body `Hello, World!`), computed outside this project.
    #[test]
    fn clu_003_webhook_signature_known_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("hook");
        std::fs::write(&secret, "It's a Secret to Everybody\n").unwrap();
        let mut cfg = Config::default();
        cfg.cluster.git = Some(GitSourceConfig {
            repo: "https://example.com/r".into(),
            git_ref: "main".into(),
            path: "t.toml".into(),
            credentials_file: None,
            poll_secs: 60,
            require_signed: false,
            allowed_signers_file: None,
            allow_rewind: false,
            max_bytes: wayline_config::ByteSize::mib(1),
            webhook_secret_file: Some(
                wayline_config::SafeString::new(secret.to_string_lossy().into_owned()).unwrap(),
            ),
        });
        let sig = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(webhook_ok(&cfg, Some(sig), b"Hello, World!").is_ok());
        assert!(webhook_ok(&cfg, Some(sig), b"Hello, World?").is_err());
        assert!(webhook_ok(&cfg, Some(&sig.replace("7571", "7572")), b"Hello, World!").is_err());
    }
}
