use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use refact_chat_api::NotificationEvent;
use refact_runtime_api::event_bus::{payload::NotificationsPayload, GapReason, Topic};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::Notify;

use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use super::{hub::Partition, project_key};

const MAX_NOTIFICATIONS: usize = 256;
const MAX_NOTIFICATION_BYTES: usize = 48 * 1024;
const MAX_NOTIFICATION_HISTORY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Notifications {
    records: VecDeque<(usize, NotificationEvent)>,
    bytes: usize,
    pending: VecDeque<(u64, usize, NotificationEvent)>,
    next_id: u64,
    scope: u64,
    needs_recheck: bool,
    invalidated: bool,
    wake: Arc<Notify>,
}

impl Notifications {
    pub(crate) fn snapshot(&self) -> NotificationsPayload {
        NotificationsPayload::Snapshot {
            notifications: self
                .records
                .iter()
                .map(|(_, event)| event.clone())
                .collect(),
        }
    }

    fn push(&mut self, size: usize, event: NotificationEvent) {
        self.bytes += size;
        self.records.push_back((size, event));
        while self.records.len() > MAX_NOTIFICATIONS || self.bytes > MAX_NOTIFICATION_HISTORY_BYTES
        {
            if let Some((size, _)) = self.records.pop_front() {
                self.bytes -= size;
            }
        }
    }

    fn retain(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let before = self.records.len();
        self.records.retain(|(_, event)| keep(chat_id(event)));
        self.bytes = self.records.iter().map(|(size, _)| size).sum();
        self.records.len() != before
    }
}

fn chat_id(event: &NotificationEvent) -> &str {
    match event {
        NotificationEvent::TaskDone {
            chat_id, ..
        }
        | NotificationEvent::AskQuestions {
            chat_id, ..
        } => chat_id,
    }
}

/// Queues a notification; it is published only after its chat is confirmed visible in this project.
pub(crate) fn publish_notification(gcx: &GlobalContext, event: &NotificationEvent) {
    let Ok(encoded) = serde_json::to_vec(event) else {
        return;
    };
    let size = encoded.len();
    if size > MAX_NOTIFICATION_BYTES {
        return;
    }
    let mut state = gcx.event_bus_notifications.lock();
    if state.pending.len() >= MAX_NOTIFICATIONS {
        state.pending.pop_front();
    }
    state.next_id = state.next_id.wrapping_add(1);
    let id = state.next_id;
    state.pending.push_back((id, size, event.clone()));
    state.wake.notify_one();
}

pub(crate) fn workspace_membership_changed(gcx: &GlobalContext) {
    let mut state = gcx.event_bus_notifications.lock();
    state.scope = state.scope.wrapping_add(1);
    state.pending.clear();
    state.needs_recheck = true;
    if !state.invalidated && !state.records.is_empty() {
        gcx.event_bus.invalidate(
            Partition::Project,
            project_key(gcx, Topic::Notifications),
            GapReason::EpochChanged,
        );
        state.invalidated = true;
    }
    state.wake.notify_one();
}

pub(crate) fn recheck_visibility(gcx: &GlobalContext) {
    let mut state = gcx.event_bus_notifications.lock();
    state.scope = state.scope.wrapping_add(1);
    state.needs_recheck = true;
    state.wake.notify_one();
}

struct Visibility {
    scope: u64,
    pending_id: Option<u64>,
    ids: BTreeSet<String>,
    raw: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    revision: refact_worktrees::service::RegistryRevision,
}

impl Visibility {
    fn capture(gcx: &GlobalContext) -> Option<Self> {
        let (scope, pending_id, ids) = {
            let state = gcx.event_bus_notifications.lock();
            if !state.needs_recheck && state.pending.is_empty() {
                return None;
            }
            let pending = state.pending.front();
            let ids = state
                .records
                .iter()
                .map(|(_, event)| chat_id(event).to_owned())
                .chain(pending.map(|(_, _, event)| chat_id(event).to_owned()))
                .collect();
            (state.scope, pending.map(|(id, _, _)| *id), ids)
        };
        let raw = gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone();
        let revision = refact_worktrees::service::registry_revision(&gcx.cache_dir);
        let dirs = crate::files_correction::project_dirs_for_unscoped_paths(&gcx.cache_dir, &raw);
        Some(Self {
            scope,
            pending_id,
            ids,
            raw,
            dirs,
            revision,
        })
    }

    fn publish(&self, gcx: &GlobalContext, before_publish: impl FnOnce()) -> Option<()> {
        let sessions = gcx.chat_sessions.try_read().ok()?;
        let mut guards = Vec::new();
        let mut visible = BTreeSet::new();
        for id in &self.ids {
            if let Some(session) = sessions.get(id) {
                let session = session.try_lock().ok()?;
                if super::adapters::is_visible(&session, &self.dirs) {
                    visible.insert(id.as_str());
                }
                guards.push(session);
            }
        }
        before_publish();
        let _registry = self.revision.try_read_current()?;
        let roots = gcx.documents_state.workspace_folders.try_lock().ok()?;
        if *roots != self.raw {
            return None;
        }
        let mut state = gcx.event_bus_notifications.lock();
        if state.scope != self.scope
            || state.pending.front().map(|(id, _, _)| *id) != self.pending_id
        {
            return None;
        }
        let key = project_key(gcx, Topic::Notifications);
        let recheck_replay = state.needs_recheck && !state.records.is_empty();
        let pruned = state.retain(|id| visible.contains(id));
        if (pruned || state.invalidated || recheck_replay)
            && gcx
                .event_bus
                .reset(Partition::Project, key.clone(), &state.snapshot())
                .is_err()
        {
            gcx.event_bus
                .invalidate(Partition::Project, key, GapReason::EpochChanged);
            state.invalidated = true;
            return None;
        }
        state.invalidated = false;
        state.needs_recheck = false;
        if let Some((_, size, event)) = state.pending.pop_front() {
            if visible.contains(chat_id(&event)) {
                state.push(size, event.clone());
                let _ = gcx.event_bus.publish(
                    Partition::Project,
                    key.clone(),
                    &state.snapshot(),
                    Some(&event),
                );
            }
        }
        Some(())
    }
}

pub(crate) async fn run(app: AppState) {
    let gcx = app.gcx.clone();
    let wake = gcx.event_bus_notifications.lock().wake.clone();
    let mut shutdown = gcx.event_bus.shutdown_receiver();
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    loop {
        let delay = Visibility::capture(&gcx).map(|cut| {
            if cut.publish(&gcx, || {}).is_some() {
                Duration::ZERO
            } else {
                Duration::from_millis(25)
            }
        });
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = wake.notified() => {}
            _ = tokio::time::sleep(delay.unwrap_or_default()), if delay.is_some() => {}
            result = workspace.recv() => {
                if matches!(result, Err(RecvError::Closed)) { return; }
                recheck_visibility(&gcx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::types::ChatSession;
    use crate::event_bus::hub::{Connection, Principal};
    use refact_runtime_api::event_bus::*;
    use serde_json::json;

    fn task_done(chat: &str) -> NotificationEvent {
        NotificationEvent::TaskDone {
            chat_id: chat.into(),
            tool_call_id: "call".into(),
            summary: format!("{chat} finished"),
            knowledge_path: None,
        }
    }

    async fn data(connection: &mut crate::event_bus::hub::Connection) -> DataEnvelope {
        loop {
            match tokio::time::timeout(Duration::from_secs(10), connection.next())
                .await
                .expect("notification frame in time")
                .expect("open bus")
            {
                WireRecord::Data(data) => return data,
                WireRecord::Control(_) => {}
            }
        }
    }

    async fn subscribe(gcx: &GlobalContext, cursor: Option<Cursor>) -> Connection {
        let key = project_key(gcx, Topic::Notifications);
        let viewer = Principal::new("viewer".into());
        let mut connection = gcx
            .event_bus
            .open(viewer.clone(), crate::event_bus::identity(gcx))
            .unwrap();
        let WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        }) = connection.next().await.unwrap()
        else {
            panic!("hello first");
        };
        gcx.event_bus
            .commit(
                &viewer,
                ControlRequest {
                    connection_id: hello.connection_id,
                    request_id: 1,
                    replace: Some(vec![Interest {
                        topic: key.topic,
                        scope: key.scope,
                        cursor,
                        credits: None,
                    }]),
                    reset: None,
                },
                |_| Ok(Partition::Project),
            )
            .unwrap();
        connection
    }

    #[tokio::test]
    async fn notification_cut_rejects_a_scope_change_after_the_visibility_check() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let old_root = dir.path().join("old");
        let new_root = dir.path().join("new");
        std::fs::create_dir(&old_root).unwrap();
        std::fs::create_dir(&new_root).unwrap();
        let old_root = old_root.canonicalize().unwrap();
        let new_root = new_root.canonicalize().unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![old_root.clone()];
        for (id, root) in [("old-chat", old_root), ("new-chat", new_root.clone())] {
            let mut session = ChatSession::new(id.into());
            session.work_project_root = Some(root);
            gcx.chat_sessions
                .write()
                .await
                .insert(id.into(), Arc::new(tokio::sync::Mutex::new(session)));
        }
        let key = project_key(&gcx, Topic::Notifications);
        gcx.event_bus
            .replace(
                Partition::Project,
                key.clone(),
                &gcx.event_bus_notifications.lock().snapshot(),
            )
            .unwrap();
        let mut live = subscribe(&gcx, None).await;
        let initial = data(&mut live).await;
        assert_eq!(initial.payload, json!({"notifications": []}));
        let resume = Cursor {
            epoch: initial.epoch,
            seq: initial.seq,
        };
        publish_notification(&gcx, &task_done("old-chat"));
        Visibility::capture(&gcx)
            .unwrap()
            .publish(&gcx, || {})
            .unwrap();
        assert_eq!(data(&mut live).await.payload["chat_id"], "old-chat");

        publish_notification(&gcx, &task_done("old-chat"));
        let cut = Visibility::capture(&gcx).unwrap();
        let (checked, paused) = tokio::sync::oneshot::channel();
        let (proceed, release) = std::sync::mpsc::channel();
        let publisher = {
            let gcx = gcx.clone();
            tokio::task::spawn_blocking(move || {
                cut.publish(&gcx, || {
                    checked.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(10)).unwrap();
                })
            })
        };
        tokio::time::timeout(Duration::from_secs(10), paused)
            .await
            .unwrap()
            .unwrap();
        {
            let mut roots = gcx.documents_state.workspace_folders.lock().unwrap();
            *roots = vec![new_root];
            gcx.client_state_refresh.workspace_changed(&gcx);
        }
        publish_notification(&gcx, &task_done("new-chat"));
        proceed.send(()).unwrap();
        assert!(publisher.await.unwrap().is_none());

        assert_eq!(gcx.event_bus_notifications.lock().pending.len(), 1);
        Visibility::capture(&gcx)
            .unwrap()
            .publish(&gcx, || {})
            .unwrap();
        assert_eq!(data(&mut live).await.data_type, DataType::Gap);
        let repaired = data(&mut live).await;
        assert_eq!(repaired.data_type, DataType::Snapshot);
        assert_eq!(
            repaired.payload["notifications"]
                .as_array()
                .unwrap()
                .as_slice(),
            &[serde_json::to_value(task_done("new-chat")).unwrap()]
        );
        let mut resumed = subscribe(&gcx, Some(resume)).await;
        assert_eq!(
            data(&mut resumed).await.data_type,
            DataType::Gap,
            "the old cursor must not replay the old notification"
        );
        let replay_recovery = data(&mut resumed).await;
        assert_eq!(
            (replay_recovery.data_type, replay_recovery.payload),
            (DataType::Snapshot, repaired.payload)
        );
    }

    #[tokio::test]
    async fn notifications_publish_only_visible_chats_and_prune_on_visibility_loss() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let shown = Arc::new(tokio::sync::Mutex::new(ChatSession::new("shown".into())));
        let mut other = ChatSession::new("hidden".into());
        other.work_project_root = Some("/outside/the/project".into());
        {
            let mut sessions = gcx.chat_sessions.write().await;
            sessions.insert("shown".into(), shown.clone());
            sessions.insert("hidden".into(), Arc::new(tokio::sync::Mutex::new(other)));
        }
        let key = project_key(&gcx, Topic::Notifications);
        let initial = gcx.event_bus_notifications.lock().snapshot();
        gcx.event_bus
            .replace(Partition::Project, key.clone(), &initial)
            .unwrap();
        let task = tokio::spawn(run(app.clone()));
        let mut connection = subscribe(&gcx, None).await;
        assert_eq!(
            data(&mut connection).await.payload,
            json!({"notifications": []})
        );
        publish_notification(&gcx, &task_done("hidden"));
        publish_notification(&gcx, &task_done("shown"));
        let delta = data(&mut connection).await;
        assert_eq!(
            (delta.data_type, delta.payload["chat_id"].clone()),
            (DataType::Delta, json!("shown"))
        );
        assert_eq!(
            serde_json::to_value(gcx.event_bus_notifications.lock().snapshot()).unwrap()
                ["notifications"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        shown.lock().await.work_project_root = Some("/outside/the/project".into());
        app.chat.workspace_changed_tx.send(()).unwrap();
        let gap = data(&mut connection).await;
        assert_eq!(
            (gap.data_type, gap.payload["reason"].clone()),
            (DataType::Gap, json!("epoch_changed"))
        );
        let pruned = data(&mut connection).await;
        assert_eq!(
            (pruned.data_type, pruned.payload),
            (DataType::Snapshot, json!({"notifications": []}))
        );
        assert_ne!(
            pruned.epoch, delta.epoch,
            "the replay that carried the hidden chat is fenced"
        );
        task.abort();
    }
}
