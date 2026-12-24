pub mod automation_api;
pub mod automation_approval;
pub(crate) mod automation_runtime;
pub mod credentials;
pub mod cron_expr;
pub mod delivery;
pub mod exec_action;
pub mod generic_runtime;
pub mod jitter;
pub mod retry;
pub mod runner;
pub mod schedule;
pub mod source_authorization;
pub mod store;
pub mod types;
// Without private permissions, as on Windows, there is no store for the jobs.
#[cfg(all(test, unix))]
mod worktree_tests;

pub use cron_expr::{CronSchedule, human_schedule, next_run_ms as cron_next_run_ms, parse_cron};
pub use runner::{runner_change_notify, session_cron_store, CronRunner, spawn, spawn_if_enabled};
pub use retry::{classify, RetryCategory, RetryConfig};
pub use schedule::{
    missed_run_grace_ms, next_run_ms, recurring_missed_grace_state, MissedRunGraceConfig,
    RecurringMissedGraceState, ScheduleTarget,
};
pub use store::{scheduled_tasks_path, CronStore, InMemoryCronStore, JsonFileCronStore};
pub use types::{
    Action, AgentTarget, CommandSpec, CronCreatePolicy, CronRunRecord, CronTaskResponse, Delivery,
    DeliveryResponse, DEFAULT_MISSED_GRACE_MAX_MS, DEFAULT_MISSED_GRACE_MIN_MS,
    DEFAULT_RECURRING_AUTO_EXPIRE_AFTER_MS, DEFAULT_SCHEDULER_MAX_CONCURRENT_RUNS,
    DEFAULT_SCHEDULER_MAX_JOBS, DURABLE_DISABLED_NOTE, Job, RECENT_RUNS_CAP, SCHEDULER_DISABLE_ENV,
    SCHEDULER_DISABLED_ERROR, SchedulerConfig, Trigger, cron_create_policy, cron_task_response,
    delivery_from_value, delivery_kind, human_schedule_for_trigger, push_from_value, push_schema,
};

pub fn scheduler_timezone() -> chrono_tz::Tz {
    iana_time_zone::get_timezone()
        .ok()
        .and_then(|value| value.parse::<chrono_tz::Tz>().ok())
        .or_else(|| {
            std::env::var("TZ")
                .ok()
                .and_then(|value| value.trim_start_matches(':').parse::<chrono_tz::Tz>().ok())
        })
        .unwrap_or(chrono_tz::UTC)
}

pub async fn active_durable_cron_store(
    gcx: std::sync::Arc<crate::global_context::GlobalContext>,
) -> Result<Option<std::sync::Arc<dyn CronStore>>, String> {
    match crate::files_correction::get_active_project_path(gcx).await {
        None => Ok(None),
        Some(path) => tokio::task::spawn_blocking(move || open_durable_cron_store(path))
            .await
            .map_err(|error| format!("Scheduler storage task failed: {error}"))?
            .map(|store| Some(std::sync::Arc::new(store) as std::sync::Arc<dyn CronStore>)),
    }
}

/// An open that imports legacy jobs can rewrite automations.json, so automation topics recompute.
pub fn open_durable_cron_store(
    project_root: impl AsRef<std::path::Path>,
) -> Result<JsonFileCronStore, String> {
    open_durable_cron_store_signalling(
        project_root,
        &crate::event_bus_core::signals::insight::AUTOMATION_CHANGED,
    )
}

fn open_durable_cron_store_signalling(
    project_root: impl AsRef<std::path::Path>,
    automation_changed: &crate::event_bus_core::keyed::ChangeSignal,
) -> Result<JsonFileCronStore, String> {
    JsonFileCronStore::with_import_notice(project_root, || automation_changed.bump())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;

    use super::*;

    pub(crate) struct EnvGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        pub(crate) fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self {
                key,
                previous,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn memory_store() -> Arc<dyn CronStore> {
        Arc::new(InMemoryCronStore::new())
    }

    #[test]
    #[serial_test::serial(scheduler_env)]
    fn env_disable_skips_runner_spawn() {
        let _guard = EnvGuard::set(SCHEDULER_DISABLE_ENV, "1");
        let config = SchedulerConfig::default().with_startup_overrides(false);

        assert!(!config.enabled);
        assert!(spawn_if_enabled(memory_store(), config.clone()).is_none());
        assert_eq!(
            cron_create_policy(&config, false),
            Err(SCHEDULER_DISABLED_ERROR.to_string())
        );
    }

    #[cfg(not(unix))]
    #[tokio::test]
    async fn non_unix_durable_project_store_fails_closed_without_private_runtime() {
        let project = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![project.path().into()];
        let error = match active_durable_cron_store(gcx).await {
            Ok(_) => panic!("durable store must not open without private runtime permissions"),
            Err(error) => error,
        };
        assert_eq!(error, "private automation runtime permissions unsupported");
        let journal = refact_scheduler_core::automation::AutomationJournal::open(project.path());
        assert_eq!(
            journal.err().as_deref(),
            Some("private automation runtime permissions unsupported")
        );
    }

    #[cfg(not(unix))]
    #[test]
    fn non_unix_credential_store_fails_closed() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        for base in [None, Some(storage.path())] {
            assert_eq!(
                credentials::AutomationCredentialStore::open(project.path(), base)
                    .err()
                    .as_deref(),
                Some("private credential storage unavailable")
            );
        }
    }

    #[test]
    fn disable_durable_forces_session_only() {
        let config = SchedulerConfig {
            disable_durable: true,
            ..SchedulerConfig::default()
        };

        let policy = cron_create_policy(&config, true).unwrap();

        assert_eq!(
            policy,
            CronCreatePolicy {
                durable: false,
                note: Some(DURABLE_DISABLED_NOTE.to_string()),
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn durable_store_open_signals_automation_change_only_for_a_legacy_import() {
        // No test context opens this store: keep its private runtime state out of the user's cache.
        crate::test_mode::activate();
        let signal = crate::event_bus_core::keyed::ChangeSignal::new();
        let fresh = crate::test_paths::tempdir();
        let untouched = signal.subscribe();
        drop(open_durable_cron_store_signalling(fresh.path(), &signal).unwrap());
        assert!(!untouched.has_changed().unwrap());

        let project = crate::test_paths::tempdir();
        let path = scheduled_tasks_path(project.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let job = Job::new_cron_agent_chat(
            "* * * * *".into(),
            "legacy".into(),
            "legacy".into(),
            true,
            true,
            0,
        );
        std::fs::write(&path, serde_json::to_vec(&vec![&job]).unwrap()).unwrap();
        let imported = signal.subscribe();
        drop(open_durable_cron_store_signalling(project.path(), &signal).unwrap());
        assert!(imported.has_changed().unwrap());
        let catalog = refact_scheduler_core::automation::AutomationCatalog::open(project.path())
            .unwrap()
            .read()
            .unwrap();
        let ids: Vec<_> = catalog
            .legacy_jobs
            .iter()
            .map(|legacy| &legacy.id)
            .collect();
        assert_eq!(ids, vec![&job.id]);

        let reopened = signal.subscribe();
        drop(open_durable_cron_store_signalling(project.path(), &signal).unwrap());
        assert!(!reopened.has_changed().unwrap());
    }
}

pub use refact_scheduler_core::sources;
