//! The full-soak fixture's readiness barrier when Buddy never starts: within its bound the fixture
//! fails, before measuring anything, and shuts down the engine it started. Shutting a fixture down
//! also closes the process-wide spawn admission, so this check has a process of its own, which
//! installs every runtime the binary does but Buddy. Like the full soak it runs in the perf lane:
//! without `--features perf-tests` this binary is empty.
//!
//! `cargo test -p refact-app --features perf-tests --test full_soak_without_buddy -- chat::perf_harness --include-ignored --test-threads=1 --nocapture`
#![cfg(feature = "perf-tests")]

// Named like core's module, so the perf lane's `chat::perf_harness` filter selects it here too.
mod chat {
    mod perf_harness {
        use std::time::Duration;

        use refact_lsp::chat::perf_harness::run_full_soak_fixture_without_buddy;

        #[test]
        fn full_soak_fixture_fails_without_measuring_when_buddy_does_not_start() {
            // Every runtime the binary (src/main.rs) installs but Buddy, so Buddy never starts.
            refact_python_tool::install();
            refact_tools::install();
            refact_integrations_rt::install();
            refact_agents_rt::install();
            refact_features::install();
            refact_server::install();
            assert!(refact_lsp::wiring::buddy::hooks().is_none());

            let failure = run_full_soak_fixture_without_buddy(Duration::from_millis(100))
                .expect("the fixture fails at its readiness barrier, within its bound");
            assert!(
                failure
                    .error
                    .contains("Buddy's service did not start within 100ms")
                    && failure.error.contains("without measuring"),
                "{}",
                failure.error
            );
            assert!(
                failure.engine_shut_down,
                "the fixture left the engine it started running"
            );
        }
    }
}
