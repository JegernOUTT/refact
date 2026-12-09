//! With core's `test-support` compiled in but test mode never switched on, the daemon cache and
//! config roots ignore `REFACT_DAEMON_CACHE_DIR` and `REFACT_DAEMON_CONFIG_DIR`: an engine that an
//! end-to-end test starts keeps the locations a release build uses. This binary calls
//! `refact_lsp::test_mode::activate()` only after checking that, and builds no test context
//! (which would activate it).

use refact_lsp::host::paths;

// The only test in this binary, so nothing else reads the environment while it changes it.
#[test]
fn daemon_root_overrides_apply_only_in_test_mode() {
    let home = tempfile::tempdir().unwrap();
    let overrides = tempfile::tempdir().unwrap();
    // `home::home_dir()` reads HOME on Unix and USERPROFILE on Windows.
    std::env::set_var("HOME", home.path());
    std::env::set_var("USERPROFILE", home.path());
    std::env::remove_var(paths::DAEMON_DIR_ENV);
    std::env::set_var("REFACT_DAEMON_CACHE_DIR", overrides.path().join("cache"));
    std::env::set_var("REFACT_DAEMON_CONFIG_DIR", overrides.path().join("config"));

    assert!(!refact_lsp::test_mode::active());
    let cache = home.path().join(".cache").join("refact");
    assert_eq!(paths::cache_root(), cache);
    assert_eq!(paths::daemon_dir(), cache.join("daemon"));
    assert_eq!(
        paths::daemon_config_path(),
        home.path()
            .join(".config")
            .join("refact")
            .join("daemon.yaml")
    );

    // The same build honours them once a test fixture switched test mode on.
    refact_lsp::test_mode::activate();
    assert_eq!(paths::cache_root(), overrides.path().join("cache"));
    assert_eq!(
        paths::daemon_dir(),
        overrides.path().join("cache").join("daemon")
    );
    assert_eq!(
        paths::daemon_config_path(),
        overrides.path().join("config").join("daemon.yaml")
    );
}
