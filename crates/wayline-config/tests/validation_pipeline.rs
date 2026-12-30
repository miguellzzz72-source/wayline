//! REQ: OPS-005, CLU-003. File loading and snapshot checks use one ordered report.
use wayline_config::{Config, Loader, validate_config};

#[test]
fn ops_005_clu_003_collects_cross_domain_errors_in_the_same_order() {
    let mut cfg = Config::default();
    cfg.node.workers = 2048;
    cfg.node.maintenance_default_secs = 1;
    cfg.cache.min_ttl = 100;
    cfg.cache.max_ttl = 50;

    let direct = validate_config(&cfg).unwrap_err();
    let paths: Vec<_> = direct.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "node.workers",
            "node.maintenance_default_secs",
            "cache.min_ttl"
        ]
    );

    let loaded = Loader::new()
        .toml_str(
            "wayline.toml",
            "[node]\nworkers = 2048\nmaintenance_default_secs = 1",
        )
        .toml_str("node.toml", "[cache]\nmin_ttl = 100\nmax_ttl = 50")
        .load()
        .unwrap_err();
    assert_eq!(loaded, direct);
}

#[test]
fn dns_003_windows_drive_is_not_a_unix_socket_root() {
    let errors = Loader::new()
        .toml_str(
            "wayline.toml",
            r#"
            [[listen]]
            proto = "doh"
            addr = "unix:C:/run/doh.sock"
            plain_http = true
        "#,
        )
        .load()
        .unwrap_err();
    assert!(
        errors
            .iter()
            .any(|e| e.path == "listen[0].addr" && e.message.contains("absolute path"))
    );
}
