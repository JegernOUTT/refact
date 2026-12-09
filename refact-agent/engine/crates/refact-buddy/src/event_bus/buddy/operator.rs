use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::Duration;

use refact_buddy_core::operator_types::{WorkItem, OPERATOR_SCHEMA_VERSION_V1};
use refact_runtime_api::event_bus::{GapReason, Topic};
use serde::Serialize;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use super::common::{self, TopicWriter, COALESCE};
use crate::app_state::AppState;
use crate::buddy::editorial::Counters;
use crate::buddy::events::BuddyEvent;
use crate::buddy::operator_store::{Page, Stored};
use crate::buddy::outcome_runtime::OutcomeRuntime;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::buddy_editorial::editorial_metrics;
use crate::http::routers::v1::buddy_operator::{
    operator_status_with_runtime, OperatorEnvelope, OperatorStatus,
};
use crate::http::routers::v1::buddy_supervision::{
    bound_status, supervision_context, BoundSupervisionStatus, SupervisionContext,
};

#[cfg(test)]
#[path = "operator/tests.rs"]
mod tests;

/// Home "needs you" panel size (GUI `HOME_SAVED_LIMIT`).
pub(crate) const HOME_SAVED_LIMIT: usize = 3;
/// Home "delivered" scan size (GUI `HOME_DELIVERED_SCAN`).
pub(crate) const HOME_DELIVERED_SCAN: usize = 10;
/// Upper bound of `recent_changes`; older changes move `changes_floor` forward.
pub(crate) const RECENT_CHANGES_CAP: usize = 64;
/// Upper bound of published mandates; more sets `truncated`.
pub(crate) const MANDATES_CAP: usize = 50;
const SNOOZE_DEADLINE_SLACK: Duration = Duration::from_millis(50);

type WorkEnvelope = OperatorEnvelope<Vec<Stored<WorkItem>>>;

#[derive(Serialize)]
struct HomePanels {
    needs_you: WorkEnvelope,
    delivered: WorkEnvelope,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct RecentChange {
    work_id: Option<String>,
    change_seq: u64,
}

/// `buddy.operator` body. `status` is the operator status; `change_seq`,
/// `changes_floor` and `recent_changes` are the invalidation state for the explicit
/// per-work lookups: every store change with a sequence above `changes_floor` is listed
/// (at most [`RECENT_CHANGES_CAP`]); a `null` work id is a change no single work item owns.
#[derive(Serialize)]
struct OperatorBody<'a> {
    status: &'a OperatorStatus,
    home: &'a Option<HomePanels>,
    home_failed: bool,
    change_seq: u64,
    changes_floor: u64,
    recent_changes: Vec<&'a RecentChange>,
}

#[derive(Serialize)]
struct MandateEntry {
    mandate_id: String,
    status: Option<BoundSupervisionStatus>,
}

/// `buddy.supervision` body; mandates are capped at [`MANDATES_CAP`]. `privileged` is
/// true only when the worker requires the operator credential; otherwise the owner,
/// mandates and their statuses are never published.
#[derive(Serialize)]
struct SupervisionBody {
    privileged: bool,
    context: SupervisionContext,
    mandates: Vec<MandateEntry>,
    truncated: bool,
}

/// `buddy.editorial` body; metrics are published only when `privileged`.
#[derive(Serialize)]
struct EditorialBody {
    privileged: bool,
    metrics: Option<Counters>,
}

#[derive(Default)]
pub(crate) struct Journal {
    runtime: Option<OutcomeRuntime>,
    high_water: u64,
    floor: u64,
    recent: VecDeque<RecentChange>,
}

impl Journal {
    fn reset(&mut self, runtime: Option<OutcomeRuntime>, high_water: u64) {
        self.runtime = runtime;
        self.high_water = high_water;
        self.floor = high_water;
        self.recent.clear();
    }

    pub(crate) fn absorb(&mut self, high_water: u64, mut changes: Vec<(Option<String>, u64)>) {
        if high_water <= self.high_water {
            return;
        }
        changes.retain(|(_, seq)| *seq > self.high_water && *seq <= high_water);
        if high_water - self.high_water > RECENT_CHANGES_CAP as u64
            || changes.len() > RECENT_CHANGES_CAP
        {
            self.high_water = high_water;
            self.floor = high_water;
            self.recent.clear();
            return;
        }
        changes.sort_by_key(|(_, seq)| *seq);
        for (work_id, change_seq) in changes {
            self.recent.retain(|entry| entry.work_id != work_id);
            self.recent.push_back(RecentChange {
                work_id,
                change_seq,
            });
        }
        let mut sorted: Vec<_> = self.recent.drain(..).collect();
        sorted.sort_by_key(|entry| entry.change_seq);
        self.recent = sorted.into();
        while self.recent.len() > RECENT_CHANGES_CAP {
            if let Some(dropped) = self.recent.pop_front() {
                self.floor = self.floor.max(dropped.change_seq);
            }
        }
        self.high_water = high_water;
    }
}

#[derive(Clone, Copy, Default)]
struct Dirty {
    reset: Option<GapReason>,
    status: bool,
    home: bool,
    supervision: bool,
    mandates: bool,
    editorial: bool,
}

impl Dirty {
    fn all() -> Self {
        Self {
            reset: None,
            status: true,
            home: true,
            supervision: true,
            mandates: true,
            editorial: true,
        }
    }

    fn store() -> Self {
        Self {
            home: true,
            mandates: true,
            editorial: true,
            ..Self::default()
        }
    }

    fn merge(&mut self, other: Self) {
        self.reset = other.reset.or(self.reset);
        self.status |= other.status;
        self.home |= other.home;
        self.supervision |= other.supervision;
        self.mandates |= other.mandates;
        self.editorial |= other.editorial;
    }

    fn any(&self) -> bool {
        self.status || self.home || self.supervision || self.mandates || self.editorial
    }

    fn fenced(reason: GapReason) -> Self {
        Self {
            reset: Some(reason),
            ..Self::all()
        }
    }
}

struct Producer {
    gcx: Weak<GlobalContext>,
    operator: TopicWriter,
    supervision: TopicWriter,
    editorial: TopicWriter,
    journal: Journal,
    generation: u64,
    status: Option<OperatorStatus>,
    status_bytes: Option<Vec<u8>>,
    home: Option<HomePanels>,
    home_failed: bool,
    snooze_deadline: Option<Instant>,
    context_bytes: Option<Vec<u8>>,
    mandates: Vec<MandateEntry>,
    truncated: bool,
}

struct Triggers {
    cancel: tokio_util::sync::CancellationToken,
    buddy_events: Option<broadcast::Receiver<BuddyEvent>>,
    workspace: Option<broadcast::Receiver<()>>,
    trajectories: Option<broadcast::Receiver<crate::chat::TrajectoryEvent>>,
    lifecycle: Option<watch::Receiver<u64>>,
    agents: Option<watch::Receiver<()>>,
    changes: Option<watch::Receiver<u64>>,
}

pub(super) fn start(gcx: &Arc<GlobalContext>) {
    let mut lifecycle = crate::buddy::operator_runtime::subscribe_operator_lifecycle();
    lifecycle.borrow_and_update();
    let mut agents = gcx.app_state(gcx.clone()).agents.subscribe_revisions();
    agents.borrow_and_update();
    let triggers = Triggers {
        cancel: gcx.client_state.cancellation(),
        buddy_events: gcx.buddy_events_tx.as_ref().map(|tx| tx.subscribe()),
        workspace: gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe()),
        trajectories: gcx.trajectory_events_tx.as_ref().map(|tx| tx.subscribe()),
        lifecycle: Some(lifecycle),
        agents: Some(agents),
        changes: None,
    };
    crate::buddy::slot::bus_tasks(&gcx.buddy)
        .spawn(run(Producer::new(common::weak(gcx)), triggers));
}

impl Producer {
    fn new(gcx: Weak<GlobalContext>) -> Self {
        Self {
            gcx,
            operator: TopicWriter::new(Topic::BuddyOperator),
            supervision: TopicWriter::new(Topic::BuddySupervision),
            editorial: TopicWriter::new(Topic::BuddyEditorial),
            journal: Journal::default(),
            generation: 0,
            status: None,
            status_bytes: None,
            home: None,
            home_failed: false,
            snooze_deadline: None,
            context_bytes: None,
            mandates: Vec::new(),
            truncated: false,
        }
    }

    fn change_receiver(&self) -> Option<watch::Receiver<u64>> {
        self.journal
            .runtime
            .as_ref()
            .map(OutcomeRuntime::subscribe_changes)
    }

    async fn recompute(&mut self, dirty: Dirty) -> bool {
        let Some(gcx) = self.gcx.upgrade() else {
            return false;
        };
        if common::shutdown(&gcx) {
            return false;
        }
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut dirty = dirty;
        let (status, runtime) = operator_status_with_runtime(&app).await;
        let status_bytes = serde_json::to_vec(&status).ok();
        let same_runtime = match (&self.journal.runtime, &runtime) {
            (Some(old), Some(new)) => old.same_owner(new),
            (None, None) => true,
            _ => false,
        };
        if !same_runtime {
            if self.status.is_some() {
                self.reset_topics(GapReason::EpochChanged);
            }
            let high_water = runtime
                .as_ref()
                .map(|runtime| *runtime.subscribe_changes().borrow())
                .unwrap_or(0);
            self.journal.reset(runtime.clone(), high_water);
            self.generation += 1;
            dirty.merge(Dirty::all());
        }
        if status_bytes != self.status_bytes {
            self.status_bytes = status_bytes;
            dirty.supervision = true;
            dirty.editorial = true;
        }
        self.status = Some(status);
        if let Some(runtime) = runtime.as_ref() {
            let high_water = *runtime.subscribe_changes().borrow();
            if high_water > self.journal.high_water {
                let after = self.journal.high_water;
                let mut changes = runtime
                    .read(move |store| store.work_changes_after(after, RECENT_CHANGES_CAP + 1))
                    .await
                    .unwrap_or_else(|_| vec![(None, high_water)]);
                changes.extend(
                    runtime
                        .change_hints_after(after)
                        .into_iter()
                        .map(|(work_id, seq)| (Some(work_id), seq)),
                );
                self.journal.absorb(high_water, changes);
                dirty.home = true;
            }
        }
        if dirty.home {
            self.refresh_home(runtime.as_ref()).await;
        }
        self.publish_operator(&gcx);
        if dirty.supervision || dirty.mandates {
            self.publish_supervision(&gcx, &app, dirty.mandates).await;
        }
        if dirty.editorial {
            self.publish_editorial(&gcx, &app).await;
        }
        true
    }

    async fn refresh_home(&mut self, runtime: Option<&OutcomeRuntime>) {
        self.snooze_deadline = None;
        let Some(runtime) = runtime else {
            self.home = None;
            self.home_failed = false;
            return;
        };
        if let Ok(Some(until)) = runtime.read(|store| store.earliest_active_snooze()).await {
            let wait = (until - chrono::Utc::now()).to_std().unwrap_or_default();
            self.snooze_deadline = Some(Instant::now() + wait + SNOOZE_DEADLINE_SLACK);
        }
        let project = runtime.project();
        let needs_you = runtime
            .search_work_with_attention(
                None,
                HOME_SAVED_LIMIT,
                Some("needs_you".into()),
                None,
                Some("unsnoozed".into()),
            )
            .await;
        let delivered = runtime
            .search_work_with_attention(
                None,
                HOME_DELIVERED_SCAN,
                Some("delivered".into()),
                None,
                Some("all".into()),
            )
            .await;
        let envelope = |page: Page<Stored<WorkItem>>| WorkEnvelope {
            schema_version: OPERATOR_SCHEMA_VERSION_V1,
            project: project.clone(),
            data: page.entries,
            next_cursor: page.next_after,
        };
        match (needs_you, delivered) {
            (Ok(needs_you), Ok(delivered)) => {
                self.home = Some(HomePanels {
                    needs_you: envelope(needs_you),
                    delivered: envelope(delivered),
                });
                self.home_failed = false;
            }
            _ => {
                self.home = None;
                self.home_failed = true;
            }
        }
    }

    fn publish_operator(&mut self, gcx: &GlobalContext) {
        let Some(status) = self.status.as_ref() else {
            return;
        };
        let body = OperatorBody {
            status,
            home: &self.home,
            home_failed: self.home_failed,
            change_seq: self.journal.high_water,
            changes_floor: self.journal.floor,
            recent_changes: self.journal.recent.iter().collect(),
        };
        if self.operator.replace(gcx, &body).is_err() {
            self.operator.fail(gcx);
        }
    }

    async fn publish_supervision(&mut self, gcx: &GlobalContext, app: &AppState, mandates: bool) {
        let owner = crate::buddy::operator_runtime::bus_operator_identity(app);
        let context = supervision_context(app, owner.clone()).await;
        let context_bytes = serde_json::to_vec(&context).ok();
        if mandates || context_bytes != self.context_bytes {
            self.context_bytes = context_bytes;
            let (entries, truncated) = match owner.as_ref() {
                Some(_) => mandate_statuses(app).await,
                None => (Vec::new(), false),
            };
            self.mandates = entries;
            self.truncated = truncated;
        }
        let body = SupervisionBody {
            privileged: owner.is_some(),
            context,
            mandates: std::mem::take(&mut self.mandates),
            truncated: self.truncated,
        };
        if self.supervision.replace(gcx, &body).is_err() {
            self.supervision.fail(gcx);
        }
        self.mandates = body.mandates;
    }

    async fn publish_editorial(&mut self, gcx: &GlobalContext, app: &AppState) {
        let body = EditorialBody {
            privileged: crate::buddy::operator_runtime::bus_operator_identity(app).is_some(),
            metrics: editorial_metrics(app).await,
        };
        if self.editorial.replace(gcx, &body).is_err() {
            self.editorial.fail(gcx);
        }
    }

    fn reset_topics(&self, reason: GapReason) {
        if let Some(gcx) = self.gcx.upgrade() {
            self.operator.reset(&gcx, reason);
            self.supervision.reset(&gcx, reason);
            self.editorial.reset(&gcx, reason);
        }
    }
}

async fn mandate_statuses(app: &AppState) -> (Vec<MandateEntry>, bool) {
    let Ok(runtime) = crate::buddy::operator_runtime::runtime(
        app,
        crate::buddy::operator_runtime::OperatorCapability::Supervision,
    )
    .await
    else {
        return (Vec::new(), false);
    };
    let Ok(mut ids) = runtime
        .read(|store| store.latest_document_ids(crate::buddy::supervision::LINKS, MANDATES_CAP + 1))
        .await
    else {
        return (Vec::new(), false);
    };
    let truncated = ids.len() > MANDATES_CAP;
    ids.truncate(MANDATES_CAP);
    let mut entries = Vec::with_capacity(ids.len());
    for mandate_id in ids {
        let status = bound_status(app, &runtime, mandate_id.clone()).await.ok();
        entries.push(MandateEntry {
            mandate_id,
            status,
        });
    }
    (entries, truncated)
}

impl Producer {
    fn watched_chats(&self) -> std::collections::HashSet<String> {
        self.mandates
            .iter()
            .filter_map(|entry| entry.status.as_ref())
            .flat_map(BoundSupervisionStatus::chat_ids)
            .collect()
    }
}

impl Triggers {
    async fn next(
        &mut self,
        snooze_deadline: Option<Instant>,
        watched: &std::collections::HashSet<String>,
    ) -> Option<Dirty> {
        tokio::select! {
            _ = self.cancel.cancelled() => None,
            event = recv_buddy(&mut self.buddy_events) => Some(event),
            () = recv_signal(&mut self.workspace) => Some(Dirty::fenced(GapReason::EpochChanged)),
            () = recv_trajectory(&mut self.trajectories, watched) => Some(Dirty { mandates: true, ..Dirty::default() }),
            () = watch_changed(&mut self.lifecycle) => Some(Dirty::all()),
            () = watch_changed(&mut self.agents) => Some(Dirty { mandates: true, ..Dirty::default() }),
            () = watch_changed(&mut self.changes) => Some(Dirty::store()),
            () = wait_deadline(snooze_deadline) => Some(Dirty { home: true, ..Dirty::default() }),
        }
    }

    fn drain(&mut self, watched: &std::collections::HashSet<String>) -> Dirty {
        let mut dirty = Dirty::default();
        if let Some(receiver) = self.buddy_events.as_mut() {
            loop {
                match receiver.try_recv() {
                    Ok(event) => dirty.merge(buddy_dirty(&event)),
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {
                        dirty.merge(Dirty::fenced(GapReason::SourceLag))
                    }
                    Err(_) => break,
                }
            }
        }
        if let Some(receiver) = self.workspace.as_mut() {
            while matches!(
                receiver.try_recv(),
                Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_))
            ) {
                dirty.merge(Dirty::fenced(GapReason::EpochChanged));
            }
        }
        if let Some(receiver) = self.trajectories.as_mut() {
            loop {
                match receiver.try_recv() {
                    Ok(event) if watched.contains(&event.id) => dirty.mandates = true,
                    Ok(_) => {}
                    Err(broadcast::error::TryRecvError::Lagged(_)) => dirty.mandates = true,
                    Err(_) => break,
                }
            }
        }
        if take_change(&mut self.lifecycle) {
            dirty.merge(Dirty::all());
        }
        if take_change(&mut self.agents) {
            dirty.mandates = true;
        }
        if take_change(&mut self.changes) {
            dirty.merge(Dirty::store());
        }
        dirty
    }
}

fn buddy_dirty(event: &BuddyEvent) -> Dirty {
    match event {
        BuddyEvent::ServiceChanged => Dirty::all(),
        BuddyEvent::SettingsChanged {
            ..
        }
        | BuddyEvent::PulseUpdated {
            ..
        } => Dirty {
            status: true,
            supervision: true,
            editorial: true,
            ..Dirty::default()
        },
        _ => Dirty::default(),
    }
}

fn take_change<T>(receiver: &mut Option<watch::Receiver<T>>) -> bool {
    let Some(rx) = receiver.as_mut() else {
        return false;
    };
    match rx.has_changed() {
        Ok(true) => {
            rx.borrow_and_update();
            true
        }
        Ok(false) => false,
        Err(_) => {
            *receiver = None;
            false
        }
    }
}

async fn recv_buddy(rx: &mut Option<broadcast::Receiver<BuddyEvent>>) -> Dirty {
    loop {
        let Some(receiver) = rx.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.recv().await {
            Ok(event) => {
                let dirty = buddy_dirty(&event);
                if dirty.any() {
                    return dirty;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                return Dirty::fenced(GapReason::SourceLag)
            }
            Err(broadcast::error::RecvError::Closed) => *rx = None,
        }
    }
}

async fn recv_signal(rx: &mut Option<broadcast::Receiver<()>>) {
    loop {
        let Some(receiver) = rx.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.recv().await {
            Ok(()) | Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => *rx = None,
        }
    }
}

async fn recv_trajectory(
    rx: &mut Option<broadcast::Receiver<crate::chat::TrajectoryEvent>>,
    watched: &std::collections::HashSet<String>,
) {
    loop {
        let Some(receiver) = rx.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.recv().await {
            Ok(event) if watched.contains(&event.id) => return,
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => return,
            Err(broadcast::error::RecvError::Closed) => *rx = None,
        }
    }
}

async fn watch_changed<T>(rx: &mut Option<watch::Receiver<T>>) {
    loop {
        let Some(receiver) = rx.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.changed().await {
            Ok(()) => return,
            Err(_) => *rx = None,
        }
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

async fn run(mut producer: Producer, mut triggers: Triggers) {
    let mut dirty = Dirty::all();
    let mut subscribed_generation = 0;
    loop {
        let running = tokio::select! {
            biased;
            _ = triggers.cancel.cancelled() => false,
            running = producer.recompute(dirty) => running,
        };
        if !running {
            break;
        }
        if subscribed_generation != producer.generation {
            subscribed_generation = producer.generation;
            triggers.changes = producer.change_receiver().map(|mut receiver| {
                receiver.borrow_and_update();
                receiver
            });
        }
        if triggers
            .changes
            .as_ref()
            .is_some_and(|receiver| *receiver.borrow() > producer.journal.high_water)
        {
            take_change(&mut triggers.changes);
            dirty = Dirty::store();
            continue;
        }
        let watched = producer.watched_chats();
        let Some(first) = triggers.next(producer.snooze_deadline, &watched).await else {
            break;
        };
        dirty = first;
        if let Some(reason) = dirty.reset.take() {
            producer.reset_topics(reason);
        }
        tokio::select! {
            _ = triggers.cancel.cancelled() => break,
            _ = tokio::time::sleep(COALESCE) => {}
        }
        dirty.merge(triggers.drain(&watched));
        if let Some(reason) = dirty.reset.take() {
            producer.reset_topics(reason);
        }
    }
    producer.reset_topics(GapReason::SourceLag);
}
