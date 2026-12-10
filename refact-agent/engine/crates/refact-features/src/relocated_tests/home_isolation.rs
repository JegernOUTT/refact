//! Core's home isolation guard (`refact_lsp::home_isolation_tests`) over the fixtures that moved
//! here with the scheduler.

/// Runs each fixture in a fresh child test process whose HOME is an empty directory: nothing may
/// appear there.
#[cfg(unix)]
#[test]
fn fixtures_leave_an_empty_home_untouched() {
    refact_lsp::home_isolation_tests::assert_fixtures_leave_an_empty_home_untouched(&[
        "scheduler::automation_runtime::tests::automation_runtime_stays_under_the_test_process_root",
        // Opens a durable store directly, without a test context.
        "scheduler::tests::durable_store_open_signals_automation_change_only_for_a_legacy_import",
    ]);
}
