//! REQ: DNS-002, UPS-001 (ADR-247) — `[node] post_quantum_key_exchange` reaches the one TLS helper.
//!
//! Every TLS and QUIC surface of the node, and every client it makes, takes its crypto provider from
//! `wayline_net::tls::crypto_provider` (the guard test
//! `dns_002_every_crypto_provider_comes_from_the_one_helper` keeps it so). The helper's process
//! default is set here, once, when a command that reads the configuration starts (`run`, and the
//! `cluster` and `lists fetch` commands, which dial out), before anything binds or connects;
//! `self-update` (by hand, and as the root update service) reads the default files best effort
//! ([`apply_from_files`]). The commands that talk to something else (`ctl`, `mcp`,
//! `support-package`, `import technitium`) and every process that applies nothing use the built-in
//! default, hybrid on; the helper fixes that default at the first provider it builds, so a
//! provider built before `apply` is reported ([`apply`]), not silently different. The setting is
//! node-local and a change takes a restart (the reload lists `[node]` among the settings that wait
//! for one, `restart_only_changes`).

use std::path::PathBuf;

use wayline_config::{Config, Loader};
use tracing::{error, warn};

/// What the configuration says: `true` offers the hybrid post-quantum key exchange (the default),
/// `false` takes every ML-KEM group out of every provider this process builds.
pub(crate) fn post_quantum(cfg: &Config) -> bool {
    cfg.node.post_quantum_key_exchange
}

/// Sets the process default of the TLS helper from `cfg`. One log line when the exchange is off,
/// nothing when it is on; an `error` line when a provider was built before this call and the
/// default it fixed is not what the configuration says.
pub(crate) fn apply(cfg: &Config) {
    apply_with(
        cfg,
        wayline_net::tls::set_process_post_quantum,
        wayline_net::tls::process_post_quantum,
    );
}

/// [`apply`] for a command that dials out from the node's host and loads no configuration for
/// itself (`wayline self-update` and the root update service's run of it): reads the files (and
/// the environment, as `run` does) and applies what they say. Read-only and best effort: a missing
/// or broken file changes nothing and the command goes on with the built-in default (hybrid on),
/// so the command never fails on the configuration.
pub(crate) fn apply_from_files(files: &[PathBuf]) {
    apply_from_files_with(files, apply);
}

/// [`apply_from_files`] with what is done with the configuration given; whether the files were read.
fn apply_from_files_with(files: &[PathBuf], then: impl FnOnce(&Config)) -> bool {
    match files
        .iter()
        .fold(Loader::new(), Loader::file)
        .process_env()
        .load()
    {
        Ok(loaded) => {
            then(&loaded.config);
            true
        }
        Err(_) => false,
    }
}

/// [`apply`] with the setter and the reader given, so a test can see what the configuration hands
/// over, and what is said when the default was already fixed, without touching the process default
/// (a global the other tests of this binary read). Returns the value the process uses.
fn apply_with(cfg: &Config, set: impl FnOnce(bool) -> bool, in_use: impl FnOnce() -> bool) -> bool {
    let on = post_quantum(cfg);
    let used = if set(on) { on } else { in_use() };
    match say(on, used) {
        Say::Nothing => {}
        Say::SwitchedOff => {
            warn!("post-quantum key exchange is switched off; TLS uses classic groups only");
        }
        // A provider was built before the setting was applied, so the default was fixed at its own
        // value: the providers of this process disagree with the file. That is a start-up order
        // mistake, not an operator's: say so loudly rather than offer the wrong exchange.
        Say::TooLate => error!(
            configured = on,
            in_use = used,
            "[node] post_quantum_key_exchange is {on} but a TLS provider was already built with \
             {used}: the setting was applied too late (a start-up order mistake); the process keeps {used}"
        ),
    }
    used
}

/// What the start-up says about the setting.
#[derive(Debug, PartialEq, Eq)]
enum Say {
    /// On, as configured: nothing to say.
    Nothing,
    /// Off, as configured: one `warn` line.
    SwitchedOff,
    /// The value in use is not the configured one: one `error` line.
    TooLate,
}

/// What is said for a configured value `on` and the value `used` by the process.
fn say(on: bool, used: bool) -> Say {
    if used != on {
        Say::TooLate
    } else if on {
        Say::Nothing
    } else {
        Say::SwitchedOff
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use wayline_config::Loader;

    use super::*;

    fn config(toml: &str) -> Config {
        Loader::new()
            .toml_str("test.toml", toml)
            .env(Vec::<(String, String)>::new())
            .load()
            .unwrap()
            .config
    }

    /// What `apply_with` hands to the setter for a configuration, and whether it was called.
    fn handed_over(toml: &str) -> Option<bool> {
        let got = Cell::new(None);
        // Under a capturing subscriber, like the test that reads the log: tracing keeps what each
        // log call site was told, and a call no subscriber sees, made at the same time as the
        // other test's, can leave it switched off for that test.
        let _ = logged(|| {
            apply_with(
                &config(toml),
                |on| {
                    got.set(Some(on));
                    true
                },
                || true,
            );
        });
        got.get()
    }

    /// The levels and messages `f` logs.
    fn logged(f: impl FnOnce()) -> Vec<(tracing::Level, String)> {
        use tracing_subscriber::layer::SubscriberExt as _;
        #[derive(Clone, Default)]
        struct Seen(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                if f.name() == "message" {
                    self.0 = format!("{v:?}");
                }
            }
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Seen {
            fn on_event(
                &self,
                e: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut text = Text(String::new());
                e.record(&mut text);
                if let Ok(mut v) = self.0.lock() {
                    v.push((*e.metadata().level(), text.0));
                }
            }
        }
        let seen = Seen::default();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(seen.clone()), f);
        seen.0.lock().map(|v| v.clone()).unwrap_or_default()
    }

    /// `apply_with` for a configuration where the set returns `won`, and the value already fixed
    /// in the process is `fixed`: what it returns and what it logs.
    fn applied(toml: &str, won: bool, fixed: bool) -> (bool, Vec<(tracing::Level, String)>) {
        let mut used = None;
        let log = logged(|| {
            used = Some(apply_with(&config(toml), |_| won, || fixed));
        });
        (used.unwrap_or(!fixed), log)
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — the value of the file reaches the helper: `false` is handed
    // over as off, and the default and an explicit `true` as on. A wiring mistake (the setting never
    // read, or inverted) fails here.
    #[test]
    fn dns_002_the_node_setting_reaches_the_tls_helper() {
        assert_eq!(handed_over(""), Some(true), "the default is on");
        assert_eq!(
            handed_over("[node]\npost_quantum_key_exchange = true\n"),
            Some(true)
        );
        assert_eq!(
            handed_over("[node]\npost_quantum_key_exchange = false\n"),
            Some(false)
        );
        assert!(!post_quantum(&config(
            "[node]\npost_quantum_key_exchange = false\n"
        )));
    }

    /// What `apply_from_files_with` hands over for these file contents, and whether it read them.
    fn from_files(contents: &[&str]) -> (Option<bool>, bool) {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<PathBuf> = contents
            .iter()
            .enumerate()
            .map(|(i, text)| {
                let p = dir.path().join(format!("{i}.toml"));
                std::fs::write(&p, text).unwrap();
                p
            })
            .collect();
        let got = Cell::new(None);
        let read = apply_from_files_with(&files, |cfg| got.set(Some(post_quantum(cfg))));
        (got.get(), read)
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — `self-update` reads the setting from the default files, and
    // never fails on them: a file that says off hands over off, one that says nothing hands over on,
    // and a missing, unparsable or invalid file hands over nothing, so the command keeps the
    // built-in default.
    #[test]
    fn dns_002_the_update_command_reads_the_setting_and_survives_a_broken_file() {
        assert_eq!(
            from_files(&["[node]\npost_quantum_key_exchange = false\n"]),
            (Some(false), true)
        );
        assert_eq!(from_files(&["# nothing set\n"]), (Some(true), true));
        assert_eq!(
            from_files(&["[node]\npost_quantum_key_exchange = true\n"]),
            (Some(true), true)
        );
        assert_eq!(
            from_files(&["[node\npost_quantum_key_exchange = false\n"]),
            (None, false),
            "not TOML"
        );
        assert_eq!(
            from_files(&["[node]\npost_quantum_key_exchange = \"no\"\n"]),
            (None, false),
            "a value of the wrong type"
        );
        // No file at all (a host with no configuration): the same as the defaults, on.
        let got = Cell::new(None);
        assert!(apply_from_files_with(&[], |cfg| got.set(Some(post_quantum(cfg)))));
        assert_eq!(got.get(), Some(true));
        // A path that does not exist: not read, nothing handed over.
        let got = Cell::new(None);
        assert!(!apply_from_files_with(
            &[PathBuf::from("/nonexistent/wayline.toml")],
            |cfg| got.set(Some(post_quantum(cfg)))
        ));
        assert_eq!(got.get(), None);
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — `self-update`, by hand and as the root update service,
    // applies the setting before it builds a client, and the other short-lived commands do not read
    // it (they use the built-in default, which `docs/running.md` and ADR-247 say). A source-order
    // check on `main.rs`: it shows the call is there, first, in both branches of the command's
    // arm, and that the commands the docs list as using the default do not call `apply`; it does
    // not run the command or show what a handshake offers.
    #[test]
    fn dns_002_self_update_applies_the_setting_before_it_dials() {
        let main = include_str!("main.rs");
        let arm = main.find("Command::SelfUpdate {");
        assert!(arm.is_some(), "the SelfUpdate arm is in main.rs");
        let arm = &main[arm.unwrap()..];
        let arm = &arm[..arm.find("Command::Import {").unwrap_or(arm.len())];
        // The arm is `if let Some(request) = request { <service> } else { <by hand> }`.
        let halves = arm.split_once("} else {");
        assert!(halves.is_some(), "the arm has the two branches");
        let (service, by_hand) = halves.unwrap();
        for (text, call, dial) in [
            (service, "run_update_request(", "root update service"),
            (by_hand, "run_self_update(", "by hand"),
        ] {
            let at = text.find(call);
            assert!(at.is_some(), "the {dial} branch calls {call}");
            let before = &text[..at.unwrap()];
            assert_eq!(
                before.matches("update_tls_setting()").count(),
                1,
                "the {dial} branch applies the setting, once, before {call}"
            );
        }
        let helper = main.find("fn update_tls_setting() {");
        assert!(helper.is_some(), "the helper exists");
        let helper = &main[helper.unwrap()..];
        let helper = &helper[..helper.find("\n}\n").unwrap_or(helper.len())];
        assert!(
            helper.contains("tls_policy::apply_from_files(&config_files(Vec::new()))"),
            "it applies the default files' setting: {helper}"
        );
        // The commands documented as using the built-in default do not apply anything.
        for (start, end) in [
            ("fn run_ctl(", "fn run_mcp("),
            ("fn run_import_technitium(", "fn run_import_pihole("),
        ] {
            let from = main.find(start).unwrap_or(0);
            let body = &main[from..];
            let body = &body[..body.find(end).unwrap_or(body.len())];
            assert!(
                !body.contains("tls_policy::"),
                "`{start}` is documented as using the built-in default"
            );
        }
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — what the start-up says for each pair of the configured value
    // and the value the process uses: nothing when it is on and in use, the one `warn` when it is
    // off and in use, and the `error` when the two differ, in either direction.
    #[test]
    fn dns_002_the_start_up_says_what_became_of_the_setting() {
        assert_eq!(say(true, true), Say::Nothing);
        assert_eq!(say(false, false), Say::SwitchedOff);
        assert_eq!(say(false, true), Say::TooLate);
        assert_eq!(say(true, false), Say::TooLate);
    }

    // REQ: DNS-002, UPS-001 (ADR-247) — when a provider was built before the setting was applied
    // (the set loses, because the default was fixed by that first read) and the fixed value is not
    // the file's, the process logs one `error`, naming both values, and keeps the fixed value. The
    // same value, or a set that wins, logs no `error`. (Only the `error` call site is read here: the
    // `warn` of an off setting is the other test's, and the real binary's log is read by
    // `dns_002_the_node_setting_reaches_the_dot_listener_and_the_api_port_of_the_binary`.)
    #[test]
    fn dns_002_a_setting_applied_after_a_provider_was_built_is_reported() {
        use tracing::Level;
        const OFF: &str = "[node]\npost_quantum_key_exchange = false\n";
        let errors = |log: &[(Level, String)]| -> Vec<String> {
            log.iter()
                .filter(|(l, _)| *l == Level::ERROR)
                .map(|(_, m)| m.clone())
                .collect()
        };
        // The file says off, a provider already took the default (on): the process keeps on, and says so.
        let (used, log) = applied(OFF, false, true);
        assert!(used, "the process keeps the value already in use");
        let said = errors(&log);
        assert_eq!(said.len(), 1, "{log:?}");
        assert!(
            said[0].contains("is false") && said[0].contains("built with true"),
            "it names the configured and the used value: {log:?}"
        );
        // The file says on (the default), and the fixed value is off: the same report, the other way.
        let (used, log) = applied("", false, false);
        assert!(!used);
        let said = errors(&log);
        assert_eq!(said.len(), 1, "{log:?}");
        assert!(
            said[0].contains("is true") && said[0].contains("built with false"),
            "{log:?}"
        );
        // The set lost but the value in use is the file's, or the set won: no error.
        for (toml, won, fixed) in [
            ("", false, true),
            (OFF, false, false),
            (OFF, true, true),
            ("", true, false),
        ] {
            let (_, log) = applied(toml, won, fixed);
            assert!(errors(&log).is_empty(), "{toml:?} {won} {fixed}: {log:?}");
        }
    }
}
