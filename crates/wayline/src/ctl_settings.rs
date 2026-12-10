//! REQ: API-014 (ADR-268; GitHub issue #196) — `wayline ctl export-settings`: the settings a
//! person made by hand, from a running node's `GET /api/v1/settings/export`, written to a file.
//! It signs in like every `wayline ctl` command (`WAYLINE_TOKEN` or `--token-file`, an operator's
//! or an administrator's API token). The file is written owner-only (`0600`) and never replaces
//! another without `--force`; it is read back with the settings file's own types before anything is
//! written, so a node that speaks a newer format is told so and no file is left behind.
//!
//! REQ: API-014 (ADR-268) — `wayline ctl import-settings FILE [--apply] [--kind K]...`: reads such a
//! file back. Without `--apply` it only asks the node what an import would do and changes nothing.
//! With `--apply` it shows the preview and says plainly that an import cannot be undone and to take
//! a backup (`wayline backup create`); where a person can answer (standard input and standard error
//! are both terminals) it asks `[y/N]` and imports only on a yes, unless `--yes` is given; a script
//! is not asked. It then imports in one change with the version the preview was made at, so a change
//! made meanwhile stores nothing. A file with an entry the node refuses is a non-zero exit, for a
//! preview as for an apply; nothing is stored then. What the file or the node says is printed without
//! control characters.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{Api, Rendered, printable, printable_lines, query, s};
use crate::settings_file::{self, Kind};

/// REQ: API-014 (ADR-268; review of T47.2, finding 2) — a reading error as it may be printed: the
/// text of a settings file (a TOML parse error quotes the line it stopped at, an unknown field is
/// named as the file spells it) or of a path is the author's, and reaches the terminal without a
/// control character or text-direction control (the line breaks stay).
pub(crate) fn file_error(text: &str) -> String {
    printable_lines(text)
}

/// `wayline ctl export-settings`.
#[derive(Debug, clap::Args)]
pub(crate) struct ExportSettingsArgs {
    /// A kind to include; repeat for several: `upstream`, `upstream_group`, `list`, `schedule`,
    /// `group`, `client`, `record`, `forward`, `rule`, `anomaly_mute`. Default: every kind but
    /// `anomaly_mute` (mutes are about particular devices).
    #[arg(long = "kind", conflicts_with = "all_kinds")]
    pub(crate) kinds: Vec<String>,
    /// Include every kind, anomaly mutes too.
    #[arg(long)]
    pub(crate) all_kinds: bool,
    /// The file to write (owner-only, mode 0600). It names your devices, so keep it private.
    #[arg(short, long)]
    pub(crate) output: PathBuf,
    /// Replace the file when it exists.
    #[arg(long)]
    pub(crate) force: bool,
}

/// The `kinds` parameter the arguments ask for (`None`: the node's default).
pub(crate) fn kinds_asked(a: &ExportSettingsArgs) -> Option<String> {
    if a.all_kinds {
        Some(
            Kind::ALL
                .iter()
                .map(|k| k.name())
                .collect::<Vec<_>>()
                .join(","),
        )
    } else if a.kinds.is_empty() {
        None
    } else {
        Some(a.kinds.join(","))
    }
}

/// Asks the node, checks what came back, writes the file, and says what is in it.
pub(crate) async fn export_settings(api: &Api, a: &ExportSettingsArgs) -> Result<Rendered, String> {
    if a.output.exists() && !a.force {
        return Err(format!(
            "{} exists: use --force to replace it",
            a.output.display()
        ));
    }
    let q = query(&[("kinds", kinds_asked(a))]);
    let Value::String(text) = api.get(&format!("settings/export{q}")).await? else {
        return Err("the node answered with something that isn't a settings file".to_owned());
    };
    // What the node sent is not trusted to be free of control characters either.
    let file = settings_file::parse(&text).map_err(|e| file_error(&e))?;
    write_private(&a.output, text.as_bytes(), a.force)?;
    Ok((
        summary(&a.output, text.len(), &file),
        Some(Box::new(export_text) as Box<dyn Fn(&Value) -> String>),
    ))
}

/// What the command reports (and `--json` prints) about the file it wrote.
pub(crate) fn summary(output: &Path, bytes: usize, file: &settings_file::SettingsFile) -> Value {
    let counts = file.counts();
    let head = &file.wayline_settings;
    json!({
        "output": output.display().to_string(),
        "bytes": bytes,
        "exported": counts.exported,
        "inheritedLeftOut": head.inherited_left_out,
        "leftOut": head.left_out.iter()
            .map(|l| json!({"kind": l.kind, "name": l.name, "reason": l.reason}))
            .collect::<Vec<_>>(),
        "valuesRemoved": head.values_removed.iter()
            .map(|r| json!({"kind": r.kind, "name": r.name, "fields": r.fields}))
            .collect::<Vec<_>>(),
    })
}

/// Writes `bytes` to `path`, owner-only (0600): a new file, or with `force` the file replaced.
pub(crate) fn write_private(path: &Path, bytes: &[u8], force: bool) -> Result<(), String> {
    use std::io::Write as _;
    write_private_with(path, force, |f| f.write_all(bytes))
}

/// Makes `path` the file `fill` writes, owner-only (0600), and leaves no other file behind.
///
/// Without `force` the file is created at `path` (`create_new`: an existing file, a symlink
/// included, is an error and is never followed) and removed again if writing it fails. With `force`
/// the content is written to a new file next to `path` (`create_new`, 0600, so it is never another
/// file's content or mode), flushed to disk, and renamed over `path`: until then the old file is as
/// it was, a failed write leaves it untouched (the new file is removed), and a symlink at `path` is
/// replaced by the file, not written through.
pub(crate) fn write_private_with(
    path: &Path,
    force: bool,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<(), String> {
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let target = if force {
        sibling_of(path)?
    } else {
        path.to_path_buf()
    };
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.mode(0o600);
    }
    let mut f = open.open(&target).map_err(fail)?;
    let written = (|| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Whatever the umask made of the mode above.
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        fill(&mut f)?;
        f.sync_all()?;
        if force {
            std::fs::rename(&target, path)?;
        }
        Ok(())
    })();
    drop(f);
    if let Err(e) = written {
        // The file made here, and only it (the target of a replacement is never touched).
        let _ = std::fs::remove_file(&target);
        return Err(fail(e));
    }
    Ok(())
}

/// A name for the new file of a replacement: next to `path`, so the rename stays on one file system.
fn sibling_of(path: &Path) -> Result<PathBuf, String> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let name = path
        .file_name()
        .ok_or_else(|| format!("{}: not a file name", path.display()))?
        .to_string_lossy();
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(dir.join(format!(
        ".{name}.{}-{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )))
}

/// What the command says after it wrote the file. Names the node sent reach the terminal without
/// their control characters.
pub(crate) fn export_text(v: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let counts: Vec<String> = v["exported"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, n)| format!("{} {}", printable(k), n))
                .collect()
        })
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "Wrote {} ({} bytes, owner-only): {}",
        printable(&s(v, "output")),
        s(v, "bytes"),
        counts.join(", ")
    );
    if v["inheritedLeftOut"].as_bool().unwrap_or(false) {
        out.push_str(
            "Note: entries inherited from the cluster version are not in this file: this node was promoted from a replica, and the file holds only what it stored itself.\n",
        );
    }
    let left = v["leftOut"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !left.is_empty() {
        let _ = writeln!(
            out,
            "Left out ({}), named in the file's header:",
            left.len()
        );
        for l in left {
            let _ = writeln!(
                out,
                "  {} {}: {}",
                printable(&s(l, "kind")),
                printable(&s(l, "name")),
                printable(&s(l, "reason"))
            );
        }
    }
    let removed = v["valuesRemoved"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !removed.is_empty() {
        let _ = writeln!(
            out,
            "User names and passwords in addresses, header values, query values and fragments were taken out of {} entries; supply them again where they are used:",
            removed.len()
        );
        for r in removed {
            let _ = writeln!(
                out,
                "  {} {}: {}",
                printable(&s(r, "kind")),
                printable(&s(r, "name")),
                printable(&s(r, "fields"))
            );
        }
    }
    out.push_str(
        "Treat the file like a backup: it names your devices, MAC addresses and local names. Keep it private and delete it when it has been used.\n",
    );
    out
}

// ---- import-settings

/// `wayline ctl import-settings`.
#[derive(Debug, clap::Args)]
pub(crate) struct ImportSettingsArgs {
    /// The settings file to read (what `export-settings` wrote; at most 2 MiB).
    pub(crate) file: PathBuf,
    /// Import it. Without this the command only checks the file and says what an import would do:
    /// nothing is changed. An import cannot be undone: run `wayline backup create` first.
    #[arg(long)]
    pub(crate) apply: bool,
    /// A kind to read; repeat for several: `upstream`, `upstream_group`, `list`, `schedule`,
    /// `group`, `client`, `record`, `forward`, `rule`, `anomaly_mute`. Default: every kind but
    /// `anomaly_mute`.
    #[arg(long = "kind")]
    pub(crate) kinds: Vec<String>,
    /// Do not ask before importing. With `--apply`, a command that runs in a terminal (standard
    /// input and standard error are both terminals) shows what it would add and asks `[y/N]`; a
    /// script or a CI job is never asked, and neither is anyone who gives `--yes`.
    #[arg(long)]
    pub(crate) yes: bool,
}

/// The line said before an import is made, and in the preview that says how to make it.
pub(crate) const CANNOT_UNDO: &str = "This cannot be undone: run `wayline backup create` first.";

/// The question a person at a terminal is asked after the preview of `--apply`.
pub(crate) const QUESTION: &str =
    "Apply these changes? This cannot be undone: run `wayline backup create` first. [y/N] ";

/// What `--apply` does before it imports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Import at once (the preview was printed first): a script, or `--yes`.
    Go,
    /// Print [`QUESTION`] and import only on a yes.
    Ask,
}

/// REQ: API-014 (ADR-268; review of T47.2, the confirmation) — whether `--apply` asks first: only
/// when a person can be there to answer (standard input and standard error are both terminals) and
/// did not say `--yes`. A script, a pipe, a CI job or a cron job (either one is a file or a pipe) is
/// never asked, and keeps what it did before the question existed.
pub(crate) const fn gate(yes: bool, stdin_terminal: bool, stderr_terminal: bool) -> Gate {
    if !yes && stdin_terminal && stderr_terminal {
        Gate::Ask
    } else {
        Gate::Go
    }
}

/// Whether an answer to [`QUESTION`] is a yes: `y` or `yes`, in any case, with spaces around it.
/// Anything else, an empty line included, is a no.
pub(crate) fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Asks [`QUESTION`] on standard error and reads the answer from standard input (one line, at most
/// 64 bytes of it; the end of the input is a no).
fn ask_a_person() -> bool {
    use std::io::{BufRead as _, Read as _, Write as _};
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "{QUESTION}");
    let _ = err.flush();
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .take(64)
        .read_line(&mut line)
        .unwrap_or(0);
    read > 0 && is_yes(&line)
}

/// The file's text, read at most [`settings_file::MAX_BYTES`] bytes of, from a regular file only (a
/// device or a pipe is never read).
///
/// REQ: API-014 (ADR-268; review of T47.2, finding 6) — the path is looked at BEFORE it is opened (a
/// symlink is followed, as `open` follows it): opening a FIFO with no writer blocks until one comes,
/// so a path that is not a regular file is refused without being opened. The opened file is looked at
/// again, so a path that was replaced between the two calls is not read either (only a replacement by
/// a FIFO in that gap could still wait; the check is not a lock). The path is shown without control
/// characters.
pub(crate) fn read_capped(path: &Path) -> Result<String, String> {
    use std::io::Read as _;
    let shown = printable(&path.display().to_string());
    let fail = |e: std::io::Error| format!("{shown}: {e}");
    let not_a_file = || format!("{shown}: not a regular file");
    if !std::fs::metadata(path).map_err(fail)?.is_file() {
        return Err(not_a_file());
    }
    let file = std::fs::File::open(path).map_err(fail)?;
    let meta = file.metadata().map_err(fail)?;
    if !meta.is_file() {
        return Err(not_a_file());
    }
    let cap = settings_file::MAX_BYTES;
    if meta.len() > cap as u64 {
        return Err(format!(
            "{shown}: {} bytes; a settings file holds at most {cap}",
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(fail)?;
    if bytes.len() > cap {
        return Err(format!(
            "{shown}: more than the {cap} bytes a settings file holds"
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{shown}: not UTF-8 text"))
}

impl Api {
    /// `POST /api/v1/settings/import` with `text` as the body (`text/plain`), and the version the
    /// preview was made at as `If-Match` for an apply. The answer, or what the node said, shown
    /// without control characters.
    async fn import_call(
        &self,
        query: &str,
        text: &str,
        expect: Option<u64>,
    ) -> Result<Value, String> {
        let url = self.url(&format!("settings/import{query}"));
        let mut req = http::Request::builder()
            .method(http::Method::POST)
            .uri(url.as_str())
            .header("authorization", format!("Bearer {}", self.token))
            .header("accept", "application/json")
            .header("content-type", "text/plain");
        if let Some(v) = expect {
            req = req.header("if-match", format!("\"{v}\""));
        }
        if let Some(r) = self.reason.as_deref() {
            req = req.header(wayline_api::auth::routes::REASON, r);
        }
        let req = req
            .body(text.as_bytes().to_vec())
            .map_err(|e| e.to_string())?;
        let resp = self
            .client
            .request(req, super::MAX_ANSWER)
            .await
            .map_err(|e| format!("can't reach {url}: {}", printable(&e.message)))?;
        let status = resp.status();
        let body = resp.into_body();
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(v);
        }
        let detail = v
            .get("detail")
            .or_else(|| v.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let hint = v
            .get("hint")
            .and_then(Value::as_str)
            .map_or_else(String::new, |h| format!(" ({h})"));
        Err(printable(&format!("HTTP {status}: {detail}{hint}")))
    }
}

/// Reads the file, asks the node what an import would do, and with `--apply` imports it: after a
/// question when a person is at a terminal (see [`gate`]), at once otherwise.
pub(crate) async fn import_settings(api: &Api, a: &ImportSettingsArgs) -> Result<Rendered, String> {
    use std::io::IsTerminal as _;
    let (stdin, stderr) = (
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    );
    import_settings_with(api, a, gate(a.yes, stdin, stderr), ask_a_person).await
}

/// [`import_settings`] with the decision whether to ask, and the asking, given: what a test of the
/// command's flow supplies, so no terminal is needed.
pub(crate) async fn import_settings_with(
    api: &Api,
    a: &ImportSettingsArgs,
    gate: Gate,
    confirm: impl FnOnce() -> bool,
) -> Result<Rendered, String> {
    let text = read_capped(&a.file)?;
    // Nothing is sent that this end can tell the node would not read. The reading error quotes the
    // file, which is somebody else's text until it has been looked at: it is printed without control
    // characters.
    settings_file::parse(&text).map_err(|e| file_error(&e))?;
    let kinds = (!a.kinds.is_empty()).then(|| a.kinds.join(","));
    let preview_query = query(&[
        ("dryRun", Some("true".to_owned())),
        ("kinds", kinds.clone()),
    ]);
    let preview = api.import_call(&preview_query, &text, None).await?;
    let adds = preview["summary"]["add"].as_u64().unwrap_or(0);
    let refused = preview["summary"]["refused"].as_u64().unwrap_or(0);
    if refused > 0 {
        return Err(format!(
            "{}Nothing was imported: {refused} entr{} can't be imported (see `refused` above). Fix the file, or read fewer kinds with --kind.",
            import_text(&preview),
            if refused == 1 { "y" } else { "ies" },
        ));
    }
    if !a.apply {
        return Ok((
            preview,
            Some(Box::new(preview_text) as Box<dyn Fn(&Value) -> String>),
        ));
    }
    if adds == 0 {
        return Ok((
            preview,
            Some(Box::new(preview_text) as Box<dyn Fn(&Value) -> String>),
        ));
    }
    // What is about to be stored, and what cannot be taken back, before it is.
    eprintln!("{}", import_text(&preview));
    match gate {
        Gate::Go => eprintln!("{CANNOT_UNDO}"),
        // The question says it again, and a person who does not say yes changes nothing.
        Gate::Ask => {
            if !confirm() {
                return Ok((
                    json!({"applied": false, "declined": true, "summary": preview["summary"]}),
                    Some(
                        Box::new(|_: &Value| "Not imported: nothing was changed.\n".to_owned())
                            as Box<dyn Fn(&Value) -> String>,
                    ),
                ));
            }
        }
    }
    let version = preview["configVersion"].as_u64();
    let apply_query = query(&[("dryRun", Some("false".to_owned())), ("kinds", kinds)]);
    let done = api.import_call(&apply_query, &text, version).await?;
    Ok((
        done,
        Some(Box::new(applied_text) as Box<dyn Fn(&Value) -> String>),
    ))
}

/// The counts and the entries that are not unchanged, without control characters or text-direction
/// controls from the node.
pub(crate) fn import_text(v: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let count = |k: &str| v["summary"][k].as_u64().unwrap_or(0);
    let _ = writeln!(
        out,
        "Add {}, unchanged {}, conflict {}, refused {}, needs a value {}, left out {} (kinds not read: {} entries).",
        count("add"),
        count("unchanged"),
        count("conflict"),
        count("refused"),
        count("needs_value"),
        count("left_out"),
        count("not_selected")
    );
    for e in v["entries"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let outcome = s(e, "outcome");
        // An entry that is the same here is not listed, unless it has something to say (a credential
        // in the file that is not imported).
        let has_warnings = e["warnings"].as_array().is_some_and(|w| !w.is_empty());
        if outcome == "unchanged" && !has_warnings {
            continue;
        }
        let word = match outcome.as_str() {
            "needs_value" => "needs a value",
            other => other,
        };
        let origin = s(e, "origin");
        let mut line = format!(
            "  {word} {} {}",
            printable(&s(e, "kind")),
            printable(&s(e, "name"))
        );
        if !origin.is_empty() {
            let _ = write!(line, " (defined: {})", printable(&origin));
        }
        let reason = s(e, "reason");
        if !reason.is_empty() {
            let _ = write!(line, ": {}", printable(&reason));
        }
        let fields = s(e, "fields");
        if !fields.is_empty() {
            let _ = write!(line, " [put a value in: {}]", printable(&fields));
        }
        let _ = writeln!(out, "{line}");
        for w in e["warnings"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let _ = writeln!(out, "    warning: {}", printable(w.as_str().unwrap_or("")));
        }
    }
    for w in v["warnings"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let _ = writeln!(out, "warning: {}", printable(w.as_str().unwrap_or("")));
    }
    out
}

/// What the command says for a preview.
pub(crate) fn preview_text(v: &Value) -> String {
    let mut out = import_text(v);
    if v["summary"]["add"].as_u64().unwrap_or(0) > 0 {
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "Nothing was changed. To import the {} entries to add, run again with --apply. {CANNOT_UNDO}\n",
                v["summary"]["add"]
            ),
        );
    } else {
        out.push_str("Nothing was changed, and there is nothing to add.\n");
    }
    out
}

/// What the command says after an import.
pub(crate) fn applied_text(v: &Value) -> String {
    let mut out = String::new();
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "Imported {} entries in one change (configuration version {}). It cannot be undone: restore a backup, or change the entries one by one.\n",
            v["summary"]["add"], v["configVersion"]
        ),
    );
    if let Some(git) = v["keepInGit"].as_str() {
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "This node's configuration comes from Git: add this to keep the entries there:\n{}\n",
                printable(git)
            ),
        );
    }
    out
}
