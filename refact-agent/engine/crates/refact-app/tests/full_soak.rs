//! The full-soak benchmark's CI fixture, moved from core's perf harness. The full soak starts every
//! subsystem a running engine has, Buddy included, so it needs every runtime the shipped binary
//! installs, and core's own tests cannot install Buddy, which lives in a crate above core. Like the
//! rest of the perf lane it is a benchmark: without `--features perf-tests` this binary is empty,
//! and it runs single-threaded:
//!
//! `cargo test -p refact-app --features perf-tests --test full_soak -- chat::perf_harness --include-ignored --test-threads=1 --nocapture`
#![cfg(feature = "perf-tests")]

// Named like core's module, so the perf lane's `chat::perf_harness` filter selects it here too.
mod chat {
    mod perf_harness {
        use refact_lsp::chat::perf_harness::{assert_full_soak_invariants, run_full_soak_ci_fixture};

        #[test]
        fn full_soak_ci_fixture_starts_required_subsystems() {
            // Every runtime the binary (src/main.rs) installs before the engine starts.
            refact_python_tool::install();
            refact_tools::install();
            refact_integrations_rt::install();
            refact_agents_rt::install();
            refact_buddy::install();
            refact_server::install();

            let report = run_full_soak_ci_fixture().expect("full soak CI fixture should run");
            eprintln!(
                "{}",
                serde_json::to_string_pretty(&report).expect("full soak report serializes")
            );

            assert_eq!(report.workload.chat_count, 1);
            assert_eq!(report.variants.len(), 2);
            assert_eq!(report.variants[0].variant, "legacy");
            assert_eq!(report.variants[1].variant, "optimized");
            assert!(report.variants[0].rollout_switches.as_all_disabled());
            assert!(report.variants[1].rollout_switches.as_all_enabled());
            assert_full_soak_invariants(
                &report.variants[0].counters,
                &report.variants[0].subsystems,
            )
            .expect("legacy full soak invariants");
            assert_full_soak_invariants(
                &report.variants[1].counters,
                &report.variants[1].subsystems,
            )
            .expect("optimized full soak invariants");
            for variant in &report.variants {
                assert_eq!(
                    variant.tool_call_end_to_end_latency.sample_count,
                    variant.tool_call_stages.accounted_latency.sample_count
                );
                assert_eq!(
                    variant.tool_call_stages.unattributed_latency.sample_count,
                    1
                );
                let process = variant
                    .process_samples
                    .first()
                    .expect("full soak process sample");
                assert!(process.sample_count >= 2);
                assert!(process.cpu_time_delta_us.is_some());
                assert!(process.rss_baseline_bytes.is_some());
                assert!(process.rss_peak_bytes.is_some());
                assert!(process.read_bytes_delta.is_some());
                assert!(process.write_bytes_delta.is_some());
            }
        }
    }
}
