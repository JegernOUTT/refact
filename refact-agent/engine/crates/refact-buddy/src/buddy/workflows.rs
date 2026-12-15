use crate::buddy::slot::BuddySlotExt;
use std::future::Future;

use chrono::Utc;

pub use refact_buddy_core::workflows::*;

use crate::app_state::AppState;
use crate::wiring::buddy::{WorkflowEnd, WorkflowRun};
use crate::buddy::actor::BuddyService;
use super::types::BuddyActivity;

// workflow_failure_summary and workflow_failure_report moved to refact_buddy_core::workflows
// (re-exported above).

/// Maps internal workflow IDs to canonical Buddy signal_type names.
/// The GUI uses these names in its signal catalog.
pub fn canonical_signal_type(workflow_id: &str) -> &str {
    match workflow_id {
        "commit_message" | "commit_msg" => "commit_msg",
        "compress_trajectory" | "compression" => "compression",
        "memo_extraction" | "memory_extract" => "memory_extract",
        "kg_enrich" | "kg_deprecate" | "knowledge_update" => "knowledge_update",
        "title_generating" | "title_generation" => "title_generating",
        "follow_up" => "generating",
        other => other,
    }
}

// moved to crate::wiring::buddy, where core's workflows build them
pub use crate::wiring::buddy::{WorkflowReport, WorkflowReportScope};

#[cfg(test)]
pub(crate) async fn buddy_wrap_workflow_report<T, F, Fut>(
    gcx: AppState,
    workflow_id: &str,
    icon: &str,
    xp: u64,
    summary_fn: impl Fn(&T) -> String,
    scope: WorkflowReportScope,
    report_fn: impl FnOnce(&Result<T, String>) -> WorkflowReport,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let run = begin_workflow(gcx, workflow_id, icon, xp, Some(scope)).await?;
    crate::wiring::buddy::finish_workflow(
        run,
        summary_fn,
        |result| Some(report_fn(result)),
        workflow_fn,
    )
    .await
}

pub async fn buddy_wrap_workflow<T, F, Fut>(
    gcx: AppState,
    workflow_id: &str,
    icon: &str,
    xp: u64,
    summary_fn: impl Fn(&T) -> String,
    workflow_fn: F,
) -> Result<T, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let run = begin_workflow(gcx, workflow_id, icon, xp, None).await?;
    crate::wiring::buddy::finish_workflow(run, summary_fn, |_| None, workflow_fn).await
}

/// Begins recording workflow `workflow_id`: validates it, records its start in the outcome store
/// and shows that it runs. Fails, and the workflow must not run, when the start cannot be
/// persisted.
pub(crate) async fn begin_workflow(
    gcx: AppState,
    workflow_id: &str,
    icon: &str,
    _xp: u64,
    scope: Option<WorkflowReportScope>,
) -> Result<Box<dyn WorkflowRun>, String> {
    if !crate::buddy::actor::validate_workflow_id(workflow_id) {
        return Err(format!("invalid workflow_id: {workflow_id}"));
    }

    let label = workflow_label(workflow_id);
    let signal_type = canonical_signal_type(workflow_id);
    let dedupe_key = format!("workflow_{}", workflow_id);
    let mut started = crate::buddy::actor::make_runtime_event(
        signal_type,
        &format!("Running {}...", label),
        "system",
        &dedupe_key,
        "started",
        None,
    );
    started.speech_text = Some(format!("I'm working on {}...", label));
    started.scene = Some("working".to_string());
    started.persistent = true;
    let outcome_runtime = {
        let buddy = gcx.buddy.buddy.service().lock().await;
        buddy
            .as_ref()
            .and_then(|service| service.outcome_runtime.clone())
    };
    let outcome_start = outcome_runtime.as_ref().map(|runtime| {
        let mut start = runtime.start_workflow(workflow_id, Utc::now().to_rfc3339());
        if let Some(scope) = scope {
            start.coverage = scope.observed_scope;
            start.input_fingerprint = scope.input_fingerprint;
        }
        start
    });
    if let (Some(runtime), Some(start)) = (&outcome_runtime, &outcome_start) {
        runtime
            .begin_workflow(start.clone())
            .await
            .map_err(|error| {
                format!("Workflow start could not be persisted; workflow was not run: {error}")
            })?;
    }

    crate::buddy::actor::buddy_enqueue_event(gcx.clone(), started).await;
    Ok(Box::new(BuddyWorkflowRun {
        gcx,
        workflow_id: workflow_id.to_string(),
        icon: icon.to_string(),
        label: label.to_string(),
        dedupe_key,
        outcome_runtime,
        outcome_start,
    }))
}

/// A workflow run [`begin_workflow`] began.
struct BuddyWorkflowRun {
    gcx: AppState,
    workflow_id: String,
    icon: String,
    label: String,
    dedupe_key: String,
    outcome_runtime: Option<super::outcome_runtime::OutcomeRuntime>,
    outcome_start: Option<super::outcome_runtime::WorkflowOutcomeStart>,
}

#[async_trait::async_trait]
impl WorkflowRun for BuddyWorkflowRun {
    /// Only a run whose start is recorded in the outcome store publishes a report, and never a
    /// housekeeping one (the conditions `buddy_wrap_workflow_inner` built its report under).
    fn publishes_report(&self) -> bool {
        self.outcome_runtime.is_some()
            && self.outcome_start.is_some()
            && !workflow_visibility(&self.workflow_id).is_housekeeping()
    }

    /// Records the outcome and the activity of the run; fails when the outcome could not be
    /// persisted, and then the workflow's result must not be trusted as published.
    async fn finish(self: Box<Self>, end: WorkflowEnd) -> Result<(), String> {
        let BuddyWorkflowRun {
            gcx,
            workflow_id,
            icon,
            label,
            dedupe_key,
            outcome_runtime,
            outcome_start,
        } = *self;
        let workflow_id = workflow_id.as_str();
        let icon = icon.as_str();
        let success = end.error.is_none();
        let summary = end.summary;
        finish_run(
            gcx,
            workflow_id,
            icon,
            &label,
            dedupe_key,
            outcome_runtime,
            outcome_start,
            success,
            summary,
            end.error,
            end.report,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_run(
    gcx: AppState,
    workflow_id: &str,
    icon: &str,
    label: &str,
    dedupe_key: String,
    outcome_runtime: Option<super::outcome_runtime::OutcomeRuntime>,
    outcome_start: Option<super::outcome_runtime::WorkflowOutcomeStart>,
    success: bool,
    summary: String,
    error: Option<String>,
    report: Option<WorkflowReport>,
) -> Result<(), String> {
    if let (Some(runtime), Some(start)) = (outcome_runtime, outcome_start) {
        // A housekeeping workflow's terminal result never becomes a per-run work
        // item. The outcome is still recorded; the Desk stays empty until the
        // loop is durably blocked.
        let run_id = start.run_id.clone();
        let report = if workflow_visibility(workflow_id).is_housekeeping() {
            None
        } else {
            report
        };
        let retained_report = super::jobs::autonomous_chats::redact_and_cap_text(
            report
                .as_ref()
                .map(|report| report.body.as_str())
                .unwrap_or(&summary),
            24_000,
        );
        use super::outcome_runtime::PendingWorkflowPublication;
        let terminal = match error.as_ref() {
            None => super::outcome_runtime::WorkflowTerminal::Inconclusive,
            Some(error) => terminal_from_workflow_result(&Err(error.clone())),
        };
        let pending = if workflow_visibility(workflow_id).is_housekeeping() {
            PendingWorkflowPublication::Housekeeping {
                blocked: runtime.record_housekeeping_terminal(workflow_id, &terminal),
                start,
                terminal,
                category: error
                    .as_ref()
                    .map(|error| WorkflowFailureCategory::classify(error)),
            }
        } else if let Some(report) = report {
            PendingWorkflowPublication::Report {
                start,
                title: report.title,
                body: report.body,
                evidence: report.evidence,
                terminal: report.terminal,
            }
        } else {
            PendingWorkflowPublication::Report {
                title: super::outcome_runtime::workflow_result_title(label, &terminal),
                start,
                body: if summary.trim().is_empty() {
                    "The workflow returned no readable summary.".into()
                } else {
                    summary.clone()
                },
                evidence: vec![],
                terminal,
            }
        };
        if let Err(error) = pending.publish(&runtime).await {
            let retention = match runtime.retain_pending_publication(pending) {
                Ok(()) => {
                    "Publication retained in memory for explicit retry; not durable across restart"
                        .to_string()
                }
                Err(error) => format!("Publication not retained in memory: {error}"),
            };
            crate::buddy::actor::buddy_complete_event(gcx.clone(), &dedupe_key, "failed").await;
            let retained = format!(
                "Workflow {workflow_id}; run {run_id}; publication blocked. Execution success: {success}. {retention}. Do not automatically rerun side effects.\nExecution summary: {}\n\n{retained_report}",
                super::jobs::autonomous_chats::redact_and_cap_text(&summary, 1_000),
            );
            let roots = crate::files_correction::get_project_dirs(gcx.gcx.clone()).await;
            if let Some(root) = roots.first() {
                BuddyService::append_workflow_transcript_to_path(
                    &gcx.buddy.buddy_events_tx,
                    root,
                    workflow_id,
                    &retained,
                    false,
                )
                .await;
            }
            let error = super::jobs::autonomous_chats::redact_and_cap_text(&error, 1_000);
            return Err(format!(
                "Workflow result could not be persisted; execution may have completed. Do not automatically rerun side effects: {error}\n{retained}"
            ));
        }
    }

    let failure_report = error
        .as_ref()
        .map(|error| workflow_failure_report(workflow_id, error, None));

    let buddy_arc = gcx.buddy.buddy.service().clone();
    let events_tx = gcx.buddy.buddy_events_tx.clone();
    let project_dirs = crate::files_correction::get_project_dirs(gcx.gcx.clone()).await;
    let project_root = project_dirs.into_iter().next();
    let workflow_id_owned = workflow_id.to_string();
    let icon_owned = icon.to_string();

    let handle = tokio::spawn(async move {
        let activity = BuddyActivity {
            icon: icon_owned,
            title: summary.clone(),
            description: String::new(),
            timestamp: Utc::now().to_rfc3339(),
            activity_type: "workflow".to_string(),
            chat_id: None,
            failure_category: None,
            failure_summary: None,
        };

        let mut failure_write = None;
        let mut recovery_runtime = None;
        {
            let mut buddy = buddy_arc.lock().await;
            if let Some(svc) = buddy.as_mut() {
                svc.complete_runtime_event(&dedupe_key, "completed");
                if success {
                    recovery_runtime = svc.record_provider_rate_limit_recovery();
                    svc.add_activity(activity);
                    let now = Utc::now().to_rfc3339();
                    if let Some(ws) = svc
                        .state
                        .workflow_summaries
                        .iter_mut()
                        .find(|ws| ws.workflow_id == workflow_id_owned)
                    {
                        ws.run_count = ws.run_count.saturating_add(1);
                        ws.last_run = Some(now.clone());
                        ws.last_outcome = Some("success".to_string());
                        ws.failure_category = None;
                        ws.failure_summary = None;
                    } else {
                        svc.state.workflow_summaries.push(
                            crate::buddy::types::BuddyWorkflowSummary {
                                workflow_id: workflow_id_owned.clone(),
                                last_run: Some(now.clone()),
                                run_count: 1,
                                last_outcome: Some("success".to_string()),
                                failure_category: None,
                                failure_summary: None,
                                ..Default::default()
                            },
                        );
                    }
                    svc.dirty = true;
                    let _ = svc
                        .events_tx
                        .send(crate::buddy::events::BuddyEvent::StateUpdated {
                            state: svc.state.clone(),
                        });
                } else if let Some(report) = failure_report.as_ref() {
                    failure_write = svc.record_workflow_failure_report(report.clone());
                } else {
                    tracing::warn!(
                        "buddy: workflow {} failed without a failure report",
                        workflow_id_owned
                    );
                }
            }
        }

        if let Some(runtime) = recovery_runtime {
            if let Err(error) = runtime.clear_provider_rate_limit_work().await {
                tracing::warn!(%error, "buddy: provider rate-limit recovery was not persisted");
            }
        }

        if let Some((path, report)) = failure_write {
            BuddyService::append_workflow_failure_transcript(&events_tx, &path, &report).await;
        } else if let (false, Some(report), Some(root)) =
            (success, failure_report.as_ref(), project_root.as_ref())
        {
            let path = root.join(format!(
                ".refact/buddy/chats/workflows/{}.json",
                report.workflow_id
            ));
            BuddyService::append_workflow_failure_transcript(&events_tx, &path, report).await;
        } else if let Some(ref root) = project_root {
            BuddyService::append_workflow_transcript_to_path(
                &events_tx,
                root,
                &workflow_id_owned,
                &summary,
                success,
            )
            .await;
        }
    });

    let untracked_handle = {
        let mut buddy = gcx.buddy.buddy.service().lock().await;
        if let Some(svc) = buddy.as_mut() {
            svc.track_background_task(handle);
            None
        } else {
            Some(handle)
        }
    };
    if let Some(handle) = untracked_handle {
        let _ = handle.await;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buddy::events::BuddyEvent;
    use tokio::sync::broadcast::{self, error::TryRecvError};

    #[tokio::test]
    async fn workflow_transcript_notifies_once_per_successful_write() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = broadcast::channel(8);
        let path = dir
            .path()
            .join(".refact/buddy/chats/workflows/commit_message.json");

        let written = BuddyService::append_workflow_transcript_to_path(
            &tx,
            dir.path(),
            "commit_message",
            "Drafted a message",
            true,
        )
        .await;
        assert!(written);
        assert!(matches!(
            rx.try_recv(),
            Ok(BuddyEvent::ConversationsChanged)
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(path.is_file());

        let report = workflow_failure_report("commit_message", "context canceled", None);
        assert!(BuddyService::append_workflow_failure_transcript(&tx, &path, &report).await);
        assert!(matches!(
            rx.try_recv(),
            Ok(BuddyEvent::ConversationsChanged)
        ));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        let transcript: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(transcript["entries"].as_array().unwrap().len(), 2);
        assert_eq!(transcript["entries"][1]["success"], false);
    }

    #[tokio::test]
    async fn rejected_or_failed_workflow_transcript_does_not_notify() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = broadcast::channel(8);
        let written = BuddyService::append_workflow_transcript_to_path(
            &tx,
            dir.path(),
            "",
            "Invalid ID",
            true,
        )
        .await;
        assert!(!written);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        assert!(!dir.path().join(".refact").exists());

        let path = dir
            .path()
            .join(".refact/buddy/chats/workflows/commit_message.json");
        tokio::fs::create_dir_all(&path).await.unwrap();
        let written = BuddyService::append_workflow_transcript_to_path(
            &tx,
            dir.path(),
            "commit_message",
            "Drafted a message",
            true,
        )
        .await;
        assert!(!written);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        let report = workflow_failure_report("commit_message", "context canceled", None);
        assert!(!BuddyService::append_workflow_failure_transcript(&tx, &path, &report).await);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    async fn isolated_app() -> (
        tempfile::TempDir,
        AppState,
        super::super::outcome_runtime::OutcomeRuntime,
    ) {
        use refact_buddy_core::operator_types::{ProjectIdentity, WorkerIdentity};
        let parent = dunce::canonicalize(std::env::temp_dir()).unwrap();
        let dir = tempfile::tempdir_in(parent).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![dir.path().to_path_buf()];
        let runtime = super::super::outcome_runtime::OutcomeRuntime::open(
            dir.path(),
            ProjectIdentity {
                project_id: "workflow-test".into(),
                canonical_root: dir.path().to_string_lossy().into_owned(),
            },
            WorkerIdentity {
                worker_id: "worker".into(),
                engine_instance_id: "engine".into(),
                epoch: 1,
            },
        )
        .unwrap();
        let (tx, _) = tokio::sync::broadcast::channel(16);
        let mut service = crate::buddy::actor::BuddyService::new(
            dir.path().to_path_buf(),
            crate::buddy::state::default_buddy_state(),
            crate::buddy::settings::BuddySettings::default(),
            Vec::new(),
            crate::buddy::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        );
        service.outcome_runtime = Some(runtime.clone());
        *app.buddy.buddy.service().lock().await = Some(service);
        (dir, app, runtime)
    }

    async fn drain_side_effects(app: &AppState) {
        let tasks = app
            .buddy
            .buddy
            .service()
            .lock()
            .await
            .as_mut()
            .unwrap()
            .take_background_tasks();
        for task in tasks {
            task.await.unwrap();
        }
    }

    fn typed_report(body: String) -> WorkflowReport {
        WorkflowReport {
            title: "Trusted proposal".into(),
            body,
            terminal: super::super::outcome_runtime::WorkflowTerminal::Completed,
            evidence: vec![],
        }
    }

    fn typed_scope() -> WorkflowReportScope {
        WorkflowReportScope {
            observed_scope: "Proposal only; no application or verification".into(),
            input_fingerprint: "sha256:exact-input".into(),
        }
    }

    #[tokio::test]
    async fn typed_wrapper_publishes_full_report_and_preserves_legacy_summary() {
        use refact_buddy_core::operator_types::RunStatus;
        let (dir, app, runtime) = isolated_app().await;
        let message = "Subject\n\nDetailed proposal body".to_string();
        let result = buddy_wrap_workflow_report(
            app.clone(),
            "commit_message",
            "x",
            0,
            |_: &String| "Legacy summary".into(),
            typed_scope(),
            |result| typed_report(result.as_ref().unwrap().clone()),
            || async { Ok(message.clone()) },
        )
        .await;
        assert_eq!(result, Ok(message.clone()));
        drain_side_effects(&app).await;
        let work = runtime
            .list_work_items(None, 10)
            .await
            .unwrap()
            .entries
            .remove(0)
            .value;
        let artifact = runtime
            .get_artifact_revision(work.current_artifact_id.unwrap(), None)
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(artifact.title, "Trusted proposal");
        assert_eq!(artifact.body, message);
        let outcome = runtime
            .list_work_outcomes(work.id, None, 10)
            .await
            .unwrap()
            .entries
            .remove(0)
            .value;
        assert_eq!(outcome.status, RunStatus::Completed);
        assert_eq!(outcome.input_fingerprint, "sha256:exact-input");
        assert_eq!(
            outcome.coverage,
            "Proposal only; no application or verification"
        );
        assert!(outcome.effects.is_empty());
        assert!(artifact.proposed_action_ids.is_empty());
        let transcript: serde_json::Value = serde_json::from_str(
            &tokio::fs::read_to_string(
                dir.path()
                    .join(".refact/buddy/chats/workflows/commit_message.json"),
            )
            .await
            .unwrap(),
        )
        .unwrap();
        assert_eq!(transcript["entries"][0]["output_summary"], "Legacy summary");
        runtime.shutdown().await;
    }

    /// The report callback runs where it ran before Buddy moved out of core: for a run whose start
    /// the outcome store recorded, and never for a housekeeping one.
    #[tokio::test]
    async fn the_report_callback_runs_only_for_a_recorded_user_facing_run() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let report = |result: &Result<String, String>| {
            calls.fetch_add(1, Ordering::SeqCst);
            typed_report(result.clone().unwrap_or_default())
        };

        // No Buddy service runs, so no outcome store records the run.
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let unrecorded = buddy_wrap_workflow_report(
            AppState::from_gcx(gcx).await,
            "commit_message",
            "x",
            0,
            |output: &String| output.clone(),
            typed_scope(),
            report,
            || async { Ok("drafted".to_string()) },
        )
        .await;
        assert_eq!(unrecorded, Ok("drafted".to_string()));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A recorded housekeeping run publishes no report either.
        let (_dir, app, runtime) = isolated_app().await;
        let housekeeping = buddy_wrap_workflow_report(
            app.clone(),
            "memo_extraction",
            "x",
            0,
            |output: &String| output.clone(),
            typed_scope(),
            report,
            || async { Ok("swept".to_string()) },
        )
        .await;
        assert_eq!(housekeeping, Ok("swept".to_string()));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // A recorded user-facing run builds its report, once.
        let reported = buddy_wrap_workflow_report(
            app.clone(),
            "commit_message",
            "x",
            0,
            |output: &String| output.clone(),
            typed_scope(),
            report,
            || async { Ok("drafted".to_string()) },
        )
        .await;
        assert_eq!(reported, Ok("drafted".to_string()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drain_side_effects(&app).await;
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn compatibility_wrapper_never_infers_no_change_or_completed() {
        use refact_buddy_core::operator_types::RunStatus;
        let (_dir, app, runtime) = isolated_app().await;
        for summary in ["", "No changes needed; completed successfully"] {
            let result = buddy_wrap_workflow(
                app.clone(),
                "commit_message",
                "x",
                0,
                |_| summary.into(),
                || async { Ok::<_, String>(42) },
            )
            .await;
            assert_eq!(result, Ok(42));
            drain_side_effects(&app).await;
        }
        let work = runtime
            .list_work_items(None, 10)
            .await
            .unwrap()
            .entries
            .remove(0)
            .value;
        let outcomes = runtime.list_work_outcomes(work.id, None, 10).await.unwrap();
        assert_eq!(outcomes.entries.len(), 2);
        assert!(outcomes
            .entries
            .iter()
            .all(|entry| entry.value.status == RunStatus::Inconclusive));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn wrapper_start_persistence_failure_does_not_run_or_publish_success() {
        let (_dir, app, runtime) = isolated_app().await;
        runtime.shutdown().await;
        let called = std::sync::atomic::AtomicBool::new(false);
        let result = buddy_wrap_workflow_report(
            app.clone(),
            "commit_message",
            "x",
            0,
            |_| "Legacy summary".into(),
            typed_scope(),
            |_| typed_report("Report cannot be stored".into()),
            || async {
                called.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok::<_, String>("original value".to_string())
            },
        )
        .await;
        assert!(result.unwrap_err().contains("workflow was not run"));
        assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
        assert!(app
            .buddy
            .buddy
            .service()
            .lock()
            .await
            .as_ref()
            .unwrap()
            .runtime_queue
            .items
            .is_empty());
        assert!(app
            .buddy
            .buddy
            .service()
            .lock()
            .await
            .as_ref()
            .unwrap()
            .state
            .workflow_summaries
            .is_empty());
    }

    #[tokio::test]
    async fn wrapper_terminal_persistence_failure_does_not_publish_success_or_rerun() {
        let (_dir, app, runtime) = isolated_app().await;
        let called = std::sync::atomic::AtomicUsize::new(0);
        let result = buddy_wrap_workflow_report(
            app.clone(),
            "commit_message",
            "x",
            0,
            |_| "Legacy summary".into(),
            typed_scope(),
            |_| typed_report("Retain this assessment".into()),
            || async {
                called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                runtime.shutdown().await;
                Ok::<_, String>("original value".to_string())
            },
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("Do not automatically rerun side effects"));
        assert!(error.contains("Retain this assessment"));
        assert!(error.contains("not durable across restart"));
        let pending = runtime.pending_publications().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].workflow_id, "commit_message");
        assert!(error.contains(&pending[0].run_id));
        assert!(runtime
            .retry_pending_publication(&pending[0].run_id)
            .await
            .is_err());
        assert_eq!(runtime.pending_publications().unwrap().len(), 1);
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 1);
        let buddy = app.buddy.buddy.service().lock().await;
        assert!(buddy.as_ref().unwrap().state.workflow_summaries.is_empty());
        assert!(buddy.as_ref().unwrap().state.recent_activities.is_empty());
        assert!(buddy
            .as_ref()
            .unwrap()
            .runtime_queue
            .items
            .iter()
            .all(|event| event.status != "started"));
    }

    #[tokio::test]
    async fn pending_publication_explicit_retry_publishes_retained_report_only_once() {
        use super::super::outcome_runtime::PendingWorkflowPublication;
        let (_dir, _app, runtime) = isolated_app().await;
        let start = runtime.start_workflow("commit_message", Utc::now().to_rfc3339());
        let run_id = start.run_id.clone();
        runtime.begin_workflow(start.clone()).await.unwrap();
        let pending = PendingWorkflowPublication::Report {
            start,
            title: "Retained title".into(),
            body: "Retained full body".into(),
            evidence: vec![],
            terminal: super::super::outcome_runtime::WorkflowTerminal::Completed,
        };
        runtime.retain_pending_publication(pending.clone()).unwrap();
        runtime.retain_pending_publication(pending).unwrap();
        runtime.retry_pending_publication(&run_id).await.unwrap();
        assert!(runtime.pending_publications().unwrap().is_empty());
        assert!(runtime.retry_pending_publication(&run_id).await.is_err());
        let outcome = runtime
            .get_run_outcome(run_id)
            .await
            .unwrap()
            .unwrap()
            .value;
        let work = runtime
            .get_work_item(outcome.work_id)
            .await
            .unwrap()
            .unwrap()
            .value;
        let artifact = runtime
            .get_artifact_revision(work.current_artifact_id.unwrap(), None)
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(artifact.body, "Retained full body");
        assert_eq!(work.current_artifact_revision, Some(1));
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn housekeeping_publication_retries_do_not_count_as_new_executions() {
        use super::super::outcome_runtime::{PendingWorkflowPublication, WorkflowTerminal};
        let (_dir, _app, runtime) = isolated_app().await;
        let start = runtime.start_workflow("memo_extraction", Utc::now().to_rfc3339());
        let run_id = start.run_id.clone();
        let terminal = WorkflowTerminal::Failed {
            failure_class: Some("provider_transient".into()),
        };
        let pending = PendingWorkflowPublication::Housekeeping {
            blocked: runtime.record_housekeeping_terminal("memo_extraction", &terminal),
            start,
            terminal: terminal.clone(),
            category: Some(WorkflowFailureCategory::ProviderTransient),
        };
        runtime.shutdown().await;
        assert!(pending.publish(&runtime).await.is_err());
        runtime.retain_pending_publication(pending).unwrap();
        for _ in 0..2 {
            assert!(runtime.retry_pending_publication(&run_id).await.is_err());
        }
        for _ in 1..refact_buddy_core::workflows::HOUSEKEEPING_BLOCK_THRESHOLD - 1 {
            assert!(!runtime.record_housekeeping_terminal("memo_extraction", &terminal));
        }
        assert!(runtime.record_housekeeping_terminal("memo_extraction", &terminal));
    }

    async fn wait_for_workflow_side_effects() {
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    // ---- R-5: memo_extraction is housekeeping ----------------------------

    /// Drive the housekeeping wrapper once with a fixed outcome.
    async fn run_memo_extraction(app: &AppState, outcome: Result<usize, String>) {
        let expected = outcome.clone();
        let result = buddy_wrap_workflow(
            app.clone(),
            "memo_extraction",
            "🧠",
            8,
            |memos: &usize| format!("Memory extracted: {memos} memos"),
            || async move { outcome },
        )
        .await;
        assert_eq!(result, expected);
        drain_side_effects(app).await;
    }

    async fn work_items(
        runtime: &super::super::outcome_runtime::OutcomeRuntime,
    ) -> Vec<refact_buddy_core::operator_types::WorkItem> {
        runtime
            .list_work_items(None, 100)
            .await
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.value)
            .collect()
    }

    /// Items the user would actually see: anything not already terminal.
    async fn visible_work_items(
        runtime: &super::super::outcome_runtime::OutcomeRuntime,
    ) -> Vec<refact_buddy_core::operator_types::WorkItem> {
        use refact_buddy_core::operator_types::WorkItemState;
        work_items(runtime)
            .await
            .into_iter()
            .filter(|item| {
                !matches!(
                    item.state,
                    WorkItemState::Cancelled | WorkItemState::Delivered
                )
            })
            .collect()
    }

    fn rate_limit_error() -> String {
        "OpenAI API error (429): rate_limit_exceeded".to_string()
    }

    #[tokio::test]
    async fn housekeeping_run_creates_no_work_item() {
        let (_dir, app, runtime) = isolated_app().await;
        for memos in [7usize, 6, 8] {
            run_memo_extraction(&app, Ok(memos)).await;
        }

        // Zero Desk rows, zero artifact revisions.
        assert!(
            work_items(&runtime).await.is_empty(),
            "a successful housekeeping run published a work item"
        );
        let subject = super::super::outcome_runtime::housekeeping_subject(
            &runtime.project(),
            "memo_extraction",
        )
        .unwrap();
        assert!(runtime
            .list_artifact_revisions(subject.artifact_id(), None, 100)
            .await
            .unwrap()
            .entries
            .is_empty());

        // Accountability is preserved: every run still recorded a RunOutcome.
        assert_eq!(
            recorded_run_outcomes(&runtime).await,
            3,
            "housekeeping outcomes were not recorded"
        );
        runtime.shutdown().await;
    }

    /// Count of persisted `RunOutcome` rows. Housekeeping outcomes have no work
    /// item to list them under, which is the point, so count them at the store.
    async fn recorded_run_outcomes(runtime: &super::super::outcome_runtime::OutcomeRuntime) -> u64 {
        runtime
            .with_store(|store| store.diagnostic_summary())
            .await
            .unwrap()
            .tables
            .into_iter()
            .find(|table| table.table == "run_outcomes")
            .map(|table| table.sampled_rows)
            .expect("run_outcomes is always sampled")
    }

    #[tokio::test]
    async fn housekeeping_failure_creates_no_work_item() {
        let (_dir, app, runtime) = isolated_app().await;
        // Below the block threshold: unlucky, not blocked. Still invisible.
        for _ in 0..(refact_buddy_core::workflows::HOUSEKEEPING_BLOCK_THRESHOLD - 1) {
            run_memo_extraction(&app, Err("model unavailable".into())).await;
        }
        assert!(
            work_items(&runtime).await.is_empty(),
            "an ordinary housekeeping failure published a work item"
        );
        let subject = super::super::outcome_runtime::housekeeping_subject(
            &runtime.project(),
            "memo_extraction",
        )
        .unwrap();
        assert!(runtime
            .list_artifact_revisions(subject.artifact_id(), None, 100)
            .await
            .unwrap()
            .entries
            .is_empty());
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn blocked_housekeeping_creates_exactly_one_item() {
        use refact_buddy_core::operator_types::WorkItemState;
        let (_dir, app, runtime) = isolated_app().await;
        for _ in 0..refact_buddy_core::workflows::HOUSEKEEPING_BLOCK_THRESHOLD {
            run_memo_extraction(&app, Err(rate_limit_error())).await;
        }
        let items = visible_work_items(&runtime).await;
        assert_eq!(
            items.len(),
            1,
            "blocked housekeeping is not exactly one item"
        );
        assert_eq!(items[0].state, WorkItemState::Blocked);
        assert!(items[0].title.contains("memo extraction"));
        let artifact_id = items[0].current_artifact_id.clone().unwrap();
        let body = runtime
            .get_artifact_revision(artifact_id.clone(), None)
            .await
            .unwrap()
            .unwrap()
            .value
            .body;
        // It says what stopped and what the user can do.
        assert!(body.contains("rate limit"));
        assert!(body.contains("What you can do"));

        // Repeat: still one item, refreshed rather than duplicated.
        for _ in 0..5 {
            run_memo_extraction(&app, Err(rate_limit_error())).await;
        }
        let repeated = visible_work_items(&runtime).await;
        assert_eq!(repeated.len(), 1, "a repeated block duplicated the item");
        assert_eq!(repeated[0].id, items[0].id);
        assert_eq!(
            runtime
                .list_artifact_revisions(artifact_id, None, 100)
                .await
                .unwrap()
                .entries
                .len(),
            1,
            "a repeated block appended an artifact revision instead of folding"
        );
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn blocked_item_clears_on_recovery() {
        use refact_buddy_core::operator_types::WorkItemState;
        let (_dir, app, runtime) = isolated_app().await;
        for _ in 0..refact_buddy_core::workflows::HOUSEKEEPING_BLOCK_THRESHOLD {
            run_memo_extraction(&app, Err(rate_limit_error())).await;
        }
        let blocked = visible_work_items(&runtime).await;
        assert_eq!(blocked.len(), 1);
        let id = blocked[0].id.clone();

        run_memo_extraction(&app, Ok(4)).await;

        assert!(
            visible_work_items(&runtime).await.is_empty(),
            "the blocked item did not clear once housekeeping resumed succeeding"
        );
        // Cleared means terminal, not deleted: the row and its artifact remain.
        let retired = runtime.get_work_item(id).await.unwrap().unwrap().value;
        assert_eq!(retired.state, WorkItemState::Cancelled);
        assert!(runtime
            .get_artifact_revision(retired.current_artifact_id.unwrap(), Some(1))
            .await
            .unwrap()
            .is_some());
        runtime.shutdown().await;
    }

    #[tokio::test]
    async fn no_double_report_with_provider_rate_limit_fact() {
        use refact_buddy_core::operator_types::WorkItemState;
        let (_dir, app, runtime) = isolated_app().await;
        // R-4's aggregated provider-rate-limit item, already on the Desk.
        seed_provider_rate_limit_aggregate(&runtime).await;
        assert_eq!(visible_work_items(&runtime).await.len(), 1);

        for _ in 0..(refact_buddy_core::workflows::HOUSEKEEPING_BLOCK_THRESHOLD + 3) {
            run_memo_extraction(&app, Err(rate_limit_error())).await;
        }

        let items = visible_work_items(&runtime).await;
        assert_eq!(
            items.len(),
            1,
            "housekeeping raised a second item beside R-4's aggregate: {items:#?}"
        );
        assert_eq!(items[0].kind, "legacy_opportunity");
        assert_eq!(items[0].state, WorkItemState::NeedsAttention);
        runtime.shutdown().await;
    }

    /// Seed R-4's aggregated provider-rate-limit work item exactly as the
    /// opportunity migration produces it.
    async fn seed_provider_rate_limit_aggregate(
        runtime: &super::super::outcome_runtime::OutcomeRuntime,
    ) {
        let worker = runtime.worker();
        runtime
            .with_store(move |store| {
                let producer_id = format!(
                    "producer:{}",
                    crate::buddy::work_items::stable_hash(&["provider:rate_limited:global"])
                );
                let opportunity: crate::buddy::types::BuddyOpportunity =
                    serde_json::from_value(serde_json::json!({
                        "id": "provider-rate-limit", "kind": "config_drift",
                        "summary": "Rate limit reached", "priority": "critical", "confidence": 0.98,
                        "fact_keys": ["provider:rate_limited:global"],
                        "cooldown_key": "provider:rate_limited:global", "cooldown_secs": 0,
                        "status": "new", "proposed_actions": [],
                        "humor": null, "humor_allowed": false, "related": {},
                        "created_at": "2026-01-01T00:00:00Z",
                        "expires_at": "2026-01-02T00:00:00Z", "resolved_at": null
                    }))
                    .unwrap();
                crate::buddy::legacy_work::migrate_batch(store, &worker, &[opportunity], &[])?;
                let subject =
                    crate::buddy::outcome_runtime::provider_rate_limit_subject(store.identity())?;
                assert_eq!(subject.resource_id, producer_id);
                let seeded = store
                    .get_work_item(&subject.work_item_id())?
                    .expect("R-4 aggregate fixture must exist under the expected subject");
                let mut live = seeded.value.clone();
                live.state = refact_buddy_core::operator_types::WorkItemState::NeedsAttention;
                store.upsert_work_item(&live, Some(seeded.revision))?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// The subject key of a user-facing workflow is a stored identity: changing
    /// it re-keys existing work items and orphans the user's history. Asserted
    /// byte-for-byte against a golden fixture rather than recomputed.
    #[tokio::test]
    async fn user_facing_workflows_are_unchanged() {
        use refact_buddy_core::operator_types::WorkItemState;
        const GOLDEN_COMMIT_MESSAGE_WORK_ID: &str =
            "work:f180476eb72011ab024fadf503565bfd2e52ffc0184924280ef66953fb91ec69";
        const GOLDEN_COMMIT_MESSAGE_ARTIFACT_ID: &str =
            "artifact:f180476eb72011ab024fadf503565bfd2e52ffc0184924280ef66953fb91ec69";
        let (_dir, app, runtime) = isolated_app().await;
        assert_eq!(runtime.project().project_id, "workflow-test");
        assert_eq!(
            workflow_visibility("commit_message"),
            WorkflowVisibility::UserFacing
        );

        buddy_wrap_workflow(
            app.clone(),
            "commit_message",
            "x",
            0,
            |_| "Subject line".to_string(),
            || async { Ok::<_, String>(()) },
        )
        .await
        .unwrap();
        drain_side_effects(&app).await;

        let items = work_items(&runtime).await;
        assert_eq!(items.len(), 1, "a user-facing workflow stopped publishing");
        assert_eq!(items[0].id, GOLDEN_COMMIT_MESSAGE_WORK_ID);
        assert_eq!(
            items[0].current_artifact_id.as_deref(),
            Some(GOLDEN_COMMIT_MESSAGE_ARTIFACT_ID)
        );
        assert_eq!(items[0].subject.resource_kind, "workflow");
        assert_eq!(items[0].subject.resource_id, "commit_message");
        assert_eq!(items[0].subject.version, "workflow:commit_message");
        assert_eq!(
            items[0].scope.as_deref(),
            Some("Latest run of Commit message generation")
        );
        assert_ne!(items[0].state, WorkItemState::Cancelled);
        runtime.shutdown().await;
    }

    /// The live store holds one collapsed `memo_extraction` row carrying 1,698
    /// artifact revisions and its outcomes. Upgrading retires it; it must not
    /// delete it, its artifacts or its outcomes.
    #[tokio::test]
    async fn existing_collapsed_row_is_retired_not_deleted() {
        use refact_buddy_core::operator_types::{RunStatus, WorkItemState};
        use super::super::outcome_runtime::{
            collapsed_workflow_subject, OutcomeRuntime, WorkflowOutcomeStart, WorkflowTerminal,
        };
        let dir = tempfile::tempdir().unwrap();
        let project = refact_buddy_core::operator_types::ProjectIdentity {
            project_id: "collapsed-row".into(),
            canonical_root: dunce::canonicalize(dir.path())
                .unwrap()
                .to_string_lossy()
                .into(),
        };
        let worker = refact_buddy_core::operator_types::WorkerIdentity {
            worker_id: "worker".into(),
            engine_instance_id: "engine".into(),
            epoch: 1,
        };

        // Seed the pre-fix shape directly: one subject, many differing bodies,
        // exactly as the constant fingerprint produced in the user's store.
        let subject = collapsed_workflow_subject(&project, "memo_extraction").unwrap();
        let collapsed_id = subject.work_item_id();
        let store =
            crate::buddy::operator_store::OperatorStore::open(dir.path(), &project).unwrap();
        let seeder = OutcomeRuntime::from_store(store, project.clone(), worker.clone());
        const SEEDED_REVISIONS: usize = 12;
        for index in 0..SEEDED_REVISIONS {
            let mut start = WorkflowOutcomeStart {
                run_id: format!("seeded-run-{index}"),
                work_id: collapsed_id.clone(),
                parent_run_id: None,
                project: project.clone(),
                worker: worker.clone(),
                origin: "buddy_workflow".into(),
                workflow: "memo_extraction".into(),
                input_fingerprint: "workflow:memo_extraction".into(),
                coverage: "workflow invocation and terminal result".into(),
                started_at: "2026-09-05T00:00:00Z".into(),
            };
            start.work_id = collapsed_id.clone();
            seeder
                .publish_report(
                    start,
                    "Memo Extraction didn't finish".into(),
                    format!("Memory extracted: {index} memos"),
                    vec![],
                    WorkflowTerminal::Failed {
                        failure_class: Some("provider_rate_limit".into()),
                    },
                )
                .await
                .unwrap();
        }
        let before = seeder
            .get_work_item(collapsed_id.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(before.value.state, WorkItemState::Blocked);
        let artifact_id = before.value.current_artifact_id.clone().unwrap();
        assert_eq!(
            before.value.current_artifact_revision,
            Some(SEEDED_REVISIONS as u32)
        );
        seeder.shutdown().await;

        // Upgrade: reopening the store runs the retirement.
        let upgraded = OutcomeRuntime::open(dir.path(), project.clone(), worker.clone()).unwrap();
        let retired = upgraded
            .get_work_item(collapsed_id.clone())
            .await
            .unwrap()
            .expect("the collapsed row must still exist");
        assert_eq!(
            retired.value.state,
            WorkItemState::Cancelled,
            "the collapsed row was not retired"
        );

        // Nothing was deleted. Every revision and every outcome still reads.
        let revisions = upgraded
            .list_artifact_revisions(artifact_id.clone(), None, 200)
            .await
            .unwrap();
        assert_eq!(revisions.entries.len(), SEEDED_REVISIONS);
        for index in 0..SEEDED_REVISIONS {
            let revision = upgraded
                .get_artifact_revision(artifact_id.clone(), Some(index as u32 + 1))
                .await
                .unwrap()
                .expect("every seeded revision must stay readable");
            assert!(revision.value.body.contains(&format!("{index} memos")));
        }
        let outcomes = upgraded
            .list_work_outcomes(collapsed_id.clone(), None, 200)
            .await
            .unwrap();
        assert_eq!(outcomes.entries.len(), SEEDED_REVISIONS);
        assert!(outcomes
            .entries
            .iter()
            .all(|entry| entry.value.status == RunStatus::Failed));
        for index in 0..SEEDED_REVISIONS {
            assert!(upgraded
                .get_run_outcome(format!("seeded-run-{index}"))
                .await
                .unwrap()
                .is_some());
        }

        // Idempotent: reopening again does not churn the row.
        upgraded.shutdown().await;
        let reopened = OutcomeRuntime::open(dir.path(), project, worker).unwrap();
        let again = reopened.get_work_item(collapsed_id).await.unwrap().unwrap();
        assert_eq!(again.value.state, WorkItemState::Cancelled);
        assert_eq!(again.revision, retired.revision);
        reopened.shutdown().await;
    }

    async fn wait_for_path(path: &std::path::Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if tokio::fs::try_exists(path).await.unwrap_or(false) {
                return;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn workflow_wrapper_rejects_invalid_id_before_event_or_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        *app.buddy.buddy.service().lock().await = Some(crate::buddy::actor::BuddyService::new(
            dir.path().to_path_buf(),
            crate::buddy::state::default_buddy_state(),
            crate::buddy::settings::BuddySettings::default(),
            Vec::new(),
            crate::buddy::runtime_queue::RuntimeQueue::new(),
            tx,
            None,
        ));

        let result = buddy_wrap_workflow(
            app.clone(),
            "../bad",
            "⚙️",
            1,
            |_| "ok".to_string(),
            || async { Ok::<_, String>(()) },
        )
        .await;

        assert_eq!(result.unwrap_err(), "invalid workflow_id: ../bad");
        let lock = app.buddy.buddy.service().lock().await;
        let svc = lock.as_ref().unwrap();
        assert!(svc.runtime_queue.items.is_empty());
        assert!(svc.state.recent_activities.is_empty());
        assert!(svc.state.workflow_summaries.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(
            !tokio::fs::try_exists(dir.path().join(".refact/buddy/chats/workflows/bad.json"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn workflow_wrapper_failure_fallback_transcript_uses_report_not_raw_error() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        {
            *app.workspace
                .documents_state
                .workspace_folders
                .lock()
                .unwrap() = vec![dir.path().to_path_buf()];
        }
        *app.buddy.buddy.service().lock().await = None;
        let raw_error = "OpenAI 404: model secret-model-not-found token=rawsecret not found";

        let result = buddy_wrap_workflow(
            app.clone(),
            "commit_msg",
            "⚙️",
            1,
            |_| "ok".to_string(),
            || async move { Err::<(), _>(raw_error.to_string()) },
        )
        .await;

        assert_eq!(result.unwrap_err(), raw_error);
        wait_for_workflow_side_effects().await;
        let path = dir
            .path()
            .join(".refact/buddy/chats/workflows/commit_msg.json");
        wait_for_path(&path).await;
        let value: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        let entry = &value["entries"][0];
        let output = entry["output_summary"].as_str().unwrap();
        let summary = entry["failure_summary"].as_str().unwrap();
        assert_eq!(entry["success"], false);
        assert_eq!(entry["failure_category"], "model_unavailable");
        assert!(summary.contains("Model unavailable"));
        assert!(output.contains("[REDACTED"));
        assert!(!output.contains("rawsecret"));
        assert!(!summary.contains("rawsecret"));
    }
}
