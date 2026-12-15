use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::Mutex;
use refact_work_core::identity::{RunKey, WorkKey};
use refact_work_core::store::goals::{GoalWorkError, GoalWorkRevision};
use refact_work_core::store::records::{now_ms, IntentState, RunIntentRecord};
use refact_work_core::CoordinationSettings;

use super::leases::{LeaseError, LeaseManager, LeaseRenewal};
use super::reconcile::{run_lease_key, GoalRunAuthority, LaunchProtocol, ProtocolError};
use crate::app_state::AppState;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static AFTER_GOAL_INTENT_ADVANCE_COMMIT:
        (IntentState, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);
}

pub struct LaunchIntent {
    protocol: LaunchProtocol,
    renewal: LeaseRenewal,
    run: RunKey,
    current: RunIntentRecord,
}

/// Owns one claimed ordinary-goal attempt for the lifetime of its live session.
/// Dropping it stops renewal but leaves the intent unsettled for reconciliation.
pub struct GoalRunOwner {
    intent: Option<LaunchIntent>,
    authority: Arc<GoalRunAuthority>,
    commits: Arc<Mutex<()>>,
}

/// Marks one goal attempt as owned by a live claim or owner in this process. The mark is the
/// in-process proof that no other owner exists, and dropping it — after settlement, or when a
/// claim or settlement is cancelled at any await — leaves the attempt reclaimable.
struct LiveRunMark(Option<RunKey>);

impl LiveRunMark {
    fn mark(run: &RunKey) -> Result<Self, LaunchIntentError> {
        if !live_goal_runs().insert(run.clone()) {
            return Err(LaunchIntentError::GoalClaim(GoalWorkError::Invalid(
                "this goal attempt already has a live owner in this engine",
            )));
        }
        Ok(Self(Some(run.clone())))
    }

    /// Hands the mark to a live owner, whose own drop clears it.
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for LiveRunMark {
    fn drop(&mut self) {
        if let Some(run) = self.0.take() {
            live_goal_runs().remove(&run);
        }
    }
}

impl GoalRunOwner {
    pub(crate) async fn claim(
        leases: Arc<LeaseManager>,
        run: RunKey,
        revision: GoalWorkRevision,
        controller: &str,
    ) -> Result<Self, LaunchIntentError> {
        let mark = LiveRunMark::mark(&run)?;
        let (intent, authority) =
            LaunchIntent::claim_reclaiming_stranded(leases, run, revision, controller).await?;
        mark.keep();
        Ok(Self {
            intent: Some(intent),
            authority,
            commits: Arc::default(),
        })
    }

    pub(crate) fn authority(&self) -> Arc<GoalRunAuthority> {
        self.authority.clone()
    }

    /// Serializes this attempt's state writes so each one observes the previous revision.
    pub(crate) fn commits(&self) -> Arc<Mutex<()>> {
        self.commits.clone()
    }

    #[cfg(test)]
    pub(crate) fn run(&self) -> Option<&RunKey> {
        self.intent.as_ref().map(LaunchIntent::run)
    }

    pub(crate) async fn acknowledge_for_execution(&mut self) -> Result<(), LaunchIntentError> {
        let intent = self
            .intent
            .as_mut()
            .ok_or(LaunchIntentError::GoalClaim(GoalWorkError::RunRevoked))?;
        match intent.current.state {
            IntentState::Persisted => {
                intent.dispatched(now_ms()).await?;
                intent.acknowledged(now_ms()).await
            }
            IntentState::Dispatched => intent.acknowledged(now_ms()).await,
            IntentState::Acknowledged => Ok(()),
            IntentState::Terminal => Err(LaunchIntentError::GoalClaim(GoalWorkError::RunRevoked)),
        }
    }

    pub(crate) async fn settle(&mut self) -> Result<(), LaunchIntentError> {
        let intent = self
            .intent
            .take()
            .ok_or(LaunchIntentError::GoalClaim(GoalWorkError::RunRevoked))?;
        let _live = LiveRunMark(Some(intent.run().clone()));
        intent.terminal(now_ms()).await
    }
}

impl Drop for GoalRunOwner {
    fn drop(&mut self) {
        if let Some(intent) = &self.intent {
            live_goal_runs().remove(intent.run());
        }
    }
}

/// Goal attempts with a live owner in this process. A lease this engine instance still
/// holds for any other attempt belongs to an owner that was dropped without settling.
fn live_goal_runs() -> std::sync::MutexGuard<'static, std::collections::HashSet<RunKey>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<RunKey>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// An earlier goal attempt that no live owner can finish, held under its lease so the caller
/// can durably record that its effects are uncertain before the attempt is settled.
pub(crate) struct InterruptedGoalAttempt<'a> {
    leases: &'a LeaseManager,
    protocol: LaunchProtocol,
    holder: super::leases::LeaseHolder,
    current: RunIntentRecord,
    run: RunKey,
    _live: LiveRunMark,
}

impl InterruptedGoalAttempt<'_> {
    pub(crate) async fn settle(self) -> Result<(), LaunchIntentError> {
        let settled = self
            .protocol
            .advance(&self.holder, &self.current, IntentState::Terminal, now_ms())
            .await;
        if let Err(error) = self.leases.release(&self.holder).await {
            tracing::warn!(run = %self.run, %error, "could not release a settled goal attempt lease");
        }
        settled.map(|_| ()).map_err(Into::into)
    }
}

/// Take hold of an earlier goal attempt that no live owner can finish. `None` means there is
/// nothing to settle. The lease must be free or provably abandoned; if this hold is dropped
/// before settling, the lease stays with this engine and the next hold reclaims it.
pub(crate) async fn hold_interrupted_goal_attempt<'a>(
    leases: &'a LeaseManager,
    run: &RunKey,
) -> Result<Option<InterruptedGoalAttempt<'a>>, LaunchIntentError> {
    let protocol = leases.launch_protocol();
    let Some(current) = protocol
        .state_of(run)
        .await
        .map_err(|error| LaunchIntentError::Lease(LeaseError::from(error)))?
    else {
        return Ok(None);
    };
    if current.state == IntentState::Terminal {
        return Ok(None);
    }
    let live = LiveRunMark::mark(run)?;
    let holder = acquire_stranded_goal_lease(
        leases,
        &run_lease_key(run),
        "settle interrupted goal attempt",
    )
    .await?;
    Ok(Some(InterruptedGoalAttempt {
        leases,
        protocol,
        holder,
        current,
        run: run.clone(),
        _live: live,
    }))
}

/// Acquire a goal attempt's lease for a caller holding that attempt's live mark. A lease this
/// engine still holds was stranded by an owner or claim dropped mid-flight, so it is reclaimed;
/// another engine's lease is taken over only when its holder is provably gone.
async fn acquire_stranded_goal_lease(
    leases: &LeaseManager,
    lease_key: &str,
    reason: &str,
) -> Result<super::leases::LeaseHolder, LaunchIntentError> {
    match leases.acquire(lease_key, now_ms()).await {
        Ok(holder) => Ok(holder),
        Err(LeaseError::Held(holder)) if holder.holder_instance == leases.instance_id() => {
            Ok(leases.reclaim_abandoned(lease_key, now_ms()).await?)
        }
        Err(LeaseError::Held(_)) => Ok(leases.take_over(lease_key, reason, now_ms()).await?.lease),
        Err(error) => Err(error.into()),
    }
}

#[derive(Clone)]
pub struct LaunchIntentSlot {
    inner: Arc<LaunchIntentSlotInner>,
}

struct LaunchIntentSlotInner {
    intent: Mutex<Option<LaunchIntent>>,
    occupied: AtomicBool,
}

impl Drop for LaunchIntentSlotInner {
    fn drop(&mut self) {
        if let Some(intent) = self.intent.get_mut().as_ref() {
            tracing::warn!(run = ?intent.run(), "launch intent slot dropped before terminal settlement");
        }
    }
}

impl LaunchIntentSlot {
    pub async fn persist_for_agent(app: &AppState, agent_id: &str, generation: u64) -> Self {
        let settings = crate::file_activity::settings();
        Self::persist_for_agent_with_settings(app, agent_id, generation, &settings).await
    }

    async fn persist_for_agent_with_settings(
        app: &AppState,
        agent_id: &str,
        generation: u64,
        settings: &CoordinationSettings,
    ) -> Self {
        match LaunchIntent::persist_for_agent_with_settings(app, agent_id, generation, settings)
            .await
        {
            Some(intent) => Self::with_intent(intent),
            None => Self::empty(),
        }
    }

    pub(crate) fn with_intent(intent: LaunchIntent) -> Self {
        Self {
            inner: Arc::new(LaunchIntentSlotInner {
                intent: Mutex::new(Some(intent)),
                occupied: AtomicBool::new(true),
            }),
        }
    }

    pub fn empty() -> Self {
        Self {
            inner: Arc::new(LaunchIntentSlotInner {
                intent: Mutex::new(None),
                occupied: AtomicBool::new(false),
            }),
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.inner.occupied.load(Ordering::Acquire)
    }

    pub async fn dispatched(&self) {
        let mut intent = self.inner.intent.lock().await;
        if let Some(intent) = intent.as_mut() {
            if let Err(error) = intent.dispatched(now_ms()).await {
                tracing::warn!(run = ?intent.run(), %error, "failed to advance launch intent to dispatched");
            }
        }
    }

    pub async fn acknowledged(&self) {
        let mut intent = self.inner.intent.lock().await;
        if let Some(intent) = intent.as_mut() {
            if let Err(error) = intent.acknowledged(now_ms()).await {
                tracing::warn!(run = ?intent.run(), %error, "failed to advance launch intent to acknowledged");
            }
        }
    }

    pub async fn settle(&self) {
        let intent = self.inner.intent.lock().await.take();
        self.inner.occupied.store(false, Ordering::Release);
        if let Some(intent) = intent {
            if let Err(error) = intent.terminal(now_ms()).await {
                tracing::warn!(%error, "failed to settle launch intent");
            }
        }
    }
}

#[derive(Debug)]
pub enum LaunchIntentError {
    Lease(LeaseError),
    Protocol(ProtocolError),
    GoalClaim(GoalWorkError),
}

impl std::fmt::Display for LaunchIntentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LaunchIntentError::Lease(error) => write!(f, "{error}"),
            LaunchIntentError::Protocol(error) => write!(f, "{error}"),
            LaunchIntentError::GoalClaim(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for LaunchIntentError {}

impl From<LeaseError> for LaunchIntentError {
    fn from(error: LeaseError) -> Self {
        LaunchIntentError::Lease(error)
    }
}

impl From<ProtocolError> for LaunchIntentError {
    fn from(error: ProtocolError) -> Self {
        LaunchIntentError::Protocol(error)
    }
}

impl LaunchIntent {
    pub async fn persist(
        leases: Arc<LeaseManager>,
        run: RunKey,
        at_ms: i64,
    ) -> Result<LaunchIntent, LaunchIntentError> {
        let lease = leases.acquire(&run_lease_key(&run), at_ms).await?;
        let mut renewal = LeaseRenewal::spawn(leases.clone(), lease);
        let protocol = leases.launch_protocol();
        let current = match protocol.persist_intent(renewal.holder(), &run, at_ms).await {
            Ok(current) => current,
            Err(error) => {
                let _ = renewal.shutdown().await;
                return Err(error.into());
            }
        };
        Ok(LaunchIntent {
            protocol,
            renewal,
            run,
            current,
        })
    }

    /// Prepare a goal attempt for an already authorized controller. This never dispatches
    /// a turn or claims that the preceding attempt's effects have settled.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn claim_for_goal(
        leases: Arc<LeaseManager>,
        run: RunKey,
        revision: GoalWorkRevision,
        controller: &str,
    ) -> Result<(Self, Arc<GoalRunAuthority>), LaunchIntentError> {
        if run.runtime() != refact_work_core::RuntimeKind::Goal {
            return Err(LaunchIntentError::GoalClaim(GoalWorkError::Invalid(
                "expected a goal run",
            )));
        }
        let holder = leases.acquire(&run_lease_key(&run), now_ms()).await?;
        Self::claim_with_lease(leases, run, revision, controller, holder).await
    }

    /// Claim an adopted goal attempt whose live mark the caller holds. A lease for this attempt
    /// stranded by an earlier claim cancelled before it was recorded is reclaimed instead of
    /// blocking every later resume.
    async fn claim_reclaiming_stranded(
        leases: Arc<LeaseManager>,
        run: RunKey,
        revision: GoalWorkRevision,
        controller: &str,
    ) -> Result<(Self, Arc<GoalRunAuthority>), LaunchIntentError> {
        if run.runtime() != refact_work_core::RuntimeKind::Goal {
            return Err(LaunchIntentError::GoalClaim(GoalWorkError::Invalid(
                "expected a goal run",
            )));
        }
        let holder = acquire_stranded_goal_lease(
            &leases,
            &run_lease_key(&run),
            "claim a stranded goal attempt",
        )
        .await?;
        Self::claim_with_lease(leases, run, revision, controller, holder).await
    }

    async fn claim_with_lease(
        leases: Arc<LeaseManager>,
        run: RunKey,
        revision: GoalWorkRevision,
        controller: &str,
        holder: super::leases::LeaseHolder,
    ) -> Result<(Self, Arc<GoalRunAuthority>), LaunchIntentError> {
        let protocol = leases.launch_protocol();
        let mut renewal = LeaseRenewal::spawn(leases, holder);
        match protocol
            .persist_and_claim_goal_run(renewal.holder(), &run, revision, controller)
            .await
        {
            Ok((permit, current)) => Ok((
                Self {
                    protocol,
                    renewal,
                    run,
                    current,
                },
                permit,
            )),
            Err(error) => {
                if let Err(release) = renewal.shutdown().await {
                    tracing::warn!(%run, %release, "could not release refused goal claim");
                }
                Err(LaunchIntentError::GoalClaim(error))
            }
        }
    }

    pub async fn persist_for_agent(
        app: &AppState,
        agent_id: &str,
        generation: u64,
    ) -> Option<LaunchIntent> {
        let settings = crate::file_activity::settings();
        Self::persist_for_agent_with_settings(app, agent_id, generation, &settings).await
    }

    async fn persist_for_agent_with_settings(
        app: &AppState,
        agent_id: &str,
        generation: u64,
        settings: &CoordinationSettings,
    ) -> Option<LaunchIntent> {
        let path = refact_work_core::default_store_path(&app.paths.cache_dir);
        if !settings.enabled {
            super::outbox::note_durability_unavailable(
                &path,
                "coordination is disabled".to_string(),
            );
            return None;
        }
        let Some(leases) = super::leases::leases_for_settings(app, settings).await else {
            return None;
        };
        let run = WorkKey::background_agent(agent_id).run(generation);
        match Self::persist(leases, run, now_ms()).await {
            Ok(intent) => Some(intent),
            Err(error) => {
                super::outbox::note_durability_unavailable(&path, error.to_string());
                None
            }
        }
    }

    pub async fn dispatched(&mut self, at_ms: i64) -> Result<(), LaunchIntentError> {
        self.advance(IntentState::Dispatched, at_ms).await
    }

    pub async fn acknowledged(&mut self, at_ms: i64) -> Result<(), LaunchIntentError> {
        self.advance(IntentState::Acknowledged, at_ms).await
    }

    pub async fn terminal(self, at_ms: i64) -> Result<(), LaunchIntentError> {
        let LaunchIntent {
            protocol,
            mut renewal,
            run: _,
            current,
        } = self;
        let advanced = protocol
            .advance(renewal.holder(), &current, IntentState::Terminal, at_ms)
            .await;
        let released = renewal.shutdown().await;
        advanced.map(|_| ())?;
        released?;
        Ok(())
    }

    pub fn state(&self) -> IntentState {
        self.current.state
    }

    pub fn run(&self) -> &RunKey {
        &self.run
    }

    async fn advance(&mut self, next: IntentState, at_ms: i64) -> Result<(), LaunchIntentError> {
        let current = self
            .protocol
            .advance(self.renewal.holder(), &self.current, next, at_ms)
            .await?;
        #[cfg(test)]
        if let Ok((state, entered, release)) =
            AFTER_GOAL_INTENT_ADVANCE_COMMIT.try_with(Clone::clone)
        {
            if state == next {
                entered.notify_one();
                release.notified().await;
            }
        }
        self.current = current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordination::leases::LeaseRenewal;
    use refact_work_core::identity::ProjectKey;
    use refact_work_core::store::CoordinationStore;
    use uuid::Uuid;

    const NOW_MS: i64 = 1_800_000_000_000;

    fn project_id() -> String {
        format!("launch-{}", Uuid::new_v4())
    }

    fn settings() -> CoordinationSettings {
        CoordinationSettings {
            enabled: true,
            lease_ttl_ms: 5_000,
            lease_renew_interval_ms: 4_000,
            ..CoordinationSettings::default()
        }
    }

    async fn store(settings: &CoordinationSettings) -> Arc<CoordinationStore> {
        Arc::new(CoordinationStore::open_in_memory(settings).await.unwrap())
    }

    fn manager(
        store: Arc<CoordinationStore>,
        project: &str,
        settings: &CoordinationSettings,
    ) -> Arc<LeaseManager> {
        let access = store.authorize(ProjectKey::new(project));
        Arc::new(LeaseManager::new(store, access, "test-engine", settings).unwrap())
    }

    fn run(agent_id: &str, generation: u64) -> RunKey {
        WorkKey::background_agent(agent_id).run(generation)
    }

    async fn intent_record(
        store: &CoordinationStore,
        project: &str,
        run: &RunKey,
    ) -> RunIntentRecord {
        store
            .get_run_intent(&store.authorize(ProjectKey::new(project)), run)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn goal_admission_claims_once_and_waits_for_settlement_across_store_reopen() {
        use refact_work_core::{FilesystemKind, ProjectKey};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work.sqlite");
        let project = project_id();
        let settings = CoordinationSettings::default();
        let open = || async {
            Arc::new(
                CoordinationStore::open_on_filesystem(&path, &settings, FilesystemKind::Local)
                    .await
                    .unwrap(),
            )
        };
        let first = open().await;
        let peer = open().await;
        let access = first.authorize(ProjectKey::new(&project));
        let key = WorkKey::goal("durable-launch");
        let goal = first
            .import_goal_work(&access, &key, "controller", json!({"stage": "ready"}))
            .await
            .unwrap();
        let first_run = key.run(1);
        let wrong = LaunchIntent::claim_for_goal(
            manager(peer.clone(), &project, &settings),
            first_run.clone(),
            goal.revision,
            "foreign",
        )
        .await;
        assert!(matches!(
            wrong,
            Err(LaunchIntentError::GoalClaim(GoalWorkError::Stale { .. }))
        ));
        assert!(first
            .get_run_intent(&access, &first_run)
            .await
            .unwrap()
            .is_none());
        assert!(first
            .get_lease(&access, &first_run.lease_key())
            .await
            .unwrap()
            .is_none());

        let (left, right) = tokio::join!(
            LaunchIntent::claim_for_goal(
                manager(first.clone(), &project, &settings),
                first_run.clone(),
                goal.revision,
                "controller"
            ),
            LaunchIntent::claim_for_goal(
                manager(peer, &project, &settings),
                first_run.clone(),
                goal.revision,
                "controller"
            ),
        );
        let mut winner = match (left, right) {
            (Ok((winner, _)), Err(LaunchIntentError::Lease(LeaseError::Held(_))))
            | (Err(LaunchIntentError::Lease(LeaseError::Held(_))), Ok((winner, _))) => winner,
            _ => panic!("exactly one contender must own the goal attempt"),
        };
        assert_eq!(winner.state(), IntentState::Persisted);
        assert_eq!(
            intent_record(&first, &project, &first_run).await.state,
            IntentState::Persisted
        );
        winner.dispatched(now_ms()).await.unwrap();

        let reopened = open().await;
        let reopened_access = reopened.authorize(ProjectKey::new(&project));
        let successor = key.run(2);
        let leases = manager(reopened.clone(), &project, &settings);
        let result = LaunchIntent::claim_for_goal(
            leases.clone(),
            successor.clone(),
            goal.revision,
            "controller",
        )
        .await;
        assert!(matches!(result,
            Err(LaunchIntentError::GoalClaim(GoalWorkError::PreviousRunUnsettled(run))) if run == first_run
        ));
        assert!(reopened
            .get_run_intent(&reopened_access, &successor)
            .await
            .unwrap()
            .is_none());
        assert!(reopened
            .get_lease(&reopened_access, &successor.lease_key())
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            intent_record(&reopened, &project, &first_run).await.state,
            IntentState::Dispatched
        );

        winner.terminal(now_ms()).await.unwrap();
        assert_eq!(
            reopened
                .prune_settled_run_intents(&reopened_access, i64::MAX)
                .await
                .unwrap(),
            1
        );
        let (mut next, _) =
            LaunchIntent::claim_for_goal(leases, successor.clone(), goal.revision, "controller")
                .await
                .unwrap();
        assert_eq!(next.run(), &successor);
        assert_eq!(next.state(), IntentState::Persisted);
        let claimed = refact_work_core::store::goals::GoalWork {
            last_attempt: 2,
            ..goal.clone()
        };
        assert_eq!(
            reopened
                .get_goal_work(&reopened_access, &key)
                .await
                .unwrap(),
            Some(claimed)
        );

        // Release the lease without a terminal transition to simulate an interrupted launch.
        assert!(next.renewal.shutdown().await.unwrap());
        drop(next);
        let fresh = open().await;
        use super::super::reconcile::{
            InspectionReason, LaunchEvidence, ReconcileTrigger, Reconciler, ReconcilerSetup,
        };
        let reconciler = Reconciler::new(
            fresh.clone(),
            &ReconcilerSetup {
                project: ProjectKey::new(&project),
                instance_id: "restart".into(),
                settings: settings.clone(),
                evidence: Arc::new(|_| LaunchEvidence::unknown()),
                start: Arc::new(|run, _| {
                    Box::pin(async move { panic!("unexpected replay: {run}") })
                }),
            },
        )
        .unwrap();
        let report = reconciler
            .reconcile(ReconcileTrigger::Startup, now_ms())
            .await;
        assert!(report.failed.is_empty(), "{report:?}");
        assert!(report.started.is_empty(), "{report:?}");
        let [inspection] = report.needs_inspection.as_slice() else {
            panic!("{report:?}")
        };
        assert_eq!(inspection.run, successor);
        assert_eq!(
            inspection.reason,
            InspectionReason::NoAuthorizedResumePolicy
        );
        assert_eq!(
            intent_record(&fresh, &project, &successor).await.state,
            IntentState::Persisted
        );
    }

    #[tokio::test]
    async fn an_adopted_claim_reclaims_the_lease_a_cancelled_claim_stranded() {
        use serde_json::json;
        let settings = settings();
        let store = store(&settings).await;
        let project = project_id();
        let access = store.authorize(ProjectKey::new(&project));
        let key = WorkKey::goal(format!("stranded-{}", Uuid::new_v4()));
        let goal = store
            .import_goal_work(&access, &key, "controller", json!({"stage": "ready"}))
            .await
            .unwrap();
        let leases = manager(store.clone(), &project, &settings);
        let run = key.run(1);
        // A claim cancelled after acquiring the lease and before recording the attempt.
        let stranded = leases
            .acquire(&run_lease_key(&run), now_ms())
            .await
            .unwrap();
        assert!(
            matches!(
                LaunchIntent::claim_for_goal(
                    leases.clone(),
                    run.clone(),
                    goal.revision,
                    "controller"
                )
                .await,
                Err(LaunchIntentError::Lease(LeaseError::Held(_)))
            ),
            "an ordinary claim never seizes a held lease"
        );
        let mut owner =
            GoalRunOwner::claim(leases.clone(), run.clone(), goal.revision, "controller")
                .await
                .expect("the stranded lease of this engine is reclaimed");
        assert_ne!(
            store
                .get_lease(&access, &run_lease_key(&run))
                .await
                .unwrap()
                .unwrap()
                .owner_token,
            stranded.owner_token
        );
        assert!(
            matches!(
                GoalRunOwner::claim(leases.clone(), run.clone(), goal.revision, "controller").await,
                Err(LaunchIntentError::GoalClaim(GoalWorkError::Invalid(_)))
            ),
            "a live owner in this engine is never reclaimed"
        );
        owner.settle().await.unwrap();
        assert!(!live_goal_runs().contains(&run));
    }

    async fn claimed_goal_attempt(
        name: &str,
    ) -> (
        Arc<CoordinationStore>,
        String,
        Arc<LeaseManager>,
        RunKey,
        GoalRunOwner,
    ) {
        use serde_json::json;
        let settings = settings();
        let store = store(&settings).await;
        let project = project_id();
        let access = store.authorize(ProjectKey::new(&project));
        let key = WorkKey::goal(format!("{name}-{}", Uuid::new_v4()));
        let goal = store
            .import_goal_work(&access, &key, "controller", json!({"stage": "ready"}))
            .await
            .unwrap();
        let leases = manager(store.clone(), &project, &settings);
        let run = key.run(1);
        let mut owner =
            GoalRunOwner::claim(leases.clone(), run.clone(), goal.revision, "controller")
                .await
                .unwrap();
        owner.acknowledge_for_execution().await.unwrap();
        (store, project, leases, run, owner)
    }

    #[tokio::test]
    async fn a_cancelled_settlement_keeps_no_live_mark() {
        let (_store, _project, _leases, run, mut owner) =
            claimed_goal_attempt("cancelled-settle").await;
        assert!(live_goal_runs().contains(&run));
        {
            let mut settling = Box::pin(owner.settle());
            let _ = futures::poll!(&mut settling);
        }
        assert!(
            !live_goal_runs().contains(&run),
            "a settlement dropped mid-write must not leave a live mark that blocks reclaiming"
        );
    }

    #[tokio::test]
    async fn an_interrupted_attempt_hold_dropped_before_settling_is_reclaimed() {
        let (store, project, leases, run, owner) = claimed_goal_attempt("dropped-hold").await;
        drop(owner);
        assert!(!live_goal_runs().contains(&run));
        let held = hold_interrupted_goal_attempt(&leases, &run)
            .await
            .unwrap()
            .expect("the abandoned attempt is held for settlement");
        assert!(
            hold_interrupted_goal_attempt(&leases, &run).await.is_err(),
            "a live hold is never reclaimed from under it"
        );
        drop(held);
        hold_interrupted_goal_attempt(&leases, &run)
            .await
            .unwrap()
            .expect("a dropped hold is reclaimable")
            .settle()
            .await
            .unwrap();
        assert_eq!(
            intent_record(&store, &project, &run).await.state,
            IntentState::Terminal
        );
        assert!(hold_interrupted_goal_attempt(&leases, &run)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn dropped_renewal_stops_renewing_and_lease_expires() {
        let project = project_id();
        let settings = CoordinationSettings {
            lease_ttl_ms: 80,
            lease_renew_interval_ms: 10,
            ..CoordinationSettings::default()
        };
        let store = store(&settings).await;
        let leases = manager(store, &project, &settings);
        let run = run("agent-5", 1);
        let holder = leases
            .acquire(&run_lease_key(&run), now_ms())
            .await
            .unwrap();
        let renewal = LeaseRenewal::spawn(leases.clone(), holder);
        drop(renewal);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let stale = leases
            .inspect(&run_lease_key(&run), now_ms())
            .await
            .unwrap()
            .unwrap();
        assert!(stale.expired_for_ms > 0);
    }

    #[tokio::test]
    async fn concurrent_slot_settlement_transitions_once_and_later_boundaries_are_noops() {
        let project = project_id();
        let settings = settings();
        let store = store(&settings).await;
        let leases = manager(store.clone(), &project, &settings);
        let run_key = run("slot-concurrent", 1);
        let intent = LaunchIntent::persist(leases.clone(), run_key.clone(), NOW_MS)
            .await
            .unwrap();
        let slot = LaunchIntentSlot::with_intent(intent);
        let first = slot.clone();
        let second = slot.clone();

        tokio::join!(first.settle(), second.settle());
        slot.dispatched().await;

        assert!(slot.is_empty());
        assert_eq!(
            intent_record(&store, &project, &run_key).await.state,
            IntentState::Terminal
        );
        assert!(leases
            .inspect(&run_lease_key(&run_key), NOW_MS + 3)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn acknowledged_before_dispatched_does_not_panic_and_settles() {
        let project = project_id();
        let settings = settings();
        let store = store(&settings).await;
        let leases = manager(store.clone(), &project, &settings);
        let run_key = run("slot-out-of-order", 1);
        let intent = LaunchIntent::persist(leases, run_key.clone(), NOW_MS)
            .await
            .unwrap();
        let slot = LaunchIntentSlot::with_intent(intent);

        slot.acknowledged().await;
        assert_eq!(
            intent_record(&store, &project, &run_key).await.state,
            IntentState::Acknowledged
        );
        slot.settle().await;
        assert_eq!(
            intent_record(&store, &project, &run_key).await.state,
            IntentState::Terminal
        );
    }

    #[tokio::test]
    async fn background_agent_run_key_matches_reconciliation_record_lookup() {
        let project = project_id();
        let settings = settings();
        let store = store(&settings).await;
        let leases = manager(store.clone(), &project, &settings);
        let run_key = run("agent-roundtrip", 7);
        let intent = LaunchIntent::persist(leases, run_key.clone(), NOW_MS)
            .await
            .unwrap();
        assert_eq!(
            intent.run().work.runtime,
            refact_work_core::RuntimeKind::BackgroundAgent
        );
        assert_eq!(intent.run().work.id, "agent-roundtrip");
        assert_eq!(intent.run().attempt, 7);
        assert_eq!(intent_record(&store, &project, &run_key).await.run, run_key);
        intent.terminal(NOW_MS + 1).await.unwrap();
    }
}
