use crate::buddy::slot::BuddySlotExt;
use std::future::pending;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use refact_runtime_api::event_bus::{GapReason, Topic};
use serde::Serialize;
use tokio::sync::{broadcast, watch};
use tokio::time::{sleep_until, Instant};

use super::common::{shutdown, weak, TopicWriter, COALESCE};
use crate::buddy::actor::redact_sensitive;
use crate::buddy::briefing::{assemble_briefing, load_briefing, BuddyBriefing};
use crate::buddy::conversation_ledger::{
    list_all_buddy_conversations_with_diagnostics, LedgerDiagnostics,
};
use crate::buddy::diagnostics::DiagnosticContext;
use crate::buddy::events::BuddyEvent;
use crate::buddy::operator_runtime::{bound_project_root, BuddyRootScope};
use crate::buddy::outcome_runtime::OutcomeRuntime;
use crate::buddy::receipts::{load_receipts, BuddyReceipt};
use crate::buddy::settings::{storage_metadata, BuddySettings, BuddyStorageMetadata};
use crate::buddy::snapshot::{BuddySnapshot, ChatReactionDebug};
use crate::buddy::types::{
    BuddyActivity, BuddyConversationEntry, BuddyDraft, BuddyOpportunity, BuddyPulse,
    BuddyRuntimeEvent, BuddySpeechItem, BuddyState, DraftKind, SpeechDecisionRecord,
};
use crate::global_context::GlobalContext;

const HISTORY_CAP: usize = 50;
const CONVERSATION_CAP: usize = 100;
const BATCH_CAP: usize = 64;
const DELTA_BYTES_CAP: usize = 240 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Authority {
    #[default]
    Legacy,
    WorkItems,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Service {
    Ready,
    Uninitialized,
}

#[derive(Default, Serialize)]
struct Conversations {
    entries: Vec<BuddyConversationEntry>,
    diagnostics: LedgerDiagnostics,
    #[serde(skip)]
    truncated: bool,
}

#[derive(Default, Serialize)]
struct Receipts {
    receipts: Vec<BuddyReceipt>,
    next_after: Option<u64>,
    authority: Authority,
}

#[derive(Default, Serialize)]
struct Opportunities {
    opportunities: Vec<BuddyOpportunity>,
    next_after: Option<u64>,
    authority: Authority,
}

#[derive(Default, Serialize)]
struct Briefing {
    briefing: Option<BuddyBriefing>,
    authority: Authority,
}

#[derive(Clone, Serialize)]
struct DraftMetadata {
    id: String,
    kind: DraftKind,
    title: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

impl From<BuddyDraft> for DraftMetadata {
    fn from(draft: BuddyDraft) -> Self {
        Self {
            id: draft.id,
            kind: draft.kind,
            title: redact_sensitive(&draft.title),
            created_at: draft.created_at,
            expires_at: draft.expires_at,
        }
    }
}

#[derive(Serialize)]
struct Snapshot {
    enabled: bool,
    state: BuddyState,
    settings: BuddySettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    storage: Option<BuddyStorageMetadata>,
    recent_diagnostics: Vec<DiagnosticContext>,
    runtime_queue: Vec<BuddyRuntimeEvent>,
    now_playing: Option<BuddyRuntimeEvent>,
    active_speech: Option<BuddySpeechItem>,
    pulse: BuddyPulse,
    opportunities: Vec<BuddyOpportunity>,
    active_drafts: Vec<DraftMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_reaction_debug: Option<ChatReactionDebug>,
}

fn redact_diagnostic(ctx: &mut DiagnosticContext) {
    ctx.error_message = redact_sensitive(&ctx.error_message);
    ctx.source_file = ctx.source_file.as_deref().map(redact_sensitive);
    ctx.tool_name = ctx.tool_name.as_deref().map(redact_sensitive);
    ctx.model_id = ctx.model_id.as_deref().map(redact_sensitive);
}

fn redact_speech_decisions(records: &mut [SpeechDecisionRecord]) {
    for record in records {
        record.preview.clear();
        record.source.clear();
    }
}

fn project_speech(speech: BuddySpeechItem) -> BuddySpeechItem {
    if !speech.editorial_delivery_required {
        return speech;
    }
    BuddySpeechItem {
        editorial_delivery_required: true,
        id: speech.id,
        text: String::new(),
        mood: String::new(),
        scope: speech.scope,
        persistent: speech.persistent,
        ttl_seconds: speech.ttl_seconds,
        dedupe_key: None,
        speech_intent: None,
        created_at: speech.created_at,
        controls: Vec::new(),
        chat_id: speech.chat_id,
    }
}

impl From<BuddySnapshot> for Snapshot {
    fn from(snapshot: BuddySnapshot) -> Self {
        let BuddySnapshot {
            enabled,
            mut state,
            settings,
            storage,
            mut recent_diagnostics,
            runtime_queue,
            now_playing,
            active_speech,
            pulse,
            opportunities,
            active_drafts,
            chat_reaction_debug,
        } = snapshot;
        for ctx in &mut recent_diagnostics {
            redact_diagnostic(ctx);
        }
        redact_speech_decisions(&mut state.speech_decisions);
        Self {
            enabled,
            state,
            settings,
            storage,
            recent_diagnostics,
            runtime_queue,
            now_playing,
            active_speech: active_speech.map(project_speech),
            pulse,
            opportunities,
            active_drafts: active_drafts.into_iter().map(DraftMetadata::from).collect(),
            chat_reaction_debug,
        }
    }
}

impl Snapshot {
    fn uninitialized(root: Option<&std::path::Path>) -> Self {
        Self {
            enabled: false,
            state: {
                let mut state = crate::buddy::state::default_buddy_state();
                state.identity.created_at.clear();
                state.semantic.last_active.clear();
                state
            },
            settings: BuddySettings::default(),
            storage: root.map(storage_metadata),
            recent_diagnostics: Vec::new(),
            runtime_queue: Vec::new(),
            now_playing: None,
            active_speech: None,
            pulse: BuddyPulse::default(),
            opportunities: Vec::new(),
            active_drafts: Vec::new(),
            chat_reaction_debug: None,
        }
    }
}

#[derive(Serialize)]
struct StateBody<'a> {
    enabled: bool,
    service: Service,
    snapshot: &'a Snapshot,
    speech_decisions: &'a [SpeechDecisionRecord],
    activities: &'a [BuddyActivity],
    diagnostics: &'a [DiagnosticContext],
    conversations: &'a Conversations,
    receipts: &'a Receipts,
    briefing: &'a Briefing,
    opportunities: &'a Opportunities,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(tag = "event_type")]
enum StateEvent {
    Batch {
        events: Vec<StateEvent>,
    },
    SpeechDecisionsUpdated {
        decisions: Vec<SpeechDecisionRecord>,
    },
    DraftCreated {
        draft: DraftMetadata,
    },
    DraftConsumed {
        draft_id: String,
        #[serde(flatten)]
        metadata: DraftRemovalMetadata,
    },
    DraftRemoved {
        draft_id: String,
        #[serde(flatten)]
        metadata: DraftRemovalMetadata,
    },
    #[serde(untagged)]
    Ordinary(BuddyEvent),
}

#[derive(Default, Serialize)]
struct DraftRemovalMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<DraftKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

#[derive(Default)]
struct Dirty {
    rebuild: bool,
    conversations: bool,
    receipts: bool,
    operator: bool,
    briefing: bool,
    diagnostics: bool,
    snapshot_only: bool,
    events: Vec<BuddyEvent>,
}

impl Dirty {
    fn actor(&mut self, event: BuddyEvent) {
        match event {
            BuddyEvent::ServiceChanged => self.rebuild = true,
            BuddyEvent::ConversationsChanged => self.conversations = true,
            BuddyEvent::ReceiptsChanged => self.receipts = true,
            BuddyEvent::BriefingChanged => self.briefing = true,
            BuddyEvent::DiagnosticsPersisted => self.diagnostics = true,
            _ if self.events.len() == BATCH_CAP => {
                self.events.clear();
                self.snapshot_only = true;
            }
            _ if !self.rebuild => self.events.push(event),
            _ => {}
        }
    }
}

#[derive(Default)]
struct Projection {
    root: Option<PathBuf>,
    owner: Option<Arc<()>>,
    runtime: Option<OutcomeRuntime>,
    conversations: Conversations,
    diagnostics: Vec<DiagnosticContext>,
    receipts: Receipts,
    briefing: Briefing,
    activities: Vec<BuddyActivity>,
    activities_truncated: bool,
    opportunities: Opportunities,
    drafts: Vec<DraftMetadata>,
    last: Option<serde_json::Value>,
}

fn sanitize_receipts(receipts: &mut [BuddyReceipt]) {
    for receipt in receipts {
        receipt.pre_image = None;
    }
}

impl Projection {
    async fn refresh(
        &mut self,
        gcx: &Arc<GlobalContext>,
        writer: &TopicWriter,
        operator_changes: &mut Option<watch::Receiver<u64>>,
        dirty: Dirty,
    ) -> Result<bool, String> {
        let roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone()).await;
        let (root, owner, storage, runtime, snapshot) = {
            let buddy = gcx.buddy.service().lock().await;
            if let Some(service) = buddy.as_ref().filter(|svc| {
                matches!(
                    bound_project_root(&svc.project_root, &roots),
                    BuddyRootScope::Bound(_)
                )
            }) {
                let runtime = service.outcome_runtime.clone().filter(|runtime| {
                    service.operator_features.storage
                        && !runtime.is_closed()
                        && runtime.project().canonical_root
                            == service.project_root.to_string_lossy()
                });
                (
                    Some(service.project_root.clone()),
                    Some(service.admission_identity()),
                    service.operator_features.storage,
                    runtime,
                    Some(service.snapshot()),
                )
            } else {
                let fallback = (buddy.is_none() && roots.len() == 1).then(|| roots[0].clone());
                (fallback, None, false, None, None)
            }
        };

        let identity_changed = self.root != root
            || match (&self.owner, &owner) {
                (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
                (None, None) => false,
                _ => true,
            };
        let runtime_changed = match (&self.runtime, &runtime) {
            (Some(previous), Some(current)) => !previous.same_owner(current),
            (None, None) => false,
            _ => true,
        };
        if identity_changed {
            if self.root.is_some() || self.owner.is_some() {
                writer.reset(gcx, GapReason::EpochChanged);
            }
            self.root = root;
            self.owner = owner;
            self.drafts.clear();
            self.last = None;
        }
        if runtime_changed {
            *operator_changes = runtime.as_ref().map(OutcomeRuntime::subscribe_changes);
            self.runtime = runtime;
        }
        let full = dirty.rebuild || identity_changed || runtime_changed;
        let mut snapshot = snapshot
            .map(Snapshot::from)
            .unwrap_or_else(|| Snapshot::uninitialized(self.root.as_deref()));
        let authority = if storage {
            Authority::WorkItems
        } else {
            Authority::Legacy
        };
        if full || dirty.conversations {
            self.conversations = match &self.root {
                Some(root) => {
                    let (mut entries, diagnostics) =
                        list_all_buddy_conversations_with_diagnostics(root, None).await;
                    let truncated = entries.len() > CONVERSATION_CAP;
                    entries.truncate(CONVERSATION_CAP);
                    for entry in &mut entries {
                        entry.title = redact_sensitive(&entry.title);
                    }
                    Conversations {
                        entries,
                        diagnostics,
                        truncated,
                    }
                }
                None => Conversations::default(),
            };
        }
        let now = chrono::Local::now();
        let today = now.format("%Y-%m-%d").to_string();
        if full || dirty.diagnostics {
            self.diagnostics = match &self.root {
                Some(root) => crate::buddy::storage::load_recent_diagnostics(root, 100).await?,
                None => Vec::new(),
            };
            for ctx in &mut self.diagnostics {
                redact_diagnostic(ctx);
            }
        }
        if storage {
            if full || dirty.operator {
                let (opportunities, receipts, activities, activities_truncated) =
                    match &self.runtime {
                        Some(runtime) => runtime
                            .read(|store| {
                                use crate::buddy::legacy_work::{
                                    activity_history_page, projection_page, receipt_history_page,
                                };
                                let (opportunities, next_after) =
                                    projection_page(store, None, HISTORY_CAP)?;
                                let opportunities = Opportunities {
                                    opportunities,
                                    next_after,
                                    authority: Authority::WorkItems,
                                };
                                let (mut receipts, next_after) =
                                    receipt_history_page(store, None, HISTORY_CAP)?;
                                sanitize_receipts(&mut receipts);
                                let receipts = Receipts {
                                    receipts,
                                    next_after,
                                    authority: Authority::WorkItems,
                                };
                                let (activities, next_after) =
                                    activity_history_page(store, None, HISTORY_CAP)?;
                                Ok((opportunities, receipts, activities, next_after.is_some()))
                            })
                            .await
                            .map_err(|error| error.to_string())?,
                        None => (
                            Opportunities {
                                authority,
                                ..Opportunities::default()
                            },
                            Receipts {
                                authority,
                                ..Receipts::default()
                            },
                            Vec::new(),
                            false,
                        ),
                    };
                self.opportunities = opportunities;
                self.receipts = receipts;
                self.activities = activities;
                self.activities_truncated = activities_truncated;
            }
            snapshot
                .opportunities
                .clone_from(&self.opportunities.opportunities);
            snapshot
                .state
                .opportunities
                .clone_from(&snapshot.opportunities);
            if full || dirty.operator || dirty.briefing {
                let mut briefing = self.runtime.as_ref().map(|_| {
                    assemble_briefing(
                        &snapshot.state,
                        &snapshot.pulse,
                        &snapshot.opportunities,
                        self.receipts.receipts.clone(),
                        today,
                    )
                });
                if let (Some(new), Some(old)) = (&mut briefing, &self.briefing.briefing) {
                    new.generated_at.clone_from(&old.generated_at);
                    if serde_json::to_vec(&*new).ok() != serde_json::to_vec(old).ok() {
                        new.generated_at = now.to_rfc3339();
                    }
                }
                self.briefing = Briefing {
                    briefing,
                    authority,
                };
            }
        } else {
            self.opportunities = Opportunities {
                opportunities: snapshot
                    .opportunities
                    .iter()
                    .take(HISTORY_CAP)
                    .cloned()
                    .collect(),
                next_after: None,
                authority,
            };
            self.activities = snapshot
                .state
                .recent_activities
                .iter()
                .take(HISTORY_CAP)
                .cloned()
                .collect();
            self.activities_truncated = snapshot.state.recent_activities.len() > HISTORY_CAP;
            if full || dirty.receipts {
                let mut receipts = match &self.root {
                    Some(root) if self.owner.is_some() => load_receipts(root).await,
                    _ => Vec::new(),
                };
                receipts.sort_by_key(|receipt| std::cmp::Reverse(receipt.created_at));
                receipts.truncate(HISTORY_CAP);
                sanitize_receipts(&mut receipts);
                self.receipts = Receipts {
                    receipts,
                    next_after: None,
                    authority,
                };
            }
            if full || dirty.briefing {
                let mut briefing = match &self.root {
                    Some(root) if self.owner.is_some() => load_briefing(root, Some(&today)).await,
                    _ => None,
                };
                if let Some(briefing) = &mut briefing {
                    sanitize_receipts(&mut briefing.receipts);
                }
                self.briefing = Briefing {
                    briefing,
                    authority,
                };
            }
        }
        let snapshot_only = full
            || dirty.snapshot_only
            || dirty.conversations
            || dirty.receipts
            || dirty.operator
            || dirty.briefing
            || dirty.diagnostics;
        let body = StateBody {
            enabled: snapshot.enabled,
            service: if self.owner.is_some() {
                Service::Ready
            } else {
                Service::Uninitialized
            },
            snapshot: &snapshot,
            speech_decisions: &snapshot.state.speech_decisions,
            activities: &self.activities,
            diagnostics: &self.diagnostics,
            conversations: &self.conversations,
            receipts: &self.receipts,
            briefing: &self.briefing,
            opportunities: &self.opportunities,
            truncated: self.conversations.truncated
                || self.activities_truncated
                || self.receipts.next_after.is_some()
                || self.opportunities.next_after.is_some()
                || snapshot.opportunities.len() > self.opportunities.opportunities.len(),
        };
        let has_edge_event = dirty.events.iter().any(|event| {
            matches!(
                event,
                BuddyEvent::NavigationRequest { .. } | BuddyEvent::OperatorSignal { .. }
            )
        });
        let body_value = serde_json::to_value(&body).map_err(|error| error.to_string())?;
        if self.last.as_ref() == Some(&body_value) && !has_edge_event {
            return Ok(true);
        }
        let edge_only = snapshot_only && !full && !dirty.snapshot_only;
        let event = if self.owner.is_none() || (snapshot_only && !edge_only) {
            None
        } else if edge_only {
            let events = dirty
                .events
                .into_iter()
                .filter(|event| {
                    matches!(
                        event,
                        BuddyEvent::NavigationRequest { .. } | BuddyEvent::OperatorSignal { .. }
                    )
                })
                .map(StateEvent::Ordinary)
                .collect::<Vec<_>>();
            (!events.is_empty()).then_some(StateEvent::Batch {
                events,
            })
        } else {
            project_events(dirty.events, storage, &snapshot, &self.drafts)
        };
        let current_roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone()).await;
        let buddy = gcx.buddy.service().lock().await;
        let same_owner = match (&self.owner, buddy.as_ref()) {
            (Some(owner), Some(service)) => service.has_admission_identity(owner),
            (None, None) => true,
            (None, Some(service)) => !matches!(
                bound_project_root(&service.project_root, &roots),
                BuddyRootScope::Bound(_)
            ),
            (Some(_), None) => false,
        };
        if current_roots != roots || !same_owner {
            writer.reset(gcx, GapReason::EpochChanged);
            self.last = None;
            return Ok(false);
        }
        self.drafts.clone_from(&snapshot.active_drafts);
        // A mixed burst publishes its authoritative snapshot before delivering edges.
        // Overflow and source lag drop edges rather than pretending replay was continuous.
        if let Some(event) = event {
            if serde_json::to_vec(&event).is_ok_and(|bytes| bytes.len() <= DELTA_BYTES_CAP) {
                if edge_only {
                    writer
                        .replace(gcx, &body_value)
                        .map_err(|error| format!("{error:?}"))?;
                }
                writer
                    .publish(gcx, &body_value, &event)
                    .map_err(|error| format!("{error:?}"))?;
                self.last = Some(body_value);
                return Ok(true);
            }
        }
        writer
            .replace(gcx, &body_value)
            .map_err(|error| format!("{error:?}"))?;
        self.last = Some(body_value);
        Ok(true)
    }
}

fn project_events(
    events: Vec<BuddyEvent>,
    storage: bool,
    snapshot: &Snapshot,
    drafts: &[DraftMetadata],
) -> Option<StateEvent> {
    let mut drafts = drafts.to_vec();
    let mut events: Vec<_> = events
        .into_iter()
        .filter_map(|event| {
            Some(match event {
                BuddyEvent::DraftCreated {
                    draft,
                } => {
                    let draft = DraftMetadata::from(draft);
                    drafts.push(draft.clone());
                    StateEvent::DraftCreated {
                        draft,
                    }
                }
                BuddyEvent::DraftRemoved {
                    ref draft_id,
                }
                | BuddyEvent::DraftConsumed {
                    ref draft_id,
                } => {
                    let metadata = drafts
                        .iter()
                        .rev()
                        .find(|draft| &draft.id == draft_id)
                        .map(|draft| DraftRemovalMetadata {
                            kind: Some(draft.kind),
                            title: Some(draft.title.clone()),
                        })
                        .unwrap_or_default();
                    if matches!(event, BuddyEvent::DraftRemoved { .. }) {
                        StateEvent::DraftRemoved {
                            draft_id: draft_id.clone(),
                            metadata,
                        }
                    } else {
                        StateEvent::DraftConsumed {
                            draft_id: draft_id.clone(),
                            metadata,
                        }
                    }
                }
                BuddyEvent::StateUpdated {
                    mut state,
                } => {
                    if storage {
                        state.opportunities.clone_from(&snapshot.opportunities);
                        state.suggestion_state.clear();
                        state.dismissed_history.clear();
                    }
                    redact_speech_decisions(&mut state.speech_decisions);
                    StateEvent::Ordinary(BuddyEvent::StateUpdated {
                        state,
                    })
                }
                BuddyEvent::SpeechDecisionsChanged => StateEvent::SpeechDecisionsUpdated {
                    decisions: snapshot.state.speech_decisions.clone(),
                },
                BuddyEvent::SpeechUpdated {
                    speech,
                } => StateEvent::Ordinary(BuddyEvent::SpeechUpdated {
                    speech: project_speech(speech),
                }),
                BuddyEvent::DiagnosticAdded {
                    mut diagnostic,
                } => {
                    redact_diagnostic(&mut diagnostic);
                    StateEvent::Ordinary(BuddyEvent::DiagnosticAdded {
                        diagnostic,
                    })
                }
                BuddyEvent::OpportunityProduced {
                    ..
                }
                | BuddyEvent::OpportunityResolved {
                    ..
                }
                | BuddyEvent::SuggestionAdded {
                    ..
                }
                | BuddyEvent::SuggestionDismissed {
                    ..
                } if storage => return None,
                other => StateEvent::Ordinary(other),
            })
        })
        .collect();
    match events.len() {
        0 => None,
        1 => events.pop(),
        _ => Some(StateEvent::Batch {
            events,
        }),
    }
}

async fn recv<T: Clone>(
    receiver: &mut Option<broadcast::Receiver<T>>,
) -> Result<T, broadcast::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

pub(super) fn start(gcx: &Arc<GlobalContext>) {
    let stop = gcx.client_state.cancellation();
    let context = weak(gcx);
    let mut buddy = gcx
        .buddy_events_tx
        .as_ref()
        .map(broadcast::Sender::subscribe);
    let mut workspace = gcx
        .workspace_changed_tx
        .as_ref()
        .map(broadcast::Sender::subscribe);
    let mut trajectory = gcx
        .trajectory_events_tx
        .as_ref()
        .map(broadcast::Sender::subscribe);
    crate::buddy::slot::bus_tasks(&gcx.buddy).spawn(async move {
        use broadcast::error::RecvError::{Closed, Lagged};
        let writer = TopicWriter::new(Topic::BuddyState);
        let mut projection = Projection::default();
        let mut operator_changes: Option<watch::Receiver<u64>> = None;
        let mut dirty = Dirty { rebuild: true, ..Dirty::default() };
        let mut deadline = Some(Instant::now());
        loop {
            let alive = context.upgrade().is_some_and(|gcx| !shutdown(&gcx));
            if !alive { return; }
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                result = recv(&mut workspace) => match result {
                    Err(Closed) => { workspace = None; continue; }
                    _ => {
                        if let Some(gcx) = context.upgrade() {
                            writer.reset(&gcx, GapReason::EpochChanged);
                        }
                        projection.last = None;
                        dirty = Dirty { rebuild: true, ..Dirty::default() };
                    }
                },
                _ = async { match deadline { Some(at) => sleep_until(at).await, None => pending().await } } => {
                    let Some(gcx) = context.upgrade() else { return; };
                    let result = tokio::select! {
                        _ = stop.cancelled() => return,
                        result = projection.refresh(&gcx, &writer, &mut operator_changes, std::mem::take(&mut dirty)) => result,
                    };
                    deadline = match result {
                        Ok(true) => None,
                        Ok(false) => {
                            dirty.rebuild = true;
                            Some(Instant::now() + COALESCE)
                        }
                        Err(error) => {
                            tracing::warn!(%error, "buddy state projection rebuild failed");
                            writer.fail(&gcx);
                            projection.last = None;
                            dirty.rebuild = true;
                            None
                        }
                    };
                    continue;
                },
                result = recv(&mut buddy) => match result {
                    Ok(event) => dirty.actor(event),
                    Err(Closed) => { buddy = None; continue; }
                    Err(Lagged(_)) => {
                        if let Some(gcx) = context.upgrade() {
                            writer.reset(&gcx, GapReason::SourceLag);
                        }
                        projection.last = None;
                        dirty = Dirty { rebuild: true, ..Dirty::default() };
                    }
                },
                result = recv(&mut trajectory) => match result {
                    Ok(event) => {
                        if !projection.conversations.entries.iter().any(|entry| entry.id == event.id) {
                            continue;
                        }
                        dirty.conversations = true;
                    }
                    Err(Closed) => { trajectory = None; continue; }
                    Err(Lagged(_)) => dirty.conversations = true,
                },
                result = async { match operator_changes.as_mut() {
                    Some(receiver) => receiver.changed().await,
                    None => pending().await,
                }} => {
                    if result.is_err() { operator_changes = None; }
                    dirty.operator = true;
                },
            }
            deadline.get_or_insert_with(|| Instant::now() + COALESCE);
        }
    });
}

#[cfg(test)]
mod tests;
