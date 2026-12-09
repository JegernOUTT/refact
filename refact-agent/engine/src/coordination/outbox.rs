//! Background delivery audit. Restart never dispatches work from this store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use refact_work_core::{
    default_store_path, CoordinationSettings, CoordinationStore, DeliveryOutboxRecord,
    DeliveryState, ProjectKey, StoreError, StoreWarning,
};
use tokio::sync::{Mutex as AMutex, OnceCell};

use crate::app_state::AppState;
use crate::chat::types::{DeliveryStatus, PendingDelivery};

/// Scope for chats that belong to no project checkout. It is a literal, so it
/// can never collide with a project identity hash.
pub const UNSCOPED_PROJECT: &str = "no-project";


/// Distinct durability failures retained for reporting; a store that keeps
/// failing must not grow this without bound.
const MAX_DEGRADED_WARNINGS: usize = 32;

#[derive(Debug)]
pub struct OutboxRecovery {
    pub needs_inspection: Vec<DeliveryOutboxRecord>,
    pub unadmitted: Vec<DeliveryOutboxRecord>,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static AUDIT_COMPLETED: Arc<tokio::sync::Notify>;
}

pub(crate) fn schedule_observation(job: impl std::future::Future<Output = ()> + Send + 'static) {
    static CAPACITY: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    let permit = CAPACITY.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(128))).clone().try_acquire_owned();
    let Ok(permit) = permit else {
        tracing::warn!("Delivery audit queue is full; in-memory delivery is unchanged");
        return;
    };
    #[cfg(test)]
    let completed = AUDIT_COMPLETED.try_with(Arc::clone).ok();
    tokio::spawn(async move {
        let _permit = permit;
        job.await;
        #[cfg(test)]
        if let Some(completed) = completed {
            completed.notify_one();
        }
    });
}

/// Payload key of a delivery stored before its caller admitted it under the
/// lock that accepts it.
const AWAITING_ADMISSION: &str = "awaiting_admission";

fn awaiting_admission(record: &DeliveryOutboxRecord) -> bool {
    serde_json::from_str::<serde_json::Value>(&record.payload)
        .ok()
        .and_then(|payload| payload.get(AWAITING_ADMISSION).and_then(|v| v.as_bool()))
        == Some(true)
}

/// Delivery ids whose next state transition fails, to test the paths after a failed write.
#[cfg(test)]
pub(crate) static FAIL_NEXT_TRANSITION: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub struct DeliveryOutbox {
    store: Arc<CoordinationStore>,
    access: refact_work_core::ProjectAccess,
}

impl DeliveryOutbox {
    pub async fn open(
        path: &Path,
        project: ProjectKey,
        settings: &CoordinationSettings,
    ) -> Result<Self, StoreError> {
        let store = Arc::new(CoordinationStore::open(path, settings).await?);
        Ok(DeliveryOutbox::with_store(store, project))
    }

    pub fn with_store(store: Arc<CoordinationStore>, project: ProjectKey) -> Self {
        let access = store.authorize(project);
        DeliveryOutbox {
            store,
            access,
        }
    }

    /// Persist an accepted delivery as `Pending`. An existing row is left
    /// exactly as it is: a settled message must not be resurrected, and a
    /// message already in flight must not lose its unknown outcome.
    pub async fn persist_accepted(
        &self,
        recipient: &str,
        delivery: &PendingDelivery,
    ) -> Result<(), StoreError> {
        if self
            .store
            .get_outbox_message(&self.access, &delivery.id)
            .await?
            .is_some()
        {
            return Ok(());
        }
        let payload = serde_json::to_string(delivery)
            .map_err(|error| StoreError::Decode(format!("encode delivery payload: {error}")))?;
        let now = refact_work_core::now_ms();
        self.store
            .put_outbox_message(
                &self.access,
                &DeliveryOutboxRecord {
                    project: self.access.project().clone(),
                    message_id: delivery.id.clone(),
                    recipient: recipient.to_string(),
                    state: DeliveryState::Pending,
                    attempts: 0,
                    created_at_ms: now,
                    updated_at_ms: now,
                    payload,
                },
            )
            .await
    }

    /// Hand-off point. Everything between here and the recorded outcome is an
    /// unknown-outcome window that recovery refuses to replay.
    pub async fn mark_dispatched(&self, delivery_id: &str) -> Result<(), StoreError> {
        self.transition(delivery_id, DeliveryState::InFlight, true)
            .await
    }

    /// Persist and hand off in one step. `None` means durability could not be
    /// achieved: the caller proceeds without it rather than refusing to
    /// deliver, and the failure is reported through the store warning channel.
    /// `Some(false)` means the row was stored but its hand-off was not: the
    /// caller keeps the outbox so a later refusal can still mark it failed.
    pub async fn accept_for_dispatch(
        &self,
        recipient: &str,
        delivery: &PendingDelivery,
    ) -> Option<bool> {
        if let Err(error) = self.persist_accepted(recipient, delivery).await {
            note_durability_unavailable(self.store.path(), error.to_string());
            return None;
        }
        if let Err(error) = self.mark_dispatched(&delivery.id).await {
            note_durability_unavailable(self.store.path(), error.to_string());
            return Some(false);
        }
        Some(true)
    }

    /// Record what the recipient itself reports. `Unknown` writes nothing: an
    /// outcome nobody knows must not be invented.
    pub async fn record_status(
        &self,
        delivery_id: &str,
        status: DeliveryStatus,
    ) -> Result<(), StoreError> {
        match state_for_status(status) {
            Some(state) => self.transition(delivery_id, state, false).await,
            None => Ok(()),
        }
    }

    async fn transition(
        &self,
        delivery_id: &str,
        state: DeliveryState,
        bump_attempts: bool,
    ) -> Result<(), StoreError> {
        #[cfg(test)]
        {
            let mut failing = FAIL_NEXT_TRANSITION
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(at) = failing.iter().position(|id| id == delivery_id) {
                failing.remove(at);
                return Err(StoreError::Io("injected transition failure".into()));
            }
        }
        let Some(mut record) = self
            .store
            .get_outbox_message(&self.access, delivery_id)
            .await?
        else {
            return Ok(());
        };
        if record.state.is_terminal() || record.state == state {
            let reason = match record.state == state {
                true => "already_in_state",
                false => "already_terminal",
            };
            super::metrics::record_delivery_duplicate(reason);
            return Ok(());
        }
        record.state = state;
        if bump_attempts {
            record.attempts = record.attempts.saturating_add(1);
        }
        let now_ms = refact_work_core::now_ms();
        super::metrics::record_delivery_lag(
            "transition",
            now_ms.saturating_sub(record.created_at_ms).max(0),
        );
        record.updated_at_ms = now_ms;
        self.store.put_outbox_message(&self.access, &record).await
    }

    pub async fn status_of(&self, delivery_id: &str) -> Result<Option<DeliveryState>, StoreError> {
        Ok(self
            .store
            .get_outbox_message(&self.access, delivery_id)
            .await?
            .map(|record| record.state))
    }

    pub async fn recover(&self) -> Result<OutboxRecovery, StoreError> {
        let (unadmitted, needs_inspection) = self.store
            .list_outbox_messages_in_states(&self.access, &[DeliveryState::InFlight, DeliveryState::Pending])
            .await?.into_iter().partition(awaiting_admission);
        Ok(OutboxRecovery { needs_inspection, unadmitted })
    }

    /// Delete settled messages older than the retention window. A message with
    /// an unknown outcome is never deleted by age.
    pub async fn prune_settled(
        &self,
        now_ms: i64,
        retention_secs: u64,
    ) -> Result<usize, StoreError> {
        let window = i64::try_from(retention_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let pruned = self
            .store
            .prune_settled_outbox_messages(&self.access, now_ms.saturating_sub(window))
            .await?;
        super::metrics::record_delivery_expiry("retention_window", pruned as u64);
        Ok(pruned)
    }
}

fn state_for_status(status: DeliveryStatus) -> Option<DeliveryState> {
    match status {
        DeliveryStatus::Pending => Some(DeliveryState::Pending),
        DeliveryStatus::Delivered => Some(DeliveryState::Delivered),
        DeliveryStatus::Consumed => Some(DeliveryState::Consumed),
        DeliveryStatus::Expired => Some(DeliveryState::Expired),
        DeliveryStatus::Superseded => Some(DeliveryState::Superseded),
        DeliveryStatus::Sealed | DeliveryStatus::Failed => Some(DeliveryState::Failed),
        DeliveryStatus::Unknown => None,
    }
}

type StoreCell = Arc<OnceCell<Arc<CoordinationStore>>>;

static STORES: OnceLock<AMutex<HashMap<PathBuf, StoreCell>>> = OnceLock::new();

/// One store per path per process. The registry lock is released before the
/// open, so no lock is ever held across store I/O.
pub(super) async fn store_for_path(
    path: &Path,
    settings: &CoordinationSettings,
) -> Result<Arc<CoordinationStore>, StoreError> {
    let cell = {
        let mut stores = STORES
            .get_or_init(|| AMutex::new(HashMap::new()))
            .lock()
            .await;
        stores
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone()
    };
    cell.get_or_try_init(|| async {
        let store = CoordinationStore::open(path, settings).await?;
        for warning in store.warnings() {
            tracing::warn!("coordination store: {warning}");
        }
        Ok(Arc::new(store))
    })
    .await
    .map(Arc::clone)
}

/// Report that durability is unavailable, through the store's own warning
/// channel. Nothing downstream may then describe the affected work as
/// persisted.
pub fn note_durability_unavailable(path: &Path, reason: String) {
    let warning = StoreWarning::DurabilityUnavailable {
        path: path.display().to_string(),
        reason,
    };
    tracing::warn!("coordination store: {warning}");
    let mut warnings = degraded_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // A test process runs many contexts' stores side by side; their reports must not crowd out
    // the one a test checks.
    let room = warnings.len() < MAX_DEGRADED_WARNINGS || crate::test_mode::active();
    if !warnings.contains(&warning) && room {
        warnings.push(warning);
    }
}

/// Every distinct durability failure this process has reported.
pub fn durability_warnings() -> Vec<StoreWarning> {
    degraded_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn degraded_warnings() -> &'static Mutex<Vec<StoreWarning>> {
    static WARNINGS: OnceLock<Mutex<Vec<StoreWarning>>> = OnceLock::new();
    WARNINGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// The engine's durable outbox for `project`, or `None` when there is none to
/// use. Durability is additive: coordination being disabled, and a store that
/// cannot be opened, both leave the caller with in-memory delivery rather than
/// no delivery. An unopenable store is reported, never passed off as working.
pub async fn outbox_for(app: &AppState, project: ProjectKey) -> Option<DeliveryOutbox> {
    let settings = crate::file_activity::settings();
    if !settings.enabled {
        return None;
    }
    let path = default_store_path(&app.paths.cache_dir);
    match store_for_path(&path, &settings).await {
        Ok(store) => Some(DeliveryOutbox::with_store(store, project)),
        Err(error) => {
            note_durability_unavailable(&path, error.to_string());
            None
        }
    }
}

pub async fn project_key_for_root(app: &AppState, source_root: Option<PathBuf>) -> ProjectKey {
    let root = match source_root {
        Some(root) => Some(root),
        None => crate::files_correction::get_project_dirs(app.gcx.clone())
            .await
            .into_iter()
            .next(),
    };
    root.map(|root| ProjectKey::new(crate::coordination::roots::project_identity(&root)))
        .unwrap_or_else(|| ProjectKey::new(UNSCOPED_PROJECT))
}

async fn report_recovered_deliveries(outbox: &DeliveryOutbox) {
    let recovery = match outbox.recover().await {
        Ok(recovery) => recovery,
        Err(error) => {
            tracing::warn!("outbox recovery failed: {error}");
            return;
        }
    };
    for record in &recovery.needs_inspection {
        tracing::warn!(
            message_id = %record.message_id,
            recipient = %record.recipient,
            attempts = record.attempts,
            "outbox message was dispatched without a recorded outcome; \
             it needs inspection and is not retried automatically"
        );
    }
    for record in &recovery.unadmitted {
        tracing::warn!(
            message_id = %record.message_id,
            recipient = %record.recipient,
            "outbox delivery failed: the engine restarted before it was admitted; it is never delivered"
        );
        if let Err(error) = outbox
            .record_status(&record.message_id, DeliveryStatus::Failed)
            .await
        {
            tracing::warn!(message_id = %record.message_id, %error, "outbox could not mark an unadmitted delivery failed");
        }
    }
}

/// Owner of the recovery and retention work: recovers once at startup, then
/// prunes settled messages until the shutdown flag is raised.
pub async fn outbox_recovery_background_task(app: AppState, shutdown: Arc<AtomicBool>) {
    if shutdown.load(Ordering::SeqCst) {
        return;
    }
    let settings = crate::file_activity::settings();
    let project = project_key_for_root(&app, None).await;
    let Some(outbox) = outbox_for(&app, project).await else {
        return;
    };
    if shutdown.load(Ordering::SeqCst) {
        return;
    }
    report_recovered_deliveries(&outbox).await;
    let interval = Duration::from_secs(settings.outbox_prune_interval_secs);
    loop {
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = crate::background_tasks::wait_for_shutdown(app.gcx.clone()) => return,
        }
        if shutdown.load(Ordering::SeqCst) {
            return;
        }
        match outbox
            .prune_settled(refact_work_core::now_ms(), settings.outbox_retention_secs)
            .await
        {
            Ok(pruned) if pruned > 0 => {
                tracing::info!("outbox retention pruned {pruned} settled messages")
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("outbox retention failed: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatContent, ChatMessage};
    use crate::chat::types::{ChatSession, DeliveryOutcome, PushMode, ThreadParams};

    fn settings() -> CoordinationSettings {
        CoordinationSettings::default()
    }

    fn delivery(id: &str) -> PendingDelivery {
        PendingDelivery::with_id(
            id,
            vec![ChatMessage {
                role: "user".to_string(),
                content: ChatContent::SimpleText(format!("durable {id}")),
                ..Default::default()
            }],
            PushMode::Append,
            "test",
            false,
        )
    }

    async fn open(path: &Path, project: &str) -> DeliveryOutbox {
        DeliveryOutbox::open(path, ProjectKey::new(project), &settings())
            .await
            .unwrap()
    }

    async fn reopen(outbox: DeliveryOutbox, path: &Path, project: &str) -> DeliveryOutbox {
        let DeliveryOutbox {
            store, ..
        } = outbox;
        let store = Arc::into_inner(store).expect("test holds the only store handle");
        store.close().await.unwrap();
        open(path, project).await
    }

    #[tokio::test]
    async fn outbox_restart_reports_pending_without_dispatching_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let outbox = open(&path, "alpha").await;
        outbox.persist_accepted("chat-1", &delivery("accepted")).await.unwrap();
        let outbox = reopen(outbox, &path, "alpha").await;
        report_recovered_deliveries(&outbox).await;
        let recovery = outbox.recover().await.unwrap();
        assert_eq!(recovery.needs_inspection.len(), 1);
        assert_eq!(recovery.needs_inspection[0].recipient, "chat-1");
        assert_eq!(outbox.status_of("accepted").await.unwrap(), Some(DeliveryState::Pending));
    }

    #[tokio::test]
    async fn duplicate_live_delivery_is_deduplicated_at_the_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let outbox = open(&path, "alpha").await;
        let envelope = delivery("repeat");
        outbox.persist_accepted("chat-1", &envelope).await.unwrap();

        let mut session = ChatSession::new("chat-1".to_string());
        assert_eq!(
            session.enqueue_delivery(envelope.clone()).unwrap(),
            DeliveryOutcome::Delivered
        );
        assert_eq!(
            session.enqueue_delivery(envelope.clone()).unwrap(),
            DeliveryOutcome::Duplicate
        );
        assert_eq!(session.messages.len(), 1);


        let mut restarted = ChatSession::new_with_trajectory(
            "chat-1".to_string(),
            session.messages.clone(),
            ThreadParams::default(),
            "2026-01-01T00:00:00Z".to_string(),
            None,
            Vec::new(),
            None,
        );
        restarted.restore_pending_deliveries(Vec::new());
        assert_eq!(
            restarted
                .enqueue_delivery(envelope)
                .unwrap(),
            DeliveryOutcome::Duplicate,
            "a redelivered message must be inserted once logically"
        );
        assert_eq!(restarted.messages.len(), 1);
    }

    #[tokio::test]
    async fn outbox_settled_messages_stay_settled_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let outbox = open(&path, "alpha").await;
        for (id, status) in [
            ("gone", DeliveryStatus::Expired),
            ("replaced", DeliveryStatus::Superseded),
            ("landed", DeliveryStatus::Delivered),
        ] {
            outbox
                .persist_accepted("chat-1", &delivery(id))
                .await
                .unwrap();
            outbox.mark_dispatched(id).await.unwrap();
            outbox.record_status(id, status).await.unwrap();
        }
        outbox
            .record_status("replaced", DeliveryStatus::Delivered)
            .await
            .unwrap();

        let outbox = reopen(outbox, &path, "alpha").await;
        let recovery = outbox.recover().await.unwrap();
        assert!(recovery.needs_inspection.is_empty());
        assert_eq!(
            outbox.status_of("replaced").await.unwrap(),
            Some(DeliveryState::Superseded),
            "a settled outcome is never overwritten by a later one"
        );
        assert_eq!(
            outbox.status_of("gone").await.unwrap(),
            Some(DeliveryState::Expired)
        );
    }

    #[tokio::test]
    async fn outbox_unknown_outcome_is_surfaced_instead_of_being_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let outbox = open(&path, "alpha").await;
        outbox
            .persist_accepted("chat-1", &delivery("dispatched"))
            .await
            .unwrap();
        outbox.mark_dispatched("dispatched").await.unwrap();

        let outbox = reopen(outbox, &path, "alpha").await;
        let recovery = outbox.recover().await.unwrap();
        assert_eq!(recovery.needs_inspection.len(), 1);
        assert_eq!(recovery.needs_inspection[0].message_id, "dispatched");
        assert_eq!(recovery.needs_inspection[0].attempts, 1);
        assert_eq!(
            outbox.status_of("dispatched").await.unwrap(),
            Some(DeliveryState::InFlight)
        );
    }

    #[tokio::test]
    async fn outbox_retention_prunes_settled_but_never_unknown_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let outbox = open(&path, "alpha").await;
        for id in ["settled", "unknown", "queued"] {
            outbox
                .persist_accepted("chat-1", &delivery(id))
                .await
                .unwrap();
        }
        outbox.mark_dispatched("settled").await.unwrap();
        outbox
            .record_status("settled", DeliveryStatus::Delivered)
            .await
            .unwrap();
        outbox.mark_dispatched("unknown").await.unwrap();

        let future = refact_work_core::now_ms() + 10_000;
        assert_eq!(outbox.prune_settled(future, 1).await.unwrap(), 1);
        assert_eq!(outbox.status_of("settled").await.unwrap(), None);
        assert_eq!(
            outbox.status_of("unknown").await.unwrap(),
            Some(DeliveryState::InFlight)
        );
        assert_eq!(
            outbox.status_of("queued").await.unwrap(),
            Some(DeliveryState::Pending)
        );
    }

    #[tokio::test]
    async fn outbox_is_isolated_per_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coordination.sqlite");
        let alpha = open(&path, "alpha").await;
        alpha
            .persist_accepted("chat-alpha", &delivery("alpha-only"))
            .await
            .unwrap();
        let beta = DeliveryOutbox::with_store(alpha.store.clone(), ProjectKey::new("beta"));
        beta.persist_accepted("chat-beta", &delivery("beta-only"))
            .await
            .unwrap();

        let alpha_recovery = alpha.recover().await.unwrap();
        let beta_recovery = beta.recover().await.unwrap();
        assert_eq!(alpha_recovery.needs_inspection.len(), 1);
        assert_eq!(alpha_recovery.needs_inspection[0].message_id, "alpha-only");
        assert_eq!(beta_recovery.needs_inspection.len(), 1);
        assert_eq!(beta_recovery.needs_inspection[0].message_id, "beta-only");
        assert_eq!(beta.status_of("alpha-only").await.unwrap(), None);
    }

    async fn delivery_app(
        chat_id: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        AppState,
        Arc<AMutex<ChatSession>>,
    ) {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            workspace.path().join("cache"),
            config.path().to_path_buf(),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        let session = Arc::new(AMutex::new(ChatSession::new(chat_id.to_string())));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session.clone());
        (workspace, config, app, session)
    }

}
