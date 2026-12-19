//! `chat.collaboration`: one invalidation lane per watched chat, fed by the collaboration store's
//! change stream (`crate::chat::collaboration::subscribe`). A cut carries only the chat's latest
//! observed collaboration revision and a presence counter, never thread content, actors or inbox
//! recipients; the account inbox stays authorized HTTP polling and subscribers refetch the
//! authorized snapshot over HTTP. The topic is chat-scoped (`AccessClass::Chat`): control
//! admission and every delivery recheck the caller's chat access (`stream_access`), and neither
//! public links nor observation connections can subscribe to it.
//!
//! Every lane lifetime starts in a new epoch, so a cursor from an earlier lifetime never resumes
//! it. A lagged store receiver re-cuts every lane in a new epoch, a closed one marks them
//! unavailable and resubscribes with a bounded backoff, and a project-directory change rebinds the
//! producer to the new project's store after revoking the lanes of chats that are not visible in
//! it, so two projects' chats never share a lane.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use refact_runtime_api::event_bus::payload::ChatCollaborationPayload;
use refact_runtime_api::event_bus::{GapReason, Scope, Topic, TopicKey, MAX_SAFE_INTEGER};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::broadcast::Receiver;

use crate::app_state::AppState;
use crate::chat::collaboration::Change;
use crate::event_bus_core::is_visible;

use super::hub::Partition;
use super::{chat_key, project_id};

/// Store changes applied per wake before the lanes are cut, so a burst cannot starve interests.
const MAX_BATCH: usize = 1024;
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(30);

pub(crate) fn start(app: AppState) {
    let hub = app.gcx.event_bus.clone();
    hub.keep_producer(tokio::spawn(run(app, |app: AppState| async move {
        crate::chat::collaboration::subscribe(&app).await
    })));
}

#[derive(Default)]
struct Lane {
    signal: ChatCollaborationPayload,
}

impl Lane {
    /// Folds one store change in; whether subscribers must refetch.
    fn apply(&mut self, change: &Change) -> bool {
        let before = self.signal;
        self.signal.revision = Some(change.revision);
        if change.presence {
            // Presence can repeat a revision; the counter still makes the cut distinct. It wraps
            // inside the JSON-safe integer range the GUI accepts.
            self.signal.presence = (self.signal.presence + 1) % MAX_SAFE_INTEGER;
        }
        self.signal != before
    }
}

type Lanes = BTreeMap<String, Lane>;

enum Exit {
    Shutdown,
    ProjectChanged(Vec<PathBuf>),
    SourceClosed,
}

fn lane_key(app: &AppState, chat_id: &str) -> TopicKey {
    chat_key(&app.gcx, Topic::ChatCollaboration, chat_id)
}

async fn project_dirs(app: &AppState) -> Vec<PathBuf> {
    crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await
}

/// The chats whose collaboration lane this worker's project is asked for. Control admission
/// already validated the key; anything else is never cut.
fn watched_chats(app: &AppState) -> BTreeSet<String> {
    let project = project_id(&app.gcx);
    app.gcx
        .event_bus
        .interests()
        .into_iter()
        .filter_map(|(partition, key)| match (partition, key) {
            (
                Partition::Project,
                TopicKey {
                    topic: Topic::ChatCollaboration,
                    scope:
                        Scope::Project {
                            project_id,
                            chat_id: Some(chat_id),
                            resource_id: None,
                            variant: None,
                        },
                },
            ) if project_id == project => Some(chat_id),
            _ => None,
        })
        .collect()
}

/// `fresh` starts the lane in a new epoch; otherwise the cut advances the current one.
fn cut(app: &AppState, chat_id: &str, lane: &Lane, fresh: bool) {
    let hub = &app.gcx.event_bus;
    let key = lane_key(app, chat_id);
    let result = if fresh {
        hub.reset(Partition::Project, key.clone(), &lane.signal)
    } else {
        hub.replace(Partition::Project, key.clone(), &lane.signal)
    };
    if result.is_err() {
        hub.checkpoint_unavailable(Partition::Project, key);
    }
}

/// Starts lanes for new interests, answers snapshot requests and drops unwatched lanes.
fn sync(app: &AppState, lanes: &mut Lanes) {
    let desired = watched_chats(app);
    lanes.retain(|id, _| {
        let keep = desired.contains(id);
        if !keep {
            app.gcx
                .event_bus
                .forget(Partition::Project, &lane_key(app, id));
        }
        keep
    });
    for id in desired {
        match lanes.get(&id) {
            Some(lane) => {
                if app
                    .gcx
                    .event_bus
                    .needs_checkpoint(&Partition::Project, &lane_key(app, &id))
                {
                    cut(app, &id, lane, false);
                }
            }
            None => {
                let lane = lanes.entry(id.clone()).or_default();
                cut(app, &id, lane, true);
            }
        }
    }
}

/// Applies one wake's worth of store changes. A lag means unknown chats changed: every lane is
/// re-cut in a new epoch so each subscriber refetches.
fn apply_batch(
    app: &AppState,
    lanes: &mut Lanes,
    first: Result<Change, RecvError>,
    changes: &mut Receiver<Change>,
) -> bool {
    let mut touched = BTreeSet::new();
    let mut lagged = false;
    let mut closed = false;
    let mut next = Some(first);
    let mut applied = 0;
    while let Some(result) = next.take() {
        match result {
            Ok(change) => {
                if let Some(lane) = lanes.get_mut(&change.chat_id) {
                    if lane.apply(&change) {
                        touched.insert(change.chat_id);
                    }
                }
            }
            Err(RecvError::Lagged(_)) => lagged = true,
            Err(RecvError::Closed) => {
                closed = true;
                break;
            }
        }
        applied += 1;
        if applied >= MAX_BATCH {
            break;
        }
        next = match changes.try_recv() {
            Ok(change) => Some(Ok(change)),
            Err(TryRecvError::Lagged(n)) => Some(Err(RecvError::Lagged(n))),
            Err(TryRecvError::Closed) => Some(Err(RecvError::Closed)),
            Err(TryRecvError::Empty) => None,
        };
    }
    if lagged {
        for (id, lane) in lanes.iter() {
            cut(app, id, lane, true);
        }
    } else {
        for id in touched {
            if let Some(lane) = lanes.get(&id) {
                cut(app, &id, lane, false);
            }
        }
    }
    !closed
}

async fn drive(
    app: &AppState,
    dirs: &[PathBuf],
    changes: &mut Receiver<Change>,
    lanes: &mut Lanes,
    interests: &mut tokio::sync::watch::Receiver<u64>,
    workspace: &mut tokio::sync::broadcast::Receiver<()>,
) -> Exit {
    loop {
        sync(app, lanes);
        tokio::select! {
            result = changes.recv() => {
                if !apply_batch(app, lanes, result, changes) {
                    return Exit::SourceClosed;
                }
            }
            result = interests.changed() => if result.is_err() { return Exit::Shutdown; },
            result = workspace.recv() => {
                if matches!(result, Err(RecvError::Closed)) {
                    return Exit::Shutdown;
                }
                let now = project_dirs(app).await;
                if now.as_slice() != dirs {
                    return Exit::ProjectChanged(now);
                }
            }
        }
    }
}

/// The store now belongs to another project: revoke the lanes of chats that are not visible in
/// it, and start every surviving lane over in a new epoch on the new store.
async fn rebind(app: &AppState, dirs: &[PathBuf], lanes: &mut Lanes) {
    lanes.clear();
    for id in watched_chats(app) {
        let session = app.gcx.chat_sessions.read().await.get(&id).cloned();
        let visible = match session {
            Some(session) => is_visible(&*session.lock().await, dirs),
            None => false,
        };
        if !visible {
            app.gcx.event_bus.revoke_key(&lane_key(app, &id));
        }
    }
}

/// The store stream ended: live lanes become unavailable and waiting subscribers are released
/// without a cut, until a new stream starts every lane over in a new epoch.
fn suspend(app: &AppState, lanes: &mut Lanes) {
    let hub = &app.gcx.event_bus;
    for id in std::mem::take(lanes).into_keys() {
        hub.invalidate(Partition::Project, lane_key(app, &id), GapReason::SourceLag);
    }
    for id in watched_chats(app) {
        hub.finish_remote_checkpoint(&Partition::Project, &lane_key(app, &id));
    }
}

async fn run<F, Fut>(app: AppState, subscribe: F)
where
    F: Fn(AppState) -> Fut,
    Fut: Future<Output = Receiver<Change>>,
{
    let mut interests = app.gcx.event_bus.interest_changes();
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut lanes = Lanes::new();
    let mut retry = FIRST_RETRY;
    let mut dirs = project_dirs(&app).await;
    loop {
        let mut changes = subscribe(app.clone()).await;
        // A switch while subscribing could pair one project's store with another's lanes.
        let current = project_dirs(&app).await;
        if current != dirs {
            rebind(&app, &current, &mut lanes).await;
            dirs = current;
            continue;
        }
        let exit = match changes.try_recv() {
            Err(TryRecvError::Closed) => Exit::SourceClosed,
            first => {
                retry = FIRST_RETRY;
                sync(&app, &mut lanes);
                let open = match first {
                    Ok(change) => apply_batch(&app, &mut lanes, Ok(change), &mut changes),
                    Err(TryRecvError::Lagged(n)) => {
                        apply_batch(&app, &mut lanes, Err(RecvError::Lagged(n)), &mut changes)
                    }
                    Err(_) => true,
                };
                if open {
                    drive(
                        &app,
                        &dirs,
                        &mut changes,
                        &mut lanes,
                        &mut interests,
                        &mut workspace,
                    )
                    .await
                } else {
                    Exit::SourceClosed
                }
            }
        };
        match exit {
            Exit::Shutdown => return,
            Exit::ProjectChanged(next) => {
                rebind(&app, &next, &mut lanes).await;
                dirs = next;
            }
            Exit::SourceClosed => {
                suspend(&app, &mut lanes);
                tokio::select! {
                    _ = tokio::time::sleep(retry) => {}
                    result = workspace.recv() => if matches!(result, Err(RecvError::Closed)) { return; },
                }
                retry = (retry * 2).min(MAX_RETRY);
                let next = project_dirs(&app).await;
                if next != dirs {
                    rebind(&app, &next, &mut lanes).await;
                    dirs = next;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "collaboration_topics_tests.rs"]
mod tests;
