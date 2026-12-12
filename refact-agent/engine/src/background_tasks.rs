use std::iter::IntoIterator;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use std::vec;
use tokio::task::JoinHandle;

const ABORT_TIMEOUT: Duration = Duration::from_secs(10);
const CACHE_MAINTENANCE_START_DELAY: Duration = Duration::from_secs(2 * 60);
const CACHE_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

use crate::global_context::GlobalContext;
use crate::knowledge_index::{build_knowledge_index, knowledge_index_watcher_background_task};

pub async fn wait_for_shutdown(gcx: Arc<GlobalContext>) {
    gcx.shutdown.cancelled().await;
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn shutdown_wait_observes_notification_and_late_subscription_without_advancing_clock() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let started = tokio::time::Instant::now();
    let wait = wait_for_shutdown(gcx.clone());
    tokio::pin!(wait);
    assert!(futures::poll!(&mut wait).is_pending());
    gcx.request_shutdown();
    wait.await;
    wait_for_shutdown(gcx.clone()).await;
    assert!(gcx.shutdown_flag.load(Ordering::SeqCst));
    assert_eq!(tokio::time::Instant::now(), started);
}

// Core's tests never install review, apps and the scheduler, so the full soak must refuse instead
// of running, and reporting, an engine without its scheduler.
#[cfg(test)]
#[tokio::test]
async fn full_soak_background_tasks_refuse_without_the_scheduler() {
    let gcx = crate::global_context::tests::make_test_gcx().await;
    let error = start_full_soak_background_tasks(gcx)
        .await
        .err()
        .expect("the full soak needs the session scheduler");
    assert!(error.contains("refact_features::install()"), "{error}");
}

async fn cache_maintenance_background_task(
    gcx: Arc<GlobalContext>,
    app: crate::app_state::AppState,
) {
    let mut delay = CACHE_MAINTENANCE_START_DELAY;
    loop {
        if gcx.shutdown_flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = wait_for_shutdown(gcx.clone()) => return,
        }
        if gcx.shutdown_flag.load(Ordering::SeqCst) {
            return;
        }
        let spill_dir = gcx.cache_dir.join("exec");
        if let Err(error) = refact_exec::spill::sweep_spill_dir(&spill_dir).await {
            tracing::warn!("exec spill maintenance failed: {error}");
        }
        if let Err(error) = crate::cache_maintenance::sweep_logs_dir(&gcx.cache_dir).await {
            tracing::warn!("log cache maintenance failed: {error}");
        }
        let removed = crate::wiring::integrations::sweep_registered_browser_profiles(&app).await;
        if removed > 0 {
            tracing::info!("removed {removed} stale browser profiles");
        }
        let trajectory_dirs = crate::chat::trajectories::list_trajectory_dirs(&gcx).await;
        let removed = crate::chat::trajectory_index::sweep_trajectory_index_tmp_files_in_roots(
            &trajectory_dirs,
            crate::chat::trajectory_index::TRAJECTORY_INDEX_TMP_SWEEP_MAX_AGE,
        )
        .await;
        if removed > 0 {
            tracing::info!("removed {removed} orphaned trajectory index tmp files");
        }
        delay = CACHE_MAINTENANCE_INTERVAL;
    }
}

pub struct BackgroundTasksHolder {
    gcx: Option<Arc<GlobalContext>>,
    tasks: Vec<JoinHandle<()>>,
    presence: Option<crate::coordination::presence::PresenceService>,
    reconciliation: Option<crate::coordination::reconcile::ReconciliationService>,
}

impl Default for BackgroundTasksHolder {
    fn default() -> Self {
        BackgroundTasksHolder::new(vec![])
    }
}

impl BackgroundTasksHolder {
    pub fn new(tasks: Vec<JoinHandle<()>>) -> Self {
        BackgroundTasksHolder {
            gcx: None,
            tasks,
            presence: None,
            reconciliation: None,
        }
    }

    pub fn with_gcx(gcx: Arc<GlobalContext>, tasks: Vec<JoinHandle<()>>) -> Self {
        BackgroundTasksHolder {
            gcx: Some(gcx),
            tasks,
            presence: None,
            reconciliation: None,
        }
    }

    fn set_presence(&mut self, presence: crate::coordination::presence::PresenceService) {
        self.presence = Some(presence);
    }

    fn set_reconciliation(
        &mut self,
        reconciliation: crate::coordination::reconcile::ReconciliationService,
    ) {
        self.reconciliation = Some(reconciliation);
    }

    pub fn push_back(&mut self, task: JoinHandle<()>) {
        self.tasks.push(task);
    }

    pub fn extend<T>(&mut self, tasks: T)
    where
        T: IntoIterator<Item = JoinHandle<()>>,
    {
        self.tasks.extend(tasks);
    }

    pub async fn abort(&mut self) {
        // Closing spawn-owner admission is a SHUTDOWN action, not an "abort this
        // holder" action: `abort` is also how a holder is recycled while the
        // process keeps running. Only latch the
        // process-global gate when this engine is genuinely shutting down.
        let close_admission = self
            .gcx
            .as_ref()
            .is_some_and(|gcx| gcx.shutdown_flag.load(std::sync::atomic::Ordering::Relaxed));
        crate::agents::spawn_owners::drain_spawn_owners(close_admission).await;
        if let Some(presence) = self.presence.take() {
            if let Err(error) = presence.shutdown().await {
                tracing::warn!("engine presence shutdown failed: {error}");
            }
        }
        if let Some(reconciliation) = self.reconciliation.take() {
            reconciliation.shutdown().await;
        }
        if let Some(gcx) = &self.gcx {
            crate::wiring::integrations::drain_operator_cleanup(gcx).await;
        }
        for task in self.tasks.iter_mut() {
            task.abort();
        }
        let join_all = futures::future::join_all(self.tasks.drain(..));
        if tokio::time::timeout(ABORT_TIMEOUT, join_all).await.is_err() {
            tracing::warn!(
                "background_tasks: some tasks did not finish within {:?} after abort, continuing shutdown",
                ABORT_TIMEOUT
            );
        }
        // Runner cancellation may enqueue owned source-demand cleanup. Join it only
        // after producers have unwound, so shutdown cannot miss a late finalizer.
        if close_admission {
            if let Some(gcx) = &self.gcx {
                if tokio::time::timeout(
                    Duration::from_secs(5),
                    gcx.python_tool.registry.shutdown_all(),
                )
                .await
                .is_err()
                {
                    tracing::warn!("python worker shutdown exceeded five seconds");
                }
                crate::wiring::features::shutdown_apps(gcx.clone()).await;
            }
        }
        // Aborting callers may have queued rollback finalizers after the first
        // drain; creation admission is already closed when shutting down.
        crate::agents::spawn_owners::drain_spawn_owners(close_admission).await;
        if let Some(gcx) = &self.gcx {
            crate::wiring::integrations::drain_operator_cleanup(gcx).await;
        }
    }
}

/// The full-soak benchmark's background tasks, and whether the session scheduler runner (which
/// lives in refact-features) is among them.
pub struct FullSoakBackgroundTasks {
    pub tasks: BackgroundTasksHolder,
    pub scheduler_started: bool,
}

/// Starts what a full engine runs in the background, for the full-soak benchmark. It refuses to
/// start without review, apps and the scheduler installed: a soak without them would measure,
/// and report on, a different engine.
pub async fn start_full_soak_background_tasks(
    gcx: Arc<GlobalContext>,
) -> Result<FullSoakBackgroundTasks, String> {
    crate::wiring::features::require_installed()?;
    let app_state = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let presence_app = app_state.clone();
    let goal_monitor_app = app_state.clone();
    let background_agent_monitor_app = app_state.clone();
    let cache_maintenance_app = app_state.clone();
    let outbox_app = app_state.clone();
    let outbox_shutdown = gcx.shutdown_flag.clone();
    let attention_app = app_state.clone();
    let attention_shutdown = gcx.shutdown_flag.clone();
    let provenance_app = app_state.clone();
    let provenance_shutdown = gcx.shutdown_flag.clone();
    let background_agent_monitor_shutdown = gcx.shutdown_flag.clone();
    let trajectory_index_coordinator = gcx.trajectory_index_coordinator.clone();
    let trajectory_index_shutdown = gcx.shutdown_flag.clone();
    let mut bg = BackgroundTasksHolder::with_gcx(
        gcx.clone(),
        vec![
            tokio::spawn(crate::client_state::refresh::run(
                gcx.clone(),
            )),
            tokio::spawn(crate::files_in_workspace::files_in_workspace_init_task(
                gcx.clone(),
            )),
            tokio::spawn(crate::codegraph::cg_highlev::codegraph_background_task(
                gcx.clone(),
            )),
            tokio::spawn(crate::chat::start_agent_monitor(app_state)),
            tokio::spawn(crate::chat::start_goal_monitor(goal_monitor_app)),
            tokio::spawn(
                crate::chat::trajectory_index::trajectory_index_coordinator_background_task(
                    trajectory_index_coordinator,
                    trajectory_index_shutdown,
                ),
            ),
            tokio::spawn(crate::wiring::agents::run_background_agent_monitor(
                background_agent_monitor_app,
                background_agent_monitor_shutdown,
            )),
            tokio::spawn(
                crate::coordination::outbox::outbox_recovery_background_task(
                    outbox_app,
                    outbox_shutdown,
                ),
            ),
            tokio::spawn(
                crate::attention_delivery::attention_delivery_background_task(
                    attention_app,
                    attention_shutdown,
                ),
            ),
            tokio::spawn(
                crate::coordination::file_provenance::file_provenance_background_task(
                    provenance_app,
                    provenance_shutdown,
                ),
            ),
            tokio::spawn(cache_maintenance_background_task(
                gcx.clone(),
                cache_maintenance_app,
            )),
            tokio::spawn({
                let gcx = gcx.clone();
                async move {
                    let app = crate::app_state::AppState::from_gcx(gcx).await;
                    crate::wiring::buddy::background_task(app).await
                }
            }),
        ],
    );
    bg.extend(crate::wiring::integrations::spawn_session_reaper(gcx.clone()));
    if let Some(presence) =
        crate::coordination::presence::start_background_presence(&presence_app).await
    {
        bg.set_presence(presence);
    }
    if let Some(reconciliation) =
        crate::coordination::reconcile::start_background_reconciliation(&presence_app).await
    {
        bg.set_reconciliation(reconciliation);
    }
    let scheduler = crate::wiring::features::spawn_session_scheduler(gcx);
    let scheduler_started = scheduler.is_some();
    bg.extend(scheduler);
    Ok(FullSoakBackgroundTasks {
        tasks: bg,
        scheduler_started,
    })
}

pub async fn start_background_tasks(gcx: Arc<GlobalContext>) -> BackgroundTasksHolder {
    crate::browser_settings::init_from_disk(&gcx.config_dir).await;
    let (stats_tx, stats_rx) = tokio::sync::mpsc::channel(1000);
    {
        *gcx.llm_stats_sender.lock().unwrap() = Some(stats_tx);
    }
    let gcx_for_knowledge_index = gcx.clone();
    let gcx_for_stats = gcx.clone();
    let app_state = crate::app_state::AppState::from_gcx(gcx.clone()).await;
    let presence_app = app_state.clone();
    let goal_monitor_app = app_state.clone();
    let background_agent_monitor_app = app_state.clone();
    let cache_maintenance_app = app_state.clone();
    let outbox_app = app_state.clone();
    let outbox_shutdown = gcx.shutdown_flag.clone();
    let attention_app = app_state.clone();
    let attention_shutdown = gcx.shutdown_flag.clone();
    let provenance_app = app_state.clone();
    let provenance_shutdown = gcx.shutdown_flag.clone();
    let background_agent_monitor_shutdown = gcx.shutdown_flag.clone();
    let trajectory_index_coordinator = gcx.trajectory_index_coordinator.clone();
    let trajectory_index_shutdown = gcx.shutdown_flag.clone();
    let mut bg = BackgroundTasksHolder::with_gcx(
        gcx.clone(),
        vec![
            tokio::spawn(crate::client_state::refresh::run(
                gcx.clone(),
            )),
            tokio::spawn(crate::files_in_workspace::files_in_workspace_init_task(
                gcx.clone(),
            )),
            tokio::spawn(crate::codegraph::cg_highlev::codegraph_background_task(
                gcx.clone(),
            )),
            tokio::spawn(crate::knowledge::enrichment::index_history(gcx.clone())),
            tokio::spawn(crate::knowledge_graph::knowledge_cleanup_background_task(
                gcx.clone(),
            )),
            tokio::spawn(crate::knowledge_graph::cleanup_inactive_memories_on_startup(gcx.clone())),
            tokio::spawn(cache_maintenance_background_task(
                gcx.clone(),
                cache_maintenance_app,
            )),
            tokio::spawn(crate::wiring::buddy::trajectory_memos_task(
                gcx.clone(),
            )),
            crate::chat::notifications::spawn_notification_subscriber(gcx.clone()),
            tokio::spawn(crate::chat::start_agent_monitor(app_state)),
            tokio::spawn(crate::chat::start_goal_monitor(goal_monitor_app)),
            tokio::spawn(
                crate::chat::trajectory_index::trajectory_index_coordinator_background_task(
                    trajectory_index_coordinator,
                    trajectory_index_shutdown,
                ),
            ),
            tokio::spawn(crate::wiring::agents::run_background_agent_monitor(
                background_agent_monitor_app,
                background_agent_monitor_shutdown,
            )),
            tokio::spawn(
                crate::coordination::outbox::outbox_recovery_background_task(
                    outbox_app,
                    outbox_shutdown,
                ),
            ),
            tokio::spawn(
                crate::attention_delivery::attention_delivery_background_task(
                    attention_app,
                    attention_shutdown,
                ),
            ),
            tokio::spawn(
                crate::coordination::file_provenance::file_provenance_background_task(
                    provenance_app,
                    provenance_shutdown,
                ),
            ),
            tokio::spawn(
                crate::providers::oauth_refresh::oauth_token_refresh_background_task(gcx.clone()),
            ),
            tokio::spawn(crate::stats::writer::stats_writer_task(
                gcx_for_stats,
                stats_rx,
            )),
            tokio::spawn(async move {
                let index = build_knowledge_index(gcx_for_knowledge_index.clone()).await;
                *gcx_for_knowledge_index.knowledge_index.lock().await = index;
                gcx_for_knowledge_index
                    .knowledge_generation
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::event_bus_core::signals::insight::KNOWLEDGE_CHANGED.bump();
                tracing::info!("knowledge_index: built");
                knowledge_index_watcher_background_task(gcx_for_knowledge_index).await;
            }),
            tokio::spawn({
                let gcx = gcx.clone();
                async move {
                    let app = crate::app_state::AppState::from_gcx(gcx).await;
                    crate::wiring::buddy::background_task(app).await
                }
            }),
        ],
    );
    bg.extend(crate::wiring::integrations::spawn_session_reaper(gcx.clone()));
    bg.extend(crate::wiring::integrations::spawn_browser_monitors(gcx.clone()).await);
    if let Some(presence) =
        crate::coordination::presence::start_background_presence(&presence_app).await
    {
        bg.set_presence(presence);
    }
    if let Some(reconciliation) =
        crate::coordination::reconcile::start_background_reconciliation(&presence_app).await
    {
        bg.set_reconciliation(reconciliation);
    }
    bg.extend(crate::wiring::features::spawn_scheduler(gcx.clone()).await);
    if !gcx.cmdline.daemon_endpoint.is_empty() {
        bg.push_back(tokio::spawn(crate::daemon_link::daemon_link_task(
            gcx.clone(),
        )));
    }
    bg.push_back(tokio::spawn(crate::privacy::refresh_policy_in_background(gcx.clone())));
    let files_jsonl_path = gcx.clone().cmdline.files_jsonl_path.clone();
    if !files_jsonl_path.is_empty() {
        bg.extend(vec![tokio::spawn(
            crate::files_in_jsonl::reload_if_jsonl_changes_background_task(gcx.clone()),
        )]);
    }
    bg
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn abort_cancels_every_owned_task_and_joins_before_returning() {
        let unwound = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let mut holder = BackgroundTasksHolder::default();
        let flag = DropFlag(unwound.clone());
        holder.push_back(tokio::spawn(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
        }));
        let done = finished.clone();
        let completed = tokio::spawn(async move {
            done.store(true, Ordering::SeqCst);
        });
        while !finished.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
        holder.extend([completed]);
        holder.push_back(tokio::spawn(std::future::pending::<()>()));
        let started = std::time::Instant::now();
        holder.abort().await;
        assert!(started.elapsed() < ABORT_TIMEOUT);
        assert!(holder.tasks.is_empty());
        assert!(unwound.load(Ordering::SeqCst));
        assert!(finished.load(Ordering::SeqCst));
        holder.abort().await;
        assert!(holder.tasks.is_empty());
    }
}
