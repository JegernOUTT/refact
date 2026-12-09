//! Notification history state and its publish helpers (moved from `event_bus::projections`).
//! The producer that publishes visible notifications stays in `crate::event_bus::projections`.

use std::collections::VecDeque;
use std::sync::Arc;

use refact_chat_api::NotificationEvent;
use refact_runtime_api::event_bus::{payload::NotificationsPayload, GapReason, Topic};
use tokio::sync::Notify;

use super::{hub::Partition, project_key};
use crate::global_context::GlobalContext;

const MAX_NOTIFICATIONS: usize = 256;
const MAX_NOTIFICATION_BYTES: usize = 48 * 1024;
const MAX_NOTIFICATION_HISTORY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Notifications {
    pub(crate) records: VecDeque<(usize, NotificationEvent)>,
    bytes: usize,
    pub(crate) pending: VecDeque<(u64, usize, NotificationEvent)>,
    next_id: u64,
    pub(crate) scope: u64,
    pub(crate) needs_recheck: bool,
    pub(crate) invalidated: bool,
    pub(crate) wake: Arc<Notify>,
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

    pub(crate) fn push(&mut self, size: usize, event: NotificationEvent) {
        self.bytes += size;
        self.records.push_back((size, event));
        while self.records.len() > MAX_NOTIFICATIONS || self.bytes > MAX_NOTIFICATION_HISTORY_BYTES
        {
            if let Some((size, _)) = self.records.pop_front() {
                self.bytes -= size;
            }
        }
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&str) -> bool) -> bool {
        let before = self.records.len();
        self.records.retain(|(_, event)| keep(chat_id(event)));
        self.bytes = self.records.iter().map(|(size, _)| size).sum();
        self.records.len() != before
    }
}

pub(crate) fn chat_id(event: &NotificationEvent) -> &str {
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
