//! REQ: DNS-002, UPS-001 (ADR-247) — `[node] post_quantum_key_exchange` reaches the one TLS helper.
//!
//! Every TLS and QUIC surface of the node, and every client it makes, takes its crypto provider from
//! `wayline_net::tls::crypto_provider` (the guard test
//! `dns_002_every_crypto_provider_comes_from_the_one_helper` keeps it so). The helper's process
//! default is set here, once, when a command that reads the configuration starts (`run`, and the
//! `cluster` and `lists fetch` commands, which dial out), before anything binds or connects. The
//! setting is node-local and a change takes a restart (the reload lists `[node]` among the settings
//! that wait for one, `restart_only_changes`).

use wayline_config::Config;
use tracing::warn;

/// What the configuration says: `true` offers the hybrid post-quantum key exchange (the default),
/// `false` takes every ML-KEM group out of every provider this process builds.
pub(crate) fn post_quantum(cfg: &Config) -> bool {
    cfg.node.post_quantum_key_exchange
}

/// Sets the process default of the TLS helper from `cfg`. One log line when the exchange is off,
/// nothing when it is on.
pub(crate) fn apply(cfg: &Config) {
    apply_with(cfg, wayline_net::tls::set_process_post_quantum);
}

/// [`apply`] with the setter given, so a test can see what the configuration hands over without
/// setting the process default (a global the other tests of this binary read).
fn apply_with(cfg: &Config, set: impl FnOnce(bool) -> bool) {
    let on = post_quantum(cfg);
    set(on);
    if !on {
        warn!("post-quantum key exchange is switched off; TLS uses classic groups only");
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
        apply_with(&config(toml), |on| {
            got.set(Some(on));
            true
        });
        got.get()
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
}
