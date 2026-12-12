//! Chat-scoped admission of event-bus subscriptions: whether each chat a control request names is
//! visible in this workspace, pending (its session is busy) or hidden. The broker endpoint and the
//! chat adapters in refact-server ask it before they subscribe.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use refact_runtime_api::caller::{Account, AccountId, AccountRole, Caller};
use refact_runtime_api::event_bus::{
    topic_access::AccessClass, ControlRequest, ErrorCode, Scope, TopicKey,
};
use refact_runtime_api::resource_access::Grant;
use tokio::sync::broadcast;

use crate::app_state::AppState;
use crate::chat::trajectories::TrajectoryEvent;

use super::{grant_store::GrantStore, is_visible, keyed};
use crate::http::resource_guard::{access_for, AccessSnapshot};

pub struct Audience {
    pub root: PathBuf,
    pub account: AccountId,
    pub access: AccessSnapshot,
    chat_revision: u64,
    task_generation: u64,
    task_events_seq: u64,
    trajectories: broadcast::Receiver<TrajectoryEvent>,
}

impl Audience {
    pub async fn load(app: &AppState, account: &AccountId, root: &Path) -> Result<Self, ErrorCode> {
        let caller = Caller::Account(Account {
            id: account.clone(),
            role: AccountRole::User,
        });
        // Capture before awaiting the inventory: a change during the read must invalidate it,
        // not be acknowledged as if it had been included. A lagged receiver also stays stale.
        let trajectories = app.chat.trajectory_events_tx.subscribe();
        let chat_revision = app.chat.sessions.access_revision();
        let task_generation = app.gcx.python_tool.task_bus.0.read().generation;
        let task_events_seq = app.chat.task_events_seq.load(Ordering::Acquire);
        let access = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            access_for(app, &caller, root),
        )
        .await
        .map_err(|_| ErrorCode::Unavailable)?
        .map_err(|_| ErrorCode::Unavailable)?;
        Ok(Self {
            root: root.to_owned(),
            account: account.clone(),
            access,
            chat_revision,
            task_generation,
            task_events_seq,
            trajectories,
        })
    }

    pub fn same_access(&self, other: &Self) -> bool {
        self.root == other.root && self.account == other.account && self.access == other.access
    }

    pub(super) fn same_sources(&self, other: &Self) -> bool {
        self.chat_revision == other.chat_revision
            && self.task_generation == other.task_generation
            && self.task_events_seq == other.task_events_seq
            && other.trajectories.len() == self.trajectories.len()
    }

    /// Synchronous last check before committing control or delivering a queued record.
    pub fn sources_current(&self, app: &AppState) -> bool {
        self.chat_revision == app.chat.sessions.access_revision()
            && self.task_generation == app.gcx.python_tool.task_bus.0.read().generation
            && self.task_events_seq == app.chat.task_events_seq.load(Ordering::Acquire)
            && self.trajectories.is_empty()
    }

    pub async fn current(&self, app: &AppState) -> bool {
        self.sources_current(app)
            && self.check_authorization(app).await.is_ok()
            && self.sources_current(app)
    }

    pub async fn check_authorization(&self, app: &AppState) -> Result<(), ErrorCode> {
        let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
        if roots.as_slice() != std::slice::from_ref(&self.root) {
            return Err(ErrorCode::Revoked);
        }
        if current_grant(&self.root, &self.account).await?.as_ref() != self.access.grant() {
            // Two different reads do not tell us whether the new grant permits the topic.
            return Err(ErrorCode::Unavailable);
        }
        Ok(())
    }

    pub fn allows(&self, key: &TopicKey) -> bool {
        let class = key.topic.access_class();
        if crate::event_bus::account_scoped(key.topic)
            && keyed::resource_id(key) != Some(self.account.as_str())
        {
            return false;
        }
        if !self.access.has_project_access() {
            return false;
        }
        match class {
            AccessClass::Open | AccessClass::ReadOnly | AccessClass::Workspace => true,
            AccessClass::AdminOnly | AccessClass::Host => false,
            AccessClass::Chat => keyed::chat_id(key).is_some_and(|id| self.access.allows_chat(id)),
            AccessClass::Task => {
                keyed::resource_id(key).is_some_and(|id| self.access.allows_task(id))
            }
            AccessClass::OwnList => {
                keyed::chat_id(key).is_none_or(|id| self.access.allows_chat(id))
            }
        }
    }
}

async fn current_grant(root: &Path, account: &AccountId) -> Result<Option<Grant>, ErrorCode> {
    let store = GrantStore::new(root).map_err(|_| ErrorCode::Unavailable)?;
    let account = account.clone();
    tokio::task::spawn_blocking(move || store.grant(&account))
        .await
        .map_err(|_| ErrorCode::Unavailable)?
        .map_err(|_| ErrorCode::Unavailable)
}

const ADMISSION_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Visible,
    Pending,
    Hidden,
}

pub async fn admission(
    app: &AppState,
    request: &ControlRequest,
    project: &str,
    current: &BTreeSet<TopicKey>,
) -> BTreeMap<String, Admission> {
    let keys = request
        .replace
        .iter()
        .flatten()
        .map(|i| i.key())
        .chain(request.reset.iter().flatten().cloned());
    let ids: BTreeSet<_> = keys
        .filter(|key| {
            !current.contains(key)
                && !super::task_access::owns(key.topic)
                && crate::event_bus::validate_project_key(key, project).is_ok()
        })
        .filter_map(|key| match key.scope {
            Scope::Project {
                chat_id, ..
            } => chat_id,
            Scope::Daemon => None,
        })
        .collect();
    if ids.is_empty() {
        return BTreeMap::new();
    }
    let dirs = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    let sessions = app.gcx.chat_sessions.read().await;
    let candidates: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let session = sessions.get(&id).cloned();
            (id, session)
        })
        .collect();
    drop(sessions);
    let checks = candidates.into_iter().map(|(id, session)| {
        let dirs = &dirs;
        async move {
            let result = match session {
                Some(session) => {
                    match tokio::time::timeout(ADMISSION_LOCK_WAIT, session.lock()).await {
                        Ok(session) if is_visible(&session, dirs) => Admission::Visible,
                        Ok(_) => Admission::Hidden,
                        Err(_) => Admission::Pending,
                    }
                }
                None => Admission::Hidden,
            };
            (id, result)
        }
    });
    futures::future::join_all(checks)
        .await
        .into_iter()
        .collect()
}
