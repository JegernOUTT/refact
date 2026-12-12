use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use refact_chat_api::BackgroundAgentSummary;
use refact_runtime_api::caller::AccountId;
use refact_runtime_api::event_bus::payload::{ChatActivityPayload, NotificationsPayload};
use refact_runtime_api::event_bus::{Cursor, Topic, TopicKey};
use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use crate::app_state::AppState;
use crate::event_bus_core::admission::Audience;
use crate::event_bus_core::notifications::chat_id;
use crate::tasks::events::{TaskEvent, TaskEventEnvelope};

use super::hub::{scoped_list, Partition};
use super::{adapters, keyed};

const POLL: Duration = Duration::from_millis(350);
const RECONCILE: Duration = Duration::from_secs(15);

fn source_key(key: &TopicKey) -> TopicKey {
    let mut source = key.clone();
    if let refact_runtime_api::event_bus::Scope::Project {
        resource_id, ..
    } = &mut source.scope
    {
        *resource_id = None;
    }
    source
}

async fn project(app: &AppState, key: &TopicKey, audience: &Audience) -> Option<Value> {
    let hub = &app.gcx.event_bus;
    let source = source_key(key);
    let access = &audience.access;
    match key.topic {
        Topic::HistoryList => {
            let list =
                adapters::load_filtered_history(app, key, |id| access.allows_chat(id)).await?;
            serde_json::to_value(list).ok()
        }
        Topic::ChatActivity => {
            let mut snapshot: ChatActivityPayload = hub.list_source(&source)?;
            snapshot.chats.retain(|row| access.allows_chat(&row.id));
            serde_json::to_value(snapshot).ok()
        }
        Topic::TasksList => {
            let TaskEventEnvelope {
                event: TaskEvent::Snapshot {
                    mut tasks,
                },
                ..
            } = hub.list_source(&source)?
            else {
                return None;
            };
            tasks.retain(|row| access.allows_task(&row.id));
            Some(json!({"type":"snapshot", "seq":0, "tasks":tasks}))
        }
        Topic::Notifications => {
            let NotificationsPayload::Snapshot {
                mut notifications,
            } = hub.list_source(&source)?
            else {
                return None;
            };
            notifications.retain(|event| access.allows_chat(chat_id(event)));
            serde_json::to_value(NotificationsPayload::Snapshot {
                notifications,
            })
            .ok()
        }
        Topic::AgentsStatus if keyed::chat_id(key).is_some() => {
            let mut rows: Vec<BackgroundAgentSummary> = hub.list_source(&source)?;
            rows.retain(|row| {
                access.allows_chat(&row.parent_chat_id)
                    && row
                        .child_chat_id
                        .as_deref()
                        .is_none_or(|id| access.allows_chat(id))
            });
            serde_json::to_value(rows).ok()
        }
        Topic::AgentsStatus => {
            let count = app
                .agents
                .list_all()
                .await
                .iter()
                .filter(|row| {
                    access.allows_chat(&row.parent_chat_id)
                        && row
                            .child_chat_id
                            .as_deref()
                            .is_none_or(|id| access.allows_chat(id))
                })
                .count();
            Some(json!({"count": count}))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Lists {
    audience: Option<Arc<Audience>>,
    sources: BTreeMap<TopicKey, Option<Cursor>>,
}

impl Lists {
    async fn refresh(
        &mut self,
        app: &AppState,
        account: &AccountId,
        keys: BTreeSet<TopicKey>,
        dirty: bool,
        agents_changed: bool,
    ) {
        let hub = &app.gcx.event_bus;
        self.sources.retain(|key, _| keys.contains(key));
        let refresh = dirty
            || match &self.audience {
                Some(view) => !view.current(app).await,
                None => true,
            };
        if refresh {
            let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
            self.audience = None;
            self.sources.clear();
            let [root] = roots.as_slice() else { return };
            let Ok(view) = Audience::load(app, account, root).await else {
                return;
            };
            if !view.current(app).await {
                return;
            }
            self.audience = Some(Arc::new(view));
        }
        let Some(view) = &self.audience else { return };
        for key in keys {
            if !view.sources_current(app) {
                self.audience = None;
                return;
            }
            if !view.allows(&key) {
                hub.revoke_key(&key);
                continue;
            }
            let source = hub.cursor(&Partition::Project, &source_key(&key));
            if self.sources.get(&key) == Some(&source)
                && !hub.needs_checkpoint(&Partition::Project, &key)
                && !(agents_changed && key.topic == Topic::AgentsStatus)
            {
                continue;
            }
            let Some(demand) = hub.demand(&Partition::Project, &key) else {
                continue;
            };
            let snapshot = project(app, &key, view).await;
            if !view.current(app).await {
                self.audience = None;
                return;
            }
            if hub.complete_list_snapshot(key.clone(), demand, view.clone(), snapshot.as_ref()) {
                self.sources.insert(key, source);
            } else {
                self.sources.remove(&key);
            }
        }
    }
}

async fn run_account(
    app: AppState,
    account: String,
    mut keys: watch::Receiver<BTreeSet<TopicKey>>,
) {
    let Some(account) = AccountId::new(account) else {
        return;
    };
    let mut topology = app.chat.sessions.1.activity.subscribe_topology();
    let mut agents = app.agents.subscribe_revisions();
    let mut trajectories = app.chat.trajectory_events_tx.subscribe();
    let mut tasks = app.chat.task_events_tx.subscribe();
    let mut lists = Lists::default();
    let mut reconcile = Instant::now() + RECONCILE;
    loop {
        let wanted = keys.borrow_and_update().clone();
        let agents_changed = agents.has_changed().unwrap_or(true);
        agents.borrow_and_update();
        let dirty = !trajectories.is_empty()
            || !tasks.is_empty()
            || topology.has_changed().unwrap_or(true)
            || Instant::now() >= reconcile;
        if dirty {
            trajectories = trajectories.resubscribe();
            tasks = tasks.resubscribe();
            topology.borrow_and_update();
            reconcile = Instant::now() + RECONCILE;
        }
        tokio::select! {
            biased;
            changed = keys.changed() => {
                if changed.is_err() { return; }
                // A cancelled pass may already have acknowledged source revisions.
                lists = Lists::default();
                continue;
            }
            _ = lists.refresh(&app, &account, wanted, dirty, agents_changed) => {}
        }
        tokio::select! {
            changed = keys.changed() => if changed.is_err() { return; },
            _ = tokio::time::sleep(POLL) => {},
        }
    }
}

struct AccountWorker {
    keys: watch::Sender<BTreeSet<TopicKey>>,
    _task: AbortOnDropHandle<()>,
}

pub(crate) async fn run(app: AppState) {
    let hub = &app.gcx.event_bus;
    let mut interests = hub.interest_changes();
    let mut shutdown = hub.shutdown_receiver();
    let mut workers = BTreeMap::<String, AccountWorker>::new();
    loop {
        interests.borrow_and_update();
        let mut pending = BTreeMap::<String, BTreeSet<TopicKey>>::new();
        for (partition, key) in hub.interests() {
            if partition == Partition::Project && scoped_list(&key) {
                if let Some(account) = keyed::resource_id(&key) {
                    pending.entry(account.to_owned()).or_default().insert(key);
                }
            }
        }
        // One refresh per watched account, with the latest key set as its only queued work.
        workers.retain(|account, _| pending.contains_key(account));
        for (account, wanted) in pending {
            if let Some(worker) = workers.get(&account) {
                worker.keys.send_if_modified(|current| {
                    if *current == wanted {
                        return false;
                    }
                    *current = wanted;
                    true
                });
            } else {
                let (keys, receiver) = watch::channel(wanted);
                let task = tokio::spawn(run_account(app.clone(), account.clone(), receiver));
                workers.insert(
                    account,
                    AccountWorker {
                        keys,
                        _task: AbortOnDropHandle::new(task),
                    },
                );
            }
        }
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|closed| *closed) => return,
            result = interests.changed() => if result.is_err() { return; },
        }
    }
}
