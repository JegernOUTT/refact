//! One runtime-owned completion bridge. Results remain native messages, never parsed as JSON.
use std::sync::Arc;

use crate::privacy::filename_filter::{check_paths, context_file_paths, PathCheckError};
use crate::app_state::AppState;
use crate::call_validation::{ChatContent, ChatMessage};
use crate::privacy::classification_cache::ClearanceStamp;
use crate::tool_jobs::{JobReceipt, JobSnapshot, JobStatus};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Duration;

    // Current-thread tests install per-invocation hooks; no process-global hook
    // can intercept another test or a completion bridge on a different thread.
    type LandingHook = Box<dyn FnMut(&str, &super::super::types::ChatSession)>;
    #[derive(Clone, Copy, Debug)]
    enum Fence {
        Customization,
        Caps,
        Policy,
        Classification,
        Registry,
        Workspace,
    }

    thread_local! {
        static METADATA_WORKER: RefCell<Option<Box<dyn FnOnce() + Send>>> = RefCell::new(None);
        static INSPECTION_WORKER: RefCell<Option<Box<dyn FnOnce() + Send>>> = RefCell::new(None);
        static AFTER_METADATA_OBSERVATION: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static METADATA_BOUNDARY: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static BEFORE_METADATA_LOCK: RefCell<Option<tokio::sync::oneshot::Sender<()>>> = const { RefCell::new(None) };
        static HELD_FENCE: std::cell::Cell<Option<Fence>> = const { std::cell::Cell::new(None) };
        static LANDING_HOOK: RefCell<Option<LandingHook>> = RefCell::new(None);
        static BEFORE_INSPECTION_COMMIT: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static BEFORE_FINAL_AUDIT: RefCell<Option<Box<dyn FnOnce() + Send>>> = RefCell::new(None);
        static FINAL_AUDIT_GATE: RefCell<Option<Arc<AuditGate>>> = RefCell::new(None);
        static LOSE_LANDING_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static BRIDGE_SCAN_DONE: RefCell<Option<Arc<tokio::sync::Notify>>> = RefCell::new(None);
        static AUDIT_LOG: RefCell<Vec<(&'static str, String)>> = const { RefCell::new(Vec::new()) };
        static FORCED_REFUSAL: RefCell<Option<(String, Reconcile)>> = const { RefCell::new(None) };
        static BRIDGE_START_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static BEFORE_BRIDGE_OWNER_CHECK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
        static RETRY_IDS: RefCell<std::collections::HashMap<String, Vec<String>>> =
            RefCell::new(std::collections::HashMap::new());
        /// Whether the bridge had a timed retry armed at its last loop pass.
        static BRIDGE_RETRY_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Whether the bridge's last loop pass had nothing in flight (false before its first).
        static BRIDGE_IDLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    struct HookReset;
    impl Drop for HookReset {
        fn drop(&mut self) {
            METADATA_WORKER.with(|slot| *slot.borrow_mut() = None);
            INSPECTION_WORKER.with(|slot| *slot.borrow_mut() = None);
            AFTER_METADATA_OBSERVATION.with(|slot| *slot.borrow_mut() = None);
            METADATA_BOUNDARY.with(|slot| *slot.borrow_mut() = None);
            BEFORE_METADATA_LOCK.with(|slot| *slot.borrow_mut() = None);
            HELD_FENCE.with(|slot| slot.set(None));
            LANDING_HOOK.with(|hook| *hook.borrow_mut() = None);
            BEFORE_FINAL_AUDIT.with(|hook| *hook.borrow_mut() = None);
            FINAL_AUDIT_GATE.with(|gate| *gate.borrow_mut() = None);
            BEFORE_INSPECTION_COMMIT.with(|hook| *hook.borrow_mut() = None);
            BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = None);
            BEFORE_BRIDGE_OWNER_CHECK.with(|hook| *hook.borrow_mut() = None);
            LOSE_LANDING_ACK.with(|lose| lose.set(false));
            AUDIT_LOG.with(|log| log.borrow_mut().clear());
            FORCED_REFUSAL.with(|forced| *forced.borrow_mut() = None);
            BRIDGE_START_FAILURE.with(|fail| fail.set(false));
            RETRY_IDS.with(|slot| slot.borrow_mut().clear());
            BRIDGE_RETRY_ARMED.with(|armed| armed.set(false));
            BRIDGE_IDLE.with(|idle| idle.set(false));
        }
    }
    /// Diagnostic bound for a wait on an observable step: a stall fails the test with a message
    /// instead of hanging it. It is not a budget the step must meet; on a loaded machine these
    /// steps took longer than the old 3-10 s budgets.
    pub(crate) const WATCHDOG: Duration = Duration::from_secs(120);

    /// The watchdog ran out before the step finished.
    #[derive(Debug)]
    pub(crate) struct WatchdogExpired;

    impl std::fmt::Display for WatchdogExpired {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "watchdog: no progress within {WATCHDOG:?}")
        }
    }

    /// `step`, or `Err` once [`WATCHDOG`] of wall-clock time has passed. A std thread keeps the
    /// time, so the watchdog registers no tokio timer: on a paused clock it neither expires when
    /// the clock jumps nor gives auto-advance a deadline to jump to.
    pub(crate) async fn watch<T>(
        step: impl std::future::Future<Output = T>,
    ) -> Result<T, WatchdogExpired> {
        let (expired, alarm) = tokio::sync::oneshot::channel::<()>();
        let (finished, done) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = done.recv_timeout(WATCHDOG) {
                let _ = expired.send(());
            }
        });
        tokio::pin!(step);
        let outcome = tokio::select! {
            biased;
            value = &mut step => Ok(value),
            _ = alarm => Err(WatchdogExpired),
        };
        drop(finished);
        outcome
    }

    /// Moves a paused clock through the bridge's retry ticks until `done()` holds.
    ///
    /// Tokio advances a paused clock by itself whenever the runtime has nothing to run, and it
    /// does not wait for work outside its timers and blocking pool (sockets, other threads). A
    /// bridge attempt waiting on such work let the clock run ahead of it, to the test's own
    /// deadline, with only a few attempts made. Here the clock moves only between attempts: this
    /// loop never lets the runtime park (it only yields), so only its own advances move the clock,
    /// and it advances only while the bridge's last loop pass had nothing in flight. As on a real
    /// clock, an attempt finishes before time moves on.
    async fn step_paused_bridge(what: &str, mut done: impl FnMut() -> bool) {
        // The timer wheel counts whole milliseconds from the runtime's start and rounds a deadline
        // up: on a clock paused between two milliseconds, advancing by exactly one interval stops
        // short of the tick due at the new time.
        let step = BRIDGE_RECONCILE_INTERVAL + Duration::from_millis(1);
        watch(async {
            loop {
                while !BRIDGE_IDLE.with(std::cell::Cell::get) {
                    tokio::task::yield_now().await;
                }
                if done() {
                    return;
                }
                tokio::time::advance(step).await;
                // The test body is polled before the tasks the advance woke: let the bridge take
                // its tick before reading its state again.
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("watchdog: {what} did not happen within {WATCHDOG:?}"));
    }

    /// Whether the bridge had a timed retry armed at its last loop pass.
    fn bridge_retry_armed() -> bool {
        BRIDGE_RETRY_ARMED.with(std::cell::Cell::get)
    }

    pub(super) fn landing_hook(stage: &str, session: &super::super::types::ChatSession) {
        LANDING_HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(stage, session);
            }
        });
    }

    pub(super) fn with_held_fence<T>(app: &AppState, commit: impl FnOnce() -> T) -> T {
        match HELD_FENCE.with(std::cell::Cell::get) {
            Some(Fence::Customization) => {
                let _held = app.gcx.project_registry_cache.try_write().unwrap();
                commit()
            }
            Some(Fence::Caps) => {
                let _held = app.gcx.hold_chat_caps_publication();
                commit()
            }
            Some(Fence::Policy) => {
                let _held = app.gcx.privacy_policy_load.try_write().unwrap();
                commit()
            }
            Some(Fence::Classification) => {
                let _held = app.gcx.privacy_classification.hold_publication_for_test();
                commit()
            }
            Some(Fence::Registry) => {
                let registry = refact_worktrees::service::registry_revision(&app.gcx.cache_dir);
                let _held = registry.hold_publication_for_test();
                commit()
            }
            Some(Fence::Workspace) => {
                let _held = app
                    .gcx
                    .documents_state
                    .workspace_folders
                    .try_lock()
                    .unwrap();
                commit()
            }
            None => commit(),
        }
    }

    pub(super) fn metadata_worker() -> Option<Box<dyn FnOnce() + Send>> {
        METADATA_WORKER.with(|slot| slot.borrow_mut().take())
    }

    pub(super) fn inspection_worker() -> Option<Box<dyn FnOnce() + Send>> {
        INSPECTION_WORKER.with(|slot| slot.borrow_mut().take())
    }

    struct MetadataObservation;
    impl Drop for MetadataObservation {
        fn drop(&mut self) {
            if let Some(hook) = AFTER_METADATA_OBSERVATION.with(|slot| slot.borrow_mut().take()) {
                hook();
            }
        }
    }

    pub(super) fn metadata_observation() -> impl Drop {
        MetadataObservation
    }

    pub(super) fn metadata_boundary() {
        if let Some(hook) = METADATA_BOUNDARY.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    pub(super) fn before_metadata_lock() {
        if let Some(sender) = BEFORE_METADATA_LOCK.with(|slot| slot.borrow_mut().take()) {
            let _ = sender.send(());
        }
    }

    pub(super) fn before_inspection_commit() {
        if let Some(hook) = BEFORE_INSPECTION_COMMIT.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    pub(super) fn before_final_audit() -> Option<Box<dyn FnOnce() + Send>> {
        if let Some(gate) = FINAL_AUDIT_GATE.with(|gate| gate.borrow().clone()) {
            return Some(Box::new(move || gate.park()));
        }
        BEFORE_FINAL_AUDIT.with(|hook| hook.borrow_mut().take())
    }

    /// How long a test gate holds a worker or thread before letting it go by itself: longer than
    /// [`WATCHDOG`], so a step that wrongly waits for a gated worker fails by the watchdog first,
    /// and a slow step between parking and release does not make the gate give up.
    const GATE_SELF_RELEASE: Duration = Duration::from_secs(300);

    /// Parks every final landing audit, not only the first, until released.
    #[derive(Default)]
    struct AuditGate {
        released: std::sync::Mutex<bool>,
        changed: std::sync::Condvar,
        entered: tokio::sync::Notify,
        parked: std::sync::atomic::AtomicUsize,
        self_released: std::sync::atomic::AtomicBool,
    }

    impl AuditGate {
        fn park(&self) {
            use std::sync::atomic::Ordering::SeqCst;
            self.parked.fetch_add(1, SeqCst);
            self.entered.notify_one();
            let released = self.released.lock().unwrap();
            let (released, wait) = self
                .changed
                .wait_timeout_while(released, GATE_SELF_RELEASE, |released| !*released)
                .unwrap();
            drop(released);
            if wait.timed_out() {
                self.self_released.store(true, SeqCst);
            }
            self.parked.fetch_sub(1, SeqCst);
        }

        fn release(&self) {
            *self.released.lock().unwrap() = true;
            self.changed.notify_all();
        }

        fn parked(&self) -> usize {
            self.parked.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Whether a parked audit was let go by the gate's own timeout, not by the test.
        fn self_released(&self) -> bool {
            self.self_released.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// Releases the gate when dropped, so a failing test never leaves audits parked.
    struct ReleaseGateOnDrop(Arc<AuditGate>);

    impl Drop for ReleaseGateOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    pub(super) fn lose_landing_ack() -> bool {
        LOSE_LANDING_ACK.with(|lose| lose.replace(false))
    }

    pub(super) fn audit_log(stage: &'static str, job_id: &str) {
        AUDIT_LOG.with(|log| log.borrow_mut().push((stage, job_id.to_owned())));
    }

    fn audited(stage: &str, job_id: &str) -> usize {
        AUDIT_LOG.with(|log| {
            log.borrow()
                .iter()
                .filter(|(logged, job)| *logged == stage && job == job_id)
                .count()
        })
    }

    pub(super) fn forced_refusal(job_id: &str) -> Option<Reconcile> {
        FORCED_REFUSAL.with(|forced| {
            forced
                .borrow()
                .as_ref()
                .filter(|(job, _)| job == job_id)
                .map(|(_, outcome)| *outcome)
        })
    }

    pub(super) fn take_bridge_start_failure() -> bool {
        BRIDGE_START_FAILURE.with(|fail| fail.replace(false))
    }

    pub(super) fn observe_retries<T>(
        retries: &std::collections::HashMap<String, std::collections::HashMap<String, T>>,
        armed: bool,
    ) {
        BRIDGE_RETRY_ARMED.with(|slot| slot.set(armed));
        RETRY_IDS.with(|slot| {
            *slot.borrow_mut() = retries
                .iter()
                .map(|(chat, envelopes)| (chat.clone(), envelopes.keys().cloned().collect()))
                .collect();
        });
    }

    fn retry_ids(chat: &str) -> Vec<String> {
        RETRY_IDS.with(|slot| slot.borrow().get(chat).cloned().unwrap_or_default())
    }

    /// The bridge passed its loop, `idle` when nothing was in flight.
    pub(super) fn bridge_loop_pass(idle: bool) {
        BRIDGE_IDLE.with(|slot| slot.set(idle));
        if !idle {
            return;
        }
        BRIDGE_SCAN_DONE.with(|hook| {
            if let Some(done) = hook.borrow().as_ref() {
                done.notify_one();
            }
        });
    }

    pub(super) fn before_bridge_owner_check() {
        let hook = BEFORE_BRIDGE_OWNER_CHECK.with(|slot| slot.borrow_mut().take());
        if let Some(hook) = hook {
            hook();
        }
    }

    #[test]
    fn a_receipt_tells_the_model_the_result_comes_by_itself() {
        let receipt = JobReceipt {
            job_id: "job-1".into(),
            binding: crate::tool_jobs::JobBinding {
                scoped_authorization: None,
                scope_keys: vec![],
                chat_id: "chat".into(),
                tool_call_id: "call-1".into(),
                tool_name: "python".into(),
                model: "model".into(),
                turn_id: "turn".into(),
            },
            status: JobStatus::Accepted,
            result_url: String::new(),
            cancel_url: String::new(),
        };
        let message = receipt_message(&receipt);
        assert_eq!(
            message.content.content_text_only(),
            "Accepted background tool job job-1; execution is not complete. The result will arrive automatically in this chat and start your next turn, so do not poll for it and do not replay the invocation."
        );
        assert_eq!(message.tool_call_id, "call-1");
        assert_eq!(message.tool_failed, None);
    }

    /// The assistant turn a job answers (its message id is the job's turn) and the job's
    /// accepted receipt, as in a real chat.
    fn call_and_receipt(receipt: &JobReceipt) -> [ChatMessage; 2] {
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.message_id = receipt.binding.turn_id.clone();
        call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": receipt.binding.tool_call_id,
            "type": "function",
            "function": {"name": receipt.binding.tool_name, "arguments": "{}"},
        }))
        .unwrap()]);
        [call, receipt_message(receipt)]
    }

    pub(crate) fn add_call_and_receipt(
        session: &mut super::super::types::ChatSession,
        receipt: &JobReceipt,
    ) {
        for message in call_and_receipt(receipt) {
            session.add_message(message);
        }
    }

    pub(crate) async fn policy_race_fixture(
        chat_id: &str,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture(chat_id).await
    }

    /// An engine over `temp` whose `agent` mode lists `cat`; a second call is a
    /// fresh engine on the same stored chats.
    async fn app_in(temp: &tempfile::TempDir) -> AppState {
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let mut caps = crate::caps::CodeAssistantCaps::default();
        caps.defaults.chat_default_model = "model".into();
        caps.chat_models.insert(
            "model".into(),
            Arc::new(crate::caps::ChatModelRecord {
                base: crate::caps::BaseModelRecord {
                    id: "model".into(),
                    ..Default::default()
                },
                supports_tools: true,
                supports_agent: true,
                ..Default::default()
            }),
        );
        {
            crate::global_context::tests::install_stamped_caps(
                &gcx,
                Arc::new(caps),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .await;
        }
        crate::client_state::refresh::publish_startup_modes(&gcx).await;
        crate::yaml_configs::customization_registry::get_project_registry_for_root(
            gcx.clone(),
            Some(root.clone()),
            false,
        )
        .await
        .unwrap();
        let scope = crate::yaml_configs::mode_scope::ModeScope::Project(root);
        assert!(
            crate::yaml_configs::mode_scope::committed_registry(&gcx, &scope)
                .await
                .is_some()
        );
        AppState::from_gcx(gcx).await
    }

    async fn policy_fixture(
        chat_id: &str,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture_with_path(chat_id, false).await
    }

    async fn policy_fixture_with_path(
        chat_id: &str,
        include_path: bool,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture_with_scope(chat_id, include_path, None).await
    }

    async fn policy_fixture_with_scope(
        chat_id: &str,
        include_path: bool,
        scoped: Option<bool>,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        policy_fixture_with_binding(chat_id, include_path, scoped, true).await
    }

    async fn policy_fixture_with_binding(
        chat_id: &str,
        include_path: bool,
        scoped: Option<bool>,
        pin_authorization: bool,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        let temp = crate::test_paths::tempdir();
        let app = app_in(&temp).await;
        let root = temp.path().join("workspace");
        let context_files = if include_path {
            let path = root.join("readme.txt");
            std::fs::write(&path, "context fixture").unwrap();
            vec![serde_json::from_value(serde_json::json!({
                "file_name": path.to_string_lossy(),
                "file_content": "context fixture",
            }))
            .unwrap()]
        } else {
            vec![]
        };
        let mut session = super::super::types::ChatSession::new(chat_id.into());
        session.thread.mode = "agent".into();
        session.thread.model = "model".into();
        let scope_keys = if scoped == Some(true) {
            let worktree = root.join("worktree");
            std::fs::create_dir(&worktree).unwrap();
            session.thread.worktree = Some(
                serde_json::from_value(serde_json::json!({
                    "id": "fixture", "kind": "git", "root": worktree,
                    "source_workspace_root": root, "repo_root": root,
                }))
                .unwrap(),
            );
            vec![crate::tool_jobs::ScopeKey::Worktree {
                project: root.clone(),
                root: worktree,
            }]
        } else if scoped == Some(false) {
            vec![crate::tool_jobs::ScopeKey::Worktree {
                project: root.clone(),
                root: root.clone(),
            }]
        } else {
            vec![]
        };
        session.work_project_root = Some(root);
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let scoped_authorization = if pin_authorization {
            let binding = {
                let live = session.lock().await;
                crate::yaml_configs::mode_scope::ScopeBinding::of(&live)
            };
            let scope = binding.resolve(&app.gcx);
            let catalog = app
                .tool_registry
                .acquire_tool_catalog_for_mode_scope("agent", Some("model"), &scope.to_catalog())
                .await;
            Some(
                capture_scoped_job_authorization(&app, chat_id, "agent", &catalog)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization,
                    scope_keys,
                    chat_id: chat_id.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async move {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "native race result".into(),
                            )],
                            context_files,
                        },
                    )
                },
            )
            .await
            .unwrap();
        let snapshot = app
            .runtime
            .tool_jobs
            .wait_terminal(chat_id, &receipt.job_id)
            .await
            .unwrap();
        let mut pending = super::super::types::PendingDelivery::with_id(
            format!("tool_job:{}:{}", receipt.job_id, snapshot.revision),
            vec![],
            super::super::types::PushMode::Append,
            "tool_job.completed",
            false,
        );
        pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
            job_id: receipt.job_id.clone(),
            revision: snapshot.revision,
            chat_id: chat_id.into(),
            tool_call_id: "call".into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: "turn".into(),
        });
        {
            let mut live = session.lock().await;
            add_call_and_receipt(&mut live, &receipt);
            live.enqueue_delivery(pending).unwrap();
        }
        // A successful initial clearance prevents an early return from making
        // either race test vacuously pass.
        let initial = checked_snapshot(&app, chat_id, &receipt.job_id)
            .await
            .unwrap();
        assert!(!initial.pending && initial.snapshot.result.is_some());
        (temp, app, session, receipt)
    }

    #[tokio::test]
    async fn a_runner_owned_chat_gets_its_job_result_at_its_own_boundary_exactly_once() {
        let chat = "runner-owned-job-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        // The chat belongs to a background child whose run holds it.
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "runner-job-parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "runner job".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&agent.agent_id, chat.into())
            .await
            .unwrap();
        let mut config = crate::subchat::test_support::minimal_config(chat, "runner-job-parent");
        config.tools = crate::subchat::ToolsPolicy::Only(vec!["cat".into()]);
        config.background_agent_id = Some(agent.agent_id.clone());
        app.agent_executions
            .remember_config(&agent.agent_id, config);
        let lease = session
            .lock()
            .await
            .claim_runner(
                "job-runner".into(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .unwrap();
        let history = session.lock().await.messages.clone();
        let is_result = |message: &ChatMessage| {
            message
                .content
                .content_text_only()
                .contains("native race result")
        };

        // The completion bridge never lands into the history the runner owns.
        land_deferred_jobs(&app, &session).await;
        {
            let live = session.lock().await;
            assert_eq!(live.messages.len(), history.len());
            assert!(live
                .pending_deliveries
                .iter()
                .any(|pending| pending.deferred_job.is_some()));
        }

        // The runner's own boundary resolves it through the same audit.
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                chat.into(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        {
            let mut ccx = ccx.lock().await;
            ccx.background_agent_id = Some(agent.agent_id.clone());
            ccx.runner_delivery_lease = Some(lease.clone());
        }
        let mut messages = history.clone();
        crate::subchat::drain_background_agent_inbox(&ccx, &mut messages).await;
        assert_eq!(
            messages.iter().filter(|message| is_result(message)).count(),
            1
        );
        let envelope_queued = |session: &super::super::types::ChatSession| {
            session
                .pending_deliveries
                .iter()
                .any(|pending| pending.deferred_job.is_some())
        };
        {
            // In the runner's history only: nothing is settled before its commit.
            let live = session.lock().await;
            assert_eq!(
                live.messages.len(),
                history.len(),
                "the runner owns the history"
            );
            assert!(
                envelope_queued(&live),
                "the envelope stays until the commit"
            );
        }
        assert!(
            app.runtime
                .tool_jobs
                .background_terminal_ref(chat, &receipt.job_id)
                .is_some(),
            "the job keeps its result until the commit"
        );
        assert!(app
            .agents
            .pending_deliveries(&agent.agent_id)
            .await
            .iter()
            .all(|pending| pending.deferred_job.is_none()));
        // A later boundary lands nothing twice.
        crate::subchat::drain_background_agent_inbox(&ccx, &mut messages).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(
            messages.iter().filter(|message| is_result(message)).count(),
            1
        );
        assert!(!session
            .lock()
            .await
            .messages
            .iter()
            .any(|message| is_result(message)));

        // The runner saves its history; once that snapshot is committed, the
        // envelope is settled and the job acknowledged, exactly once.
        crate::subchat::mirror_subchat_messages_into_session(&app, chat, &messages).await;
        session.lock().await.increment_version();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        assert!(
            crate::subchat::acknowledge_saved_runner_deliveries(
                &app,
                &agent.agent_id,
                chat,
                &messages,
            )
            .await
        );
        assert!(!envelope_queued(&*session.lock().await));
        assert!(
            app.runtime
                .tool_jobs
                .background_terminal_ref(chat, &receipt.job_id)
                .is_none(),
            "the job is acknowledged after the commit"
        );
        crate::subchat::drain_background_agent_inbox(&ccx, &mut messages).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(
            messages.iter().filter(|message| is_result(message)).count(),
            1
        );
        assert_eq!(
            session
                .lock()
                .await
                .messages
                .iter()
                .filter(|message| is_result(message))
                .count(),
            1
        );
        session.lock().await.release_runner(&lease);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_job_result_parked_behind_a_runners_last_step_lands_once_the_runner_lets_the_chat_go()
    {
        let chat = "released-runner-job-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let is_result = |message: &ChatMessage| {
            message
                .content
                .content_text_only()
                .contains("native race result")
        };
        // A stateful runner of no background agent holds the chat; its last
        // step's tool call is still open in the history it mirrors there.
        let mut config = crate::subchat::test_support::minimal_config(chat, "released-job-parent");
        config.runner_lease_token = Some("released-job-runner".into());
        config.abort_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let mut guard = {
            let mut live = session.lock().await;
            let mut step = ChatMessage::new("assistant".into(), String::new());
            step.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                "id": "runner-last-step",
                "type": "function",
                "function": {"name": "cat", "arguments": "{}"},
            }))
            .unwrap()]);
            live.add_message(step);
            Some(crate::subchat::RunnerLeaseGuard::claim(&session, &mut live, &config).unwrap())
        };
        // The job's result comes behind that step: the bridge parks it until a
        // destination wake, and the runner takes no further boundary.
        let _reset = HookReset;
        let scanned = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|slot| *slot.borrow_mut() = Some(scanned.clone()));
        ensure_bridge(&app);
        watch(scanned.notified())
            .await
            .expect("the bridge looked at the runner's chat");
        {
            let mut live = session.lock().await;
            let mut answer = ChatMessage::new("tool".into(), "step done".into());
            answer.tool_call_id = "runner-last-step".into();
            live.add_message(answer);
            assert!(!live.messages.iter().any(|message| is_result(message)));
            assert!(live
                .pending_deliveries
                .iter()
                .any(|pending| pending.deferred_job.is_some()));
        }
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());

        // Letting the chat go hands the result to the bridge, which lands it once.
        crate::subchat::release_runner_chat(&app, chat, &config, &mut guard).await;
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        {
            let live = session.lock().await;
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|message| is_result(message))
                    .count(),
                1
            );
            assert!(live
                .pending_deliveries
                .iter()
                .all(|pending| pending.deferred_job.is_none()));
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn a_landed_result_is_settled_only_once_a_committed_snapshot_holds_it() {
        let chat = "landed-result-settlement";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let is_result = |message: &ChatMessage| {
            message
                .content
                .content_text_only()
                .contains("native race result")
        };
        let envelope_queued = |session: &super::super::types::ChatSession| {
            session
                .pending_deliveries
                .iter()
                .any(|pending| pending.deferred_job.is_some())
        };
        // A runner landed the result in its history, saved that history to the
        // chat, and let the chat go before settling the envelope.
        let lease = session
            .lock()
            .await
            .claim_runner(
                "landing-runner".into(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
            .unwrap();
        let landed = land_deferred_jobs_for_runner(&app, &session, &lease).await;
        assert_eq!(landed.len(), 1);
        let mut with_result = session.lock().await.messages.clone();
        with_result.extend(crate::chat::delivery::delivery_tail(&landed[0]));
        crate::subchat::mirror_subchat_messages_into_session(&app, chat, &with_result).await;
        session.lock().await.release_runner(&lease);
        assert!(session.lock().await.messages.iter().any(|m| is_result(m)));

        // The bridge sees the result in the history; before the writer captures
        // that history, an edit takes the result out of it.
        let (entered, release) = crate::chat::test_gates::arm("landed_settlement", chat);
        let settling = tokio::spawn({
            let (app, session) = (app.clone(), session.clone());
            async move { land_deferred_jobs(&app, &session).await }
        });
        watch(entered.notified())
            .await
            .expect("the bridge found the landed result");
        {
            let mut live = session.lock().await;
            let without: Vec<ChatMessage> = live
                .messages
                .iter()
                .filter(|m| !is_result(m))
                .cloned()
                .collect();
            live.replace_messages(without);
        }
        release.notify_one();
        watch(settling)
            .await
            .expect("the bridge pass ended")
            .unwrap();
        // A newer snapshot without the result settles nothing.
        assert!(
            envelope_queued(&*session.lock().await),
            "the envelope was settled by a snapshot that does not hold its result"
        );
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);

        // Committed with the result, it is settled exactly once, and never landed again.
        session.lock().await.replace_messages(with_result.clone());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        land_deferred_jobs(&app, &session).await;
        land_deferred_jobs(&app, &session).await;
        assert!(!envelope_queued(&*session.lock().await));
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        assert_eq!(
            session
                .lock()
                .await
                .messages
                .iter()
                .filter(|m| is_result(m))
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_agents_job_result_parked_behind_its_runners_last_step_lands_once_after_release() {
        let chat = "released-agent-job-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let is_result = |message: &ChatMessage| {
            message
                .content
                .content_text_only()
                .contains("native race result")
        };
        // A background child whose run holds the chat, its last step's tool call
        // still open in the history it mirrors there.
        let (agent, _, _) = app
            .agents
            .create(crate::agents::types::CreateAgentRequest {
                parent_chat_id: "released-agent-parent".into(),
                parent_root_chat_id: None,
                parent_tool_call_id: None,
                kind: crate::agents::types::BgAgentKind::Subagent,
                config_name: "subagent".into(),
                title: "released agent job".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&agent.agent_id, chat.into())
            .await
            .unwrap();
        let mut config =
            crate::subchat::test_support::minimal_config(chat, "released-agent-parent");
        config.tools = crate::subchat::ToolsPolicy::Only(vec!["cat".into()]);
        config.background_agent_id = Some(agent.agent_id.clone());
        config.runner_lease_token = Some("released-agent-runner".into());
        config.abort_flag = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
        app.agent_executions
            .remember_config(&agent.agent_id, config.clone());
        let mut guard = {
            let mut live = session.lock().await;
            let mut step = ChatMessage::new("assistant".into(), String::new());
            step.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                "id": "runner-last-step",
                "type": "function",
                "function": {"name": "cat", "arguments": "{}"},
            }))
            .unwrap()]);
            live.add_message(step);
            Some(crate::subchat::RunnerLeaseGuard::claim(&session, &mut live, &config).unwrap())
        };
        let generation = app
            .agents
            .get_any(&agent.agent_id)
            .await
            .unwrap()
            .run_generation;
        if let Some(guard) = guard.as_mut() {
            guard.hand_off_on_drop(&app, chat, Some((agent.agent_id.as_str(), generation)));
        }
        // The job's result comes behind that step: the bridge parks it, and the
        // runner takes no further boundary.
        let _reset = HookReset;
        let scanned = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|slot| *slot.borrow_mut() = Some(scanned.clone()));
        ensure_bridge(&app);
        watch(scanned.notified())
            .await
            .expect("the bridge looked at the runner's chat");
        {
            let mut live = session.lock().await;
            let mut answer = ChatMessage::new("tool".into(), "step done".into());
            answer.tool_call_id = "runner-last-step".into();
            live.add_message(answer);
            assert!(!live.messages.iter().any(|message| is_result(message)));
            assert!(live
                .pending_deliveries
                .iter()
                .any(|pending| pending.deferred_job.is_some()));
        }
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());

        // The run lets the chat go: the result lands in the agent's chat, once.
        crate::subchat::release_runner_chat(&app, chat, &config, &mut guard).await;
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        {
            let live = session.lock().await;
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|message| is_result(message))
                    .count(),
                1
            );
            assert!(live
                .pending_deliveries
                .iter()
                .all(|pending| pending.deferred_job.is_none()));
        }
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn scoped_job_authorization_uses_current_owner_policy_not_active_project() {
        use crate::yaml_configs::mode_scope::ModeScope;
        let (temp, app, session, receipt) = policy_fixture("scoped-job-authority").await;
        let b = temp.path().join("workspace");
        let a = temp.path().join("active-a");
        std::fs::create_dir(&a).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![a.clone(), b.clone()];
        crate::client_state::refresh::publish_startup_modes(&app.gcx).await;
        let b_scope = ModeScope::Project(b.clone());
        let pin = receipt.binding.scoped_authorization.as_ref().unwrap();
        assert_eq!(pin.scope, b_scope);
        assert_eq!(pin.binding.project_root.as_deref(), Some(b.as_path()));
        assert!(pin.owner.ptr_eq(&Arc::downgrade(&session)));
        let mut previous = pin.publication;
        assert_eq!(
            app.gcx.committed_registries.publication(&b_scope),
            Some(previous)
        );
        let thread = session.lock().await.thread.clone();
        let check =
            |owner, job| CatalogRevision::audit(&app, owner, &thread, "model", "cat", Some(job));
        assert!(
            check(&session, &receipt.binding).await.1.is_some(),
            "A's publication must not revoke B"
        );
        let mode_file = b.join(".refact/modes/agent.yaml");
        std::fs::create_dir_all(mode_file.parent().unwrap()).unwrap();
        for (tools, present) in [("[cat]", true), ("[]", false)] {
            std::fs::write(
                &mode_file,
                format!("schema_version: 1\nid: agent\ntools: {tools}\n"),
            )
            .unwrap();
            crate::yaml_configs::customization_registry::invalidate_all_registry_caches(
                app.gcx.clone(),
            )
            .await;
            crate::yaml_configs::customization_registry::get_project_registry_for_root(
                app.gcx.clone(),
                Some(b.clone()),
                true,
            )
            .await
            .unwrap();
            crate::yaml_configs::mode_scope::committed_registry(&app.gcx, &b_scope)
                .await
                .unwrap();
            let published = app.gcx.committed_registries.publication(&b_scope).unwrap();
            assert!(published > previous, "B policy was not republished");
            previous = published;
            assert_eq!(check(&session, &receipt.binding).await.1.is_some(), present);
        }
        let mut replacement = super::super::types::ChatSession::new(thread.id.clone());
        replacement.thread = thread.clone();
        replacement.work_project_root = Some(b);
        let replacement = Arc::new(tokio::sync::Mutex::new(replacement));
        app.chat
            .sessions
            .write()
            .await
            .insert(thread.id.clone(), replacement.clone());
        assert!(check(&replacement, &receipt.binding).await.1.is_none());
        let unbound = Arc::new(tokio::sync::Mutex::new(
            super::super::types::ChatSession::new(thread.id.clone()),
        ));
        app.chat
            .sessions
            .write()
            .await
            .insert(thread.id.clone(), unbound.clone());
        assert!(check(&unbound, &receipt.binding).await.1.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shipping_bridge_lands_retained_result_and_repairs_lost_ack_without_submission() {
        for (chat, use_default_model, lost_ack) in [
            ("startup-retained", false, false),
            ("startup-default-model", true, false),
            ("startup-lost-ack", false, true),
        ] {
            let (_temp, app, session, receipt) = policy_fixture(chat).await;
            let snapshot = app.runtime.tool_jobs.get(chat, &receipt.job_id).unwrap();
            let delivery_id = format!("tool_job:{}:{}", receipt.job_id, snapshot.revision);
            {
                let mut session = session.lock().await;
                // The pre-restart chat has only its call and accepted receipt,
                // not an already-enqueued completion hint.
                session.pending_deliveries.clear();
                if use_default_model {
                    session.thread.model.clear();
                }
            }
            if lost_ack {
                let mut pending = super::super::types::PendingDelivery::with_id(
                    delivery_id.clone(),
                    vec![],
                    super::super::types::PushMode::Append,
                    "tool_job.completed",
                    false,
                );
                pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
                    job_id: receipt.job_id.clone(),
                    revision: snapshot.revision,
                    chat_id: chat.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                });
                session.lock().await.enqueue_delivery(pending).unwrap();
                // Model process loss precisely after the real append and its
                // required save, before the runtime's durable ACK.
                LOSE_LANDING_ACK.with(|lose| lose.set(true));
                land_deferred_jobs(&app, &session).await;
                assert!(!LOSE_LANDING_ACK.with(|lose| lose.get()));
                assert!(session
                    .lock()
                    .await
                    .delivered_delivery_ids
                    .contains(&delivery_id));
            }
            crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
            assert_eq!(app.runtime.tool_jobs.background_terminals().len(), 1);
            let restored = session.clone();
            assert_eq!(
                restored.lock().await.messages.len(),
                if lost_ack { 3 } else { 2 }
            );
            // Suppress model execution, not completion reconciliation. This
            // keeps the oracle local and prevents any external model request.
            restored
                .lock()
                .await
                .queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let appended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = appended.clone();
            let _reset = HookReset;
            LANDING_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                    if stage == "appended" {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }))
            });
            // This is the shipping startup entry point. No submit, explicit
            // ensure_bridge, or manual landing call occurs during recovery.
            super::super::session_runtime::start_session_cleanup_task(app.clone());
            app.runtime
                .tool_jobs
                .wait_background_ack_for_test(chat, &receipt.job_id)
                .await;
            assert!(app.runtime.tool_jobs.background_terminals().is_empty());
            let locked = restored.lock().await;
            assert_eq!(locked.messages.len(), 3);
            assert_eq!(
                locked.messages[2].content.content_text_only(),
                "native race result"
            );
            assert_eq!(locked.messages[2].message_id, format!("{delivery_id}:0"));
            assert!(locked.delivered_delivery_ids.contains(&delivery_id));
            assert!(locked.pending_deliveries.is_empty());
            if !lost_ack {
                assert!(locked.delivery_wake_sources.contains("external"));
            }
            assert_eq!(
                appended.load(std::sync::atomic::Ordering::SeqCst),
                usize::from(!lost_ack)
            );
            drop(locked);
            crate::chat::trajectories::wait_live_writer_for_test(&app, &restored).await;
            let persisted =
                super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat)
                    .await
                    .unwrap();
            assert_eq!(
                persisted.messages.len(),
                3,
                "the accepted live append must eventually be saved"
            );
            app.runtime
                .shutdown_flag
                .store(true, std::sync::atomic::Ordering::SeqCst);
            app.runtime.tool_jobs.shutdown().await;
            assert!(!restored.lock().await.closed);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_freshness_bridge_lands_and_wakes_after_publication() {
        for (chat, publish_caps) in [("equivalent-caps", true), ("classification-epoch", false)] {
            let (_temp, app, session, receipt) = policy_fixture(chat).await;
            {
                let mut live = session.lock().await;
                live.pending_deliveries.clear();
                assert!(!live
                    .queue_processor_running
                    .load(std::sync::atomic::Ordering::SeqCst));
            }
            let gcx = app.gcx.clone();
            let mut change = true;
            let _reset = HookReset;
            LANDING_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move |stage, _| {
                    if stage != "before_guard" {
                        return;
                    }
                    if std::mem::take(&mut change) {
                        if publish_caps {
                            crate::global_context::tests::republish_test_caps(&gcx, false);
                        } else {
                            crate::privacy::classification_cache::invalidate(&gcx);
                        }
                    }
                }));
            });
            ensure_bridge(&app);
            watch(
                app.runtime
                    .tool_jobs
                    .wait_background_ack_for_test(chat, &receipt.job_id),
            )
            .await
            .unwrap_or_else(|_| panic!("{chat}: bridge did not acknowledge the retained result"));
            watch(async {
                loop {
                    let live = session.lock().await;
                    let queue_started = live
                        .queue_processor_counters
                        .processor_starts
                        .load(std::sync::atomic::Ordering::Relaxed)
                        != 0;
                    if queue_started && live.delivery_wake_sources.is_empty() {
                        break;
                    }
                    let changed = live.queue_notify.clone().notified_owned();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    drop(live);
                    changed.await;
                }
            })
            .await
            .expect("idle bridge must dispatch the automatic continuation");
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty(), "{chat}");
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|message| {
                        message.content.content_text_only() == "native race result"
                    })
                    .count(),
                1
            );
            assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_freshness_inspection_ignores_unrelated_customization_invalidation() {
        let chat = "unrelated-customization-during-inspection";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        // The invalidation's reload of the cleared registry is a later publication of its own,
        // and one that lands inside the retry rightly withholds the result. Hold it, so the
        // invalidation is the only change this inspection sees.
        let scope = {
            let live = session.lock().await;
            crate::yaml_configs::mode_scope::ScopeBinding::of(&live).resolve(&app.gcx)
        };
        let reload = crate::yaml_configs::customization_registry::tests::hold_registry_loads(
            &app.gcx,
            scope.root().expect("the fixture is project-scoped"),
        );
        let gcx = app.gcx.clone();
        let _reset = HookReset;
        BEFORE_INSPECTION_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                crate::yaml_configs::customization_registry::invalidate_customization_caches(
                    &gcx, false,
                );
            }));
        });
        let snapshot = checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("unrelated customization invalidation must not hide a retained result");
        assert_eq!(
            snapshot.snapshot.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        reload.close();
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_freshness_inspection_uses_default_model_mcp_policy() {
        let chat = "default-model-mcp";
        let temp = crate::test_paths::tempdir();
        let app = app_in(&temp).await;
        crate::tools::tools_list::tests::install_job_mcp_fixture(&app.gcx).await;
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        for id in ["default/model", "explicit/model", "receipt/model"] {
            let mut model = (*caps.chat_models["model"]).clone();
            model.base.id = id.into();
            caps.chat_models.insert(id.into(), Arc::new(model));
        }
        caps.defaults.chat_default_model = "default/model".into();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), 0).await;
        let privacy_path = app.gcx.config_dir.join("privacy.yaml");
        let policy = |servers| {
            format!(
            "tool_access:\n  providers:\n    default: {{mcp: [{servers}]}}\n    explicit: {{mcp: [fixture]}}\n    receipt: {{mcp: [other]}}\n"
        )
        };
        std::fs::write(&privacy_path, policy("fixture")).unwrap();
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        let mut live = super::super::types::ChatSession::new(chat.into());
        live.thread.mode = "agent".into();
        live.thread.model = "explicit/model".into();
        live.work_project_root = Some(temp.path().join("workspace"));
        let session = Arc::new(tokio::sync::Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "call".into(),
                    tool_name: "mcp_fixture_read".into(),
                    model: "receipt/model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new("tool".into(), "MCP result".into())],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        app.runtime
            .tool_jobs
            .wait_terminal(chat, &receipt.job_id)
            .await
            .unwrap();
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .unwrap()
            .result
            .is_some());
        session.lock().await.thread.model.clear();
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .unwrap()
            .result
            .is_some());
        std::fs::write(&privacy_path, policy("other")).unwrap();
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        assert!(checked_snapshot(&app, chat, &receipt.job_id).await.is_err());
        session.lock().await.thread.model = "explicit/model".into();
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .unwrap()
            .result
            .is_some());
        // Hold the publication window: install the policy but leave the catalog key unchanged.
        let saved = app.gcx.privacy_policy_load.read().unwrap().clone();
        let mut revoked = (*saved.policy).clone();
        revoked
            .tool_access
            .providers
            .get_mut("explicit")
            .unwrap()
            .mcp
            .clear();
        app.gcx.privacy_policy_load.write().unwrap().policy = Arc::new(revoked);
        assert!(
            checked_snapshot(&app, chat, &receipt.job_id).await.is_err(),
            "the installed policy must win over a cached tool allowance"
        );
        *app.gcx.privacy_policy_load.write().unwrap() = saved;
        app.gcx.tool_catalog_generations.advance_privacy();
        let gcx = app.gcx.clone();
        let _reset = HookReset;
        BEFORE_INSPECTION_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || publish_agent_tools_at_boundary(&gcx, &[])));
        });
        assert!(
            checked_snapshot(&app, chat, &receipt.job_id)
                .await
                .unwrap()
                .result
                .is_some(),
            "user-facing execution still offers MCP with empty tools and allow_mcp"
        );
        session.lock().await.thread.link_type = Some("agent".into());
        assert!(
            checked_snapshot(&app, chat, &receipt.job_id).await.is_err(),
            "Policy intent must still deny MCP when the tool list is empty"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round3_provider_revision_drift_is_pending() {
        let chat = "provider-revision-drift";
        let (_temp, app, _, receipt) = policy_fixture(chat).await;
        set_result_provider(&app, "http://127.0.0.1:1").await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .unwrap()
            .result
            .is_some());
        set_result_provider(&app, "http://127.0.0.1:2").await;
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("provider revision drift must yield a pending observation")
            .result
            .is_none());
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn publish_agent_tools(gcx: &Arc<crate::global_context::GlobalContext>, tools: &[&str]) {
        let file = gcx.config_dir.join("modes/agent.yaml");
        let mut mode: serde_yaml::Value =
            serde_yaml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        mode["tools"] = serde_yaml::to_value(tools).unwrap();
        mode["allow_mcp"] = serde_yaml::Value::Bool(true);
        std::fs::write(file, serde_yaml::to_string(&mode).unwrap()).unwrap();
        crate::yaml_configs::customization_registry::invalidate_customization_caches(gcx, true);
        use crate::yaml_configs::mode_scope::{governing_fresh_modes, ModeScope};
        let scope = ModeScope::for_new_chat(gcx);
        let root = scope.root().expect("the fixture is project-scoped");
        crate::yaml_configs::customization_registry::tests::commit_project_registry(gcx, root)
            .await;
        crate::client_state::refresh::publish_current_modes_for_test(gcx).await;
        assert_eq!(
            governing_fresh_modes(gcx, &scope).unwrap().registry.modes["agent"].tools,
            tools,
        );
    }

    fn publish_agent_tools_at_boundary(
        gcx: &Arc<crate::global_context::GlobalContext>,
        tools: &'static [&'static str],
    ) {
        let gcx = gcx.clone();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(publish_agent_tools(&gcx, tools));
        })
        .join()
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_reaudit_saved_mode_revocation_withholds_landing() {
        let (_temp, app, session, receipt) = policy_fixture("saved-mode-landing").await;
        let gcx = app.gcx.clone();
        let mut publish = true;
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "before_guard" && std::mem::take(&mut publish) {
                    publish_agent_tools_at_boundary(&gcx, &["tree"]);
                }
            }));
        });
        land_deferred_jobs(&app, &session).await;
        assert_eq!(
            session.lock().await.messages.len(),
            2,
            "saved revocation must withhold native output"
        );
        land_deferred_jobs(&app, &session).await;
        assert_eq!(
            session.lock().await.messages.len(),
            2,
            "the re-audit must also withhold output"
        );
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref("saved-mode-landing", &receipt.job_id)
            .is_some());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_reaudit_saved_mode_revocation_withholds_inspection() {
        let chat = "saved-mode-inspection";
        let (_temp, app, _, receipt) = policy_fixture(chat).await;
        let gcx = app.gcx.clone();
        let _reset = HookReset;
        BEFORE_INSPECTION_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                publish_agent_tools_at_boundary(&gcx, &["tree"])
            }));
        });
        let observation = checked_snapshot(&app, chat, &receipt.job_id).await;
        assert!(
            observation.is_err(),
            "a real saved revocation must deny inspection"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_reaudit_reconciles_after_retry_budget_on_caps_publication() {
        let chat = "caps-publish-after-reconciliation-budget";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        let root = temp.path().join("new-workspace");
        std::fs::create_dir(&root).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
        }
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        let _reset = HookReset;
        let idle = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|slot| *slot.borrow_mut() = Some(idle.clone()));
        tokio::time::pause();
        ensure_bridge(&app);
        for _ in 0..=MAX_BRIDGE_RECONCILE_ATTEMPTS {
            watch(idle.notified())
                .await
                .expect("each bridge reconcile attempt must finish");
        }
        // Outlast every timed retry: only the caps publication wake can land it now.
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round3_unlock_only_reconciles_after_the_fast_budget() {
        let chat = "caps-contention-after-fast-budget";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
        }
        let _reset = HookReset;
        let idle = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|slot| *slot.borrow_mut() = Some(idle.clone()));
        tokio::time::pause();
        let guard = app.gcx.hold_chat_caps_publication();
        ensure_bridge(&app);
        for _ in 0..=MAX_BRIDGE_RECONCILE_ATTEMPTS {
            watch(idle.notified())
                .await
                .expect("each bridge reconcile attempt must finish");
        }
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);
        drop(guard);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        watch(async {
            loop {
                let live = session.lock().await;
                if live
                    .queue_processor_counters
                    .processor_starts
                    .load(std::sync::atomic::Ordering::Relaxed)
                    > 0
                    && live.delivery_wake_sources.is_empty()
                {
                    assert_eq!(
                        live.messages
                            .iter()
                            .filter(|message| {
                                message.content.content_text_only() == "native race result"
                            })
                            .count(),
                        1
                    );
                    break;
                }
                let wake = live.queue_notify.clone().notified_owned();
                tokio::pin!(wake);
                wake.as_mut().enable();
                drop(live);
                wake.await;
            }
        })
        .await
        .expect("unlock must dispatch the continuation without a publication");
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_reaudit_inspection_reports_metadata_across_revision_change() {
        let chat = "job-status-race";
        let (_temp, app, _, _) = policy_fixture(chat).await;
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (finish, finish_rx) = tokio::sync::oneshot::channel();
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "running".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async move {
                    started.send(()).unwrap();
                    let _ = finish_rx.await;
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        started_rx.await.unwrap();
        let jobs = app.runtime.tool_jobs.clone();
        let job = receipt.job_id.clone();
        let _reset = HookReset;
        BEFORE_INSPECTION_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                assert_eq!(jobs.cancel(chat, &job), Some(JobStatus::CancelRequested));
            }));
        });
        let observation = checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("a revision transition must not fail authorized inspection");
        assert!(observation.result.is_none());
        assert_eq!(observation.receipt.job_id, receipt.job_id);
        assert_eq!(observation.status, JobStatus::CancelRequested);
        finish.send(()).unwrap();
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_reaudit_inspection_reports_unavailable_for_unpublished_workspace() {
        let chat = "job-caps-workspace-drift";
        let (temp, app, _, receipt) = policy_fixture(chat).await;
        let root = temp.path().join("new-workspace");
        std::fs::create_dir(&root).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        let observation = checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("caps publication drift must not fail authorized inspection");
        assert!(observation.result.is_none());
        assert_eq!(observation.receipt.job_id, receipt.job_id);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round3_result_route_returns_pending_then_payload() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let chat = "result-route-pending";
        let (_temp, app, _, receipt) = policy_fixture(chat).await;
        let router = crate::http::routers::v1::tool_jobs::router().with_state(app.clone());
        let uri = format!("/chats/{chat}/tool-jobs/{}/result", receipt.job_id);
        let get = || {
            router.clone().oneshot(
                Request::builder()
                    .uri(uri.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let old = app.gcx.published_chat_caps.swap(None).unwrap();
        let response = get().await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["result"].is_null());
        assert!(json["result_unavailable_reason"]
            .as_str()
            .unwrap()
            .contains("not available yet"));
        app.gcx.published_chat_caps.store(Some(old));
        let response = get().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(json["result"]["messages"].is_array());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round3_catalog_reconnect_wakes_withheld_result() {
        use crate::tools::tools_list::tests::set_job_mcp_fixture;
        let chat = "deferred-tool-reconnect";
        let temp = crate::test_paths::tempdir();
        let app = app_in(&temp).await;
        set_job_mcp_fixture(&app.gcx, false).await;
        let mut live = super::super::types::ChatSession::new(chat.into());
        live.thread.mode = "agent".into();
        live.thread.model = "model".into();
        live.work_project_root = Some(temp.path().join("workspace"));
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "call".into(),
                    tool_name: "mcp_fixture_read".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new("tool".into(), "MCP result".into())],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        app.runtime
            .tool_jobs
            .wait_terminal(chat, &receipt.job_id)
            .await
            .unwrap();
        add_call_and_receipt(&mut live, &receipt);
        let session = Arc::new(tokio::sync::Mutex::new(live));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        let _reset = HookReset;
        bridge_scan(&app).await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);
        set_job_mcp_fixture(&app.gcx, true).await;
        app.gcx.tool_catalog_generations.advance_integrations();
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        assert!(session.lock().await.pending_deliveries.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_followup_stale_filename_denial_becomes_allowed() {
        let chat = "stale-filename-denial";
        let (temp, app, _, receipt) = policy_fixture_with_path(chat, true).await;
        let path = temp.path().join("workspace/readme.txt");
        let saved = app.gcx.privacy_policy_load.read().unwrap().clone();
        let mut denying = (*saved.policy).clone();
        denying.enabled = Some(true);
        denying.blocked.push("**/readme.txt".into());
        app.gcx.privacy_policy_load.write().unwrap().policy = Arc::new(denying);
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        let destination = crate::privacy::records::provider_destination("model");
        assert!(matches!(
            check_paths(&app.gcx, &destination, [path.as_path()]),
            Err(PathCheckError::Denied(_))
        ));
        let gcx = app.gcx.clone();
        let _reset = HookReset;
        let published = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = published.clone();
        BEFORE_INSPECTION_COMMIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                *gcx.privacy_policy_load.write().unwrap() = saved;
                crate::privacy::publish_test_filename_inputs(&gcx);
                published.store(true, std::sync::atomic::Ordering::Relaxed);
            }));
        });
        let snapshot = checked_snapshot(&app, chat, &receipt.job_id).await.unwrap();
        assert!(observed.load(std::sync::atomic::Ordering::Relaxed));
        check_paths(&app.gcx, &destination, [path.as_path()]).unwrap();
        assert_eq!(snapshot.snapshot.result.unwrap().context_files.len(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_followup_held_fence_matrix() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        for fence in [
            Fence::Customization,
            Fence::Caps,
            Fence::Policy,
            Fence::Classification,
            Fence::Registry,
            Fence::Workspace,
        ] {
            let chat = format!("held-result-fence-{fence:?}");
            let (_temp, app, session, receipt) =
                policy_fixture_with_scope(&chat, true, Some(true)).await;
            let router = crate::http::routers::v1::tool_jobs::router().with_state(app.clone());
            let uri = format!("/chats/{chat}/tool-jobs/{}/result", receipt.job_id);
            let get = || {
                router.clone().oneshot(
                    Request::builder()
                        .uri(uri.as_str())
                        .body(Body::empty())
                        .unwrap(),
                )
            };
            let _reset = HookReset;
            HELD_FENCE.with(|slot| slot.set(Some(fence)));
            let observation = checked_snapshot(&app, &chat, &receipt.job_id)
                .await
                .unwrap();
            assert!(
                observation.result.is_none(),
                "held {fence:?} leaked native output"
            );
            assert_eq!(observation.receipt.job_id, receipt.job_id);
            let response = get().await.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED, "held {fence:?}");
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(json["result"].is_null(), "held {fence:?}");

            land_deferred_jobs(&app, &session).await;
            {
                let live = session.lock().await;
                assert_eq!(
                    live.messages.len(),
                    2,
                    "held {fence:?} landed native output"
                );
                assert_eq!(live.pending_deliveries.len(), 1, "held {fence:?}");
            }
            assert_eq!(
                app.runtime.tool_jobs.delivery_ack_count(),
                0,
                "held {fence:?}"
            );
            HELD_FENCE.with(|slot| slot.set(None));

            let response = get().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "released {fence:?}");
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["result"]["context_files"].as_array().unwrap().len(), 1);
            land_deferred_jobs(&app, &session).await;
            land_deferred_jobs(&app, &session).await;
            assert_eq!(
                app.runtime.tool_jobs.delivery_ack_count(),
                1,
                "released {fence:?}"
            );
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty(), "released {fence:?}");
            assert_eq!(
                live.messages
                    .iter()
                    .filter(|message| {
                        message.content.content_text_only() == "native race result"
                    })
                    .count(),
                1,
                "released {fence:?}"
            );
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round4_mcp_proxy_rechecks_concrete_target() {
        use crate::tools::tools_description::Tool;
        let chat = "deferred-proxy-target";
        let (_temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        session.lock().await.pending_deliveries.clear();
        crate::tools::tools_list::tests::install_proxy_job_fixture(&app.gcx).await;
        app.gcx.tool_catalog_generations.advance_integrations();
        let mut receipts = Vec::new();
        for target in ["mcp_alpha_0", "mcp_beta_1"] {
            let ccx = Arc::new(tokio::sync::Mutex::new(
                crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                    app.clone(),
                    4096,
                    1,
                    false,
                    vec![],
                    chat.into(),
                    None,
                    "model".into(),
                    None,
                    None,
                )
                .await,
            ));
            let receipt = runtime
                .submit_background(
                    crate::tool_jobs::JobBinding {
                        scoped_authorization: None,
                        scope_keys: vec![],
                        chat_id: chat.into(),
                        tool_call_id: target.into(),
                        tool_name: "mcp_call".into(),
                        model: "model".into(),
                        turn_id: "turn".into(),
                    },
                    |_| async move {
                        let args = std::collections::HashMap::from([
                            ("tool_name".into(), serde_json::json!(target)),
                            ("args".into(), serde_json::json!({})),
                        ]);
                        let (_, output) = crate::tools::tool_mcp_call::ToolMcpCall {}
                            .tool_execute(ccx, &target.into(), &args)
                            .await
                            .unwrap();
                        let messages = output
                            .into_iter()
                            .filter_map(|item| match item {
                                crate::call_validation::ContextEnum::ChatMessage(message) => {
                                    Some(message)
                                }
                                _ => None,
                            })
                            .collect();
                        (
                            JobStatus::Succeeded,
                            crate::tool_jobs::JobResult {
                                had_corrections: false,
                                messages,
                                context_files: vec![],
                            },
                        )
                    },
                )
                .await
                .unwrap();
            runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
            assert!(checked_snapshot(&app, chat, &receipt.job_id)
                .await
                .unwrap()
                .result
                .is_some());
            add_call_and_receipt(&mut *session.lock().await, &receipt);
            receipts.push(receipt);
        }
        let policy = app.gcx.config_dir.join("privacy.yaml");
        std::fs::write(
            &policy,
            "tool_access:\n  providers:\n    model: {mcp: [beta]}\n",
        )
        .unwrap();
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        let alpha = checked_snapshot(&app, chat, &receipts[0].job_id).await;
        assert!(
            alpha.map_or(true, |observation| observation.result.is_none()),
            "revoked proxy target must not be returned"
        );
        assert!(checked_snapshot(&app, chat, &receipts[1].job_id)
            .await
            .unwrap()
            .result
            .is_some());
        let _reset = HookReset;
        ensure_bridge(&app);
        runtime
            .wait_background_ack_for_test(chat, &receipts[1].job_id)
            .await;
        // A transient refusal can end alpha's first attempt before its guard and schedule a
        // retry while the bridge is idle, so wait for alpha's own guard visit, not for idle.
        watch(async {
            while audited("before_guard", &receipts[0].job_id) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("alpha must reach its guard");
        // Nothing awaits between the guard and its append, so a pass would already show here.
        assert_eq!(
            landed_for(&*session.lock().await, &receipts[0].job_id),
            0,
            "alpha is withheld at its guard"
        );
        assert!(runtime
            .background_terminal_ref(chat, &receipts[0].job_id)
            .is_some());
        assert!(runtime
            .background_terminal_ref(chat, &receipts[1].job_id)
            .is_none());
        std::fs::write(
            &policy,
            "tool_access:\n  providers:\n    model: {mcp: [alpha, beta]}\n",
        )
        .unwrap();
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        runtime
            .wait_background_ack_for_test(chat, &receipts[0].job_id)
            .await;
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round4_metadata_rechecks_workspace_after_session_wait() {
        let chat = "metadata-workspace-detach";
        let (_temp, app, _, receipt) = policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        app.gcx.published_chat_caps.store(None);
        let gcx = app.gcx.clone();
        METADATA_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                gcx.documents_state
                    .workspace_folders
                    .lock()
                    .unwrap()
                    .clear();
            }))
        });
        assert!(
            checked_snapshot(&app, chat, &receipt.job_id).await.is_err(),
            "detached scope must not produce metadata"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round4_released_result_is_not_http_pending() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let chat = "released-result-not-pending";
        let (_temp, app, _, receipt) = policy_fixture(chat).await;
        app.runtime.tool_jobs.release_results_over(0);
        let _reset = HookReset;
        HELD_FENCE.with(|slot| slot.set(Some(Fence::Policy)));
        let router = crate::http::routers::v1::tool_jobs::router().with_state(app.clone());
        let uri = format!("/chats/{chat}/tool-jobs/{}/result", receipt.job_id);
        let response = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "released results are definitive"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn install_loopback_model(app: &AppState) -> tokio::net::TcpListener {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        let model = Arc::make_mut(caps.chat_models.get_mut("model").unwrap());
        model.base.name = "deferred-job-loopback-fixture".into();
        model.base.endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        model.base.wire_format = crate::llm::WireFormat::OpenaiChatCompletions;
        model.base.tokenizer = "fake".into();
        model.base.n_ctx = 131_072;
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        listener
    }

    async fn install_continuation_history(
        session: &Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        receipt: &JobReceipt,
    ) {
        {
            let mut live = session.lock().await;
            live.thread.include_project_info = false;
            live.thread.auto_enrichment_enabled = Some(false);
            live.pending_deliveries.clear();
            let [call, accepted] = call_and_receipt(receipt);
            live.replace_messages(vec![
                crate::chat::prompts::base_system_message(),
                ChatMessage::new("user".into(), "fixture question".into()),
                call,
                accepted,
            ]);
        }
    }

    async fn read_loopback_continuation(listener: tokio::net::TcpListener) -> serde_json::Value {
        use tokio::io::AsyncWriteExt;
        watch(async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(reply.as_bytes()).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&request).unwrap()
        }).await.expect("idle result must reach the loopback provider without another send")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round4_idle_landing_reaches_provider() {
        let chat = "idle-result-continuation";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        let listener = install_loopback_model(&app).await;
        install_continuation_history(&session, &receipt).await;
        // Force the first audit to lose its fence; only the bridge may start this turn.
        let gcx = app.gcx.clone();
        let mut change = true;
        LANDING_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "before_guard" && std::mem::take(&mut change) {
                    crate::privacy::classification_cache::invalidate(&gcx);
                }
            }))
        });
        ensure_bridge(&app);
        let request = read_loopback_continuation(listener).await;
        assert!(request["messages"]
            .to_string()
            .contains("native race result"));
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round5_metadata_worker_does_not_hold_session() {
        use axum::extract::{Path, State};
        let chat = "metadata-worker-unlocked";
        let (_temp, app, session, receipt) =
            policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        // Exercise real Send admission, but stop the processor from changing
        // the destination while the earlier observation is parked.
        session
            .lock()
            .await
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let caps = app.gcx.published_chat_caps.swap(None).unwrap();
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        METADATA_WORKER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                entered.send(()).unwrap();
                release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
            }))
        });
        let inspect = checked_snapshot(&app, chat, &receipt.job_id);
        tokio::pin!(inspect);
        tokio::select! {
            _ = &mut inspect => panic!("inspection finished before the worker barrier"),
            reached = entered_rx => reached.unwrap(),
        }
        let unlocked = session.try_lock().is_ok();
        if !unlocked {
            release.send(()).unwrap();
            panic!("metadata attachment worker must not hold the chat mutex");
        }
        app.gcx.published_chat_caps.store(Some(caps));
        let response = watch(super::super::handlers::handle_v1_chat_command(
            State(app.clone()),
            Path(chat.into()),
            serde_json::to_vec(&serde_json::json!({
                "type": "user_message", "client_request_id": "unlocked-metadata",
                "content": "send while metadata attachment is checked",
            }))
            .unwrap()
            .into(),
        ))
        .await
        .expect("send must not wait for the metadata worker")
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        assert_eq!(
            session
                .lock()
                .await
                .command_queue
                .front()
                .unwrap()
                .client_request_id,
            "unlocked-metadata"
        );
        release.send(()).unwrap();
        assert!(inspect.await.unwrap().pending);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round5_workspace_boundary_collision_is_http_pending() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use std::cell::RefCell;
        use std::rc::Rc;
        use tower::ServiceExt;
        let chat = "metadata-boundary-contention";
        let (_temp, app, _, receipt) = policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        let caps = app.gcx.published_chat_caps.swap(None).unwrap();
        let gcx = app.gcx.clone();
        let (acquire, acquire_rx) = std::sync::mpsc::channel();
        let (acquired, acquired_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            acquire_rx.recv().unwrap();
            let _held = gcx.documents_state.workspace_folders.lock().unwrap();
            acquired.send(()).unwrap();
            release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
        });
        // Release after checked_snapshot returns but before HTTP reauthorization reads roots.
        let release = Rc::new(RefCell::new(Some(release)));
        let release_at_return = release.clone();
        AFTER_METADATA_OBSERVATION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                release_at_return
                    .borrow_mut()
                    .take()
                    .unwrap()
                    .send(())
                    .unwrap();
            }))
        });
        METADATA_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                acquire.send(()).unwrap();
                acquired_rx.recv_timeout(WATCHDOG).unwrap();
            }))
        });
        let router = crate::http::routers::v1::tool_jobs::router().with_state(app.clone());
        let uri = format!("/chats/{chat}/tool-jobs/{}/result", receipt.job_id);
        let get = || {
            router.clone().oneshot(
                Request::builder()
                    .uri(uri.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = get().await.unwrap();
        worker.join().unwrap();
        assert_eq!(
            response.status(),
            StatusCode::ACCEPTED,
            "scope contention must not become 404"
        );
        app.gcx.published_chat_caps.store(Some(caps));
        assert_eq!(get().await.unwrap().status(), StatusCode::OK);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round5_cancelled_proxy_settles_without_native_output() {
        check_undispatched_proxy_settlement(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round5_proxy_lookup_failure_settles_without_native_output() {
        check_undispatched_proxy_settlement(false).await;
    }

    async fn check_undispatched_proxy_settlement(cancel: bool) {
        use crate::tools::tools_description::Tool;
        let chat = if cancel {
            "queued-proxy-cancel"
        } else {
            "proxy-lookup-failure"
        };
        let (_temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                chat.into(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        crate::tools::tools_list::tests::install_proxy_job_fixture(&app.gcx).await;
        app.gcx.tool_catalog_generations.advance_integrations();
        let (waiting, waiting_rx) = tokio::sync::oneshot::channel();
        let (dispatch, dispatch_rx) = tokio::sync::oneshot::channel();
        let receipt = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "proxy-call".into(),
                    tool_name: "mcp_call".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |abort| async move {
                    waiting.send(()).unwrap();
                    dispatch_rx.await.unwrap();
                    let status = if abort.load(std::sync::atomic::Ordering::Acquire) {
                        JobStatus::Cancelled
                    } else {
                        let args = std::collections::HashMap::from([
                            ("tool_name".into(), serde_json::json!("mcp_missing_target")),
                            ("args".into(), serde_json::json!({})),
                        ]);
                        let error = crate::tools::tool_mcp_call::ToolMcpCall {}
                            .tool_execute(ccx, &"proxy-call".into(), &args)
                            .await
                            .unwrap_err();
                        assert!(
                            error.contains("MCP tool 'mcp_missing_target' not found"),
                            "{error}"
                        );
                        JobStatus::Failed
                    };
                    (
                        status,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "PRIVATE INTERNAL ERROR".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        waiting_rx.await.unwrap();
        if cancel {
            assert_eq!(
                runtime.cancel(chat, &receipt.job_id),
                Some(JobStatus::CancelRequested)
            );
        }
        dispatch.send(()).unwrap();
        let terminal = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        assert_eq!(
            terminal.status,
            if cancel {
                JobStatus::Cancelled
            } else {
                JobStatus::Failed
            }
        );
        let observation = checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("undispatched proxy must be inspectable as a source-free terminal notice");
        let result = observation.snapshot.result.unwrap();
        assert!(result.context_files.is_empty());
        assert_eq!(result.messages.len(), 1);
        assert!(!result.messages[0]
            .content
            .content_text_only()
            .contains("PRIVATE INTERNAL ERROR"));
        let notice = result.messages[0].content.content_text_only();
        assert_eq!(
            notice,
            "Background MCP call ended before dispatch. It was not retried."
        );
        let listener = install_loopback_model(&app).await;
        install_continuation_history(&session, &receipt).await;
        // Removing proxy exposure must not strand a notice with no native data.
        publish_agent_tools(&app.gcx, &["tree"]).await;
        let _reset = HookReset;
        ensure_bridge(&app);
        let request = read_loopback_continuation(listener).await;
        let wire_messages = request["messages"].to_string();
        assert_eq!(wire_messages.matches(&notice).count(), 1);
        assert!(!wire_messages.contains("PRIVATE INTERNAL ERROR"));
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        signal_bridge_destination(&app, chat).await;
        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(
            live.messages
                .iter()
                .filter(|m| m
                    .extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"] == receipt.job_id.as_str()))
                .count(),
            1
        );
        assert_eq!(
            runtime.delivery_ack_count(),
            2,
            "one ACK for this job and one for the fixture"
        );
        assert_eq!(
            runtime.jobs_for_chat(chat),
            2,
            "the tool invocation must not be replayed"
        );
        drop(live);
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round5_dispatched_proxy_without_provenance_stays_withheld() {
        let chat = "missing-proxy-provenance";
        let (_temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        crate::tools::tools_list::tests::install_proxy_job_fixture(&app.gcx).await;
        app.gcx.tool_catalog_generations.advance_integrations();
        let receipt = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "proxy-call".into(),
                    tool_name: "mcp_call".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    crate::tool_jobs::mark_mcp_job_dispatched(None);
                    (
                        JobStatus::Failed,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "PRIVATE INTERNAL ERROR".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let terminal = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        assert!(matches!(
            runtime.mcp_dispatch(chat, &receipt.job_id, terminal.revision),
            Some(crate::tool_jobs::McpJobDispatch::Dispatched(None))
        ));
        assert!(checked_snapshot(&app, chat, &receipt.job_id).await.is_err());
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
            add_call_and_receipt(&mut live, &receipt);
        }
        let _reset = HookReset;
        bridge_scan(&app).await;
        assert_eq!(runtime.delivery_ack_count(), 1);
        assert!(runtime
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());
        assert_eq!(session.lock().await.messages.len(), 4);
        runtime.shutdown().await;
    }

    fn count_landing_stage(stage: &'static str) -> Arc<std::sync::atomic::AtomicUsize> {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = count.clone();
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |current, _| {
                if current == stage {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        count
    }

    async fn set_params_versioned(app: &AppState, chat: &str, patch: serde_json::Value) {
        use axum::extract::{Path, State};
        let session = open_session(app, chat).unwrap();
        let revision = session.lock().await.settings_revision();
        let command = serde_json::json!({
            "type": "set_params_versioned", "client_request_id": "deferred-settings-edit",
            "mutation": {
                "expected_revision": revision, "mutation_id": uuid::Uuid::new_v4(),
                "patch": patch,
            },
        });
        let response = super::super::handlers::handle_v1_chat_command(
            State(app.clone()),
            Path(chat.into()),
            serde_json::to_vec(&command).unwrap().into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    async fn wait_for_continuation_start(
        session: &Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
    ) {
        watch(async {
            loop {
                let live = session.lock().await;
                let started = live
                    .queue_processor_counters
                    .processor_starts
                    .load(std::sync::atomic::Ordering::Relaxed)
                    != 0;
                if started && live.delivery_wake_sources.is_empty() {
                    break;
                }
                let changed = live.queue_notify.clone().notified_owned();
                tokio::pin!(changed);
                changed.as_mut().enable();
                drop(live);
                changed.await;
            }
        })
        .await
        .expect("the idle chat must start its continuation without another send");
    }

    /// Drops queued hints and keeps the job's call and receipt, as after a restart.
    async fn retain_receipt_only(
        session: &Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        receipt: &JobReceipt,
    ) {
        let mut live = session.lock().await;
        live.pending_deliveries.clear();
        if receipt_ownership(&live, &deferred_ref(receipt)).is_empty() {
            add_call_and_receipt(&mut live, receipt);
        }
    }

    fn deferred_ref(receipt: &JobReceipt) -> refact_core::chat_types::DeferredJobRef {
        let binding = &receipt.binding;
        refact_core::chat_types::DeferredJobRef {
            job_id: receipt.job_id.clone(),
            revision: 0,
            chat_id: binding.chat_id.clone(),
            tool_call_id: binding.tool_call_id.clone(),
            tool_name: binding.tool_name.clone(),
            model: binding.model.clone(),
            turn_id: binding.turn_id.clone(),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_sampling_change_at_parked_audit_lands_once_and_continues() {
        let chat = "sampling-change-at-final-audit";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        let listener = install_loopback_model(&app).await;
        install_continuation_history(&session, &receipt).await;
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                entered.send(()).unwrap();
                release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
            }));
        });
        let landed = count_landing_stage("appended");
        ensure_bridge(&app);
        watch(entered_rx)
            .await
            .expect("the bridge must reach its final audit")
            .unwrap();
        set_params_versioned(&app, chat, serde_json::json!({"temperature": 0.5})).await;
        assert_eq!(session.lock().await.thread.temperature, Some(0.5));
        release.send(()).unwrap();
        let request = read_loopback_continuation(listener).await;
        let wire = request["messages"].to_string();
        assert_eq!(wire.matches("native race result").count(), 1);
        let runtime = &app.runtime.tool_jobs;
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        watch(async {
            loop {
                let live = session.lock().await;
                if live
                    .messages
                    .iter()
                    .any(|m| m.role == "assistant" && m.content.content_text_only() == "continued")
                {
                    break;
                }
                let changed = live.queue_notify.clone().notified_owned();
                tokio::pin!(changed);
                changed.as_mut().enable();
                drop(live);
                let _ = tokio::time::timeout(Duration::from_millis(50), changed).await;
            }
        })
        .await
        .expect("the continuation reply must be recorded");
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(runtime.delivery_ack_count(), 1);
        assert_eq!(
            runtime.jobs_for_chat(chat),
            1,
            "the tool invocation must not be replayed"
        );
        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(
            live.messages
                .iter()
                .filter(|m| { m.content.content_text_only() == "native race result" })
                .count(),
            1
        );
        assert!(!live.messages.iter().any(|m| m.role == "error"));
        assert_eq!(live.thread.temperature, Some(0.5));
        drop(live);
        runtime.shutdown().await;
    }

    /// Runs one inspection, parked inside its blocking audit worker (the full audit,
    /// or the metadata fallback) while `edit` commits a settings change.
    async fn inspect_across_edit(
        app: &AppState,
        chat: &str,
        job_id: &str,
        metadata: bool,
        edit: impl std::future::Future<Output = ()>,
    ) -> Result<ObservedJob, String> {
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let worker: Box<dyn FnOnce() + Send> = Box::new(move || {
            entered.send(()).unwrap();
            release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
        });
        let slot = if metadata {
            &METADATA_WORKER
        } else {
            &INSPECTION_WORKER
        };
        slot.with(|slot| *slot.borrow_mut() = Some(worker));
        let inspection = tokio::spawn({
            let (app, chat, job_id) = (app.clone(), chat.to_owned(), job_id.to_owned());
            async move { checked_snapshot(&app, &chat, &job_id).await }
        });
        watch(entered_rx)
            .await
            .expect("the inspection must reach its audit worker")
            .unwrap();
        edit.await;
        release.send(()).unwrap();
        inspection.await.unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_sampling_change_during_inspection_returns_the_result() {
        let chat = "sampling-change-during-inspection";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        let job = receipt.job_id.as_str();
        let edit = set_params_versioned(&app, chat, serde_json::json!({"temperature": 0.5}));
        let observed = inspect_across_edit(&app, chat, job, false, edit)
            .await
            .expect("a sampling-only edit must not hide the result");
        assert_eq!(session.lock().await.thread.temperature, Some(0.5));
        assert!(!observed.pending);
        assert_eq!(
            observed.snapshot.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result",
        );
        let edit = async { session.lock().await.thread.mode = "explore".into() };
        assert!(
            inspect_across_edit(&app, chat, job, false, edit)
                .await
                .is_err(),
            "a real destination change must still withhold",
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_sampling_change_during_metadata_fallback_stays_pending() {
        let chat = "sampling-change-during-metadata";
        let (_temp, app, session, receipt) =
            policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        app.gcx.published_chat_caps.store(None);
        let job = receipt.job_id.as_str();
        let edit = async { session.lock().await.thread.temperature = Some(0.5) };
        let observed = inspect_across_edit(&app, chat, job, true, edit)
            .await
            .expect("a sampling-only edit must not fail metadata inspection");
        assert!(observed.pending);
        assert!(observed.snapshot.result.is_none());
        let edit = async { session.lock().await.thread.mode = "explore".into() };
        assert!(
            inspect_across_edit(&app, chat, job, true, edit)
                .await
                .is_err(),
            "a real destination change must still refuse metadata",
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_removed_provider_lands_when_publication_restores_it() {
        let chat = "provider-authority-restored";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        set_result_provider(&app, "http://127.0.0.1:1").await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps.clone(), 0).await;
        retain_receipt_only(&session, &receipt).await;
        app.gcx.providers.write().await.remove("model").unwrap();
        let _reset = HookReset;
        let landed = count_landing_stage("appended");
        bridge_scan(&app).await;
        let runtime = &app.runtime.tool_jobs;
        assert_eq!(runtime.delivery_ack_count(), 0);
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        assert!(session
            .lock()
            .await
            .messages
            .iter()
            .all(|m| { m.content.content_text_only() != "native race result" }));
        set_result_provider(&app, "http://127.0.0.1:1").await;
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        wait_for_continuation_start(&session).await;
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(runtime.delivery_ack_count(), 1);
        assert_eq!(
            runtime.jobs_for_chat(chat),
            1,
            "the tool invocation must not be replayed"
        );
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_detached_scope_lands_when_workspace_publication_restores_it() {
        let chat = "scope-restored-by-workspace";
        let (temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        let root = temp.path().join("workspace");
        let second = temp.path().join("second");
        std::fs::create_dir(&second).unwrap();
        let attached = vec![root.clone(), second.clone()];
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = attached.clone();
        let receipt = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![crate::tool_jobs::ScopeKey::Worktree {
                        project: second.clone(),
                        root: second.clone(),
                    }],
                    chat_id: chat.into(),
                    tool_call_id: "scoped-call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new("tool".into(), "scoped result".into())],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        assert!(checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .unwrap()
            .result
            .is_some());
        retain_receipt_only(&session, &receipt).await;
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        let _reset = HookReset;
        let landed = count_landing_stage("appended");
        bridge_scan(&app).await;
        assert_eq!(
            runtime.delivery_ack_count(),
            1,
            "only the fixture job is acknowledged"
        );
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = attached;
        app.gcx.client_state_refresh.workspace_changed(&app.gcx);
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        wait_for_continuation_start(&session).await;
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(runtime.delivery_ack_count(), 2);
        assert_eq!(
            session
                .lock()
                .await
                .messages
                .iter()
                .filter(|m| { m.content.content_text_only() == "scoped result" })
                .count(),
            1
        );
        assert_eq!(
            runtime.jobs_for_chat(chat),
            2,
            "the tool invocation must not be replayed"
        );
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_unresolved_destination_lands_when_caps_restore_the_model() {
        let chat = "destination-restored-by-caps";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        let mut missing = (*caps).clone();
        missing.chat_models.remove("model").unwrap();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(missing), 0).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        let landed = count_landing_stage("appended");
        bridge_scan(&app).await;
        let runtime = &app.runtime.tool_jobs;
        assert_eq!(runtime.delivery_ack_count(), 0);
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        wait_for_continuation_start(&session).await;
        assert_eq!(landed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(runtime.delivery_ack_count(), 1);
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_timed_retries_stop_after_the_backoff_cap() {
        let chat = "bounded-timed-retries";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        // A workspace change that caps have not caught up with stays changed.
        let root = temp.path().join("unpublished-workspace");
        std::fs::create_dir(&root).unwrap();
        *app.gcx.documents_state.workspace_folders.lock().unwrap() = vec![root];
        let caps = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        let _reset = HookReset;
        tokio::time::pause();
        ensure_bridge(&app);
        step_paused_bridge("the bounded timed retries", || {
            audited("attempt", &receipt.job_id) > usize::from(MAX_BRIDGE_RECONCILE_ATTEMPTS)
                && !bridge_retry_armed()
        })
        .await;
        let bounded = audited("attempt", &receipt.job_id);
        assert!(
            bounded > usize::from(MAX_BRIDGE_RECONCILE_ATTEMPTS),
            "{bounded}"
        );
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            audited("attempt", &receipt.job_id),
            bounded,
            "a destination that stays changed must not be re-audited on a timer forever",
        );
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);
        crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_metadata_fallback_waits_for_the_held_session() {
        let chat = "metadata-waits-for-session";
        let (_temp, app, session, receipt) =
            policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        let (worker_entered, worker_entered_rx) = tokio::sync::oneshot::channel();
        let (worker_release, worker_release_rx) = std::sync::mpsc::channel::<()>();
        METADATA_WORKER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                worker_entered.send(()).unwrap();
                worker_release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
            }))
        });
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        BEFORE_METADATA_LOCK.with(|slot| *slot.borrow_mut() = Some(entered));
        app.gcx.published_chat_caps.store(None);
        let inspection = tokio::spawn({
            let (app, job_id) = (app.clone(), receipt.job_id.clone());
            async move { checked_snapshot(&app, chat, &job_id).await }
        });
        watch(worker_entered_rx)
            .await
            .expect("the fallback must check its scope without the chat lock")
            .unwrap();
        let held = session.lock().await;
        worker_release.send(()).unwrap();
        watch(entered_rx)
            .await
            .expect("the fallback must reach its session check")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !inspection.is_finished(),
            "the metadata fallback bypassed the held session"
        );
        app.gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clear();
        drop(held);
        assert!(
            inspection.await.unwrap().is_err(),
            "a detach during the session wait must refuse",
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_detach_inside_the_writer_is_metadata_then_refused() {
        let chat = "metadata-detach-inside-writer";
        let (_temp, app, _, receipt) = policy_fixture_with_scope(chat, false, Some(false)).await;
        let _reset = HookReset;
        app.gcx.published_chat_caps.store(None);
        let gcx = app.gcx.clone();
        let (acquire, acquire_rx) = std::sync::mpsc::channel();
        let (acquired, acquired_rx) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            acquire_rx.recv().unwrap();
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            roots.clear();
            acquired.send(()).unwrap();
            release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
        });
        METADATA_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                acquire.send(()).unwrap();
                acquired_rx.recv_timeout(WATCHDOG).unwrap();
            }))
        });
        // Accepted residual: the writer has not published the detach yet, so the
        // answer comes from the last committed roots and carries no payload.
        let observed = checked_snapshot(&app, chat, &receipt.job_id)
            .await
            .expect("an unpublished detach answers from the committed roots");
        assert!(observed.pending);
        assert!(
            observed.snapshot.result.is_none(),
            "no native payload during the write"
        );
        release.send(()).unwrap();
        writer.join().unwrap();
        assert!(
            checked_snapshot(&app, chat, &receipt.job_id).await.is_err(),
            "the published detach must refuse at the next inspection",
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round6_proxy_cancelled_after_dispatch_is_not_reported_undispatched() {
        use crate::tools::tools_description::Tool;
        let chat = "proxy-cancelled-in-flight";
        let (_temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        crate::tools::tools_list::tests::install_hanging_proxy_job_fixture(
            &app.gcx,
            entered.clone(),
        )
        .await;
        app.gcx.tool_catalog_generations.advance_integrations();
        let ccx = Arc::new(tokio::sync::Mutex::new(
            crate::at_commands::at_commands::AtCommandsContext::new_from_app(
                app.clone(),
                4096,
                1,
                false,
                vec![],
                chat.into(),
                None,
                "model".into(),
                None,
                None,
            )
            .await,
        ));
        let receipt = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "proxy-call".into(),
                    tool_name: "mcp_call".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |abort| async move {
                    let args = std::collections::HashMap::from([
                        ("tool_name".into(), serde_json::json!("mcp_slow_wait")),
                        ("args".into(), serde_json::json!({})),
                    ]);
                    let mut proxy = crate::tools::tool_mcp_call::ToolMcpCall {};
                    let call_id = "proxy-call".to_string();
                    let call = proxy.tool_execute(ccx, &call_id, &args);
                    tokio::pin!(call);
                    while !abort.load(std::sync::atomic::Ordering::Acquire) {
                        tokio::select! {
                            _ = &mut call => panic!("the fixture call never finishes by itself"),
                            _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                        }
                    }
                    (
                        JobStatus::Cancelled,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "cancelled in flight".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        watch(entered.notified())
            .await
            .expect("the proxy must reach its concrete target");
        assert_eq!(
            runtime.cancel(chat, &receipt.job_id),
            Some(JobStatus::CancelRequested)
        );
        let terminal = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        assert_eq!(terminal.status, JobStatus::Cancelled);
        assert!(matches!(
            runtime.mcp_dispatch(chat, &receipt.job_id, terminal.revision),
            Some(crate::tool_jobs::McpJobDispatch::Dispatched(Some(target)))
                if target.tool == "mcp_slow_wait"
        ));
        let undispatched = "Background MCP call ended before dispatch. It was not retried.";
        let observed = checked_snapshot(&app, chat, &receipt.job_id).await.unwrap();
        let text = observed.snapshot.result.unwrap().messages[0]
            .content
            .content_text_only();
        assert_eq!(text, "cancelled in flight");
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        session
            .lock()
            .await
            .queue_processor_running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        ensure_bridge(&app);
        runtime
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        let live = session.lock().await;
        let landed: Vec<_> = live
            .messages
            .iter()
            .map(|m| m.content.content_text_only())
            .collect();
        assert_eq!(
            landed
                .iter()
                .filter(|text| *text == "cancelled in flight")
                .count(),
            1
        );
        assert!(!landed.iter().any(|text| text == undispatched));
        drop(live);
        assert_eq!(
            runtime.jobs_for_chat(chat),
            2,
            "the tool invocation must not be replayed"
        );
        runtime.shutdown().await;
    }

    /// Waits until the job's terminal result is acknowledged. A job that has not finished has no
    /// pending terminal either, so the wait starts at its terminal.
    async fn wait_for_ack(app: &AppState, chat: &str, job_id: &str) {
        let runtime = &app.runtime.tool_jobs;
        watch(async {
            runtime.wait_terminal(chat, job_id).await;
            while runtime.background_terminal_ref(chat, job_id).is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the result must be acknowledged");
    }

    fn landed_for(session: &super::super::types::ChatSession, job_id: &str) -> usize {
        session
            .messages
            .iter()
            .filter(|m| {
                m.extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"].as_str() == Some(job_id))
            })
            .count()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_exhausted_envelope_does_not_strand_a_fresh_one() {
        let chat = "per-envelope-budget";
        let (_temp, app, session, first) = policy_fixture(chat).await;
        retain_receipt_only(&session, &first).await;
        let _reset = HookReset;
        // The first envelope keeps meeting a stale audit and spends its budget.
        let refused = (first.job_id.clone(), Reconcile::Timed);
        FORCED_REFUSAL.with(|slot| *slot.borrow_mut() = Some(refused));
        tokio::time::pause();
        ensure_bridge(&app);
        tokio::time::sleep(Duration::from_secs(600)).await;
        let spent = audited("attempt", &first.job_id);
        assert!(
            spent > usize::from(MAX_BRIDGE_RECONCILE_ATTEMPTS),
            "{spent}"
        );
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(
            audited("attempt", &first.job_id),
            spent,
            "the first budget is spent"
        );
        tokio::time::resume();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let runtime = &app.runtime.tool_jobs;
        let second = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "second-call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "second-turn".into(),
                },
                |_| async move {
                    released.await.unwrap();
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new("tool".into(), "second result".into())],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        add_call_and_receipt(&mut *session.lock().await, &second);
        // A busy final fence, released without any publication.
        HELD_FENCE.with(|slot| slot.set(Some(Fence::Caps)));
        release.send(()).unwrap();
        watch(async {
            while audited("before_guard", &second.job_id) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fresh envelope must reach its final fence");
        // The fresh envelope's own timer retries it; the exhausted one is not re-audited.
        let first_audits = audited("attempt", &first.job_id);
        watch(async {
            while audited("before_guard", &second.job_id) < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the fresh envelope retries its contention");
        assert_eq!(
            audited("attempt", &first.job_id),
            first_audits,
            "another envelope's retries never re-audit the exhausted one"
        );
        HELD_FENCE.with(|slot| slot.set(None));
        wait_for_ack(&app, chat, &second.job_id).await;
        wait_for_continuation_start(&session).await;
        let live = session.lock().await;
        assert_eq!(landed_for(&live, &second.job_id), 1);
        assert_eq!(landed_for(&live, &first.job_id), 0);
        assert_eq!(
            live.pending_deliveries.len(),
            1,
            "the first envelope stays pending"
        );
        drop(live);
        assert_eq!(runtime.delivery_ack_count(), 1);
        assert!(runtime
            .background_terminal_ref(chat, &first.job_id)
            .is_some());
        assert_eq!(
            runtime.jobs_for_chat(chat),
            2,
            "no tool invocation is replayed"
        );
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_long_contention_lands_after_release_without_publication() {
        let chat = "long-contention";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        tokio::time::pause();
        HELD_FENCE.with(|slot| slot.set(Some(Fence::Caps)));
        let started = tokio::time::Instant::now();
        ensure_bridge(&app);
        // Hold the fence for 120 s, far past the bounded budget for changed destinations (about
        // 13.5 s): contention must still be retried when the fence is released.
        step_paused_bridge("the 120 s contention hold", || {
            started.elapsed() >= Duration::from_secs(120)
        })
        .await;
        let attempts = audited("before_guard", &receipt.job_id);
        assert!(attempts > 20, "contention must keep retrying: {attempts}");
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 0);
        HELD_FENCE.with(|slot| slot.set(None));
        wait_for_ack(&app, chat, &receipt.job_id).await;
        assert_eq!(landed_for(&*session.lock().await, &receipt.job_id), 1);
        assert_eq!(app.runtime.tool_jobs.delivery_ack_count(), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// A chat whose stored model is `a/model`, with `b/model` also available, and a
    /// filename zone that lets the result's context file go only to `allowed`.
    async fn zoned_destination_fixture(
        chat: &str,
        allowed: &[&str],
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
        JobReceipt,
    ) {
        // Legacy jobs have no model pin, so the current destination’s filename policy decides.
        let (temp, app, session, receipt) =
            policy_fixture_with_binding(chat, true, None, false).await;
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        for id in ["a/model", "b/model"] {
            let mut model = (*caps.chat_models["model"]).clone();
            model.base.id = id.into();
            caps.chat_models.insert(id.into(), Arc::new(model));
        }
        caps.defaults.chat_default_model = "a/model".into();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(caps), 0).await;
        let send_to = allowed
            .iter()
            .map(|provider| format!("\"{provider}\""))
            .collect::<Vec<_>>();
        std::fs::write(
            app.gcx.config_dir.join("privacy.yaml"),
            format!(
            "zones:\n  - name: restricted\n    patterns: [\"readme.txt\"]\n    send_to: [{}]\n  \
             - name: normal\n    patterns: [\"*\"]\n    send_to: [\"*\"]\n",
            send_to.join(", "),
        ),
        )
        .unwrap();
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        session.lock().await.thread.model = "a/model".into();
        (temp, app, session, receipt)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_command_override_is_the_clearance_destination() {
        for (chat, allowed) in [
            ("override-denied", &["a"][..]),
            ("override-allowed", &["a", "b"]),
        ] {
            let (_temp, app, session, receipt) = zoned_destination_fixture(chat, allowed).await;
            session.lock().await.active_command.model_override = Some("b/model".into());
            let observed = checked_snapshot(&app, chat, &receipt.job_id).await;
            land_deferred_jobs(&app, &session).await;
            let live = session.lock().await;
            let native = live
                .messages
                .iter()
                .any(|m| m.content.content_text_only() == "native race result");
            if allowed.contains(&"b") {
                assert!(observed.unwrap().snapshot.result.is_some(), "{chat}");
                assert!(
                    native,
                    "{chat}: the allowed override destination receives it"
                );
            } else {
                assert!(
                    observed.map_or(true, |observed| observed.snapshot.result.is_none()),
                    "{chat}: inspection must not return the payload to a denied override",
                );
                assert!(!native, "{chat}: landing must withhold the native result");
            }
            drop(live);
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_empty_model_clears_for_the_project_default() {
        let chat = "project-default-destination";
        // The global default `a/model` may receive the file; the project default may not.
        let (_temp, app, session, receipt) = zoned_destination_fixture(chat, &["a"]).await;
        session.lock().await.thread.model.clear();
        let global = app
            .gcx
            .published_chat_caps
            .load_full()
            .unwrap()
            .caps
            .clone();
        // A publication that does not belong to the chat's root is stale: no destination yet.
        crate::global_context::tests::republish_without_project_defaults(&app.gcx);
        let stale = checked_snapshot(&app, chat, &receipt.job_id).await;
        assert!(
            stale.map_or(true, |observed| observed.snapshot.result.is_none()),
            "a stale publication must not clear the result for its own default"
        );
        land_deferred_jobs(&app, &session).await;
        {
            let live = session.lock().await;
            assert_eq!(
                landed_for(&live, &receipt.job_id),
                0,
                "nothing lands while stale"
            );
            assert!(live.pending_deliveries.iter().any(|pending| {
                pending
                    .deferred_job
                    .as_ref()
                    .is_some_and(|reference| reference.job_id == receipt.job_id)
            }));
        }
        // The publication for the chat's root carries the project default, as dispatch sees it.
        let mut project = (*global).clone();
        project.defaults.chat_default_model = "b/model".into();
        crate::global_context::tests::install_stamped_caps(&app.gcx, Arc::new(project), 0).await;
        let observed = checked_snapshot(&app, chat, &receipt.job_id).await;
        assert!(
            observed.map_or(true, |observed| observed.snapshot.result.is_none()),
            "the project default may not receive the result"
        );
        land_deferred_jobs(&app, &session).await;
        let live = session.lock().await;
        assert!(!live
            .messages
            .iter()
            .any(|m| m.content.content_text_only() == "native race result"));
        assert_eq!(
            landed_for(&live, &receipt.job_id),
            1,
            "only the refusal notice lands"
        );
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_removed_call_voids_its_pending_result() {
        let chat = "originating-call-removed";
        let (_temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        session.lock().await.pending_deliveries.clear();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let receipt = runtime
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "edited-call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "edited-turn".into(),
                },
                |_| async move {
                    released.await.unwrap();
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "edited-away result".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let call_id = {
            let mut live = session.lock().await;
            add_call_and_receipt(&mut live, &receipt);
            let call = live.messages[live.messages.len() - 2].message_id.clone();
            assert!(live.remove_message(&call).is_some());
            assert!(receipt_ownership(&live, &deferred_ref(&receipt)).is_empty());
            call
        };
        let _reset = HookReset;
        ensure_bridge(&app);
        release.send(()).unwrap();
        wait_for_ack(&app, chat, &receipt.job_id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let live = session.lock().await;
        assert!(live.messages.iter().all(|m| m.message_id != call_id));
        assert_eq!(
            landed_for(&live, &receipt.job_id),
            0,
            "a voided result never lands"
        );
        assert!(
            live.pending_deliveries.is_empty(),
            "the envelope is settled"
        );
        let id = format!("tool_job:{}:{}", receipt.job_id, 2);
        assert_eq!(
            live.delivery_status(&id),
            super::super::types::DeliveryStatus::Superseded
        );
        assert_eq!(
            live.queue_processor_counters
                .processor_starts
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no continuation starts for a voided result",
        );
        drop(live);
        assert_eq!(
            runtime.delivery_ack_count(),
            2,
            "one ACK for the fixture and one terminal"
        );
        assert_eq!(
            runtime.jobs_for_chat(chat),
            2,
            "the tool invocation is not replayed"
        );
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_unrelated_history_edit_still_lands() {
        let chat = "unrelated-history-edit";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut live = session.lock().await;
            live.add_message(ChatMessage::new(
                "user".into(),
                "an unrelated question".into(),
            ));
            let unrelated = live.messages.last().unwrap().message_id.clone();
            assert!(live.remove_message(&unrelated).is_some());
        }
        land_deferred_jobs(&app, &session).await;
        let live = session.lock().await;
        assert_eq!(landed_for(&live, &receipt.job_id), 1);
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_failed_bridge_start_is_replaced_by_the_next_submission() {
        let chat = "bridge-start-failure";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        BRIDGE_START_FAILURE.with(|fail| fail.set(true));
        ensure_bridge(&app);
        watch(async {
            while !app.runtime.tool_jobs.completion_bridge_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed bridge task must finish");
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());
        // The next submission reinstalls the bridge, which lands the retained result.
        ensure_bridge(&app);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(landed_for(&*session.lock().await, &receipt.job_id), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// Pure main stranded an idle completion when its final clearance saw a changed privacy
    /// context (`finish_audit` → "privacy context changed"): it skipped the envelope and
    /// nothing tried again. Written against helpers that main also has.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round7_changed_privacy_context_at_final_clearance_still_lands() {
        let chat = "privacy-context-changed-at-final-clearance";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
            let receipted = live.messages.iter().any(|message| {
                message
                    .extra
                    .get("tool_job")
                    .is_some_and(|meta| meta["job_id"] == receipt.job_id.as_str())
            });
            if !receipted {
                let mut call = ChatMessage::new("assistant".into(), String::new());
                call.message_id = receipt.binding.turn_id.clone();
                call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                    "id": receipt.binding.tool_call_id,
                    "type": "function",
                    "function": {"name": receipt.binding.tool_name, "arguments": "{}"},
                }))
                .unwrap()]);
                live.add_message(call);
                live.add_message(receipt_message(&receipt));
            }
            // Keep the oracle local: the requested continuation is observed, not run.
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let _reset = HookReset;
        let gcx = app.gcx.clone();
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                crate::privacy::classification_cache::invalidate(&gcx);
            }));
        });
        ensure_bridge(&app);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(
            live.messages
                .iter()
                .filter(|m| m.content.content_text_only() == "native race result")
                .count(),
            1
        );
        assert!(
            live.delivery_wake_sources.contains("external"),
            "a continuation is requested"
        );
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// A job bound to the turn `add_open_call` creates for the same call.
    fn cat_binding(chat: &str, call_id: &str) -> crate::tool_jobs::JobBinding {
        crate::tool_jobs::JobBinding {
            scoped_authorization: None,
            scope_keys: vec![],
            chat_id: chat.into(),
            tool_call_id: call_id.into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: format!("turn-{call_id}"),
        }
    }

    fn add_open_call(session: &mut super::super::types::ChatSession, call_id: &str) {
        let mut call = ChatMessage::new("assistant".into(), String::new());
        call.message_id = format!("turn-{call_id}");
        call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
            "id": call_id,
            "type": "function",
            "function": {"name": "cat", "arguments": "{}"},
        }))
        .unwrap()]);
        session.add_message(call);
    }

    fn tool_output(text: &str) -> crate::tool_jobs::JobResult {
        crate::tool_jobs::JobResult {
            had_corrections: false,
            messages: if text.is_empty() {
                vec![]
            } else {
                vec![ChatMessage::new("tool".into(), text.into())]
            },
            context_files: vec![],
        }
    }

    /// A fixture chat whose only pending work is the result of a new job on `call_id`.
    async fn fresh_call_fixture(
        chat: &str,
    ) -> (
        tempfile::TempDir,
        AppState,
        Arc<tokio::sync::Mutex<super::super::types::ChatSession>>,
    ) {
        let (temp, app, session, old) = policy_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let old = runtime.get(chat, &old.job_id).unwrap();
        runtime
            .ack_delivered(chat, &old.receipt.job_id, old.revision)
            .await
            .unwrap();
        session.lock().await.pending_deliveries.clear();
        (temp, app, session)
    }

    fn landed_text(session: &super::super::types::ChatSession, job_id: &str) -> Vec<String> {
        session
            .messages
            .iter()
            .filter(|m| {
                m.extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"].as_str() == Some(job_id))
            })
            .map(|m| format!("{}: {}", m.role, m.content.content_text_only()))
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detached_python_feeds_wait_for_the_result_and_do_not_wake_a_second_time() {
        use crate::feeds::delivery::{is_feed_context, take_context_for_session};
        use serde_json::json;
        let chat = "python-feed-job";
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = app.runtime.tool_jobs.clone();
        let binding = crate::tool_jobs::JobBinding {
            tool_name: "python".into(),
            ..cat_binding(chat, "python-1")
        };
        let producer = app.clone();
        let receipt = runtime
            .submit_background(binding, |_| async move {
                let feeds = &producer.runtime.feeds;
                let channel = feeds
                    .execute(&producer, chat, "run", "channel", json!({"name":"ci"}))
                    .await
                    .unwrap();
                feeds
                    .execute(
                        &producer,
                        chat,
                        "run",
                        "subscribe",
                        json!({"sources":[channel["descriptor"]],"model":"wake","max_events":1}),
                    )
                    .await
                    .unwrap();
                feeds
                    .execute(
                        &producer,
                        chat,
                        "run",
                        "emit",
                        json!({"channel":"ci", "summary":"checkout failed"}),
                    )
                    .await
                    .unwrap();
                feeds.end_run(chat, "run");
                (JobStatus::Succeeded, tool_output("started watching"))
            })
            .await
            .unwrap();
        let snapshot = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        assert_eq!(snapshot.status, JobStatus::Succeeded);
        runtime.result_landed(chat, &receipt.job_id, snapshot.revision + 1);
        {
            let mut live = session.lock().await;
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            add_call_and_receipt(&mut live, &receipt);
            assert!(take_context_for_session(&app, &mut live).is_empty());
            assert!(live.delivery_wake_sources.is_empty());
            assert_eq!(
                app.runtime.feeds.list_json(chat, 0, false)[0]["wake_held"],
                1
            );
        }
        ensure_bridge(&app);
        wait_for_ack(&app, chat, &receipt.job_id).await;
        let mut live = session.lock().await;
        assert_eq!(
            landed_text(&live, &receipt.job_id),
            ["event: started watching"]
        );
        let context = take_context_for_session(&app, &mut live);
        assert_eq!(context.len(), 1);
        assert!(is_feed_context(&context[0]));
        assert!(context[0]
            .content
            .content_text_only()
            .contains("checkout failed"));
        assert!(!live
            .messages
            .iter()
            .any(crate::feeds::delivery::is_feed_message));
        assert!(live.pending_deliveries.is_empty());
        runtime.result_landed(chat, &receipt.job_id, snapshot.revision);
        assert!(take_context_for_session(&app, &mut live).is_empty());
        drop(live);
        app.runtime.feeds.end_chat(chat);
        runtime.shutdown().await;
    }

    /// Stop drops the inline claim, so the still-running job detaches, and the call is
    /// closed as interrupted. The late result lands once, as an event.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_stop_during_inline_claim_lands_the_late_result_once() {
        let chat = "stop-during-inline-claim";
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = app.runtime.tool_jobs.clone();
        add_open_call(&mut *session.lock().await, "stopped-call");
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let mut claim = Box::pin(runtime.submit(
            cat_binding(chat, "stopped-call"),
            Duration::from_secs(60),
            |_| async move {
                released.await.unwrap();
                (JobStatus::Succeeded, tool_output("late result"))
            },
        ));
        assert!(futures::poll!(&mut claim).is_pending());
        drop(claim);
        session
            .lock()
            .await
            .clear_pending_tool_calls_for_interruption();
        let job_id = runtime
            .list(Some(chat))
            .into_iter()
            .find(|(job, _)| job.receipt.binding.tool_call_id == "stopped-call")
            .map(|(job, _)| job.receipt.job_id)
            .expect("the stopped claim leaves its job running");
        ensure_bridge(&app);
        release.send(()).unwrap();
        runtime.wait_terminal(chat, &job_id).await.unwrap();
        wait_for_ack(&app, chat, &job_id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let live = session.lock().await;
        assert_eq!(landed_text(&live, &job_id), ["event: late result"]);
        assert!(live.messages.iter().any(|m| {
            m.tool_call_id == "stopped-call"
                && m.content.content_text_only() == "Tool call cancelled by interruption."
        }));
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        assert_eq!(runtime.jobs_for_chat(chat), 2, "the tool is not replayed");
        runtime.shutdown().await;
    }

    /// A durable run whose goal stopped refuses to merge the receipt, and the run's abort
    /// closes the call. The late result still lands, as an event.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_refused_goal_merge_lands_the_late_result() {
        let chat = "refused-goal-merge";
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = app.runtime.tool_jobs.clone();
        add_open_call(&mut *session.lock().await, "unmerged-call");
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let receipt = runtime
            .submit_background(cat_binding(chat, "unmerged-call"), |_| async move {
                released.await.unwrap();
                (JobStatus::Succeeded, tool_output("late goal result"))
            })
            .await
            .unwrap();
        {
            let mut live = session.lock().await;
            live.apply_run_abort();
            assert!(receipt_ownership(&live, &deferred_ref(&receipt)).is_empty());
        }
        ensure_bridge(&app);
        release.send(()).unwrap();
        runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        wait_for_ack(&app, chat, &receipt.job_id).await;
        let live = session.lock().await;
        assert_eq!(
            landed_text(&live, &receipt.job_id),
            ["event: late goal result"]
        );
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        assert_eq!(runtime.jobs_for_chat(chat), 2, "the tool is not replayed");
        runtime.shutdown().await;
    }

    /// A call with no answer yet keeps waiting; once the turn closes it, the result lands.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_unanswered_call_waits_for_its_answer() {
        let chat = "unanswered-call-waits";
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = app.runtime.tool_jobs.clone();
        add_open_call(&mut *session.lock().await, "open-call");
        let receipt = runtime
            .submit_background(cat_binding(chat, "open-call"), |_| async move {
                (JobStatus::Succeeded, tool_output("answer later"))
            })
            .await
            .unwrap();
        runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        let _reset = HookReset;
        ensure_bridge(&app);
        watch(async {
            loop {
                let pending = session.lock().await.pending_deliveries.iter().any(|d| {
                    d.deferred_job
                        .as_ref()
                        .is_some_and(|reference| reference.job_id == receipt.job_id)
                });
                if pending {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the completion is enqueued");
        tokio::time::sleep(Duration::from_millis(300)).await;
        {
            let live = session.lock().await;
            assert!(landed_text(&live, &receipt.job_id).is_empty());
            assert_eq!(live.pending_deliveries.len(), 1);
        }
        assert!(runtime
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());
        session
            .lock()
            .await
            .clear_pending_tool_calls_for_interruption();
        land_deferred_jobs(&app, &session).await;
        wait_for_ack(&app, chat, &receipt.job_id).await;
        let live = session.lock().await;
        assert_eq!(landed_text(&live, &receipt.job_id), ["event: answer later"]);
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        runtime.shutdown().await;
    }

    /// Hard-cap eviction while the final audit runs must not strand the envelope: a fresh
    /// pass settles it with the source-free not-kept notice.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_eviction_during_final_audit_settles_with_the_notice() {
        let chat = "evicted-during-final-audit";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        let runtime = app.runtime.tool_jobs.clone();
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                // Another chat's completion pushes this record past the hard cap.
                runtime.evict_undelivered_over(0);
            }));
        });
        ensure_bridge(&app);
        watch(async {
            while landed_text(&*session.lock().await, &receipt.job_id).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the envelope must settle");
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let live = session.lock().await;
        let landed = landed_text(&live, &receipt.job_id);
        assert_eq!(landed.len(), 1, "{landed:?}");
        assert!(landed[0].contains(STRANDED_REASON), "{landed:?}");
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// Cancelling a parked envelope in an idle chat acknowledges its result at once.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_cancelled_parked_result_is_acknowledged() {
        let chat = "cancelled-parked-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        let parked = (receipt.job_id.clone(), Reconcile::Publication);
        FORCED_REFUSAL.with(|slot| *slot.borrow_mut() = Some(parked));
        ensure_bridge(&app);
        watch(async {
            while audited("attempt", &receipt.job_id) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the envelope is parked");
        let id = session.lock().await.pending_deliveries[0].id.clone();
        watch(async {
            while !retry_ids(chat).contains(&id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the parked envelope is enrolled for a publication");
        super::super::delivery::update_pending_delivery_in_chat(app.clone(), chat, &id, None, true)
            .await
            .unwrap();
        wait_for_ack(&app, chat, &receipt.job_id).await;
        watch(async {
            while retry_ids(chat).contains(&id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the cancelled envelope's retry entry is forgotten");
        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert!(landed_text(&live, &receipt.job_id).is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// A result without output still answers its call with a notice. When the job did not
    /// finish cleanly, its effects may be unknown and the call is not to be repeated blindly.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_empty_result_lands_a_notice() {
        let unknown = "event: Background tool `cat` ended without output; its effects may be \
                       unknown. Do not repeat the call blindly.";
        for (chat, status, notice) in [
            (
                "empty-result",
                JobStatus::Succeeded,
                "event: Background tool `cat` finished without output.",
            ),
            ("empty-cancelled-result", JobStatus::Cancelled, unknown),
            ("empty-unknown-result", JobStatus::Unknown, unknown),
        ] {
            let (_temp, app, session) = fresh_call_fixture(chat).await;
            let runtime = app.runtime.tool_jobs.clone();
            let (release, released) = tokio::sync::oneshot::channel::<()>();
            let receipt = runtime
                .submit_background(cat_binding(chat, "silent-call"), move |_| async move {
                    released.await.unwrap();
                    (status, tool_output(""))
                })
                .await
                .unwrap();
            add_call_and_receipt(&mut *session.lock().await, &receipt);
            ensure_bridge(&app);
            release.send(()).unwrap();
            runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
            wait_for_ack(&app, chat, &receipt.job_id).await;
            let live = session.lock().await;
            assert_eq!(landed_text(&live, &receipt.job_id), [notice], "{chat}");
            assert!(live.pending_deliveries.is_empty());
            drop(live);
            runtime.shutdown().await;
        }
    }

    /// A panicked audit worker is retried instead of stranding the result.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round8_panicked_audit_worker_is_retried() {
        let chat = "panicked-audit-worker";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("injected audit worker panic")));
        });
        ensure_bridge(&app);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert_eq!(landed_for(&*session.lock().await, &receipt.job_id), 1);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// Retry-from-index drops the originating turn. A replacement turn that reuses the
    /// provider's call id and answers it never receives the old job's late result.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round9_replacement_turn_reusing_the_call_id_voids_the_old_result() {
        let chat = "replacement-turn-reuses-call-id";
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = app.runtime.tool_jobs.clone();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let receipt = runtime
            .submit_background(cat_binding(chat, "reused-call"), |_| async move {
                released.await.unwrap();
                (JobStatus::Succeeded, tool_output("old turn result"))
            })
            .await
            .unwrap();
        {
            let mut live = session.lock().await;
            let index = live.messages.len();
            add_call_and_receipt(&mut live, &receipt);
            live.truncate_messages(index);
            // The replacement turn reuses the provider's call id and answers it.
            let mut call = ChatMessage::new("assistant".into(), String::new());
            call.message_id = "replacement-turn".into();
            call.tool_calls = Some(vec![serde_json::from_value(serde_json::json!({
                "id": "reused-call",
                "type": "function",
                "function": {"name": "cat", "arguments": "{}"},
            }))
            .unwrap()]);
            live.add_message(call);
            let mut answer = ChatMessage::new("tool".into(), "replacement answer".into());
            answer.tool_call_id = "reused-call".into();
            live.add_message(answer);
        }
        ensure_bridge(&app);
        release.send(()).unwrap();
        let terminal = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        wait_for_ack(&app, chat, &receipt.job_id).await;
        let live = session.lock().await;
        assert!(
            landed_text(&live, &receipt.job_id).is_empty(),
            "nothing lands in the replacement turn"
        );
        let id = format!("tool_job:{}:{}", receipt.job_id, terminal.revision);
        assert_eq!(
            live.delivery_status(&id),
            super::super::types::DeliveryStatus::Superseded
        );
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        assert_eq!(runtime.jobs_for_chat(chat), 2, "the tool is not replayed");
        runtime.shutdown().await;
    }

    async fn legacy_call_id_bridge_case(idless: bool) {
        let chat = if idless {
            "legacy-idless-turn"
        } else {
            "legacy-replacement-turn"
        };
        let (_temp, app, session) = fresh_call_fixture(chat).await;
        let runtime = &app.runtime.tool_jobs;
        let call_id = "reused-legacy-call";
        let mut binding = cat_binding(chat, call_id);
        binding.turn_id = call_id.into();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let receipt = runtime
            .submit_background(binding, |_| async move {
                released.await.unwrap();
                (JobStatus::Succeeded, tool_output("legacy native output"))
            })
            .await
            .unwrap();
        {
            let mut live = session.lock().await;
            let index = live.messages.len();
            let [mut assistant, answer] = call_and_receipt(&receipt);
            if idless {
                assistant.message_id.clear();
                // A historical row may predate automatic ID assignment in add_message.
                live.messages.push(assistant);
            } else {
                assistant.message_id = "persisted-replacement-uuid".into();
                live.add_message(assistant);
            }
            live.add_message(answer);
            let reference = refact_core::chat_types::DeferredJobRef {
                job_id: receipt.job_id.clone(),
                revision: 0,
                chat_id: chat.into(),
                tool_call_id: call_id.into(),
                tool_name: "cat".into(),
                model: "model".into(),
                turn_id: call_id.into(),
            };
            assert_eq!(originating_turn(&live, &reference), idless.then_some(index));
        }
        ensure_bridge(&app);
        release.send(()).unwrap();
        let terminal = runtime.wait_terminal(chat, &receipt.job_id).await.unwrap();
        wait_for_ack(&app, chat, &receipt.job_id).await;
        let live = session.lock().await;
        let landed = landed_text(&live, &receipt.job_id);
        if idless {
            assert_eq!(landed, ["event: legacy native output"]);
        } else {
            assert!(landed.is_empty());
            let id = format!("tool_job:{}:{}", receipt.job_id, terminal.revision);
            assert_eq!(
                live.delivery_status(&id),
                super::super::types::DeliveryStatus::Superseded
            );
        }
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        runtime.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_legacy_call_id_cannot_match_a_persisted_replacement() {
        legacy_call_id_bridge_case(false).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_legacy_call_id_can_settle_an_idless_historical_turn() {
        legacy_call_id_bridge_case(true).await;
    }

    /// Long contention spends the shared attempt count; a record evicted under the next
    /// audit still settles with the not-kept notice.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round9_eviction_after_long_contention_settles_with_the_notice() {
        let chat = "evicted-after-long-contention";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        tokio::time::pause();
        HELD_FENCE.with(|slot| slot.set(Some(Fence::Caps)));
        let started = tokio::time::Instant::now();
        ensure_bridge(&app);
        // Hold the fence for 300 s: contention must still be retried when it is released.
        step_paused_bridge("the 300 s contention hold", || {
            started.elapsed() >= Duration::from_secs(300)
        })
        .await;
        let attempts = audited("before_guard", &receipt.job_id);
        assert!(attempts > 20, "far past the stale-audit budget: {attempts}");
        let runtime = app.runtime.tool_jobs.clone();
        BEFORE_FINAL_AUDIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || runtime.evict_undelivered_over(0)));
        });
        HELD_FENCE.with(|slot| slot.set(None));
        watch(async {
            while landed_text(&*session.lock().await, &receipt.job_id).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the evicted result must settle");
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let live = session.lock().await;
        let landed = landed_text(&live, &receipt.job_id);
        assert_eq!(landed.len(), 1, "{landed:?}");
        assert!(landed[0].contains(STRANDED_REASON), "{landed:?}");
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// Hard-cap eviction of a parked envelope's job settles it with the not-kept notice.
    #[tokio::test(flavor = "current_thread")]
    async fn deferred_round9_evicting_a_parked_result_settles_with_the_notice() {
        let chat = "evicted-while-parked";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        retain_receipt_only(&session, &receipt).await;
        let _reset = HookReset;
        let parked = (receipt.job_id.clone(), Reconcile::Publication);
        FORCED_REFUSAL.with(|slot| *slot.borrow_mut() = Some(parked));
        ensure_bridge(&app);
        watch(async {
            while audited("attempt", &receipt.job_id) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the envelope is parked");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(landed_text(&*session.lock().await, &receipt.job_id).is_empty());
        FORCED_REFUSAL.with(|slot| *slot.borrow_mut() = None);
        app.runtime.tool_jobs.evict_undelivered_over(0);
        watch(async {
            while landed_text(&*session.lock().await, &receipt.job_id).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the evicted parked result must settle");
        let live = session.lock().await;
        let landed = landed_text(&live, &receipt.job_id);
        assert_eq!(landed.len(), 1, "{landed:?}");
        assert!(landed[0].contains(STRANDED_REASON), "{landed:?}");
        assert!(live.pending_deliveries.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// A settlement pass runs at once and spends no budget, even with the budget spent;
    /// a second settlement in a row is budgeted like a stale audit.
    #[tokio::test(start_paused = true)]
    async fn deferred_round9_settlement_pass_ignores_the_spent_budget() {
        let mut retries = BridgeRetries::default();
        let stale = || vec![("envelope".to_owned(), Reconcile::Timed)];
        for _ in 0..40 {
            retries.record("chat", stale(), false, false);
            tokio::time::advance(Duration::from_secs(60)).await;
            retries.fire(false);
        }
        retries.record("chat", stale(), false, false);
        assert!(!retries.any_due(), "the stale-audit budget is spent");
        let spent = retries.0["chat"]["envelope"].attempts;
        let settle = || vec![("envelope".to_owned(), Reconcile::Settle)];
        retries.record("chat", settle(), false, false);
        let fired = retries.fire(false);
        assert!(
            matches!(&fired[..], [(chat, BridgeWork::Retry { delivery_id })]
                if chat == "chat" && delivery_id == "envelope"),
            "the settlement pass runs at once"
        );
        assert_eq!(retries.0["chat"]["envelope"].attempts, spent);
        retries.record("chat", settle(), false, false);
        assert!(!retries.any_due(), "a repeated settlement is budgeted");
    }

    async fn bridge_scan(app: &AppState) {
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        ensure_bridge(app);
        watch(done.notified()).await.expect("bridge scan");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn committed_job_result_and_bridge_do_not_wait_for_unrelated_map_writer() {
        let chat = "job-result-during-map-write";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut live = session.lock().await;
            // The real bridge must enqueue the hint, land native output, and ACK.
            live.pending_deliveries.clear();
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        let mut writer = app.chat.sessions.write().await;
        let unrelated = "unrelated-job-result-destination";
        writer.insert(
            unrelated.into(),
            Arc::new(tokio::sync::Mutex::new(
                super::super::types::ChatSession::new(unrelated.into()),
            )),
        );
        let snapshot = watch(checked_snapshot(&app, chat, &receipt.job_id))
            .await
            .expect("unrelated writer blocked job result inspection")
            .unwrap();
        assert!(snapshot.result.is_some());

        let _reset = HookReset;
        ensure_bridge(&app);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        drop(writer);

        let live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(live.messages.len(), 3);
        assert_eq!(
            live.messages[2].content.content_text_only(),
            "native race result"
        );
        drop(live);
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_reaches_provider_while_deferred_result_audit_is_held() {
        use axum::extract::{Path, State};
        use tokio::io::AsyncWriteExt;
        use tokio::sync::oneshot;
        use tokio_util::task::AbortOnDropHandle;
        use super::super::types::{PendingDelivery, PushMode};

        let chat = "send-during-deferred-audit";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut caps = (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
        let model = Arc::make_mut(caps.chat_models.get_mut("model").unwrap());
        model.base.name = "deferred-audit-fixture".into();
        model.base.endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        model.base.wire_format = crate::llm::WireFormat::OpenaiChatCompletions;
        model.base.tokenizer = "fake".into();
        model.base.n_ctx = 131_072;
        crate::global_context::tests::install_stamped_caps(
            &app.gcx,
            Arc::new(caps),
            std::time::UNIX_EPOCH.elapsed().unwrap().as_secs(),
        )
        .await;
        {
            let mut live = session.lock().await;
            live.thread.include_project_info = false;
            live.thread.auto_enrichment_enabled = Some(false);
            live.add_message(ChatMessage::new(
                "system".into(),
                "fixture instructions".into(),
            ));
            assert!(live.start_stream().is_some());
            live.enqueue_delivery(PendingDelivery::with_id(
                "ordinary-fixture-delivery",
                vec![ChatMessage::new(
                    "plain_text".into(),
                    "ordinary fixture delivery".into(),
                )],
                PushMode::Append,
                "fixture",
                false,
            ))
            .unwrap();
        }
        bridge_scan(&app).await;
        {
            let mut live = session.lock().await;
            live.finish_stream(None);
            assert_eq!(live.pending_deliveries.len(), 2);
        }

        // Park every final audit, so Send cannot finish if it awaits any of them.
        let gate = Arc::new(AuditGate::default());
        let _release_gate = ReleaseGateOnDrop(gate.clone());
        FINAL_AUDIT_GATE.with(|slot| *slot.borrow_mut() = Some(gate.clone()));
        let (sent, wire) = oneshot::channel();
        let (finish, finish_rx) = oneshot::channel::<()>();
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let body =
                super::super::generation_retry_tests::read_provider_request(&mut socket).await;
            sent.send(serde_json::from_slice::<serde_json::Value>(&body).unwrap())
                .unwrap();
            finish_rx.await.unwrap();
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"deferred audit fixture reply\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
        }));
        // Establish the race we mean to test: the worker is already parked
        // before Send can open a draft and legitimately defer a new audit.
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        watch(gate.entered.notified())
            .await
            .expect("deferred result must reach its real audit");
        // Admission must finish while the audit is parked: the gate lets it go by itself only
        // after the watchdog has failed the test.
        let response = watch(super::super::handlers::handle_v1_chat_command(
            State(app.clone()),
            Path(chat.into()),
            serde_json::to_vec(&serde_json::json!({
                "type": "user_message", "client_request_id": "send-with-held-audit",
                "content": "deferred audit fixture question",
            }))
            .unwrap()
            .into(),
        ))
        .await
        .expect("Send admission must not wait for a parked landing audit")
        .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        assert!(gate.parked() >= 1, "the landing audit must still be parked");
        let body = match watch(wire).await {
            Ok(body) => body.expect("the loopback server must receive a valid request"),
            Err(error) => {
                let live = session.lock().await;
                let errors: Vec<_> = live
                    .messages
                    .iter()
                    .filter(|m| m.role == "error")
                    .map(|m| m.content.content_text_only())
                    .collect();
                panic!("Send must reach the provider before the audit is released: {error}; state={:?}, progress={:?}, runtime error={:?}, transcript errors={errors:?}",
                    live.runtime.state, live.turn_progress(), live.runtime.error);
            }
        };
        let messages = body["messages"].to_string();
        assert!(messages.contains("ordinary fixture delivery"));
        assert!(messages.contains("deferred audit fixture question"));
        assert!(!messages.contains("native race result"));

        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        // Every parked audit was still held by the test, never let go by the gate itself.
        assert!(
            !gate.self_released(),
            "a parked audit was released by the gate's own timeout"
        );
        gate.release();
        watch(done.notified())
            .await
            .expect("bridge must finish its audit while the provider is held");
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        assert!(app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .is_some());

        finish.send(()).unwrap();
        server.await.unwrap();
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        let mut live = session.lock().await;
        assert!(live.pending_deliveries.is_empty());
        assert_eq!(
            live.messages
                .iter()
                .filter(|m| m.content.content_text_only() == "native race result")
                .count(),
            1
        );
        live.close_event_channel();
        live.queue_notify.notify_waiters();
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_revisits_accepted_result_when_its_boundary_opens() {
        let chat = "job-result-boundary-reopens";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        {
            let mut live = session.lock().await;
            live.pending_deliveries.clear();
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(live.start_stream().is_some());
        }
        bridge_scan(&app).await;
        signal_bridge_destination(&app, chat).await;
        {
            let mut live = session.lock().await;
            assert_eq!(live.pending_deliveries.len(), 1);
            assert!(!live.delivery_envelope_boundary_open(&live.pending_deliveries[0]));
            assert_eq!(live.messages.len(), 2);
            live.finish_stream(None);
            assert!(live.delivery_envelope_boundary_open(&live.pending_deliveries[0]));
        }

        signal_bridge_destination(&app, "unrelated-destination").await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        {
            let live = session.lock().await;
            assert!(
                live.pending_deliveries.is_empty(),
                "the previously accepted result must land"
            );
            let landed: Vec<_> = live
                .messages
                .iter()
                .filter(|m| {
                    m.extra.get("tool_job_result").is_some_and(|meta| {
                        meta["job_id"].as_str() == Some(receipt.job_id.as_str())
                    })
                })
                .collect();
            assert_eq!(landed.len(), 1);
            assert_eq!(landed[0].content.content_text_only(), "native race result");
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn signal_bridge_destination(app: &AppState, chat: &str) {
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        watch(done.notified())
            .await
            .expect("bridge must process the destination signal");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_acknowledges_restored_drop_after_owner_replacement() {
        use super::super::types::{ChatSession, DeliveryStatus};

        let chat = "job-drop-owner-replaced";
        let (_temp, app, original, receipt) = policy_fixture(chat).await;
        let revision = app
            .runtime
            .tool_jobs
            .get(chat, &receipt.job_id)
            .unwrap()
            .revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        let mut replacement = ChatSession::new(chat.into());
        {
            let mut live = original.lock().await;
            live.update_pending_delivery(&id, None, true).unwrap();
            assert_eq!(live.delivery_status(&id), DeliveryStatus::Failed);
            replacement.merge_dropped_deliveries(live.dropped_deliveries_for_snapshot());
        }
        let replacement = Arc::new(tokio::sync::Mutex::new(replacement));
        let sessions = app.chat.sessions.clone();
        let install = replacement.clone();
        let _reset = HookReset;
        BEFORE_BRIDGE_OWNER_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                sessions.try_write().unwrap().insert(chat.into(), install);
            }));
        });
        bridge_scan(&app).await;
        assert!(app.chat.sessions.is_committed_owner(chat, &replacement));
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        let live = replacement.lock().await;
        assert_eq!(live.delivery_status(&id), DeliveryStatus::Failed);
        assert!(live.messages.is_empty());
        assert!(live.pending_deliveries.is_empty());
        assert!(live.delivery_wake_sources.is_empty());
        drop(live);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dropped_tool_job_delivery_is_acknowledged_and_eventually_saved() {
        let chat = "dropped-delivery";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let revision = app
            .runtime
            .tool_jobs
            .get(chat, &receipt.job_id)
            .unwrap()
            .revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        assert!(!session
            .lock()
            .await
            .update_pending_delivery(&id, None, true)
            .unwrap());
        assert_eq!(
            session.lock().await.delivery_status(&id),
            super::super::types::DeliveryStatus::Failed
        );
        let _reset = HookReset;
        bridge_scan(&app).await;
        {
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), 2);
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        assert!(!session.lock().await.trajectory_dirty);
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        app.runtime
            .tool_jobs
            .delivery_destinations
            .send(chat.into())
            .unwrap();
        watch(done.notified())
            .await
            .expect("the bridge must process the destination signal");
        assert_eq!(session.lock().await.messages.len(), 2);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_result_inspection_does_not_wait_for_caps_bookkeeping() {
        let chat = "native-inspection-during-caps-write";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        app.gcx.tool_catalog_generations.advance_capabilities();
        let writer = app.gcx.caps_state.write().await;
        let result = watch(checked_snapshot(&app, chat, &receipt.job_id)).await;
        drop(writer);
        let snapshot = result
            .expect("native inspection waited for caps bookkeeping")
            .unwrap();
        assert_eq!(snapshot.receipt.job_id, receipt.job_id);
        let messages = snapshot.snapshot.result.unwrap().messages;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content.content_text_only(),
            "native race result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_result_landing_does_not_wait_for_caps_bookkeeping() {
        let chat = "native-landing-during-caps-write";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let writer = app.gcx.caps_state.write().await;
        let result = watch(land_deferred_jobs(&app, &session)).await;
        drop(writer);
        result.expect("native landing waited for caps bookkeeping");
        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(live.messages.len(), 3);
            assert_eq!(
                live.messages[2].content.content_text_only(),
                "native race result"
            );
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn released_result_receipt_does_not_require_capabilities() {
        let chat = "released-result-during-caps-write";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        app.runtime.tool_jobs.release_results_over(0);

        let writer = app.gcx.caps_state.write().await;
        let snapshot = watch(checked_snapshot(&app, chat, &receipt.job_id))
            .await
            .expect("receipt inspection must not wait for the capability writer")
            .expect("receipt inspection must not be refused by the capability writer");
        assert_eq!(snapshot.receipt.job_id, receipt.job_id);
        assert_eq!(snapshot.status, JobStatus::Succeeded);
        assert!(snapshot.result_released);
        assert!(snapshot.result.is_none());
        drop(writer);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn released_undelivered_result_lands_one_notice_without_wake_and_is_acknowledged() {
        let chat = "released-result";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        app.runtime.tool_jobs.release_results_over(0);
        let released = app.runtime.tool_jobs.get(chat, &receipt.job_id).unwrap();
        assert!(released.result.is_none() && released.result_released);
        assert_eq!(app.runtime.tool_jobs.background_terminal_refs().len(), 1);
        land_deferred_jobs(&app, &session).await;
        {
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), 3);
            let notice = &locked.messages[2];
            assert_eq!(notice.role, "event");
            let text = notice.content.content_text_only();
            assert!(text.contains("`cat`") && text.contains("`call`"));
            assert!(text.contains("result was not kept") && text.contains("not retried"));
            assert!(!text.contains("native race result"));
            assert_eq!(
                notice.extra["tool_job_result"]["job_id"],
                receipt.job_id.as_str()
            );
            assert!(locked.delivery_wake_sources.is_empty());
            assert!(locked.pending_deliveries.is_empty());
        }
        app.runtime
            .tool_jobs
            .wait_background_ack_for_test(chat, &receipt.job_id)
            .await;
        assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
        let _reset = HookReset;
        bridge_scan(&app).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 3);
        app.runtime.tool_jobs.shutdown().await;
    }

    /// A delete ends the chat's jobs, and their last words would wake the chat. If it stays after
    /// all, it hears them then.
    #[tokio::test(flavor = "current_thread")]
    async fn a_delete_holds_back_the_results_for_its_chat() {
        use super::super::types::ChatSession;
        let (deleted, other) = ("result-during-delete", "result-next-to-delete");
        let (_temp, app, chat) = fresh_call_fixture(deleted).await;
        let beside = {
            let chat = chat.lock().await;
            let mut beside = ChatSession::new(other.into());
            beside.thread.mode = chat.thread.mode.clone();
            beside.thread.model = chat.thread.model.clone();
            beside.work_project_root = chat.work_project_root.clone();
            Arc::new(tokio::sync::Mutex::new(beside))
        };
        let sessions = &app.chat.sessions;
        sessions.write().await.insert(other.into(), beside.clone());
        let held = super::super::session_runtime::reserve_for_delete(sessions, deleted).unwrap();
        let runtime = app.runtime.tool_jobs.clone();
        let mut jobs = Vec::new();
        for (id, session) in [(deleted, &chat), (other, &beside)] {
            let job = |_| async { (JobStatus::Succeeded, tool_output("the end")) };
            let binding = cat_binding(id, "call-1");
            let receipt = runtime.submit_background(binding, job).await.unwrap();
            let mut live = session.lock().await;
            live.queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            add_call_and_receipt(&mut live, &receipt);
            jobs.push(receipt.job_id);
        }
        ensure_bridge(&app);
        wait_for_ack(&app, other, &jobs[1]).await;
        assert_eq!(
            landed_text(&*beside.lock().await, &jobs[1]),
            ["event: the end"]
        );
        {
            let chat = chat.lock().await;
            assert!(landed_text(&chat, &jobs[0]).is_empty());
            assert!(chat.pending_deliveries.is_empty());
            assert!(chat.delivery_wake_sources.is_empty());
        }

        drop(held);
        wait_for_ack(&app, deleted, &jobs[0]).await;
        let chat = chat.lock().await;
        assert_eq!(landed_text(&chat, &jobs[0]), ["event: the end"]);
        assert!(chat.delivery_wake_sources.contains("external"));
        drop(chat);
        runtime.shutdown().await;
    }

    fn not_kept_notices(session: &super::super::types::ChatSession, job_id: &str) -> usize {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"] == job_id)
                    && message
                        .content
                        .content_text_only()
                        .contains("result was not kept")
            })
            .count()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn lagged_destination_recovery_does_not_wait_for_unrelated_map_writer() {
        let chat = "stranded-after-destination-lag";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        bridge_scan(&app).await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);

        let writer = app.chat.sessions.write().await;
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        let destinations = &app.runtime.tool_jobs.delivery_destinations;
        let mut witness = destinations.subscribe();
        destinations.send(chat.into()).unwrap();
        for _ in 0..512 {
            destinations.send("unrelated-destination".into()).unwrap();
        }
        assert!(matches!(
            witness.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        ));
        let recovered = watch(done.notified()).await;
        drop(writer);
        recovered.expect("lag recovery must not wait for the global session-map writer");

        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&live, &receipt.job_id), 1);
            assert!(live.delivery_wake_sources.is_empty());
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_queue_preserves_chat_order_and_requeues_it_behind_ready_chats() {
        let chat = "serial-destination";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        let terminal = app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .unwrap();
        let mut queue = BridgeQueue::default();
        queue.push(chat, BridgeWork::Recover);
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.extend([terminal]);
        queue.push(chat, BridgeWork::Recover);
        queue.push(chat, BridgeWork::Recover);
        assert!(queue.pop().is_none());
        queue.push("unrelated-1", BridgeWork::Recover);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == "unrelated-1"));
        assert!(
            matches!(queue.pop(), Some((id, BridgeWork::Terminal { job_id, .. }))
            if id == chat && job_id == receipt.job_id)
        );
        queue.push("unrelated-2", BridgeWork::Recover);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == "unrelated-2"));
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        queue.finish("unrelated-1".into());
        queue.finish("unrelated-2".into());
        assert!(queue.pop().is_none());
        assert!(queue.pending.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn bridge_compaction_preserves_live_work_and_active_chat_ownership() {
        let chat = "compacted-destination";
        let (_temp, app, _session, receipt) = policy_fixture(chat).await;
        let terminal = app
            .runtime
            .tool_jobs
            .background_terminal_ref(chat, &receipt.job_id)
            .unwrap();
        let mut queue = BridgeQueue::default();
        queue.push(chat, BridgeWork::Recover);
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.push(
            chat,
            BridgeWork::Terminal {
                job_id: "evicted".into(),
                revision: 1,
            },
        );
        queue.push(chat, BridgeWork::Recover);
        queue.extend([terminal.clone(), terminal]);
        queue.push(chat, BridgeWork::Recover);
        for id in 0..BRIDGE_COMPACT_INTERVAL {
            queue.push(&format!("closed-{id}"), BridgeWork::Recover);
        }
        queue.compact(&app);
        assert!(queue.pop().is_none());
        assert_eq!(queue.pending.len(), 1);
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        assert!(
            matches!(queue.pop(), Some((id, BridgeWork::Terminal { job_id, .. }))
            if id == chat && job_id == receipt.job_id)
        );
        queue.finish(chat.into());
        assert!(matches!(queue.pop(), Some((id, BridgeWork::Recover)) if id == chat));
        queue.finish(chat.into());
        assert!(queue.pending.is_empty());
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destination_recovery_does_not_wait_for_another_chat() {
        recovery_while_other_chat_is_locked(0).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn destination_recovery_does_not_wait_for_another_chats_backlog() {
        recovery_while_other_chat_is_locked(1025).await;
    }

    async fn recovery_while_other_chat_is_locked(retained: usize) {
        let chat = "stranded-behind-another-chat";
        let (_temp, app, session, receipt) = policy_fixture(chat).await;
        let _reset = HookReset;
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);

        let blocked_id = "blocked-destination";
        let blocked = Arc::new(tokio::sync::Mutex::new(
            super::super::types::ChatSession::new(blocked_id.into()),
        ));
        app.chat
            .sessions
            .write()
            .await
            .insert(blocked_id.into(), blocked.clone());
        for call in 0..retained {
            let job = app
                .runtime
                .tool_jobs
                .submit_background(
                    crate::tool_jobs::JobBinding {
                        scoped_authorization: None,
                        chat_id: blocked_id.into(),
                        tool_call_id: call.to_string(),
                        ..receipt.binding.clone()
                    },
                    |_| async {
                        (
                            JobStatus::Succeeded,
                            crate::tool_jobs::JobResult {
                                had_corrections: false,
                                messages: vec![],
                                context_files: vec![],
                            },
                        )
                    },
                )
                .await
                .unwrap();
            app.runtime
                .tool_jobs
                .wait_terminal(blocked_id, &job.job_id)
                .await
                .unwrap();
        }
        assert_eq!(
            app.runtime
                .tool_jobs
                .background_terminal_refs_for_chat(blocked_id)
                .len(),
            retained
        );
        if retained == 0 {
            bridge_scan(&app).await;
        }
        let held = blocked.lock().await;
        ensure_bridge(&app);
        let landed = Arc::new(tokio::sync::Notify::new());
        let notify = landed.clone();
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, live| {
                if stage == "appended" && live.chat_id == chat {
                    notify.notify_one();
                }
            }));
        });
        let destinations = &app.runtime.tool_jobs.delivery_destinations;
        destinations.send(blocked_id.into()).unwrap();
        destinations.send(chat.into()).unwrap();
        let result = watch(landed.notified()).await;
        drop(held);
        result.expect("an unrelated session lock blocked destination recovery");
        {
            let live = session.lock().await;
            assert!(live.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&live, &receipt.job_id), 1);
            assert!(live.delivery_wake_sources.is_empty());
        }
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn deferred_envelope_whose_record_is_gone_is_retired_once() {
        let chat = "stranded-delivery";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        let revision = app
            .runtime
            .tool_jobs
            .get(chat, &receipt.job_id)
            .unwrap()
            .revision;
        let id = format!("tool_job:{}:{revision}", receipt.job_id);
        let mut other = receipt.clone();
        other.job_id = "tooljob_other_lost".into();
        other.binding.tool_call_id = "other-call".into();
        {
            let mut locked = session.lock().await;
            add_call_and_receipt(&mut locked, &other);
        }
        app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id);
        assert!(!app.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let appended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = appended.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "appended" {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        bridge_scan(&app).await;
        let done = Arc::new(tokio::sync::Notify::new());
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        super::super::delivery::drain_deliveries_at_boundary(app.clone(), session.clone()).await;
        watch(done.notified())
            .await
            .expect("the bridge must process the production boundary");
        {
            let locked = session.lock().await;
            assert!(
                locked.pending_deliveries.is_empty(),
                "a stranded envelope must be retired, not retried"
            );
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
            let notice = locked.messages.last().unwrap();
            assert_eq!(notice.role, "event");
            let text = notice.content.content_text_only();
            assert!(
                text.contains("`cat`") && text.contains("`call`") && text.contains("not retried")
            );
            assert!(locked.delivery_wake_sources.is_empty());
            assert_eq!(
                locked.delivery_status(&id),
                super::super::types::DeliveryStatus::Delivered
            );
        }
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let stored = super::super::trajectories::load_trajectory_for_chat(app.gcx.clone(), chat)
            .await
            .unwrap();
        assert!(stored.pending_deliveries.is_empty());
        assert_eq!(
            stored
                .messages
                .iter()
                .filter(|message| message
                    .extra
                    .get("tool_job_result")
                    .is_some_and(|meta| meta["job_id"] == receipt.job_id.as_str()))
                .count(),
            1
        );
        signal_bridge_destination(&app, chat).await;
        {
            let locked = session.lock().await;
            assert!(locked.pending_deliveries.is_empty());
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        }
        assert_eq!(appended.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(reset);
        app.runtime.tool_jobs.shutdown().await;

        // A fresh engine restoring the stored chat runs the orphan scan.
        session.lock().await.closed = true;
        drop(session);
        drop(app);
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            temp.path().join("cache"),
            temp.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![temp.path().join("workspace")];
        let fresh = AppState::from_gcx(gcx).await;
        let restored = super::super::session_runtime::get_or_create_session_with_trajectory(
            fresh.clone(),
            &fresh.chat.sessions,
            chat,
        )
        .await
        .unwrap();
        let locked = restored.lock().await;
        let orphan_ids = locked
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
            })
            .map(|message| message.extra["event"]["payload"]["job_ids"].clone())
            .collect::<Vec<_>>();
        assert_eq!(orphan_ids, vec![serde_json::json!(["tooljob_other_lost"])]);
        assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        drop(locked);
        fresh.runtime.tool_jobs.shutdown().await;
    }

    fn orphan_reports(session: &super::super::types::ChatSession) -> Vec<serde_json::Value> {
        session
            .messages
            .iter()
            .filter(|message| {
                message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
            })
            .map(|message| message.extra["event"]["payload"]["job_ids"].clone())
            .collect()
    }

    async fn restore(
        app: &AppState,
        chat: &str,
    ) -> Arc<tokio::sync::Mutex<super::super::types::ChatSession>> {
        super::super::session_runtime::get_or_create_session_with_trajectory(
            app.clone(),
            &app.chat.sessions,
            chat,
        )
        .await
        .unwrap()
    }

    async fn forget(app: &AppState, chat: &str) {
        let session = app.chat.sessions.write().await.remove(chat).unwrap();
        session.lock().await.closed = true;
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_reports_unknown_deferred_job_once_and_retires_its_envelope() {
        let chat = "restored-stale-envelope";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        assert_eq!(session.lock().await.pending_deliveries.len(), 1);
        drop(session);
        forget(&app, chat).await;
        drop(app);

        let fresh = app_in(&temp).await;
        assert!(!fresh.runtime.tool_jobs.knows(chat, &receipt.job_id));
        let restored = restore(&fresh, chat).await;
        {
            let locked = restored.lock().await;
            assert_eq!(
                orphan_reports(&locked),
                vec![serde_json::json!([receipt.job_id])]
            );
            assert!(
                locked.pending_deliveries.is_empty(),
                "the reported call's envelope is retired at restore"
            );
            assert_eq!(not_kept_notices(&locked, &receipt.job_id), 0);
        }
        crate::chat::trajectories::wait_live_writer_for_test(&fresh, &restored).await;
        let stored = super::super::trajectories::load_trajectory_for_chat(fresh.gcx.clone(), chat)
            .await
            .unwrap();
        assert!(stored.pending_deliveries.is_empty());
        assert_eq!(
            stored
                .messages
                .iter()
                .filter(|message| message
                    .extra
                    .get("event")
                    .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE))
                .count(),
            1
        );
        let count = restored.lock().await.messages.len();
        land_deferred_jobs(&fresh, &restored).await;
        assert_eq!(restored.lock().await.messages.len(), count);
        drop(restored);
        forget(&fresh, chat).await;
        drop(fresh);

        let again = app_in(&temp).await;
        let reopened = restore(&again, chat).await;
        {
            let locked = reopened.lock().await;
            assert_eq!(locked.messages.len(), count);
            assert!(locked.pending_deliveries.is_empty());
        }
        land_deferred_jobs(&again, &reopened).await;
        assert_eq!(reopened.lock().await.messages.len(), count);
        again.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn restore_keeps_envelope_when_the_orphan_report_does_not_land() {
        let chat = "restored-report-refused";
        let (temp, app, session, receipt) = policy_fixture(chat).await;
        {
            let mut locked = session.lock().await;
            // A closed delivery queue refuses the orphan report at restore.
            locked.test_queue_capacity = Some(super::super::types::max_queue_size());
            for index in 0..super::super::types::max_queue_size() {
                let mut filler = super::super::types::PendingDelivery::with_id(
                    format!("filler-{index}"),
                    vec![ChatMessage::new("user".into(), "queued".into())],
                    super::super::types::PushMode::Append,
                    "test",
                    false,
                );
                filler.after_tool_call_id = Some("never-answered".into());
                locked.pending_deliveries.push_back(filler);
            }
        }
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        drop(session);
        forget(&app, chat).await;
        drop(app);

        let fresh = app_in(&temp).await;
        crate::privacy::load_privacy_if_needed(fresh.gcx.clone()).await;
        let loaded = super::super::trajectories::load_trajectory_for_chat(fresh.gcx.clone(), chat)
            .await
            .unwrap();
        let mut fixture = super::super::types::ChatSession::new(chat.into());
        fixture.work_project_root = Some(
            crate::coordination::scope::restored_source_root(&fresh, &loaded.source_path)
                .await
                .expect("the trajectory is stored in the fixture workspace"),
        );
        fixture.thread = loaded.thread;
        fixture.messages = loaded.messages;
        fixture.pending_deliveries = loaded.pending_deliveries.into();
        fixture.test_queue_capacity = Some(super::super::types::max_queue_size());
        let restored = Arc::new(tokio::sync::Mutex::new(fixture));
        fresh
            .chat
            .sessions
            .write()
            .await
            .insert(chat.into(), restored.clone());
        report_orphan_receipts(&fresh, &restored).await;
        let envelope = |session: &super::super::types::ChatSession| {
            session
                .pending_deliveries
                .iter()
                .filter(|delivery| delivery.deferred_job.is_some())
                .count()
        };
        {
            let locked = restored.lock().await;
            assert!(orphan_reports(&locked).is_empty(), "the report was refused");
            assert_eq!(envelope(&locked), 1, "without a report the envelope stays");
        }

        restored.lock().await.test_queue_capacity = None;
        land_deferred_jobs(&fresh, &restored).await;
        let locked = restored.lock().await;
        assert_eq!(envelope(&locked), 0);
        assert_eq!(not_kept_notices(&locked, &receipt.job_id), 1);
        drop(locked);
        fresh.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn private_readiness_completion_preserves_parked_continuation_through_bridge() {
        let chat = "private-readiness-bridge";
        let (_temp, app, session, old_receipt) = policy_race_fixture(chat).await;
        let old = app
            .runtime
            .tool_jobs
            .wait_terminal(chat, &old_receipt.job_id)
            .await
            .unwrap();
        app.runtime
            .tool_jobs
            .ack_delivered(chat, &old_receipt.job_id, old.revision)
            .await
            .unwrap();
        let receipt = app
            .runtime
            .tool_jobs
            .submit_readiness_with_token(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat.into(),
                    tool_call_id: "private".into(),
                    tool_name: "review_readiness".into(),
                    model: String::new(),
                    turn_id: "original-nonce".into(),
                },
                |_, _| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let terminal = app
            .runtime
            .tool_jobs
            .wait_terminal(chat, &receipt.job_id)
            .await
            .unwrap();
        let version = {
            let mut locked = session.lock().await;
            locked.pending_deliveries.clear();
            locked.review_readiness_pending =
                Some(super::super::types::ReviewReadinessContinuation {
                    turn_nonce: "original-nonce".into(),
                    receipt: receipt.clone(),
                    command: locked.active_command.clone(),
                    goal_wake: None,
                    recovery: None,
                    turn_settings: None,
                    trajectory_version: locked.trajectory_version,
                    thread_fingerprint: serde_json::to_value(&locked.thread).unwrap(),
                    cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    ready: true,
                });
            locked.trajectory_version
        };
        let done = Arc::new(tokio::sync::Notify::new());
        let _reset = HookReset;
        BRIDGE_SCAN_DONE.with(|hook| *hook.borrow_mut() = Some(done.clone()));
        ensure_bridge(&app);
        watch(done.notified())
            .await
            .expect("the bridge scan must finish");
        {
            let locked = session.lock().await;
            assert_eq!(locked.trajectory_version, version);
            assert!(locked.pending_deliveries.is_empty());
            assert_eq!(locked.messages.len(), 2);
        }
        assert!(
            super::super::generation::take_ready_review_continuation(&session)
                .await
                .is_some()
        );
        assert_eq!(
            session
                .lock()
                .await
                .review_readiness_resume_nonce
                .as_deref(),
            Some("original-nonce")
        );
        assert!(
            super::super::generation::take_ready_review_continuation(&session)
                .await
                .is_none()
        );
        app.runtime
            .tool_jobs
            .ack_readiness(chat, &receipt.job_id, terminal.revision)
            .await
            .unwrap();
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn set_result_provider(app: &AppState, endpoint: &str) {
        app.gcx.providers.write().await.add(Box::new(
            crate::providers::instance::ProviderInstance::from_inner(
                "model",
                Box::new(crate::providers::custom::CustomProvider {
                    enabled: true,
                    chat_endpoint: endpoint.into(),
                    ..Default::default()
                }),
            ),
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parked_final_audit_leaves_chat_and_map_unlocked_and_rechecks_before_append() {
        for change in [
            "title",
            "sampling",
            "thread-model",
            "mode",
            "allowed-tools",
            "caps",
            "provider",
            "session-map",
            "cancel-delivery",
        ] {
            let chat = format!("parked-job-audit-{change}");
            let (_temp, app, session, receipt) = policy_race_fixture(&chat).await;
            if change == "provider" {
                set_result_provider(&app, "http://127.0.0.1:1").await;
                let caps = app
                    .gcx
                    .published_chat_caps
                    .load_full()
                    .unwrap()
                    .caps
                    .clone();
                crate::global_context::tests::install_stamped_caps(&app.gcx, caps, 0).await;
                let initial = checked_snapshot(&app, &chat, &receipt.job_id)
                    .await
                    .unwrap();
                assert!(!initial.pending && initial.snapshot.result.is_some());
            }
            let _reset = HookReset;
            let (entered, entered_rx) = tokio::sync::oneshot::channel();
            let (release, release_rx) = std::sync::mpsc::channel();
            BEFORE_FINAL_AUDIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered.send(()).unwrap();
                    release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
                }));
            });

            let ((), ()) = tokio::join!(land_deferred_jobs(&app, &session), async {
                watch(entered_rx)
                    .await
                    .expect("final audit must be reached")
                    .unwrap();
                assert!(session.try_lock().is_ok());
                let mut sessions = app.chat.sessions.try_write().expect("chat map unlocked");
                match change {
                    "title" => session
                        .try_lock()
                        .unwrap()
                        .set_title("Renamed chat".into(), true),
                    "sampling" => {
                        let mut locked = session.try_lock().unwrap();
                        locked.thread.temperature = Some(0.5);
                        locked.thread.frequency_penalty = Some(0.25);
                        locked.thread.max_tokens = Some(1234);
                        locked.thread.boost_reasoning = Some(true);
                        locked.thread.reasoning_effort = Some("high".into());
                        locked.thread.thinking_budget = Some(2048);
                    }
                    "thread-model" => session.try_lock().unwrap().thread.model = "other".into(),
                    "mode" => session.try_lock().unwrap().thread.mode = "explore".into(),
                    "allowed-tools" => {
                        session.try_lock().unwrap().active_command.allowed_tools =
                            vec!["tree".into()];
                    }
                    "caps" => {
                        let mut updated =
                            (*app.gcx.published_chat_caps.load_full().unwrap().caps).clone();
                        updated.chat_models.remove("model").unwrap();
                        crate::global_context::tests::install_stamped_caps(
                            &app.gcx,
                            Arc::new(updated),
                            0,
                        )
                        .await;
                    }
                    "provider" => {
                        let published = app.gcx.published_chat_caps.load_full().unwrap();
                        set_result_provider(&app, "http://127.0.0.1:2").await;
                        assert!(Arc::ptr_eq(
                            &app.gcx.published_chat_caps.load_full().unwrap(),
                            &published
                        ));
                    }
                    "session-map" => {
                        let replacement = super::super::types::ChatSession::new(chat.clone());
                        sessions
                            .insert(chat.clone(), Arc::new(tokio::sync::Mutex::new(replacement)));
                    }
                    "cancel-delivery" => {
                        let mut locked = session.try_lock().unwrap();
                        let id = locked.pending_deliveries[0].id.clone();
                        locked.update_pending_delivery(&id, None, true).unwrap();
                    }
                    _ => unreachable!(),
                }
                release.send(()).unwrap();
            });

            let locked = session.lock().await;
            if matches!(change, "title" | "sampling") {
                if change == "title" {
                    assert_eq!(locked.thread.title, "Renamed chat");
                    assert!(locked.thread.is_title_generated);
                } else {
                    assert_eq!(locked.thread.temperature, Some(0.5));
                }
                assert_eq!(
                    locked.messages.len(),
                    3,
                    "{change} must not withhold the result"
                );
                assert_eq!(
                    locked.messages[2].content.content_text_only(),
                    "native race result",
                );
                assert!(locked.pending_deliveries.is_empty());
                drop(locked);
                land_deferred_jobs(&app, &session).await;
                assert_eq!(session.lock().await.messages.len(), 3);
                app.runtime.tool_jobs.shutdown().await;
                continue;
            }
            assert_eq!(
                locked.messages.len(),
                2,
                "stale result landed after {change}"
            );
            assert_eq!(
                locked.pending_deliveries.len(),
                usize::from(change != "cancel-delivery")
            );
            assert!(locked
                .pending_deliveries
                .iter()
                .all(|d| d.messages.is_empty()));
            drop(locked);
            assert!(app
                .runtime
                .tool_jobs
                .get(&chat, &receipt.job_id)
                .unwrap()
                .result
                .is_some());
            if matches!(change, "caps" | "provider") {
                let observed = checked_snapshot(&app, &chat, &receipt.job_id).await;
                if change == "caps" {
                    assert!(observed.is_err());
                } else {
                    assert!(observed
                        .expect("provider revision drift is pending")
                        .result
                        .is_none());
                }
                land_deferred_jobs(&app, &session).await;
                assert_eq!(session.lock().await.messages.len(), 2);
            }
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_file_backed_clearance_allows_in_memory_action_and_rejects_stale_ownership() {
        for change in [
            "unrelated",
            "policy",
            "attachment",
            "receipt",
            "privacy-epoch",
            "evicted",
            "released",
        ] {
            let chat = format!("file-backed-job-audit-{change}");
            let (_temp, app, session, receipt) = policy_fixture_with_path(&chat, true).await;
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let _reset = HookReset;
            BEFORE_FINAL_AUDIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(GATE_SELF_RELEASE).unwrap();
                }));
            });
            let ((), ()) = tokio::join!(land_deferred_jobs(&app, &session), async {
                watch(entered_rx)
                    .await
                    .expect("must reach the real final path audit")
                    .unwrap();
                let _sessions = app.chat.sessions.try_write().expect("chat map unlocked");
                let mut locked = session
                    .try_lock()
                    .expect("chat unlocked during real clearance");
                assert_eq!(locked.messages.len(), 2);
                assert!(locked.pending_deliveries[0].messages.is_empty());
                let inserted = locked.try_add_event_at_boundary(ChatMessage::new(
                    "event".into(),
                    "unrelated in-memory action".into(),
                ));
                assert!(inserted.is_some());
                match change {
                    "unrelated" => (),
                    "policy" => {
                        app.gcx.privacy_policy_load.try_write().unwrap().policy =
                            Arc::new(refact_privacy::PrivacyPolicy::default());
                        crate::privacy::publish_test_filename_inputs(&app.gcx);
                    }
                    "attachment" => locked.work_project_root = None,
                    "receipt" => {
                        assert!(locked.messages[1].extra.remove("tool_job").is_some());
                    }
                    "privacy-epoch" => crate::privacy::classification_cache::invalidate(&app.gcx),
                    "evicted" => app.runtime.tool_jobs.evict_record_for_test(&receipt.job_id),
                    "released" => app.runtime.tool_jobs.release_results_over(0),
                    _ => unreachable!(),
                }
                release_tx.send(()).unwrap();
            });
            let locked = session.lock().await;
            assert_eq!(
                locked.messages[2].content.content_text_only(),
                "unrelated in-memory action"
            );
            if change == "unrelated" {
                assert_eq!(locked.messages.len(), 5);
                assert_eq!(
                    locked.messages[3].content.content_text_only(),
                    "native race result"
                );
                assert!(
                    matches!(&locked.messages[4].content, ChatContent::ContextFiles(files) if files.len() == 1)
                );
                assert!(locked.pending_deliveries.is_empty());
            } else {
                assert_eq!(
                    locked.messages.len(),
                    3,
                    "stale clearance landed after {change}"
                );
                assert_eq!(locked.pending_deliveries.len(), 1);
                assert!(locked.pending_deliveries[0].messages.is_empty());
                if !matches!(change, "evicted" | "released") {
                    assert!(app
                        .runtime
                        .tool_jobs
                        .get(&chat, &receipt.job_id)
                        .unwrap()
                        .result
                        .is_some());
                }
            }
            drop(locked);
            if change == "unrelated" {
                app.runtime
                    .tool_jobs
                    .wait_background_ack_for_test(&chat, &receipt.job_id)
                    .await;
                assert!(app.runtime.tool_jobs.background_terminal_refs().is_empty());
            }
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn final_policy_guard_blocks_reload_through_real_append() {
        let (_temp, app, session, _) = policy_race_fixture("policy-held-append").await;
        let policy = app.gcx.privacy_policy_load.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let append_policy = policy.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            let blocked = matches!(policy.try_write(), Err(std::sync::TryLockError::WouldBlock));
            probe_tx.send(blocked).unwrap();
            policy.write().unwrap().policy = Arc::new(refact_privacy::PrivacyPolicy::default());
            done_tx.send(()).unwrap();
        });
        let appended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_append = appended.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(
                        probe_rx.recv_timeout(WATCHDOG).unwrap(),
                        "reload writer must be excluded after final comparison"
                    );
                } else if stage == "appended" {
                    assert!(
                        matches!(
                            append_policy.try_write(),
                            Err(std::sync::TryLockError::WouldBlock)
                        ),
                        "the policy read guard must still be held at append"
                    );
                    assert_eq!(session.messages.len(), 3);
                    assert_eq!(
                        session.messages[2].content.content_text_only(),
                        "native race result"
                    );
                    assert!(session.pending_deliveries.is_empty());
                    assert!(
                        matches!(
                            done_rx.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        ),
                        "policy replacement cannot finish before the actual append"
                    );
                    saw_append.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(
            appended.load(std::sync::atomic::Ordering::SeqCst),
            "real append hook was not reached"
        );
        writer.join().unwrap();
        // Replacement after a valid append does not retroactively erase it.
        assert_eq!(session.lock().await.messages.len(), 3);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn customization_fence_blocks_writer_and_rejects_prior_revocation() {
        let (_temp, app, session, _) = policy_race_fixture("customization-held-append").await;
        let cache = app.gcx.project_registry_cache.clone();
        let generations = app.gcx.tool_catalog_generations.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            probe_tx
                .send(matches!(
                    cache.try_write(),
                    Err(std::sync::TryLockError::WouldBlock)
                ))
                .unwrap();
            let mut cache = cache.write().unwrap();
            cache.cache.clear();
            generations.advance_customization();
            done_tx.send(()).unwrap();
        });
        let appended = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_append = appended.clone();
        let append_cache = app.gcx.project_registry_cache.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(probe_rx.recv_timeout(WATCHDOG).unwrap());
                } else if stage == "appended" {
                    assert!(matches!(
                        append_cache.try_write(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    assert!(matches!(
                        done_rx.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    assert_eq!(session.messages.len(), 3);
                    assert!(session.pending_deliveries.is_empty());
                    saw_append.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }));
        });
        land_deferred_jobs(&app, &session).await;
        assert!(appended.load(std::sync::atomic::Ordering::SeqCst));
        writer.join().unwrap();
        drop(reset);
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 3);
        app.runtime.tool_jobs.shutdown().await;

        let (_temp, app, session, receipt) =
            policy_race_fixture("customization-before-guard").await;
        let gcx = app.gcx.clone();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_guard = reached.clone();
        let reset = HookReset;
        LANDING_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |stage, _| {
                assert_eq!(stage, "before_guard");
                publish_agent_tools_at_boundary(&gcx, &["tree"]);
                saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
            }));
        });
        land_deferred_jobs(&app, &session).await;
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        drop(reset);
        {
            let session = session.lock().await;
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.pending_deliveries.len(), 1);
            assert!(session.pending_deliveries[0].messages.is_empty());
            assert!(session.pending_deliveries[0].deferred_job.is_some());
        }
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 2);
        let retained = app
            .runtime
            .tool_jobs
            .get_result("customization-before-guard", &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        publish_agent_tools(&app.gcx, &["cat"]).await;
        land_deferred_jobs(&app, &session).await;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 3);
        app.runtime.tool_jobs.shutdown().await;
    }

    async fn register_child(app: &AppState, chat: &str) -> String {
        use crate::agents::types::{BgAgentKind, CreateAgentRequest};
        let (record, _, _) = app
            .agents
            .create(CreateAgentRequest {
                parent_chat_id: "parent".into(),
                parent_root_chat_id: Some("parent".into()),
                parent_tool_call_id: None,
                kind: BgAgentKind::Subagent,
                config_name: "test".into(),
                title: "child".into(),
                prompt: "test".into(),
                target_files: vec![],
                model: "model".into(),
                model_type: None,
                goal_summary: None,
                plan_present: false,
                worktree_id: None,
                worktree_branch: None,
            })
            .await
            .unwrap();
        app.agents
            .mark_running(&record.agent_id, chat.into())
            .await
            .unwrap();
        let mut config = crate::subchat::test_support::minimal_config(chat, "parent");
        config.model = "model".into();
        config.tools = crate::subchat::ToolsPolicy::Only(vec!["cat".into()]);
        app.agent_executions
            .remember_config(&record.agent_id, config);
        record.agent_id
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_config_writer_is_blocked_through_actual_append_and_lands_once() {
        let chat = "child-config-fenced";
        let (_temp, app, session, _) = policy_race_fixture(chat).await;
        let id = register_child(&app, chat).await;
        let registry = app.agent_executions.clone();
        let start = Arc::new(std::sync::Barrier::new(2));
        let writer_start = start.clone();
        let (probe_tx, probe_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            writer_start.wait();
            probe_tx
                .send(registry.config_writer_blocked_for_test())
                .unwrap();
            registry.forget_config(&id);
            done_tx.send(()).unwrap();
        });
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let appended = seen.clone();
        let append_registry = app.agent_executions.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, session| {
                if stage == "compared" {
                    start.wait();
                    assert!(probe_rx.recv_timeout(WATCHDOG).unwrap());
                } else if stage == "appended" {
                    assert!(append_registry.config_writer_blocked_for_test());
                    assert_eq!(session.messages.len(), 3);
                    assert!(matches!(
                        done_rx.try_recv(),
                        Err(std::sync::mpsc::TryRecvError::Empty)
                    ));
                    appended.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(seen.load(std::sync::atomic::Ordering::SeqCst));
        writer.join().unwrap();
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 3);
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_config_revoked_missing_or_legacy_at_final_guard_retains_result() {
        for state in ["revoked", "missing", "legacy"] {
            let chat = format!("child-config-{state}");
            let (_temp, app, session, receipt) = policy_race_fixture(&chat).await;
            let id = register_child(&app, &chat).await;
            let registry = app.agent_executions.clone();
            let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let saw_guard = reached.clone();
            let _reset = HookReset;
            LANDING_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                    assert_eq!(stage, "before_guard");
                    if state == "missing" {
                        registry.forget_config(&id);
                    } else {
                        let mut config = registry.saved_config(&id).unwrap();
                        config.tools = if state == "legacy" {
                            crate::subchat::ToolsPolicy::All
                        } else {
                            crate::subchat::ToolsPolicy::None
                        };
                        registry.remember_config(&id, config);
                    }
                    saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
                }))
            });
            land_deferred_jobs(&app, &session).await;
            assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
            let locked = session.lock().await;
            assert_eq!(locked.messages.len(), 2);
            assert_eq!(locked.pending_deliveries.len(), 1);
            assert!(locked.pending_deliveries[0].messages.is_empty());
            assert!(locked.pending_deliveries[0].deferred_job.is_some());
            drop(locked);
            let retained = app
                .runtime
                .tool_jobs
                .get_result(&chat, &receipt.job_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                retained.result.unwrap().messages[0]
                    .content
                    .content_text_only(),
                "native race result"
            );
            app.runtime.tool_jobs.shutdown().await;
        }
    }

    #[tokio::test]
    async fn aggregate_across_turns_rechecks_sources_after_deferred_delivery_and_compaction() {
        let temp = tempfile::tempdir().unwrap();
        let app = app_in(&temp).await;
        let chat = "aggregate-evidence";
        app.chat.sessions.write().await.insert(
            chat.into(),
            Arc::new(tokio::sync::Mutex::new(
                crate::chat::types::ChatSession::new(chat.into()),
            )),
        );
        let path = temp.path().join("workspace/secret-source.txt");
        std::fs::write(&path, "source").unwrap();
        let mut messages = vec![
            ChatMessage::new("tool".into(), "a".repeat(1400)),
            ChatMessage::new("assistant".into(), "next call".into()),
            ChatMessage {
                role: "context_file".into(),
                content: ChatContent::ContextFiles(vec![crate::call_validation::ContextFile {
                    file_name: path.to_string_lossy().into_owned(),
                    file_content: "b".repeat(1400),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        ];
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        crate::python_tool::result_artifact::project_attachments(
            &app,
            chat,
            "model",
            &mut messages,
            1024,
        )
        .await
        .unwrap();
        let uri = messages[0].extra["result_artifact"]["uri"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(messages[2].extra["result_artifact"]["uri"], uri);
        assert_eq!(messages[1].content.content_text_only(), "next call");
        let model = crate::caps::BaseModelRecord {
            id: "model".into(),
            ..Default::default()
        };
        let result = crate::tool_jobs::JobResult {
            had_corrections: false,
            messages: messages.clone(),
            context_files: Vec::new(),
        };
        audit_native_result(&app.gcx, &result, &model).unwrap();
        app.gcx.privacy_policy_load.write().unwrap().policy =
            Arc::new(refact_privacy::PrivacyPolicy {
                enabled: Some(true),
                blocked: vec!["**/secret-source.txt".into()],
                ..Default::default()
            });
        crate::privacy::publish_test_filename_inputs(&app.gcx);
        assert!(matches!(
            audit_native_result(&app.gcx, &result, &model),
            Err(PathCheckError::Denied(_))
        ));
        let notes = crate::chat::context_rebuild::result_references(&messages);
        assert_eq!(notes.len(), 1);
        messages.extend(crate::chat::context_rebuild::result_references(&notes));
        crate::privacy::filename_filter::redact_chat_context(&app.gcx, &mut messages, "model")
            .unwrap();
        let wire = serde_json::to_string(&messages).unwrap();
        assert!(!wire.contains(&uri));
        assert!(!wire.contains("secret-source"));
        assert!(wire.contains("next call"));
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn policy_replaced_before_final_guard_retains_source_free_reference() {
        let (_temp, app, session, receipt) = policy_race_fixture("policy-before-guard").await;
        let policy = app.gcx.privacy_policy_load.clone();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_guard = reached.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "before_guard" {
                    let policy = policy.clone();
                    std::thread::spawn(move || {
                        policy.write().unwrap().policy =
                            Arc::new(refact_privacy::PrivacyPolicy::default());
                    })
                    .join()
                    .unwrap();
                    saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    panic!("changed policy must fail the final pointer comparison before {stage}");
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        {
            let session = session.lock().await;
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.pending_deliveries.len(), 1);
            assert!(session.pending_deliveries[0].messages.is_empty());
            assert!(session.pending_deliveries[0].deferred_job.is_some());
        }
        let retained = app
            .runtime
            .tool_jobs
            .get_result("policy-before-guard", &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refusal_only_publication_before_final_guard_retains_reference() {
        let (temp, app, session, receipt) = policy_race_fixture("refusal-before-guard").await;
        let history = serde_json::to_value(&session.lock().await.messages).unwrap();
        assert_eq!(
            history.as_array().unwrap().len(),
            2,
            "the original call and receipt"
        );
        let root = temp.path().join("workspace");
        crate::privacy::reload_privacy(app.gcx.clone())
            .await
            .unwrap();
        let policy = app.gcx.privacy_policy_load.read().unwrap().policy.clone();
        let gcx = app.gcx.clone();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_guard = reached.clone();
        let _reset = HookReset;
        LANDING_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |stage, _| {
                if stage == "before_guard" {
                    // The project acquires an unreadable policy file: same policy, new refusal.
                    let (gcx, root) = (gcx.clone(), root.clone());
                    std::thread::spawn(move || {
                        std::fs::create_dir_all(root.join(".refact")).unwrap();
                        std::fs::write(root.join(".refact/privacy.yaml"), "privacy_rules: [")
                            .unwrap();
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap()
                            .block_on(crate::privacy::reload_privacy(gcx))
                            .unwrap();
                    })
                    .join()
                    .unwrap();
                    saw_guard.store(true, std::sync::atomic::Ordering::SeqCst);
                } else {
                    panic!("a refusal change must fail the final comparison before {stage}");
                }
            }))
        });
        land_deferred_jobs(&app, &session).await;
        assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
        assert!(Arc::ptr_eq(
            &app.gcx.privacy_policy_load.read().unwrap().policy,
            &policy
        ));
        assert!(matches!(
            crate::privacy::filename_filter::check_paths(
                &app.gcx,
                &crate::privacy::records::provider_destination("model"),
                [temp.path().join("workspace/notes.txt").as_path()],
            ),
            Err(PathCheckError::Refused(_))
        ));
        {
            let session = session.lock().await;
            assert_eq!(serde_json::to_value(&session.messages).unwrap(), history);
            assert_eq!(session.pending_deliveries.len(), 1);
            assert!(session.pending_deliveries[0].deferred_job.is_some());
        }
        let retained = app
            .runtime
            .tool_jobs
            .get_result("refusal-before-guard", &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "native race result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[test]
    fn refusal_notices_state_their_cause() {
        use crate::privacy::filename_filter::{UNREADABLE_RULES_REFUSAL, UNVERIFIED_CHECKOUT_REFUSAL};
        let cause = |error| super::privacy_refusal_cause(&error);
        let denied = cause(PathCheckError::Denied("rule".into()));
        assert!(denied.contains("blocked by filename privacy"));
        assert!(cause(PathCheckError::Refused(format!(
            "{UNREADABLE_RULES_REFUSAL} (p: e)"
        )))
        .contains("privacy rules could not be read"));
        assert!(cause(PathCheckError::Refused(format!(
            "{UNVERIFIED_CHECKOUT_REFUSAL} (p)"
        )))
        .contains("not verified"));
    }

    #[tokio::test]
    async fn authority_revoked_after_enqueue_retains_reference_and_native_payload() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        crate::yaml_configs::project_configs_bootstrap::global_configs_try_create_all(
            &gcx.config_dir,
        )
        .await
        .unwrap();
        let workspace = tempfile::tempdir().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![workspace.path().into()];
        let app = AppState::from_gcx(gcx).await;
        let chat_id = "deferred-revoked";
        let session = Arc::new(tokio::sync::Mutex::new(
            super::super::types::ChatSession::new(chat_id.into()),
        ));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let receipt = app
            .runtime
            .tool_jobs
            .submit_background(
                crate::tool_jobs::JobBinding {
                    scoped_authorization: None,
                    scope_keys: vec![],
                    chat_id: chat_id.into(),
                    tool_call_id: "call".into(),
                    tool_name: "cat".into(),
                    model: "model".into(),
                    turn_id: "turn".into(),
                },
                |_| async {
                    (
                        JobStatus::Succeeded,
                        crate::tool_jobs::JobResult {
                            had_corrections: false,
                            messages: vec![ChatMessage::new(
                                "tool".into(),
                                "retained exact native result".into(),
                            )],
                            context_files: vec![],
                        },
                    )
                },
            )
            .await
            .unwrap();
        let snapshot = app
            .runtime
            .tool_jobs
            .wait_terminal(chat_id, &receipt.job_id)
            .await
            .unwrap();
        let mut pending = super::super::types::PendingDelivery::with_id(
            format!("tool_job:{}:{}", receipt.job_id, snapshot.revision),
            vec![],
            super::super::types::PushMode::Append,
            "tool_job.completed",
            false,
        );
        pending.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
            job_id: receipt.job_id.clone(),
            revision: snapshot.revision,
            chat_id: chat_id.into(),
            tool_call_id: "call".into(),
            tool_name: "cat".into(),
            model: "model".into(),
            turn_id: "turn".into(),
        });
        {
            let mut live = session.lock().await;
            add_call_and_receipt(&mut live, &receipt);
            live.enqueue_delivery(pending).unwrap();
        }
        // The queue boundary is a deterministic barrier: revoke after acceptance,
        // before the async coordinator can resolve any native payload.
        session.lock().await.thread.mode = "NO_TOOLS".into();
        land_deferred_jobs(&app, &session).await;
        {
            let session = session.lock().await;
            assert_eq!(session.messages.len(), 2);
            assert_eq!(session.pending_deliveries.len(), 1);
        }
        session.lock().await.closed = true;
        land_deferred_jobs(&app, &session).await;
        assert_eq!(session.lock().await.messages.len(), 2);
        app.chat.sessions.write().await.remove(chat_id);
        land_deferred_jobs(&app, &session).await;
        assert!(!app.chat.sessions.read().await.contains_key(chat_id));
        let retained = app
            .runtime
            .tool_jobs
            .get_result(chat_id, &receipt.job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            retained.result.unwrap().messages[0]
                .content
                .content_text_only(),
            "retained exact native result"
        );
        app.runtime.tool_jobs.shutdown().await;
    }

    #[tokio::test]
    async fn retained_terminal_scan_survives_lag_and_receipt_is_not_success() {
        let runtime = crate::tool_jobs::JobRuntime::new(2, 65536);
        let mut events = runtime.subscribe();
        let mut ids = Vec::new();
        for index in 0..2 {
            let receipt = runtime
                .submit_background(
                    crate::tool_jobs::JobBinding {
                        scoped_authorization: None,
                        scope_keys: vec![],
                        chat_id: "owner".into(),
                        tool_call_id: format!("call-{index}"),
                        tool_name: "cat".into(),
                        model: "model".into(),
                        turn_id: "turn".into(),
                    },
                    |_| async {
                        (
                            JobStatus::Failed,
                            crate::tool_jobs::JobResult {
                                had_corrections: false,
                                messages: vec![ChatMessage::new(
                                    "tool".into(),
                                    "plain result, not JSON".into(),
                                )],
                                context_files: vec![],
                            },
                        )
                    },
                )
                .await
                .unwrap();
            let message = receipt_message(&receipt);
            assert_eq!(message.tool_failed, None);
            assert_eq!(message.extra["tool_job"]["status"], "accepted");
            ids.push(receipt.job_id);
        }
        for id in &ids {
            runtime.wait_terminal("owner", id).await.unwrap();
        }
        // Discard hints entirely: state reconciliation still finds both records.
        while events.try_recv().is_ok() {}
        let retained = runtime.background_terminals();
        assert_eq!(retained.len(), 2);
        assert!(retained
            .iter()
            .all(|snapshot| snapshot.status == JobStatus::Failed));
        assert!(retained
            .iter()
            .all(|snapshot| snapshot.result.as_ref().unwrap().messages[0]
                .content
                .content_text_only()
                == "plain result, not JSON"));
        runtime.shutdown().await;
    }
}

fn dropped_delivery(session: &super::types::ChatSession, delivery_id: &str) -> bool {
    matches!(
        session.delivery_status(delivery_id),
        super::types::DeliveryStatus::Failed
            | super::types::DeliveryStatus::Expired
            | super::types::DeliveryStatus::Superseded
            | super::types::DeliveryStatus::Sealed
    )
}

fn open_session(
    app: &AppState,
    chat_id: &str,
) -> Option<Arc<tokio::sync::Mutex<super::types::ChatSession>>> {
    app.chat.sessions.committed_session(chat_id)
}

pub(crate) fn metadata(
    receipt: &JobReceipt,
    status: JobStatus,
    revision: u64,
    available: bool,
) -> serde_json::Value {
    let mut value = serde_json::to_value(receipt).expect("receipt serializes");
    value["status"] = serde_json::to_value(status).expect("status serializes");
    value["revision"] = revision.into();
    value["result_available"] = available.into();
    value
}

/// Rechecks BOTH present tool authority and present destination privacy. The retained
/// native result is not modified when a destination cannot currently receive it.
pub async fn checked_snapshot(
    app: &AppState,
    chat_id: &str,
    job_id: &str,
) -> Result<ObservedJob, String> {
    let snapshot = Arc::new(
        app.runtime
            .tool_jobs
            .get_result(chat_id, job_id)
            .await?
            .ok_or("tool job not found")?,
    );
    let session_arc = open_session(app, chat_id).ok_or("chat unavailable")?;
    let (thread, owner) = {
        let session = session_arc.lock().await;
        if session.closed || session.chat_id != chat_id {
            return Err("chat unavailable".into());
        }
        (
            destination_thread(&session),
            DeliveryOwner::capture(&session),
        )
    };
    let agent_id = app.agents.find_agent_id_by_child_chat_id(chat_id).await;
    let audit = |snapshot| {
        audit_checked_snapshot(
            app,
            &session_arc,
            &owner,
            &thread,
            snapshot,
            agent_id.as_deref(),
        )
    };
    match audit(Arc::clone(&snapshot)).await {
        Ok(checked) => Ok(checked),
        Err(InspectionError::Denied(error)) => Err(error),
        Err(InspectionError::Changed(_)) => match audit(Arc::clone(&snapshot)).await {
            Ok(checked) => Ok(checked),
            Err(InspectionError::Denied(error)) => Err(error),
            Err(InspectionError::Changed(reason)) => {
                if app.agents.find_agent_id_by_child_chat_id(chat_id).await != agent_id {
                    return Err("job destination changed".into());
                }
                let scope_roots = if thread.worktree.is_none()
                    && snapshot
                        .receipt
                        .binding
                        .scope_keys
                        .iter()
                        .any(|key| matches!(key, crate::tool_jobs::ScopeKey::Worktree { .. }))
                {
                    let gcx = app.gcx.clone();
                    let thread = thread.clone();
                    let snapshot = Arc::clone(&snapshot);
                    #[cfg(test)]
                    let worker = tests::metadata_worker();
                    Some(
                        tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            if let Some(worker) = worker {
                                worker();
                            }
                            let roots = gcx
                                .documents_state
                                .workspace_folders
                                .lock()
                                .map_err(|_| "job execution scope unavailable")?
                                .clone();
                            check_execution_scope(&thread, &snapshot.receipt.binding, &roots)?;
                            Ok::<_, String>(roots)
                        })
                        .await
                        .map_err(|_| "job execution scope unavailable")??,
                    )
                } else {
                    check_execution_scope(&thread, &snapshot.receipt.binding, &[])?;
                    None
                };
                #[cfg(test)]
                tests::before_metadata_lock();
                let (_owner_guard, session) = lock_current_session(app, chat_id, &session_arc)
                    .await
                    .ok_or("chat unavailable")?;
                #[cfg(test)]
                let _observation = tests::metadata_observation();
                #[cfg(test)]
                tests::metadata_boundary();
                let _scope = if let Some(expected) = &scope_roots {
                    match app.gcx.documents_state.workspace_folders.try_lock() {
                        Ok(live) if *live == *expected => Some(live),
                        Ok(_) => return Err("job execution scope changed".into()),
                        // Accepted residual: while a writer holds the mutex, this metadata-only
                        // answer relies on the roots observed when it was last released, even if
                        // the writer already published a new generation inside its critical
                        // section. No native payload is returned; landing takes the full guard.
                        Err(std::sync::TryLockError::WouldBlock) => None,
                        Err(std::sync::TryLockError::Poisoned(_)) => {
                            return Err("job execution scope unavailable".into());
                        }
                    }
                } else {
                    None
                };
                let tool = &snapshot.receipt.binding.tool_name;
                if session.closed || !owner.matches(&session) || !owner.allows(tool) {
                    return Err("job destination changed".into());
                }
                let check = |config: Option<&crate::subchat::SubchatConfig>| {
                    if agent_id.is_some() && !config_allows(config, tool) {
                        return Err("job authority changed".into());
                    }
                    current_job_metadata(app, chat_id, &snapshot).ok_or("tool job not found")
                };
                let current = match agent_id.as_deref() {
                    Some(id) => app.agent_executions.with_config_read_scope(id, check),
                    None => check(None),
                }?;
                Ok(ObservedJob::pending(current.snapshot, &reason))
            }
        },
    }
}

pub struct ObservedJob {
    pub snapshot: JobSnapshot,
    pub pending: bool,
}

impl ObservedJob {
    fn settled(mut snapshot: JobSnapshot) -> Self {
        let pending = !snapshot.status.is_terminal() && !snapshot.result_released;
        if pending {
            snapshot.result_unavailable_reason = Some("tool job has not finished".into());
        }
        Self {
            snapshot,
            pending,
        }
    }

    fn pending(mut snapshot: JobSnapshot, reason: &str) -> Self {
        snapshot.result = None;
        if snapshot.result_released {
            return Self::settled(snapshot);
        }
        snapshot.result_unavailable_reason = Some(format!("result not available yet: {reason}"));
        Self {
            snapshot,
            pending: true,
        }
    }
}

#[cfg(test)]
impl std::ops::Deref for ObservedJob {
    type Target = JobSnapshot;

    fn deref(&self) -> &JobSnapshot {
        &self.snapshot
    }
}

enum InspectionError {
    Changed(String),
    Denied(String),
}

impl From<String> for InspectionError {
    fn from(message: String) -> Self {
        Self::Denied(message)
    }
}

impl From<&str> for InspectionError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

fn current_job_metadata(
    app: &AppState,
    chat_id: &str,
    snapshot: &JobSnapshot,
) -> Option<ObservedJob> {
    app.runtime
        .tool_jobs
        .list(Some(chat_id))
        .into_iter()
        .find_map(|(current, available)| {
            (current.receipt.job_id == snapshot.receipt.job_id
                && current.receipt.binding == snapshot.receipt.binding)
                .then_some((current, available))
        })
        .map(|(mut current, available)| {
            if current.revision == snapshot.revision
                && available == snapshot.result.is_some()
                && current.result_released == snapshot.result_released
            {
                current.result = snapshot.result.clone();
            } else if available {
                return ObservedJob::pending(current, "job revision changed");
            }
            ObservedJob::settled(current)
        })
}

async fn audit_checked_snapshot(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    owner: &DeliveryOwner,
    thread: &super::types::ThreadParams,
    snapshot: Arc<JobSnapshot>,
    agent_id: Option<&str>,
) -> Result<ObservedJob, InspectionError> {
    let chat_id = &owner.chat_id;
    let (stamp, effective_root) = capture_current_clearance(app)
        .await
        .map_err(InspectionError::Changed)?;
    let published = app.gcx.published_chat_caps.load_full();
    let wants_destination =
        snapshot.result.is_some() || thread.model.is_empty() && published.is_some();
    let destination = if wants_destination {
        Some(ResultDestination::resolve(
            app,
            &thread.model,
            &stamp,
            effective_root,
        )?)
    } else {
        None
    };
    let model = destination
        .as_ref()
        .map_or(thread.model.as_str(), |dest| dest.model.id.as_str());
    let tool = &snapshot.receipt.binding.tool_name;
    let (catalog, descriptor) = CatalogRevision::audit(
        app,
        session_arc,
        thread,
        model,
        tool,
        Some(&snapshot.receipt.binding),
    )
    .await;
    let (proxy, undispatched_notice) = if tool == "mcp_call" && snapshot.result.is_some() {
        match app.runtime.tool_jobs.mcp_dispatch(
            chat_id,
            &snapshot.receipt.job_id,
            snapshot.revision,
        ) {
            Some(crate::tool_jobs::McpJobDispatch::Dispatched(Some(target))) => {
                let current = current_mcp_target(app, &target).await;
                (Some((target, current)), false)
            }
            Some(crate::tool_jobs::McpJobDispatch::NotDispatched)
                if snapshot.status.is_terminal() && snapshot.status != JobStatus::Succeeded =>
            {
                (None, true)
            }
            _ => return Err("MCP result target unavailable".into()),
        }
    } else {
        (None, false)
    };
    let gcx = app.gcx.clone();
    let audit_model = destination.as_ref().map(|dest| dest.model.clone());
    let audit_thread = thread.clone();
    let audit_snapshot = Arc::clone(&snapshot);
    #[cfg(test)]
    let worker = tests::inspection_worker();
    let (stamp, path_check) = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(worker) = worker {
            worker();
        }
        check_execution_scope(
            &audit_thread,
            &audit_snapshot.receipt.binding,
            stamp.workspaces(),
        )?;
        let path_check = match (&audit_snapshot.result, audit_model) {
            (Some(result), Some(model)) => audit_native_result(&gcx, result, &model),
            _ => Ok(()),
        };
        stamp.finish_audit(&gcx).map_err(InspectionError::Changed)?;
        Ok::<_, InspectionError>((stamp, path_check))
    })
    .await
    .map_err(|_| "job clearance unavailable")??;
    if app
        .agents
        .find_agent_id_by_child_chat_id(chat_id)
        .await
        .as_deref()
        != agent_id
    {
        return Err("job destination changed".into());
    }
    let (_owner_guard, session) = lock_current_session(app, chat_id, session_arc)
        .await
        .ok_or("chat unavailable")?;
    #[cfg(test)]
    tests::before_inspection_commit();
    let validate = |config: Option<&crate::subchat::SubchatConfig>| {
        if session.closed || !owner.matches(&session) || !owner.allows(tool) {
            return Err("job destination changed".into());
        }
        if agent_id.is_some() && !config_allows(config, tool) {
            return Err("job authority changed".into());
        }
        let _customization =
            app.gcx.project_registry_cache.try_read().map_err(|_| {
                InspectionError::Changed("customization publication is busy".into())
            })?;
        if !catalog.matches_for_landing(app, &session) {
            return Err(InspectionError::Changed(
                "result authority changed during audit".into(),
            ));
        }
        let _publication = catalog.pin_publication(app).ok_or_else(|| {
            InspectionError::Changed("mode policy publication changed during audit".into())
        })?;
        let _destination = destination
            .as_ref()
            .map(|destination| destination.try_pin(app))
            .transpose()?;
        let _privacy = stamp.try_commit_scope(&app.gcx).ok_or_else(|| {
            InspectionError::Changed("privacy or execution scope changed during audit".into())
        })?;
        if !undispatched_notice
            && !descriptor
                .as_ref()
                .is_some_and(|desc| result_tool_allowed(&stamp, model, desc))
        {
            return Err("tool result withheld by current tool authority".into());
        }
        if let Some((target, current)) = &proxy {
            if !*current || !mcp_target_allowed(&stamp, model, &owner, config, target) {
                return Err("MCP result withheld by current target authority".into());
            }
        }
        path_check.map_err(|error| match error {
            PathCheckError::Denied(message) | PathCheckError::Refused(message) => message.into(),
            PathCheckError::Unavailable(_) => {
                InspectionError::Changed("filename clearance unavailable".into())
            }
        })?;
        current_job_metadata(app, chat_id, &snapshot).ok_or_else(|| "tool job not found".into())
    };
    let commit = || match agent_id {
        Some(id) => app.agent_executions.with_config_read_scope(id, validate),
        None => validate(None),
    };
    #[cfg(test)]
    return tests::with_held_fence(app, commit);
    #[cfg(not(test))]
    commit()
}

struct ResultDestination {
    requested: String,
    project_root: Option<std::path::PathBuf>,
    effective_root: Option<std::path::PathBuf>,
    model: crate::caps::BaseModelRecord,
    provider_revision: Option<u64>,
    pin: super::stream_core::PublishedProvider,
}

impl ResultDestination {
    /// Resolves `requested` through the publication a reply is dispatched with, so an empty
    /// model means that publication's project default. Like the commit fence of a Send, it
    /// holds only while the publication belongs to the chat's effective project root; a
    /// publication for another root is stale and waits for the next one.
    fn resolve(
        app: &AppState,
        requested: &str,
        stamp: &ClearanceStamp,
        effective_root: Option<std::path::PathBuf>,
    ) -> Result<Self, InspectionError> {
        let published = app.gcx.published_chat_caps.load_full().ok_or_else(|| {
            InspectionError::Changed("model capabilities are not published".into())
        })?;
        let project_root = stamp.workspaces().first().cloned();
        if published.raw_project_root != project_root
            || published.effective_project_root() != effective_root.as_deref()
        {
            return Err(InspectionError::Changed(
                "result authority changed during audit".into(),
            ));
        }
        let model = crate::caps::resolve_chat_model(published.caps.clone(), requested)
            .map_err(|_| "result destination unresolved")?
            .base
            .clone();
        let provider = crate::tools::tools_list::provider_of_model(&model.id);
        Ok(Self {
            requested: requested.into(),
            project_root,
            effective_root,
            provider_revision: published.provider_revisions.get(provider).copied(),
            pin: super::stream_core::PublishedProvider::published(&model.id, &published),
            model,
        })
    }

    fn try_pin<'a>(
        &self,
        app: &'a AppState,
    ) -> Result<
        (
            parking_lot::RwLockReadGuard<'a, ()>,
            tokio::sync::watch::Ref<'a, refact_providers::ProviderDispatchSnapshot>,
        ),
        InspectionError,
    > {
        let provider = crate::tools::tools_list::provider_of_model(&self.model.id);
        let caps = app
            .gcx
            .try_pin_chat_caps(|current| {
                current.raw_project_root == self.project_root
                    && current.effective_project_root() == self.effective_root.as_deref()
                    && current.provider_revisions.get(provider).copied() == self.provider_revision
                    && crate::caps::resolve_chat_model(current.caps.clone(), &self.requested)
                        .is_ok_and(|record| record.base == self.model)
            })
            .ok_or_else(|| {
                InspectionError::Changed("model capabilities changed during audit".into())
            })?;
        let authority = &app.gcx.provider_dispatch_authority;
        let providers = authority.snapshot();
        let live_revision = providers.instance(provider).caps_revision;
        if authority.is_closed() || (self.provider_revision.is_some() && live_revision.is_none()) {
            return Err("result provider authority removed".into());
        }
        if live_revision != self.provider_revision || !self.pin.matches(&providers) {
            return Err(InspectionError::Changed(
                "result authority changed during audit".into(),
            ));
        }
        Ok((caps, providers))
    }
}

fn check_execution_scope(
    thread: &super::types::ThreadParams,
    binding: &crate::tool_jobs::JobBinding,
    workspaces: &[std::path::PathBuf],
) -> Result<(), String> {
    for key in &binding.scope_keys {
        if let crate::tool_jobs::ScopeKey::Worktree {
            project,
            root,
        } = key
        {
            let scope_matches = match thread.worktree.as_ref() {
                Some(worktree) => {
                    &worktree.source_workspace_root == project && &worktree.root == root
                }
                None => workspaces.iter().any(|configured| {
                    std::fs::canonicalize(configured)
                        .ok()
                        .is_some_and(|canonical| {
                            let canonical = dunce::simplified(&canonical);
                            canonical == project && canonical == root
                        })
                }),
            };
            if !scope_matches {
                return Err("job execution scope no longer attached".into());
            }
        }
    }
    Ok(())
}

fn audit_native_result(
    gcx: &Arc<crate::global_context::GlobalContext>,
    result: &crate::tool_jobs::JobResult,
    model: &crate::caps::BaseModelRecord,
) -> Result<(), PathCheckError> {
    use std::path::{Path, PathBuf};

    let diff_paths = crate::privacy::filename_filter::diff_paths(&result.messages);
    check_paths(
        gcx,
        &crate::privacy::records::provider_destination(&model.id),
        context_file_paths(&result.messages)
            .chain(
                result
                    .context_files
                    .iter()
                    .map(|file| Path::new(&file.file_name)),
            )
            .chain(diff_paths.iter().map(PathBuf::as_path)),
    )
}

/// Also returns the chat's effective project root, which the publication must belong to.
/// Accepted: the root is probed from the engine-wide workspace folders, the same unscoped
/// selection a publication is made for.
async fn capture_current_clearance(
    app: &AppState,
) -> Result<(ClearanceStamp, Option<std::path::PathBuf>), String> {
    use crate::client_state::refresh::effective_fresh_chat_root;
    crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
    let gcx = app.gcx.clone();
    tokio::task::spawn_blocking(move || {
        let stamp = ClearanceStamp::capture(&gcx)?;
        let project_root = effective_fresh_chat_root(&gcx, stamp.workspaces());
        Ok((stamp, project_root))
    })
    .await
    .map_err(|_| "job clearance unavailable")?
}

/// The thread a reply would be dispatched with: the running turn's pinned settings,
/// then the active command's model override.
fn destination_thread(session: &super::types::ChatSession) -> super::types::ThreadParams {
    let mut thread = session.effective_thread();
    let model_override = session.active_command.model_override.as_deref();
    thread.model =
        super::generation::effective_generation_model(&thread.model, model_override).to_owned();
    thread
}

pub(super) async fn capture_scoped_job_authorization(
    app: &AppState,
    chat: &str,
    mode: &str,
    catalog: &refact_runtime_api::ToolCatalogSnapshot,
) -> Option<crate::tool_jobs::ScopedJobAuthorization> {
    use crate::yaml_configs::mode_scope::{ModeScope, ScopeBinding};
    let owner = app.chat.sessions.committed_session(chat)?;
    let binding = {
        let (_registered, live) = lock_current_session(app, chat, &owner).await?;
        if live.closed || destination_thread(&live).mode != mode {
            return None;
        }
        ScopeBinding::of(&live)
    };
    if !binding.is_bound() {
        return None;
    }
    let scope = binding.resolve(&app.gcx);
    if catalog
        .mode_scope
        .as_ref()
        .map(ModeScope::from_catalog)
        .as_ref()
        != Some(&scope)
    {
        return None;
    }
    let publication = app.gcx.committed_registries.publication(&scope)?;
    let (_registered, live) = lock_current_session(app, chat, &owner).await?;
    if live.closed || destination_thread(&live).mode != mode || ScopeBinding::of(&live) != binding {
        return None;
    }
    Some(crate::tool_jobs::ScopedJobAuthorization {
        owner: Arc::downgrade(&owner),
        binding,
        scope,
        publication,
        mode: mode.to_owned(),
    })
}

struct CatalogRevision {
    generations: [u64; 7],
    scoped: Option<(
        crate::yaml_configs::mode_scope::ScopeBinding,
        crate::yaml_configs::mode_scope::ModeScope,
        u64,
    )>,
}

impl CatalogRevision {
    fn generations(app: &AppState) -> [u64; 7] {
        use std::sync::atomic::Ordering::Acquire;
        let gcx = &app.gcx;
        let generations = &gcx.tool_catalog_generations;
        [
            generations.customization.load(Acquire),
            generations.integrations.load(Acquire),
            generations.mcp.load(Acquire),
            generations.privacy.load(Acquire),
            generations.capabilities.load(Acquire),
            gcx.ext_cache_generation.load(Acquire),
            gcx.client_state.workspace_generation(),
        ]
    }

    fn matches_for_landing(&self, app: &AppState, session: &super::types::ChatSession) -> bool {
        use crate::yaml_configs::mode_scope::ScopeBinding;
        self.generations == Self::generations(app)
            && self
                .scoped
                .as_ref()
                .is_none_or(|(binding, _, _)| ScopeBinding::of(session) == *binding)
    }

    fn pin_publication<'a>(&self, app: &'a AppState) -> Option<Option<impl Drop + 'a>> {
        match &self.scoped {
            Some((_, scope, publication)) => app
                .gcx
                .committed_registries
                .pin_publication(scope, *publication)
                .map(Some),
            None => Some(None),
        }
    }

    async fn audit(
        app: &AppState,
        owner: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
        thread: &super::types::ThreadParams,
        model: &str,
        name: &str,
        job: Option<&crate::tool_jobs::JobBinding>,
    ) -> (Self, Option<refact_tool_api::ToolDesc>) {
        use crate::yaml_configs::mode_scope::ScopeBinding;
        let mut revision = Self {
            generations: Self::generations(app),
            scoped: None,
        };
        let binding = {
            let Some((_registered, live)) = lock_current_session(app, &thread.id, owner).await
            else {
                return (revision, None);
            };
            if live.closed || destination_thread(&live).mode != thread.mode {
                return (revision, None);
            }
            ScopeBinding::of(&live)
        };
        if !binding.is_bound() {
            return (revision, None);
        }
        let scope = binding.resolve(&app.gcx);
        if let Some(job) = job {
            if let Some(pin) = &job.scoped_authorization {
                if !pin.owner.ptr_eq(&Arc::downgrade(owner))
                    || pin.binding != binding
                    || pin.scope != scope
                    || pin.mode != thread.mode
                    || job.model != model
                {
                    return (revision, None);
                }
            } else if uuid::Uuid::parse_str(&job.turn_id).is_ok() {
                // Persisted assistant turns are stamped at launch. A direct or old
                // ID-less invocation may only use its live owner's bound policy.
                return (revision, None);
            }
        }
        let Some(publication) = app.gcx.committed_registries.publication(&scope) else {
            return (revision, None);
        };
        revision.scoped = Some((binding, scope.clone(), publication));
        let intent = super::generation::tool_catalog_intent_for_thread(app, thread).await;
        let descriptor = super::handlers::instant_settings::with_cache_only_caps(
            app.tool_registry.current_tool_descriptor_in_scope(
                &thread.id,
                &thread.mode,
                Some(model),
                intent,
                &scope.to_catalog(),
                publication,
                name,
            ),
        )
        .await;
        (revision, descriptor)
    }
}

fn result_tool_allowed(
    stamp: &ClearanceStamp,
    model: &str,
    desc: &refact_tool_api::ToolDesc,
) -> bool {
    use crate::tools::tools_list::{mcp_tool_allowed, provider_of_model};
    let policy = stamp.policy();
    policy.tool_access.providers.is_empty()
        || mcp_tool_allowed(policy, provider_of_model(model), desc)
}

async fn current_mcp_target(app: &AppState, target: &crate::tool_jobs::McpJobTarget) -> bool {
    super::handlers::instant_settings::with_cache_only_caps(
        crate::tools::tools_list::get_integration_mcp_tool_by_name(app.gcx.clone(), &target.tool),
    )
    .await
    .is_some_and(|tool| {
        let desc = tool.tool_description();
        desc.name == target.tool
            && desc.source.config_path == target.config_path
            && tool.config().unwrap_or_default().enabled
    })
}

fn mcp_target_allowed(
    stamp: &ClearanceStamp,
    model: &str,
    owner: &DeliveryOwner,
    config: Option<&crate::subchat::SubchatConfig>,
    target: &crate::tool_jobs::McpJobTarget,
) -> bool {
    use crate::tools::tools_list::provider_of_model;
    let server =
        crate::wiring::integrations::config::server_name_from_config_path(&target.config_path);
    let policy = &stamp.policy().tool_access;
    let provider_allowed = |provider: &str| {
        policy.providers.is_empty() || !provider.is_empty() && policy.mcp_allowed(provider, &server)
    };
    provider_allowed(&target.provider)
        && provider_allowed(provider_of_model(model))
        && (owner.allows(&target.tool) || owner.allows("mcp_call"))
        && config.is_none_or(|config| config_allows(Some(config), &target.tool))
}

fn config_allows(config: Option<&crate::subchat::SubchatConfig>, name: &str) -> bool {
    config.is_some_and(|config| {
        !matches!(config.tools, crate::subchat::ToolsPolicy::All)
            && (config.tools.allows_tool(name)
                || (matches!(name, "mcp_call" | "mcp_tool_search")
                    && crate::agents::tool_authority::allows_dispatch(&config.tools, name)))
    })
}

const MAX_BRIDGE_CHATS: usize = 8;
const BRIDGE_COMPACT_INTERVAL: usize = 1024;
const BRIDGE_RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
const MAX_BRIDGE_RECONCILE_ATTEMPTS: u8 = 8;
const MAX_BRIDGE_RETRY_BACKOFF: u8 = 6;
const MAX_BRIDGE_CONTENTION_BACKOFF: u8 = 7;

#[derive(Clone, PartialEq, Eq, Hash)]
enum BridgeWork {
    Terminal {
        job_id: String,
        revision: u64,
    },
    Recover,
    /// Re-audit every pending envelope of the chat: a publication or a destination wake.
    Reconcile,
    /// Re-audit one envelope whose own retry is due.
    Retry {
        delivery_id: String,
    },
}

#[derive(Default)]
struct BridgeQueue {
    // An entry remains present while its chat is running, even with no queued work.
    pending: std::collections::HashMap<String, PendingBridgeChat>,
    ready: std::collections::VecDeque<String>,
    added_since_compaction: usize,
}

#[derive(Default)]
struct PendingBridgeChat {
    work: std::collections::VecDeque<BridgeWork>,
    queued: std::collections::HashSet<BridgeWork>,
}

impl BridgeQueue {
    fn push(&mut self, chat: &str, work: BridgeWork) {
        let waiting = self.pending.entry(chat.to_owned()).or_insert_with(|| {
            self.ready.push_back(chat.to_owned());
            Default::default()
        });
        let new = match &work {
            BridgeWork::Terminal {
                ..
            }
            | BridgeWork::Reconcile
            | BridgeWork::Retry {
                ..
            } => waiting.queued.insert(work.clone()),
            BridgeWork::Recover => !matches!(waiting.work.back(), Some(BridgeWork::Recover)),
        };
        if new {
            waiting.work.push_back(work);
            self.added_since_compaction += 1;
        }
    }

    fn extend(&mut self, terminals: impl IntoIterator<Item = crate::tool_jobs::TerminalRef>) {
        for terminal in terminals {
            self.push(
                &terminal.receipt.binding.chat_id,
                BridgeWork::Terminal {
                    job_id: terminal.receipt.job_id,
                    revision: terminal.revision,
                },
            );
        }
    }

    fn pop(&mut self) -> Option<(String, BridgeWork)> {
        let chat = self.ready.pop_front()?;
        let waiting = self.pending.get_mut(&chat).unwrap();
        let work = waiting.work.pop_front().unwrap();
        waiting.queued.remove(&work);
        Some((chat, work))
    }

    fn finish(&mut self, chat: String) {
        if self.pending[&chat].work.is_empty() {
            self.pending.remove(&chat);
        } else {
            self.ready.push_back(chat);
        }
    }

    fn compact(&mut self, app: &AppState) {
        self.added_since_compaction = 0;
        if self
            .pending
            .values()
            .map(|chat| chat.work.len())
            .sum::<usize>()
            < BRIDGE_COMPACT_INTERVAL
        {
            return;
        }
        let chats: std::collections::HashSet<_> = app
            .chat
            .sessions
            .committed_session_candidates()
            .into_iter()
            .collect();
        let terminals: std::collections::HashMap<_, _> = app
            .runtime
            .tool_jobs
            .background_terminal_refs()
            .into_iter()
            .map(|terminal| (terminal.receipt.job_id, terminal.revision))
            .collect();
        for (chat, waiting) in &mut self.pending {
            let mut previous_recovery = false;
            waiting.work.retain(|work| match work {
                BridgeWork::Terminal {
                    job_id,
                    revision,
                } => {
                    if terminals.get(job_id) == Some(revision) {
                        previous_recovery = false;
                        true
                    } else {
                        waiting.queued.remove(work);
                        false
                    }
                }
                BridgeWork::Recover if chats.contains(chat) && !previous_recovery => {
                    previous_recovery = true;
                    true
                }
                BridgeWork::Recover => false,
                BridgeWork::Reconcile
                | BridgeWork::Retry {
                    ..
                } => true,
            });
        }
        self.ready.retain(|chat| {
            if self.pending[chat].work.is_empty() {
                self.pending.remove(chat);
                false
            } else {
                true
            }
        });
    }
}

/// What can still resolve a refused landing of one envelope.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reconcile {
    /// Landed, settled, or withheld until the chat itself changes.
    None,
    /// Only a publication or a destination wake can resolve it.
    Publication,
    /// The audit went stale: retried a bounded number of times, then by wakes.
    Timed,
    /// A writer held a fence: retried with capped backoff and no attempt limit.
    Contended,
    /// The job's record changed under the audit (evicted, released or replaced): one
    /// settlement pass, outside the retry budget, lands what the runtime now holds.
    Settle,
}

struct Retry {
    attempts: u8,
    due: Option<tokio::time::Instant>,
    /// The due pass settles a runtime transition and spends no budget.
    settle: bool,
    /// The last pass was a settlement; another settlement in a row is budgeted.
    settling: bool,
}

fn retry_delay(outcome: Reconcile, attempts: u8) -> Option<std::time::Duration> {
    let exponent = attempts.saturating_sub(MAX_BRIDGE_RECONCILE_ATTEMPTS);
    match outcome {
        Reconcile::Contended => {
            Some(BRIDGE_RECONCILE_INTERVAL * (1 << exponent.min(MAX_BRIDGE_CONTENTION_BACKOFF)))
        }
        // Past the capped backoff, only publications and destination wakes retry.
        Reconcile::Timed => (exponent <= MAX_BRIDGE_RETRY_BACKOFF)
            .then(|| BRIDGE_RECONCILE_INTERVAL * (1 << exponent)),
        // Settlement is scheduled outside the budget, in `BridgeRetries::record`.
        Reconcile::None | Reconcile::Publication | Reconcile::Settle => None,
    }
}

/// Retry state of each pending envelope, keyed by chat and then delivery id, so one
/// envelope's exhausted budget never delays another.
#[derive(Default)]
struct BridgeRetries(std::collections::HashMap<String, std::collections::HashMap<String, Retry>>);

impl BridgeRetries {
    fn record(
        &mut self,
        chat: &str,
        outcomes: Vec<(String, Reconcile)>,
        complete: bool,
        published: bool,
    ) {
        let now = tokio::time::Instant::now();
        let envelopes = self.0.entry(chat.to_owned()).or_default();
        if complete {
            envelopes.retain(|id, _| outcomes.iter().any(|(outcome_id, _)| outcome_id == id));
        }
        for (id, outcome) in outcomes {
            if outcome == Reconcile::None {
                envelopes.remove(&id);
                continue;
            }
            let retry = envelopes.entry(id).or_insert(Retry {
                attempts: 0,
                due: None,
                settle: false,
                settling: false,
            });
            let settle_now = outcome == Reconcile::Settle && !retry.settling;
            retry.settling = false;
            if settle_now {
                retry.settle = true;
                retry.due = Some(now);
                continue;
            }
            let outcome = if outcome == Reconcile::Settle {
                Reconcile::Timed
            } else {
                outcome
            };
            retry.settle = false;
            retry.due = if published {
                Some(now)
            } else {
                retry_delay(outcome, retry.attempts).map(|delay| now + delay)
            };
        }
        if envelopes.is_empty() {
            self.0.remove(chat);
        }
    }

    fn rearm(&mut self, chat: &str) {
        for retry in self
            .0
            .get_mut(chat)
            .into_iter()
            .flat_map(|envelopes| envelopes.values_mut())
        {
            retry.attempts = 0;
        }
    }

    fn any_due(&self) -> bool {
        self.0
            .values()
            .flat_map(|envelopes| envelopes.values())
            .any(|retry| retry.due.is_some())
    }

    /// After a publication, every enrolled chat is re-audited whole; otherwise only the
    /// envelopes whose own retry is due, so one envelope's timer never re-audits another.
    fn fire(&mut self, published: bool) -> Vec<(String, BridgeWork)> {
        let now = tokio::time::Instant::now();
        let mut work = Vec::new();
        for (chat, envelopes) in &mut self.0 {
            if published {
                for retry in envelopes.values_mut() {
                    retry.attempts = 0;
                    retry.due = None;
                    retry.settle = false;
                }
                work.push((chat.clone(), BridgeWork::Reconcile));
                continue;
            }
            for (delivery_id, retry) in envelopes.iter_mut() {
                if retry.due.is_some_and(|due| due <= now) {
                    if std::mem::take(&mut retry.settle) {
                        retry.settling = true;
                    } else {
                        retry.attempts = retry.attempts.saturating_add(1);
                    }
                    retry.due = None;
                    work.push((
                        chat.clone(),
                        BridgeWork::Retry {
                            delivery_id: delivery_id.clone(),
                        },
                    ));
                }
            }
        }
        work
    }
}

pub(crate) fn ensure_bridge(app: &AppState) {
    use futures::StreamExt;

    // Every job submission calls this; subscribe only when creating the bridge.
    app.runtime
        .tool_jobs
        .clone()
        .install_completion_bridge(move |mut stop| {
            let mut events = app.runtime.tool_jobs.subscribe();
            let mut destinations = app.runtime.tool_jobs.delivery_destinations.subscribe();
            let mut catalog_changes = app.gcx.tool_catalog_generations.subscribe_result_authority();
            let mut workspace_changes = app.gcx.client_state_refresh.subscribe_caps_revisions();
            let mut provider_changes = app.gcx.provider_dispatch_authority.clone();
            #[cfg(test)]
            let fail_start = tests::take_bridge_start_failure();
            let app = app.clone();
            tokio::spawn(async move {
                // The first lookup canonicalizes the cache path; keep it off async workers.
                let cache_dir = app.gcx.cache_dir.clone();
                let registry = match tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    if fail_start {
                        panic!("injected completion bridge start failure");
                    }
                    refact_worktrees::service::registry_revision(&cache_dir)
                })
                .await
                {
                    Ok(registry) => registry,
                    // The finished task is replaced by the next ensure_bridge; a cancelled
                    // start only happens while the runtime shuts down.
                    Err(error) => {
                        if error.is_panic() {
                            tracing::error!(%error, "tool job completion bridge did not start");
                        } else {
                            tracing::debug!(%error, "tool job completion bridge start cancelled");
                        }
                        return;
                    }
                };
                let mut worktree_changes = registry.changes();
                let jobs = &app.runtime.tool_jobs;
                let mut queue = BridgeQueue::default();
                let mut active = futures::stream::FuturesUnordered::new();
                queue.extend(jobs.background_terminal_refs());
                let mut retry_tick = tokio::time::interval(BRIDGE_RECONCILE_INTERVAL);
                retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // Accepted: while retries are enrolled, a 1 Hz tick prunes closed chats and
                // notices extension changes, which publish no event of their own.
                let mut extension_tick = tokio::time::interval(std::time::Duration::from_secs(1));
                extension_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut retries = BridgeRetries::default();
                let mut publication = 0u64;
                let mut publication_pending = false;
                let mut extension_revision = app.gcx.ext_cache_generation.load(
                    std::sync::atomic::Ordering::Acquire,
                );
                let mut provider_open = true;
                loop {
                    while active.len() < MAX_BRIDGE_CHATS {
                        let Some((chat, work)) = queue.pop() else { break };
                        let started_at = publication;
                        let app = &app;
                        active.push(async move {
                            (run_bridge_work(app, chat, work).await, started_at)
                        });
                    }
                    #[cfg(test)]
                    tests::observe_retries(&retries.0, retries.any_due());
                    #[cfg(test)]
                    tests::bridge_loop_pass(active.is_empty());
                    // Keep intake open for other chats even when a single destination
                    // has many queued references. Compact stale hints, not live work.
                    if queue.added_since_compaction >= BRIDGE_COMPACT_INTERVAL {
                        queue.compact(&app);
                    }
                    tokio::select! {
                        Some(((chat, outcomes, complete), started_at)) = active.next(), if !active.is_empty() => {
                            queue.finish(chat.clone());
                            let published = started_at != publication || publication_pending;
                            retries.record(&chat, outcomes, complete, published);
                        },
                        _ = extension_tick.tick(), if !retries.0.is_empty() => {
                            retries.0.retain(|chat, _| open_session(&app, chat).is_some_and(|session| {
                                // A busy chat can stay enrolled until the next tick.
                                session.try_lock().map_or(true, |live| !live.closed)
                            }));
                            let extension = app.gcx.ext_cache_generation.load(
                                std::sync::atomic::Ordering::Acquire,
                            );
                            publication_pending |= extension != extension_revision;
                            extension_revision = extension;
                        },
                        _ = retry_tick.tick(), if publication_pending || retries.any_due() => {
                            let published = std::mem::take(&mut publication_pending);
                            if published { publication = publication.wrapping_add(1); }
                            retries.0.retain(|chat, _| open_session(&app, chat).is_some());
                            for (chat, work) in retries.fire(published) {
                                queue.push(&chat, work);
                            }
                        },
                        changed = catalog_changes.changed() => {
                            if changed.is_err() { break; }
                            publication_pending = true;
                        },
                        changed = workspace_changes.changed() => {
                            if changed.is_err() { break; }
                            publication_pending = true;
                        },
                        changed = worktree_changes.changed() => {
                            if changed.is_err() { break; }
                            publication_pending = true;
                        },
                        changed = provider_changes.changed(), if provider_open => {
                            provider_open = changed;
                            publication_pending = true;
                        },
                        event = events.recv() => match event {
                            Ok(event) => queue.extend(jobs.background_terminal_ref(&event.binding.chat_id, &event.job_id)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                queue.extend(jobs.background_terminal_refs());
                            },
                            Err(_) => break,
                        },
                        destination = destinations.recv() => match destination {
                            Ok(chat) => {
                                retries.rearm(&chat);
                                queue.push(&chat, BridgeWork::Recover);
                                let terminals = jobs.background_terminal_refs_for_chat(&chat);
                                // Without a terminal pass, a complete pass forgets envelopes
                                // that left the chat (cancelled after eviction, for example).
                                if terminals.is_empty() && retries.0.contains_key(&chat) {
                                    queue.push(&chat, BridgeWork::Reconcile);
                                }
                                queue.extend(terminals);
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                for chat in app.chat.sessions.committed_session_candidates() {
                                    retries.rearm(&chat);
                                    queue.push(&chat, BridgeWork::Recover);
                                }
                                queue.extend(jobs.background_terminal_refs());
                            },
                            Err(_) => break,
                        },
                        _ = stop.changed() => break,
                        _ = app.gcx.shutdown.cancelled() => break,
                    }
                }
                while active.next().await.is_some() {}
            })
        });
}

/// Returns the chat, each touched envelope's outcome, and whether the outcomes cover
/// every pending reference of the chat.
async fn run_bridge_work(
    app: &AppState,
    chat: String,
    work: BridgeWork,
) -> (String, Vec<(String, Reconcile)>, bool) {
    // A delete ends the chat's jobs. What they still say would wake the chat, and so keep it.
    tokio::select! {
        _ = super::session_runtime::delete_is_over(&app.chat.sessions, &chat) => {},
        _ = app.gcx.shutdown.cancelled() => {},
    }
    let (outcomes, complete) = match &work {
        BridgeWork::Terminal {
            job_id,
            revision,
        } => {
            match app
                .runtime
                .tool_jobs
                .background_terminal_ref(&chat, job_id)
                .filter(|snapshot| snapshot.revision == *revision)
            {
                Some(snapshot) => deliver_terminal_reference(app, snapshot).await,
                None => (Vec::new(), false),
            }
        }
        BridgeWork::Recover => match open_session(app, &chat) {
            Some(session) => (land_stranded_deferred_jobs(app, &session).await, false),
            None => (Vec::new(), false),
        },
        BridgeWork::Reconcile => match open_session(app, &chat) {
            Some(session) => {
                let outcomes = land_deferred_jobs_matching(app, &session, |_| true).await;
                release_bridge_wake(app, &chat, &session, None).await;
                (outcomes, true)
            }
            None => (Vec::new(), false),
        },
        BridgeWork::Retry {
            delivery_id,
        } => {
            let mut outcomes = Vec::new();
            if let Some(session) = open_session(app, &chat) {
                outcomes = land_deferred_jobs_matching(app, &session, |pending| {
                    pending.id == *delivery_id
                })
                .await;
                release_bridge_wake(app, &chat, &session, None).await;
            }
            if outcomes.is_empty() {
                // The envelope already left the chat: forget its retry.
                outcomes.push((delivery_id.clone(), Reconcile::None));
            }
            (outcomes, false)
        }
    };
    (chat, outcomes, complete)
}

/// Returns the landing outcomes and whether a landing pass covered the whole chat.
async fn deliver_terminal_reference(
    app: &AppState,
    snapshot: crate::tool_jobs::TerminalRef,
) -> (Vec<(String, Reconcile)>, bool) {
    let binding = &snapshot.receipt.binding;
    let job_id = &snapshot.receipt.job_id;
    let id = format!("tool_job:{}:{}", job_id, snapshot.revision);
    let Some(session) = open_session(app, &binding.chat_id) else {
        return (Vec::new(), false);
    };
    #[cfg(test)]
    tests::before_bridge_owner_check();
    let dropped = lock_current_session(app, &binding.chat_id, &session)
        .await
        .is_some_and(|(_owner, session)| dropped_delivery(&session, &id));
    if dropped {
        let _ = app
            .runtime
            .tool_jobs
            .ack_delivered(&binding.chat_id, job_id, snapshot.revision)
            .await;
        // A cancelled or superseded envelope no longer retries.
        return (vec![(id, Reconcile::None)], false);
    }
    drop(session);
    let mut delivery = super::types::PendingDelivery::with_id(
        id.clone(),
        vec![],
        super::types::PushMode::Append,
        "tool_job.completed",
        true,
    );
    // Scope keys stay inside the in-memory runtime. This public
    // reference grants no authority and contains no native output.
    delivery.deferred_job = Some(refact_core::chat_types::DeferredJobRef {
        job_id: job_id.clone(),
        revision: snapshot.revision,
        chat_id: binding.chat_id.clone(),
        tool_call_id: binding.tool_call_id.clone(),
        tool_name: binding.tool_name.clone(),
        model: binding.model.clone(),
        turn_id: binding.turn_id.clone(),
    });
    delivery.after_tool_call_id = Some(binding.tool_call_id.clone());
    if let Err(error) =
        super::delivery::deliver_to_open_chat_with_receipt(app.clone(), &binding.chat_id, delivery)
            .await
    {
        tracing::debug!(%job_id, %error, "tool job reference remains retained");
        return (Vec::new(), false);
    }
    let Some(session) = open_session(app, &binding.chat_id) else {
        return (Vec::new(), false);
    };
    let outcomes = land_deferred_jobs_matching(app, &session, |_| true).await;
    if release_bridge_wake(app, &binding.chat_id, &session, Some(&id)).await
        && app
            .runtime
            .tool_jobs
            .background_terminal_ref(&binding.chat_id, job_id)
            .is_some()
    {
        let _ = app
            .runtime
            .tool_jobs
            .ack_delivered(&binding.chat_id, job_id, snapshot.revision)
            .await;
    }
    (outcomes, true)
}

async fn release_bridge_wake(
    app: &AppState,
    chat: &str,
    session: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    delivery_id: Option<&str>,
) -> bool {
    let Some((_owner, live)) = lock_current_session(app, chat, session).await else {
        return false;
    };
    let settled = delivery_id
        .is_some_and(|id| live.delivered_delivery_ids.contains(id) || dropped_delivery(&live, id));
    let wake = !live.closed
        && !live.delivery_wake_sources.is_empty()
        && matches!(
            live.runtime.state,
            super::types::SessionState::Idle
                | super::types::SessionState::Completed
                | super::types::SessionState::WaitingUserInput
        );
    let running = live.queue_processor_running.clone();
    let notify = live.queue_notify.clone();
    drop(live);
    drop(_owner);
    if wake && !running.swap(true, std::sync::atomic::Ordering::SeqCst) {
        tokio::spawn(super::queue::process_command_queue(
            app.clone(),
            session.clone(),
            running,
        ));
    } else if wake {
        notify.notify_one();
    }
    settled
}

/// The authority a result is audited for: the exact chat, the model and mode a reply
/// would be dispatched with, the inputs of its tool catalog and the active command's
/// allowance. Sampling, title and other presentation settings never change where a
/// result may land.
#[derive(PartialEq)]
struct DeliveryOwner {
    chat_id: String,
    thread_id: String,
    model: String,
    mode: String,
    worktree: Option<refact_core::worktree_meta::WorktreeMeta>,
    link_type: Option<String>,
    parent_id: Option<String>,
    task_meta: Option<refact_chat_api::TaskMeta>,
    work_project_root: Option<std::path::PathBuf>,
    allowed_tools: Vec<String>,
}

impl DeliveryOwner {
    fn capture(session: &super::types::ChatSession) -> Self {
        let thread = destination_thread(session);
        Self {
            chat_id: session.chat_id.clone(),
            thread_id: thread.id,
            model: thread.model,
            mode: thread.mode,
            worktree: thread.worktree,
            link_type: thread.link_type,
            parent_id: thread.parent_id,
            task_meta: thread.task_meta,
            work_project_root: session.work_project_root.clone(),
            allowed_tools: session.active_command.allowed_tools.clone(),
        }
    }

    fn matches(&self, session: &super::types::ChatSession) -> bool {
        *self == Self::capture(session)
    }

    fn allows(&self, tool: &str) -> bool {
        self.allowed_tools.is_empty() || self.allowed_tools.iter().any(|name| name == tool)
    }
}

async fn lock_current_session<'a>(
    app: &AppState,
    chat_id: &str,
    session_arc: &'a Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) -> Option<(
    super::session::SessionOwnerGuard,
    tokio::sync::MutexGuard<'a, super::types::ChatSession>,
)> {
    if !app.chat.sessions.is_committed_owner(chat_id, session_arc) {
        return None;
    }
    let session = session_arc.lock().await;
    // Callers hold this permit only for synchronous checks/updates after the
    // session lock. Replacement of this chat still serializes with the effect.
    let owner = app.chat.sessions.owner_guard(chat_id)?;
    owner.is_owner(session_arc).then_some((owner, session))
}

#[cfg(test)]
fn receipt_ownership(
    session: &super::types::ChatSession,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> Vec<(String, serde_json::Value)> {
    session
        .messages
        .iter()
        .filter_map(|message| {
            let meta = message.extra.get("tool_job")?;
            (message.role == "tool"
                && message.tool_call_id == reference.tool_call_id
                && meta["job_id"] == reference.job_id
                && meta["status"] == "accepted")
                .then(|| (message.message_id.clone(), meta.clone()))
        })
        .collect()
}

/// How the originating turn answers a result's call.
#[derive(Debug, PartialEq)]
enum CallAnswer {
    /// The job's accepted receipt.
    Receipt(Vec<(String, serde_json::Value)>),
    /// Another result already answered the call: an interruption closed it, or a durable
    /// run refused the merge of its receipt. The late result still lands, as an event,
    /// and wakes the chat as it does on main, including after the user's Stop.
    Closed(Vec<String>),
}

impl CallAnswer {
    /// Reads the answers in the originating turn's tool window only. `None` while the call
    /// has no answer yet, so an empty window never matches.
    fn current(
        session: &super::types::ChatSession,
        reference: &refact_core::chat_types::DeferredJobRef,
    ) -> Option<Self> {
        let turn = originating_turn(session, reference)?;
        let mut receipt = Vec::new();
        let mut closed = Vec::new();
        for message in &session.messages[turn + 1..] {
            match message.role.as_str() {
                "tool" | "diff" => {}
                "context_file" | "plain_text" | crate::chat::internal_roles::ERROR_ROLE => continue,
                "event"
                    if message
                        .extra
                        .get("event")
                        .and_then(|event| event.get("subkind"))
                        .and_then(serde_json::Value::as_str)
                        == Some("tick") =>
                {
                    continue
                }
                _ => break,
            }
            if message.tool_call_id != reference.tool_call_id {
                continue;
            }
            match message.extra.get("tool_job") {
                Some(meta) if meta["status"] == "accepted" => {
                    if message.role == "tool" && meta["job_id"] == reference.job_id {
                        receipt.push((message.message_id.clone(), meta.clone()));
                    }
                }
                _ => closed.push(message.message_id.clone()),
            }
        }
        if !receipt.is_empty() {
            Some(Self::Receipt(receipt))
        } else {
            (!closed.is_empty()).then_some(Self::Closed(closed))
        }
    }
}

/// The index of the assistant message the job was bound to (the job's turn), provided it
/// still carries the call. A replacement turn that reuses the provider's call id is another
/// message and never receives the old result. Legacy call-ID bindings can match only a
/// genuinely ID-less assistant, not a persisted replacement with the same provider call ID.
fn originating_turn(
    session: &super::types::ChatSession,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> Option<usize> {
    session.messages.iter().position(|message| {
        let same_turn = if message.message_id.is_empty() {
            reference.turn_id == reference.tool_call_id
        } else {
            message.message_id == reference.turn_id
        };
        message.role == "assistant"
            && same_turn
            && message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| calls.iter().any(|call| call.id == reference.tool_call_id))
    })
}

fn format_landing_messages(
    mut result: crate::tool_jobs::JobResult,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> Vec<ChatMessage> {
    if !result.context_files.is_empty() {
        let mut message = ChatMessage::default();
        message.role = "context_file".into();
        message.content = ChatContent::ContextFiles(result.context_files);
        result.messages.push(message);
    }
    for (index, message) in result.messages.iter_mut().enumerate() {
        let original_role = message.role.clone();
        let original_call = message.tool_call_id.clone();
        message.message_id = format!(
            "tool_job:{}:{}:{}",
            reference.job_id, reference.revision, index
        );
        message.extra.insert(
            "tool_job_result".into(),
            serde_json::json!({
                "job_id": reference.job_id, "revision": reference.revision,
                "tool_call_id": original_call, "original_role": original_role,
                "actor": "tool_completion", "tool_name": reference.tool_name,
            }),
        );
        if message.role == "tool" {
            message.role = "event".into();
            message.tool_call_id.clear();
            message.extra.insert(
                "event".into(),
                serde_json::json!({
                    "subkind":"system_notice", "source":"tool_job.completed",
                    "payload":{"actor":"tool_completion", "job_id":reference.job_id}
                }),
            );
        }
    }
    result.messages
}

/// Resolve source-free references only at an open boundary. The session/owner
/// guards fence lifecycle and thread changes; native output is never placed in
/// a pending envelope, even transiently. A concurrent second resolver loses the
/// pending-id comparison and therefore cannot append twice.
#[cfg(test)]
pub(crate) async fn land_deferred_jobs(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    land_deferred_jobs_matching(app, session_arc, |_| true).await;
}

async fn land_stranded_deferred_jobs(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) -> Vec<(String, Reconcile)> {
    land_deferred_jobs_matching(app, session_arc, |pending| {
        pending.deferred_job.as_ref().is_some_and(|reference| {
            !app.runtime
                .tool_jobs
                .knows(&reference.chat_id, &reference.job_id)
        })
    })
    .await
}

/// Lands every included pending reference and reports, per envelope, what can
/// still resolve a refusal.
async fn land_deferred_jobs_matching(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    include: impl Fn(&super::types::PendingDelivery) -> bool,
) -> Vec<(String, Reconcile)> {
    let envelopes = {
        let session = session_arc.lock().await;
        if session.closed {
            return Vec::new();
        }
        session
            .pending_deliveries
            .iter()
            .filter(|d| d.deferred_job.is_some() && include(d))
            .map(|d| {
                // An envelope whose turn left the history is voided even behind a boundary.
                let reachable = session.delivery_envelope_boundary_open(d)
                    || d.deferred_job
                        .as_ref()
                        .is_some_and(|reference| !originating_call_present(&session, reference));
                (d.clone(), reachable)
            })
            .collect::<Vec<_>>()
    };
    let mut outcomes = Vec::with_capacity(envelopes.len());
    for (pending, reachable) in envelopes {
        // A closed boundary reopens with a destination wake.
        let outcome = if reachable {
            land_deferred_job(app, session_arc, &pending).await
        } else {
            Reconcile::Publication
        };
        outcomes.push((pending.id, outcome));
    }
    outcomes
}

async fn land_deferred_job(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    pending: &super::types::PendingDelivery,
) -> Reconcile {
    land_deferred_job_into(app, session_arc, pending, None).await
}

/// Resolves the deferred tool-job envelopes of a chat for the runner that owns
/// it, at the runner's boundary. Each result is audited exactly as a landing
/// is, then removed from the chat's queue and acknowledged under the chat's
/// lock, and returned for the runner to append to the history it owns:
/// nothing is written to that history here, and nothing lands twice.
pub(crate) async fn land_deferred_jobs_for_runner(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    lease: &str,
) -> Vec<super::types::PendingDelivery> {
    let envelopes = {
        let session = session_arc.lock().await;
        if session.closed || !session.runner_owned_by(Some(lease)) {
            return Vec::new();
        }
        session
            .pending_deliveries
            .iter()
            .filter(|pending| pending.deferred_job.is_some())
            .filter(|pending| {
                session.delivery_envelope_boundary_open(pending)
                    || pending
                        .deferred_job
                        .as_ref()
                        .is_some_and(|reference| !originating_call_present(&session, reference))
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut landed = Vec::new();
    for pending in envelopes {
        land_deferred_job_into(app, session_arc, &pending, Some((lease, &mut landed))).await;
    }
    landed
}

/// Settles tool-job envelopes whose results a runner landed in its history,
/// once the snapshot holding that history is committed: each envelope leaves
/// the chat's queue as delivered, and its job is acknowledged. An envelope no
/// longer queued was settled already.
pub(crate) async fn settle_runner_landed_envelopes(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    envelopes: &[super::types::PendingDelivery],
) {
    let settled = {
        let mut session = session_arc.lock().await;
        let mut settled = Vec::new();
        for envelope in envelopes {
            let Some(reference) = envelope.deferred_job.as_ref() else {
                continue;
            };
            if !session
                .pending_deliveries
                .iter()
                .any(|pending| pending.id == envelope.id)
            {
                continue;
            }
            session
                .pending_deliveries
                .retain(|pending| pending.id != envelope.id);
            session.delivered_delivery_ids.insert(envelope.id.clone());
            app.runtime.tool_jobs.result_landed(
                &reference.chat_id,
                &reference.job_id,
                reference.revision,
            );
            settled.push(reference.clone());
        }
        if !settled.is_empty() {
            session.delivery_capacity.notify_waiters();
            session.emit_queue_update();
            session.mark_persisted_runtime_changed();
        }
        settled
    };
    for reference in settled {
        let _ = app
            .runtime
            .tool_jobs
            .ack_delivered(&reference.chat_id, &reference.job_id, reference.revision)
            .await;
    }
}

/// Lands one envelope: into the chat's history, or, with `runner`, into the
/// runner's list. A chat a runner owns is never landed into: its runner
/// resolves the envelope at its boundary.
async fn land_deferred_job_into(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    pending: &super::types::PendingDelivery,
    runner: Option<(&str, &mut Vec<super::types::PendingDelivery>)>,
) -> Reconcile {
    let (runner_lease, mut runner_landed) = match runner {
        Some((lease, landed)) => (Some(lease), Some(landed)),
        None => (None, None),
    };
    let runner_refusal = |session: &super::types::ChatSession| match runner_lease {
        // Retried until the runner has resolved it or let the chat go.
        None if session.has_runner_lease() => Some(Reconcile::Contended),
        Some(lease) if !session.runner_owned_by(Some(lease)) => Some(Reconcile::None),
        _ => None,
    };
    let Some(reference) = pending.deferred_job.as_ref() else {
        return Reconcile::None;
    };
    #[cfg(test)]
    tests::audit_log("attempt", &reference.job_id);
    // Resolve identity before taking synchronous config/session fences.
    let agent_id = app
        .agents
        .find_agent_id_by_child_chat_id(&reference.chat_id)
        .await;
    let (thread, owner, answer) = {
        let Some((session_owner, mut session)) =
            lock_current_session(app, &reference.chat_id, session_arc).await
        else {
            return Reconcile::None;
        };
        if session.closed
            || session.chat_id != reference.chat_id
            || !session.pending_deliveries.iter().any(|d| d == pending)
        {
            return Reconcile::None;
        }
        if let Some(outcome) = runner_refusal(&*session) {
            return outcome;
        }
        // A result a runner already landed in this history (it let the chat go
        // before settling the envelope) is settled once a committed snapshot holds
        // it, never landed twice.
        if runner_lease.is_none()
            && session.messages.iter().any(|message| {
                refact_core::chat_types::delivery_id_of_message(message)
                    == Some(pending.id.as_str())
            })
        {
            drop(session);
            drop(session_owner);
            #[cfg(any(test, feature = "test-support"))]
            crate::chat::test_gates::pass("landed_settlement", &reference.chat_id).await;
            // Proof is the committed history, not its version: a newer snapshot
            // without the result (an edit took it out first) leaves it to land again.
            return match crate::chat::trajectories::committed_deliveries(
                app,
                session_arc,
                std::slice::from_ref(&pending.id),
            )
            .await
            {
                Ok(durable) if durable.contains(&pending.id) => {
                    settle_runner_landed_envelopes(app, session_arc, std::slice::from_ref(pending))
                        .await;
                    Reconcile::None
                }
                Ok(_) | Err(_) => Reconcile::Timed,
            };
        }
        // A result whose turn left the history never lands, wherever the boundary is.
        if !originating_call_present(&session, reference) {
            let source_root = void_envelope(&mut session, pending);
            drop(session);
            drop(session_owner);
            settle_void_envelope(app, session_arc, source_root, pending).await;
            return Reconcile::None;
        }
        if !session.delivery_envelope_boundary_open(pending) {
            return Reconcile::Publication;
        }
        // A call without any answer yet waits for its receipt or for the turn to close it.
        let Some(answer) = CallAnswer::current(&session, reference) else {
            return Reconcile::Publication;
        };
        (
            destination_thread(&session),
            DeliveryOwner::capture(&session),
            answer,
        )
    };
    if !owner.allows(&reference.tool_name) {
        // The active command withholds this tool; its end or a publication re-audits.
        return Reconcile::Publication;
    }
    #[cfg(test)]
    if let Some(outcome) = tests::forced_refusal(&reference.job_id) {
        return outcome;
    }
    let (stamp, effective_root) = match capture_current_clearance(app).await {
        Ok(clearance) => clearance,
        // A busy registry publication; any other failure needs a privacy publication.
        Err(error) if error == refact_privacy::gate::PRIVACY_CONTEXT_CHANGED => {
            return Reconcile::Contended;
        }
        Err(_) => return Reconcile::Publication,
    };
    // A stale publication is Changed: the next publication or the timed retry resolves it.
    let destination = match ResultDestination::resolve(app, &thread.model, &stamp, effective_root) {
        Ok(destination) => destination,
        Err(InspectionError::Changed(_)) => return Reconcile::Timed,
        // A later caps or provider publication can restore the destination.
        Err(InspectionError::Denied(_)) => return Reconcile::Publication,
    };
    let model = destination.model.clone();
    let snapshot = app
        .runtime
        .tool_jobs
        .get(&reference.chat_id, &reference.job_id);
    let (released, stranded, binding, result, terminal_status) = match snapshot {
        Some(snapshot) => {
            let binding = snapshot.receipt.binding;
            if snapshot.receipt.job_id != reference.job_id
                || snapshot.revision != reference.revision
                || binding.chat_id != reference.chat_id
                || binding.tool_call_id != reference.tool_call_id
                || binding.tool_name != reference.tool_name
                || binding.model != reference.model
                || binding.turn_id != reference.turn_id
                || !snapshot.status.is_terminal()
            {
                return Reconcile::None;
            }
            let released = snapshot.result.is_none() && snapshot.result_released;
            let Some(result) = snapshot
                .result
                .or_else(|| released.then(|| not_kept_notice(reference, RELEASED_REASON)))
            else {
                return Reconcile::None;
            };
            (
                released,
                false,
                Some(binding),
                result,
                Some(snapshot.status),
            )
        }
        None => {
            if settled_job_ids(&*session_arc.lock().await, false).contains(&reference.job_id) {
                retire_reported_envelopes(app, session_arc).await;
                return Reconcile::None;
            }
            tracing::warn!(delivery_id = %pending.id, "tool job record no longer kept; landing a not-kept notice");
            (
                true,
                true,
                None,
                not_kept_notice(reference, STRANDED_REASON),
                None,
            )
        }
    };
    let (catalog, descriptor) = CatalogRevision::audit(
        app,
        session_arc,
        &thread,
        &destination.model.id,
        &reference.tool_name,
        binding.as_ref(),
    )
    .await;
    let (proxy, undispatched_notice) = if reference.tool_name == "mcp_call" && !released {
        match app.runtime.tool_jobs.mcp_dispatch(
            &reference.chat_id,
            &reference.job_id,
            reference.revision,
        ) {
            Some(crate::tool_jobs::McpJobDispatch::Dispatched(Some(target))) => {
                let current = current_mcp_target(app, &target).await;
                (Some((target, current)), false)
            }
            Some(crate::tool_jobs::McpJobDispatch::NotDispatched)
                if terminal_status.is_some_and(|status| status != JobStatus::Succeeded) =>
            {
                (None, true)
            }
            _ => return Reconcile::Publication,
        }
    } else {
        (None, false)
    };
    let gcx = app.gcx.clone();
    let runtime_binding = binding.clone();
    let reference_for_audit = reference.clone();
    let status_for_audit = terminal_status;
    #[cfg(test)]
    let before_audit = tests::before_final_audit();
    let Ok(audit) = tokio::task::spawn_blocking(move || {
        if let Some(binding) = runtime_binding {
            // A later workspace or worktree publication can reattach the scope.
            check_execution_scope(&thread, &binding, stamp.workspaces())
                .map_err(|_| Reconcile::Publication)?;
        }
        #[cfg(test)]
        if let Some(before_audit) = before_audit {
            before_audit();
        }
        let result = if released {
            result
        } else {
            match audit_native_result(&gcx, &result, &model) {
                Ok(()) => result,
                Err(error @ (PathCheckError::Denied(_) | PathCheckError::Refused(_))) => {
                    privacy_refusal_notice(&reference_for_audit, &error)
                }
                Err(PathCheckError::Unavailable(_)) => return Err(clearance_refusal(&stamp, &gcx)),
            }
        };
        // A result without output still answers its call.
        let result = if result.messages.is_empty() && result.context_files.is_empty() {
            no_output_notice(&reference_for_audit, status_for_audit)
        } else {
            result
        };
        let messages = format_landing_messages(result, &reference_for_audit);
        if stamp.finish_audit(&gcx).is_err() {
            return Err(clearance_refusal(&stamp, &gcx));
        }
        Ok((messages, stamp))
    })
    .await
    else {
        // The audit worker panicked or was cancelled at shutdown: audit again later.
        return Reconcile::Timed;
    };
    let (messages, stamp) = match audit {
        Ok(checked) => checked,
        Err(outcome) => return outcome,
    };
    if app
        .agents
        .find_agent_id_by_child_chat_id(&reference.chat_id)
        .await
        != agent_id
    {
        return Reconcile::None;
    }
    let Some((session_owner, mut session)) =
        lock_current_session(app, &reference.chat_id, session_arc).await
    else {
        return Reconcile::None;
    };
    if session.closed || !session.pending_deliveries.iter().any(|d| d == pending) {
        return Reconcile::None;
    }
    // The chat may have been claimed, or let go, since the audit began.
    if let Some(outcome) = runner_refusal(&*session) {
        return outcome;
    }
    if !originating_call_present(&session, reference) {
        let source_root = void_envelope(&mut session, pending);
        drop(session);
        drop(session_owner);
        settle_void_envelope(app, session_arc, source_root, pending).await;
        return Reconcile::None;
    }
    if !session.delivery_envelope_boundary_open(pending) {
        return Reconcile::Publication;
    }
    if !owner.matches(&session)
        || CallAnswer::current(&session, reference).as_ref() != Some(&answer)
    {
        // This audit is stale; audit again for the chat's current destination.
        return Reconcile::Timed;
    }
    #[cfg(test)]
    tests::landing_hook("before_guard", &session);
    #[cfg(test)]
    tests::audit_log("before_guard", &reference.job_id);
    let mut outcome = Reconcile::None;
    // Preserve the existing Session -> configs lock order (custody rebind
    // and session_runtime). No await or session acquisition in this callback.
    let apply_audit = |config: Option<&crate::subchat::SubchatConfig>| {
        if agent_id.is_some() && !config_allows(config, &reference.tool_name) {
            return false;
        }
        let _customization = match app.gcx.project_registry_cache.try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                outcome = Reconcile::Contended;
                return false;
            }
            Err(std::sync::TryLockError::Poisoned(_)) => {
                outcome = Reconcile::Publication;
                return false;
            }
        };
        if !catalog.matches_for_landing(app, &session) {
            outcome = Reconcile::Timed;
            return false;
        }
        let Some(_publication) = catalog.pin_publication(app) else {
            outcome = Reconcile::Timed;
            return false;
        };
        let _destination = match destination.try_pin(app) {
            Ok(guard) => guard,
            // A caps writer holding its fence is contention, not a change.
            Err(InspectionError::Changed(_)) if app.gcx.chat_caps_publication_busy() => {
                outcome = Reconcile::Contended;
                return false;
            }
            Err(InspectionError::Changed(_)) => {
                outcome = Reconcile::Timed;
                return false;
            }
            // A later provider publication can restore its authority.
            Err(InspectionError::Denied(_)) => {
                outcome = Reconcile::Publication;
                return false;
            }
        };
        let Some(_privacy) = stamp.try_commit_scope(&app.gcx) else {
            outcome = clearance_refusal(&stamp, &app.gcx);
            return false;
        };
        if !undispatched_notice {
            let Some(descriptor) = descriptor.as_ref() else {
                outcome = Reconcile::Publication;
                return false;
            };
            if !result_tool_allowed(&stamp, &destination.model.id, descriptor)
                || proxy.as_ref().is_some_and(|(target, current)| {
                    !current
                        || !mcp_target_allowed(
                            &stamp,
                            &destination.model.id,
                            &owner,
                            config,
                            target,
                        )
                })
            {
                outcome = Reconcile::Publication;
                return false;
            }
        }
        let jobs = &app.runtime.tool_jobs;
        let current = match binding.as_ref() {
            Some(binding) => {
                jobs.background_terminal_refs().iter().any(|current| {
                    current.receipt.job_id == reference.job_id
                        && current.revision == reference.revision
                        && &current.receipt.binding == binding
                }) && jobs
                    .list(Some(&reference.chat_id))
                    .iter()
                    .any(|(current, available)| {
                        current.receipt.job_id == reference.job_id
                            && current.revision == reference.revision
                            && &current.receipt.binding == binding
                            && *available != released
                            && current.result_released == released
                    })
            }
            None => !jobs.knows(&reference.chat_id, &reference.job_id),
        };
        if !current {
            // The record changed or was evicted after the snapshot: a settlement pass lands
            // what the runtime now holds, the source-free not-kept notice once it is gone.
            outcome = Reconcile::Settle;
            return false;
        }
        #[cfg(test)]
        tests::landing_hook("compared", &session);
        let mut landed = pending.clone();
        landed.deferred_job = None;
        landed.messages = messages;
        if stranded && settled_job_ids(&session, false).contains(&reference.job_id) {
            landed.messages.clear();
        }
        crate::file_activity::publish_visible_reads(&mut landed.messages);
        if released {
            landed.wake = false;
        }
        match runner_landed.as_mut() {
            // The runner appends it to the history it owns. The envelope stays,
            // and the job keeps its result, until the runner's snapshot holding
            // it is committed (`settle_runner_landed_envelopes`).
            Some(landed_for_runner) => landed_for_runner.push(landed),
            None => {
                session.pending_deliveries.retain(|d| d.id != pending.id);
                session.delivery_capacity.notify_waiters();
                session.append_delivery(&landed);
            }
        }
        #[cfg(test)]
        tests::landing_hook("appended", &session);
        true
    };
    let commit = || match agent_id.as_deref() {
        Some(id) => app.agent_executions.with_config_read_scope(id, apply_audit),
        None => apply_audit(None),
    };
    #[cfg(test)]
    let appended = tests::with_held_fence(app, commit);
    #[cfg(not(test))]
    let appended = commit();
    if !appended {
        return outcome;
    }
    if runner_lease.is_some() {
        // Handed to the runner: nothing is settled or acknowledged before its commit.
        return Reconcile::None;
    }
    app.runtime
        .tool_jobs
        .result_landed(&reference.chat_id, &reference.job_id, reference.revision);
    session.emit_queue_update();
    session.mark_persisted_runtime_changed();
    let source_root = crate::coordination::scope::session_source_root(&session);
    let notify = session.queue_notify.clone();
    drop(session);
    drop(session_owner);
    super::delivery::persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        vec![(pending.id.clone(), super::types::DeliveryStatus::Delivered)],
        vec![],
    );
    if pending.wake && !released && runner_lease.is_none() {
        notify.notify_one();
    }
    #[cfg(test)]
    if tests::lose_landing_ack() {
        return Reconcile::None;
    }
    let _ = app
        .runtime
        .tool_jobs
        .ack_delivered(&reference.chat_id, &reference.job_id, reference.revision)
        .await;
    Reconcile::None
}

/// Contention on a clearance fence is transient; anything else is a change.
fn clearance_refusal(
    stamp: &ClearanceStamp,
    gcx: &crate::global_context::GlobalContext,
) -> Reconcile {
    if stamp.scope_busy(gcx) {
        Reconcile::Contended
    } else {
        Reconcile::Timed
    }
}

/// A result belongs to the tool call of the exact turn it answers.
fn originating_call_present(
    session: &super::types::ChatSession,
    reference: &refact_core::chat_types::DeferredJobRef,
) -> bool {
    originating_turn(session, reference).is_some()
}

/// Settles an envelope whose originating call left the history; it never lands. Accepted:
/// after a regenerate this is silent, as the call it answered is gone from the history too.
fn void_envelope(
    session: &mut super::types::ChatSession,
    pending: &super::types::PendingDelivery,
) -> Option<std::path::PathBuf> {
    session.pending_deliveries.retain(|d| d.id != pending.id);
    session.delivery_capacity.notify_waiters();
    session.record_dropped_delivery(pending.id.clone(), super::types::DeliveryStatus::Superseded);
    session.emit_queue_update();
    session.mark_persisted_runtime_changed();
    crate::coordination::scope::session_source_root(session)
}

async fn settle_void_envelope(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
    source_root: Option<std::path::PathBuf>,
    pending: &super::types::PendingDelivery,
) {
    super::delivery::persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        vec![(pending.id.clone(), super::types::DeliveryStatus::Superseded)],
        vec![],
    );
    if let Some(reference) = pending.deferred_job.as_ref() {
        let _ = app
            .runtime
            .tool_jobs
            .ack_delivered(&reference.chat_id, &reference.job_id, reference.revision)
            .await;
    }
}

fn no_output_notice(
    reference: &refact_core::chat_types::DeferredJobRef,
    status: Option<JobStatus>,
) -> crate::tool_jobs::JobResult {
    let text = if matches!(status, Some(JobStatus::Unknown | JobStatus::Cancelled)) {
        format!(
            "Background tool `{}` ended without output; its effects may be unknown. Do not repeat the call blindly.",
            reference.tool_name
        )
    } else {
        format!(
            "Background tool `{}` finished without output.",
            reference.tool_name
        )
    };
    let mut message = ChatMessage::new("tool".into(), text);
    message.tool_call_id = reference.tool_call_id.clone();
    crate::tool_jobs::JobResult {
        had_corrections: false,
        messages: vec![message],
        context_files: vec![],
    }
}

/// Why a result was settled without its payload, without naming the withheld path.
fn privacy_refusal_cause(error: &PathCheckError) -> &'static str {
    use crate::privacy::filename_filter::{UNREADABLE_RULES_REFUSAL, UNVERIFIED_CHECKOUT_REFUSAL};
    match error {
        PathCheckError::Refused(message) if message.starts_with(UNREADABLE_RULES_REFUSAL) => {
            "a filename in it belongs to a project whose privacy rules could not be read"
        }
        PathCheckError::Refused(message) if message.starts_with(UNVERIFIED_CHECKOUT_REFUSAL) => {
            "a filename in it is in a worktree checkout that is not verified"
        }
        PathCheckError::Refused(_) => "a filename in it is withheld by the privacy settings",
        _ => "an explicit filename is blocked by filename privacy rules",
    }
}

fn privacy_refusal_notice(
    reference: &refact_core::chat_types::DeferredJobRef,
    error: &PathCheckError,
) -> crate::tool_jobs::JobResult {
    let mut message = ChatMessage::new(
        "tool".into(),
        format!(
            "Background tool `{}` finished, but its result was not delivered because {}. The \
             call was not retried.",
            reference.tool_name,
            privacy_refusal_cause(error),
        ),
    );
    message.tool_call_id = reference.tool_call_id.clone();
    crate::tool_jobs::JobResult {
        had_corrections: false,
        messages: vec![message],
        context_files: vec![],
    }
}

const RELEASED_REASON: &str = "it was released to bound engine memory before it could be delivered";
const STRANDED_REASON: &str = "the engine no longer holds its record";

/// The one notice for "no result will come for this call; it was not retried".
fn not_kept_notice(
    reference: &refact_core::chat_types::DeferredJobRef,
    reason: &str,
) -> crate::tool_jobs::JobResult {
    let mut message = ChatMessage::new(
        "event".into(),
        format!(
            "Background tool `{}` (call `{}`) finished, but its result was not kept: {reason}. The call was not retried.",
            reference.tool_name, reference.tool_call_id
        ),
    );
    message.extra.insert(
        "event".into(),
        serde_json::json!({
            "subkind": "system_notice",
            "source": "tool_job.completed",
            "payload": {
                "actor": "tool_completion",
                "job_id": reference.job_id,
                "result_released": true,
                "tool_call_id": reference.tool_call_id,
            },
        }),
    );
    crate::tool_jobs::JobResult {
        had_corrections: false,
        messages: vec![message],
        context_files: vec![],
    }
}

pub(crate) const ORPHAN_NOTICE_SOURCE: &str = "tool_job.orphaned";
const ORPHAN_NOTICE_MAX_CALLS: usize = 20;
const ORPHAN_NOTICE_MAX_FIELD: usize = 80;

struct OrphanReceipt {
    job_id: String,
    tool_name: String,
    tool_call_id: String,
}

fn bounded(text: &str) -> String {
    if text.chars().count() <= ORPHAN_NOTICE_MAX_FIELD {
        return text.to_string();
    }
    let mut cut = text
        .chars()
        .take(ORPHAN_NOTICE_MAX_FIELD)
        .collect::<String>();
    cut.push('…');
    cut
}

fn orphan_receipts(app: &AppState, session: &super::types::ChatSession) -> Vec<OrphanReceipt> {
    let settled = settled_job_ids(session, true);
    let mut orphans = Vec::new();
    let mut reported = std::collections::HashSet::new();
    for message in &session.messages {
        let Some(meta) = message.extra.get("tool_job") else {
            continue;
        };
        let (Some(job_id), Some(tool_call_id), Some(tool_name)) = (
            meta["job_id"].as_str(),
            meta["tool_call_id"].as_str(),
            meta["tool_name"].as_str(),
        ) else {
            continue;
        };
        if message.role != "tool"
            || meta["status"] != "accepted"
            || message.tool_call_id != tool_call_id
            || settled.contains(job_id)
            || reported.contains(job_id)
            || app.runtime.tool_jobs.knows(&session.chat_id, job_id)
        {
            continue;
        }
        reported.insert(job_id);
        orphans.push(OrphanReceipt {
            job_id: job_id.to_string(),
            tool_name: tool_name.to_string(),
            tool_call_id: tool_call_id.to_string(),
        });
    }
    orphans
}

/// Jobs the chat already has a result, a not-kept notice or an orphan report for.
fn settled_job_ids(
    session: &super::types::ChatSession,
    include_queued: bool,
) -> std::collections::HashSet<String> {
    let mut settled = std::collections::HashSet::new();
    let pending = session
        .pending_deliveries
        .iter()
        .filter(|_| include_queued)
        .flat_map(|delivery| delivery.messages.iter());
    for message in session.messages.iter().chain(pending) {
        if let Some(job_id) = message
            .extra
            .get("tool_job_result")
            .and_then(|value| value["job_id"].as_str())
        {
            settled.insert(job_id.to_string());
        }
        if message
            .extra
            .get("event")
            .is_some_and(|event| event["source"] == ORPHAN_NOTICE_SOURCE)
        {
            for job_id in message.extra["event"]["payload"]["job_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
            {
                settled.insert(job_id.to_string());
            }
        }
    }
    settled
}

fn orphan_notice(orphans: &[OrphanReceipt]) -> ChatMessage {
    let mut calls = orphans
        .iter()
        .take(ORPHAN_NOTICE_MAX_CALLS)
        .map(|orphan| {
            format!(
                "`{}` (call `{}`)",
                bounded(&orphan.tool_name),
                bounded(&orphan.tool_call_id)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if orphans.len() > ORPHAN_NOTICE_MAX_CALLS {
        calls.push_str(&format!(
            " and {} more",
            orphans.len() - ORPHAN_NOTICE_MAX_CALLS
        ));
    }
    let mut message = ChatMessage::new(
        "event".into(),
        format!(
            "These background tool calls have no result: the engine restarted or the result was not kept. They were not retried: {calls}."
        ),
    );
    message.extra.insert(
        "event".into(),
        serde_json::json!({
            "subkind": "system_notice",
            "source": ORPHAN_NOTICE_SOURCE,
            "payload": {
                "actor": "tool_completion",
                "job_ids": orphans.iter().map(|orphan| orphan.job_id.as_str()).collect::<Vec<_>>(),
            },
        }),
    );
    message
}

/// Returns whether every orphaned job found was reported (none found counts).
pub(crate) async fn report_orphan_receipts(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) -> bool {
    let (chat_id, orphans) = {
        let session = session_arc.lock().await;
        if session.closed {
            return true;
        }
        (session.chat_id.clone(), orphan_receipts(app, &session))
    };
    let reported = orphans.is_empty() || deliver_orphan_notice(app, &chat_id, &orphans).await;
    retire_reported_envelopes(app, session_arc).await;
    reported
}

/// Envelopes whose job the runtime does not know can land nothing new once the
/// chat holds a landed orphan report or not-kept notice for that job.
async fn retire_reported_envelopes(
    app: &AppState,
    session_arc: &Arc<tokio::sync::Mutex<super::types::ChatSession>>,
) {
    let (retired, source_root) = {
        let mut session = session_arc.lock().await;
        if session.closed {
            return;
        }
        let settled = settled_job_ids(&session, false);
        let stale = session
            .pending_deliveries
            .iter()
            .filter_map(|delivery| {
                let reference = delivery.deferred_job.as_ref()?;
                (settled.contains(&reference.job_id)
                    && !app
                        .runtime
                        .tool_jobs
                        .knows(&reference.chat_id, &reference.job_id))
                .then(|| delivery.id.clone())
            })
            .collect::<Vec<_>>();
        let retired = stale
            .into_iter()
            .filter(|id| session.update_pending_delivery(id, None, true).is_ok())
            .map(|id| (id, super::types::DeliveryStatus::Failed))
            .collect::<Vec<_>>();
        (
            retired,
            crate::coordination::scope::session_source_root(&session),
        )
    };
    if retired.is_empty() {
        return;
    }
    super::delivery::persist_delivery_observation(
        app.clone(),
        session_arc.clone(),
        source_root,
        retired,
        vec![],
    );
}

async fn deliver_orphan_notice(app: &AppState, chat_id: &str, orphans: &[OrphanReceipt]) -> bool {
    let mut ids = orphans
        .iter()
        .map(|orphan| orphan.job_id.as_str())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    let digest = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(ids.join("\n").as_bytes()))
    };
    let delivery = super::types::PendingDelivery::with_id(
        format!("{ORPHAN_NOTICE_SOURCE}:{digest}"),
        vec![orphan_notice(orphans)],
        super::types::PushMode::Append,
        ORPHAN_NOTICE_SOURCE,
        false,
    );
    match super::delivery::deliver_to_open_chat_with_receipt(app.clone(), chat_id, delivery).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%chat_id, %error, "orphaned tool job notice not delivered");
            false
        }
    }
}

pub(crate) fn receipt_message(receipt: &JobReceipt) -> ChatMessage {
    let mut message = ChatMessage::new("tool".into(), format!("Accepted background tool job {}; execution is not complete. The result will arrive automatically in this chat and start your next turn, so do not poll for it and do not replay the invocation.", receipt.job_id));
    message.tool_call_id = receipt.binding.tool_call_id.clone();
    message.extra.insert(
        "tool_job".into(),
        metadata(receipt, JobStatus::Accepted, 1, false),
    );
    // None is deliberate: admission is not execution success.
    message.tool_failed = None;
    message
}
