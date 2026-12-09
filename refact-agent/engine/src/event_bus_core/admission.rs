//! Chat-scoped admission of event-bus subscriptions: whether each chat a control request names is
//! visible in this workspace, pending (its session is busy) or hidden. The broker endpoint and the
//! chat adapters in refact-server ask it before they subscribe.

use std::collections::{BTreeMap, BTreeSet};

use refact_runtime_api::event_bus::{ControlRequest, Scope, TopicKey};

use crate::app_state::AppState;

use super::is_visible;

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
