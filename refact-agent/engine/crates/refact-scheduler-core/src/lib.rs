pub mod automation;
pub mod automation_approval;
pub mod cron_expr;
pub mod jitter;
pub mod retry;
pub mod schedule;
pub mod sources;
pub mod store;
pub mod types;

#[cfg(test)]
pub(crate) mod test_support {
    pub(crate) fn tempdir() -> tempfile::TempDir {
        let base = std::env::temp_dir();
        #[cfg(unix)]
        let base = base.canonicalize().expect("canonical temporary directory");
        tempfile::tempdir_in(base).expect("temporary test directory")
    }

    /// This test process's private cache directory, removed when the process exits: the tests
    /// keep their automation runtime state there, never in the user's cache.
    pub(crate) fn process_cache_base() -> std::path::PathBuf {
        static BASE: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        extern "C" fn remove_at_exit() {
            if let Some(base) = BASE.get() {
                let _ = std::fs::remove_dir_all(base.path());
            }
        }
        BASE.get_or_init(|| {
            let base = tempdir();
            #[cfg(unix)]
            unsafe {
                libc::atexit(remove_at_exit);
            }
            base
        })
        .path()
        .to_path_buf()
    }
}
