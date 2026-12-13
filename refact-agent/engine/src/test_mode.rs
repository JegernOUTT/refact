//! Test-only behaviour that production code switches on at run time.
//!
//! A few production paths behave differently in tests: hooks never come from the developer's
//! `~/.claude` and `gh` is never started. Core's own tests (`cfg(test)`) always run that way.
//! Code built with core's `test-support` feature runs that way only after a test fixture calls
//! [`activate`]: `cargo test --workspace` turns `test-support` on for every binary it builds,
//! including the engines that end-to-end tests start, and those must behave like production.

#[cfg(all(feature = "test-support", not(test)))]
static ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Switches this process to test behaviour. Test fixtures call it (`make_test_gcx` does);
/// nothing in production does.
#[cfg(any(test, feature = "test-support"))]
pub fn activate() {
    // Set up before test mode is switched on, so no thread sees test mode while the user's
    // cache is in use.
    isolate_private_runtime();
    #[cfg(not(test))]
    ACTIVE.store(true, std::sync::atomic::Ordering::Release);
}

/// Keeps the private automation runtime state (journals, leases, credentials) of this test
/// process under its own temporary root, never in the user's cache directory, without switching
/// to test behaviour. [`activate`] does this too; a test binary whose in-process engines must
/// otherwise behave like production calls this instead.
#[cfg(any(test, feature = "test-support"))]
pub fn isolate_private_runtime() {
    refact_scheduler_core::automation::use_test_cache_base(
        &crate::test_tmp::process_root().join("automation-runtime"),
    );
}

/// Whether production code takes its test branches: always in core's own tests, after
/// [`activate`] with `test-support`, never otherwise.
pub fn active() -> bool {
    #[cfg(test)]
    {
        true
    }
    #[cfg(all(feature = "test-support", not(test)))]
    {
        ACTIVE.load(std::sync::atomic::Ordering::Acquire)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        false
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn run_in_isolated_process() -> bool {
    use std::time::Duration;
    const CHILD: &str = "REFACT_TEST_ISOLATED_CASE";
    let thread = std::thread::current();
    let name = thread.name().expect("named libtest thread");
    assert!(name.contains("::"), "expected a libtest case name: {name}");
    if let Some(expected) = std::env::var_os(CHILD) {
        assert_eq!(expected, name);
        return false;
    }

    let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", name, "--test-threads=1", "--color=never"])
        .env(CHILD, name)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(300), command.output())
        .await
        .unwrap_or_else(|_| panic!("isolated test timed out: {name}"))
        .expect("run isolated test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success()
            && stdout.contains(name)
            && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "isolated test {name} exited with {}:\n{stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn core_tests_always_run_in_test_mode() {
        assert!(super::active());
        super::activate();
        assert!(super::active());
    }
}
