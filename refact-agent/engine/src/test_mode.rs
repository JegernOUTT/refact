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
    #[cfg(not(test))]
    ACTIVE.store(true, std::sync::atomic::Ordering::Release);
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

#[cfg(test)]
mod tests {
    #[test]
    fn core_tests_always_run_in_test_mode() {
        assert!(super::active());
        super::activate();
        assert!(super::active());
    }
}
