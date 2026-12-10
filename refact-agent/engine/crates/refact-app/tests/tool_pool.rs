//! The turn-pool benchmark's CI fixture, moved from core's perf harness. The provider is declared
//! only the native tools and `python`, so a model reaches catalog tools from `python` calls, run
//! by the Python tool runtime, a crate above core: the fixture runs here, which installs every
//! runtime the binary does. Like the rest of the perf lane it is a benchmark: without
//! `--features perf-tests` this binary is empty, and it runs single-threaded:
//!
//! `cargo test -p refact-app --features perf-tests --test tool_pool -- chat::perf_harness --include-ignored --test-threads=1 --nocapture`
#![cfg(feature = "perf-tests")]

// Named like core's module, so the perf lane's `chat::perf_harness` filter selects it here too.
mod chat {
    mod perf_harness {
        use refact_lsp::chat::perf_harness::{
            check_tool_pool_timing, enforce_timing, render_json, run_ci_fixture,
            run_tool_pool_ci_fixture, validate_report_json, ConcurrentChatBenchmarkReport,
            HarnessMode, CONCURRENT_CHAT_BENCHMARK_SCHEMA,
        };

        #[test]
        fn tool_pool_fixture_compares_real_legacy_and_pooled_operations() {
            // Every runtime the binary (src/main.rs) installs before the engine starts.
            refact_app::install_runtimes();

            let report = run_tool_pool_ci_fixture().expect("tool pool fixture should run");
            eprintln!(
                "{}",
                serde_json::to_string_pretty(&report).expect("tool pool report serializes")
            );

            assert_eq!(report.variants.len(), 2);
            let legacy = &report.variants[0];
            let pooled = &report.variants[1];
            assert_eq!(legacy.variant, "legacy");
            assert_eq!(pooled.variant, "pooled");
            // The fixture measures one sample per variant; the harness has already rejected any
            // sample whose counters differ from those its workload derives.
            assert_eq!(legacy.counters, report.workload.expected_counters(false));
            assert_eq!(pooled.counters, report.workload.expected_counters(true));
            let chats = usize::from(report.workload.chat_count);
            let catalog_calls = chats * usize::from(report.workload.tool_calls_per_chat);
            for variant in [legacy, pooled] {
                assert_eq!(variant.catalog_acquisition_latency.sample_count, chats);
                assert_eq!(variant.schema_alias_preparation_latency.sample_count, chats);
                assert_eq!(
                    variant.confirmation_preflight_latency.sample_count,
                    catalog_calls
                );
                assert_eq!(variant.execution_lookup_latency.sample_count, catalog_calls);
                assert_eq!(variant.tool_runtime_latency.sample_count, catalog_calls);
                assert_eq!(variant.python_call_latency.sample_count, chats);
            }
            assert!(legacy.warm_schema_alias_preparation_latency.is_none());
            assert_eq!(
                pooled
                    .warm_schema_alias_preparation_latency
                    .as_ref()
                    .map(|latency| latency.sample_count),
                Some(chats)
            );
            assert!(
                report
                    .comparison
                    .catalog_preflight_operation_reduction_percent
                    >= 80.0,
                "{:#?}",
                report.comparison
            );
            check_tool_pool_timing(&report.comparison, enforce_timing())
                .expect("tool pool timing policy and stage consistency");

            // The v2 report the benchmark binary renders, with this fixture's tool-pool report
            // beside a trajectory workload's, validates as one; without a v2 field it does not.
            let full = ConcurrentChatBenchmarkReport {
                schema: CONCURRENT_CHAT_BENCHMARK_SCHEMA,
                mode: HarnessMode::Quick.as_str().to_string(),
                warmup_samples: 0,
                measured_samples: 1,
                workloads: vec![run_ci_fixture().expect("trajectory CI fixture should run")],
                tool_pool_workload: report,
            };
            let rendered = render_json(&full).expect("the full report renders");
            validate_report_json(&rendered).expect("the rendered v2 report validates");
            let mut stale: serde_json::Value =
                serde_json::from_str(&rendered).expect("the rendered report is JSON");
            stale["tool_pool_workload"]["variants"][1]
                .as_object_mut()
                .expect("the pooled variant is an object")
                .remove("python_call_latency");
            assert!(validate_report_json(&stale.to_string()).is_err());
        }
    }
}
