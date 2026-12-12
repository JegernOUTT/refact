use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const DAEMON_DIR_ENV: &str = "REFACT_DAEMON_DIR";
const PROJECT_WORKER_LOG_PREFIX: &str = "project-worker-";

fn home_dir() -> PathBuf {
    home::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// A test's replacement root from `var`. Honoured only in test mode: binaries built with
/// `test-support` (the engines end-to-end tests start) keep the release locations.
#[cfg(any(test, feature = "test-support"))]
fn test_root_override(var: &str) -> Option<PathBuf> {
    if !crate::test_mode::active() {
        return None;
    }
    std::env::var(var).ok().map(PathBuf::from)
}

fn daemon_cache_root() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = test_root_override("REFACT_DAEMON_CACHE_DIR") {
        return path;
    }
    home_dir().join(".cache").join("refact")
}

pub fn cache_root() -> PathBuf {
    daemon_cache_root()
}

fn daemon_config_root() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = test_root_override("REFACT_DAEMON_CONFIG_DIR") {
        return path;
    }
    home_dir().join(".config").join("refact")
}

fn daemon_dir_override() -> Option<PathBuf> {
    std::env::var_os(DAEMON_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub fn daemon_dir() -> PathBuf {
    daemon_dir_override().unwrap_or_else(|| daemon_cache_root().join("daemon"))
}

pub fn lock_path() -> PathBuf {
    daemon_dir().join("daemon.lock")
}

pub fn daemon_json_path() -> PathBuf {
    daemon_dir().join("daemon.json")
}

pub fn events_jsonl_path() -> PathBuf {
    daemon_dir().join("events.jsonl")
}

pub fn rotated_events_jsonl_path() -> PathBuf {
    daemon_dir().join("events.jsonl.1")
}

pub fn logs_dir() -> PathBuf {
    daemon_dir().join("logs")
}

pub fn daemon_log_path() -> PathBuf {
    logs_dir().join("daemon.log")
}

pub fn project_worker_log_path(daemon_dir: &Path, id: &str, root: &Path) -> PathBuf {
    let mut digest = Sha256::new();
    digest.update(b"refact-project-worker-log-v1\0");
    digest.update((id.len() as u64).to_be_bytes());
    digest.update(id.as_bytes());
    digest.update(root.as_os_str().as_encoded_bytes());
    let key = hex::encode(digest.finalize());
    daemon_dir
        .join("logs")
        .join(format!("{PROJECT_WORKER_LOG_PREFIX}{key}.log"))
}

pub fn is_project_worker_log_name(name: &str) -> bool {
    let Some((key, suffix)) = name
        .strip_prefix(PROJECT_WORKER_LOG_PREFIX)
        .and_then(|name| name.split_once(".log"))
    else {
        return false;
    };
    key.len() == 64
        && key.bytes().all(|b| b.is_ascii_hexdigit())
        && (suffix.is_empty()
            || suffix.strip_prefix('.').is_some_and(|rotation| {
                !rotation.is_empty() && rotation.bytes().all(|b| b.is_ascii_digit())
            }))
}

pub fn projects_json_path() -> PathBuf {
    daemon_dir().join("projects.json")
}

pub fn daemon_config_path() -> PathBuf {
    daemon_dir_override()
        .map(|path| path.join("daemon.yaml"))
        .unwrap_or_else(|| daemon_config_root().join("daemon.yaml"))
}

pub fn multiuser_config_path() -> std::io::Result<PathBuf> {
    std::path::absolute(daemon_config_path().with_file_name("multiuser.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &std::path::Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self {
                key,
                previous,
            }
        }
    }

    #[test]
    #[serial(daemon)]
    fn account_store_uses_the_config_override_not_the_cache() {
        let cfg = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let _dir = EnvVarGuard::set(DAEMON_DIR_ENV, Path::new(""));
        let _config = EnvVarGuard::set("REFACT_DAEMON_CONFIG_DIR", cfg.path());
        let _cache = EnvVarGuard::set("REFACT_DAEMON_CACHE_DIR", cache.path());
        assert_eq!(
            multiuser_config_path().unwrap(),
            cfg.path().join("multiuser.json")
        );
        assert!(!multiuser_config_path().unwrap().exists());
    }

    #[test]
    #[serial(daemon)]
    fn relative_daemon_directory_opens_the_same_off_mode_store() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let relative = Path::new(dir.path().file_name().unwrap());
        let _guard = EnvVarGuard::set(DAEMON_DIR_ENV, relative);
        let path = multiuser_config_path().unwrap();
        assert_eq!(
            path,
            std::path::absolute(relative)
                .unwrap()
                .join("multiuser.json")
        );
        let accounts = refact_auth_core::AccountStore::new(path.clone()).unwrap();
        assert_eq!(
            accounts.state().unwrap().mode(),
            refact_auth_core::MultiUserMode::Off
        );
        assert!(!path.exists());
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    #[serial(daemon)]
    fn daemon_dir_env_override_isolates_daemon_state_paths() {
        let tempdir = tempfile::tempdir().unwrap();
        let _guard = EnvVarGuard::set(DAEMON_DIR_ENV, tempdir.path());
        assert_eq!(daemon_dir(), tempdir.path());
        assert_eq!(daemon_json_path(), tempdir.path().join("daemon.json"));
        assert_eq!(projects_json_path(), tempdir.path().join("projects.json"));
        assert_eq!(lock_path(), tempdir.path().join("daemon.lock"));
        assert_eq!(events_jsonl_path(), tempdir.path().join("events.jsonl"));
        assert_eq!(
            rotated_events_jsonl_path(),
            tempdir.path().join("events.jsonl.1")
        );
        assert_eq!(
            daemon_log_path(),
            tempdir.path().join("logs").join("daemon.log")
        );
        assert_eq!(daemon_config_path(), tempdir.path().join("daemon.yaml"));
        assert_eq!(
            multiuser_config_path().unwrap(),
            tempdir.path().join("multiuser.json")
        );
    }
}
