use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, atomic::Ordering};

use parking_lot::RwLock;
use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic};
use tokio::sync::broadcast::error::RecvError;

use crate::agents::types::{BackgroundAgent, BackgroundAgentSummary};
use crate::app_state::AppState;
use crate::global_context::GlobalContext;
use crate::http::routers::v1::chat_activity::ChatBinding;

use super::{chat_key, hub::Partition, project_key};

const MAX_SCOPES: usize = 512;

#[derive(Default)]
struct Access {
    raw_roots: Vec<PathBuf>,
    chats: BTreeMap<String, (ChatBinding, String, ChatBinding)>,
}

fn visible(binding: &ChatBinding, roots: &[PathBuf]) -> bool {
    !binding.closed
        && match &binding.root {
            Some(root) => roots.contains(root),
            None => roots.is_empty() && !binding.task,
        }
}

pub(crate) fn start(app: AppState) {
    let access = Arc::new(RwLock::new(Access::default()));
    let gcx = Arc::downgrade(&app.gcx);
    let guard_access = access.clone();
    app.gcx.event_bus.set_key_delivery_guard(move |key| {
        if key.topic != Topic::AgentsStatus {
            return true;
        }
        let Scope::Project {
            chat_id: Some(id), ..
        } = &key.scope
        else {
            return true;
        };
        let Some(gcx) = gcx.upgrade() else {
            return false;
        };
        allowed(&gcx, &guard_access, id)
    });
    app.gcx
        .event_bus
        .keep_producer(tokio::spawn(run(app.clone(), access)));
}

fn allowed(gcx: &GlobalContext, access: &RwLock<Access>, id: &str) -> bool {
    let access = access.read();
    let Some((binding, root_id, root)) = access.chats.get(id) else {
        return false;
    };
    let Ok(raw_roots) = gcx.documents_state.workspace_folders.lock() else {
        return false;
    };
    let activity = &gcx.chat_sessions.1.activity;
    access.raw_roots.as_slice() == raw_roots.as_slice()
        && activity.binding(id).as_ref() == Some(binding)
        && activity.binding(root_id).as_ref() == Some(root)
}

fn root_for<'a>(records: &'a [BackgroundAgent], id: &'a str) -> &'a str {
    records
        .iter()
        .find(|record| record.child_chat_id.as_deref() == Some(id))
        .and_then(|record| record.parent_root_chat_id.as_deref())
        .unwrap_or(id)
}

async fn run(app: AppState, access: Arc<RwLock<Access>>) {
    let gcx = &app.gcx;
    let hub = &gcx.event_bus;
    let activity = &gcx.chat_sessions.1.activity;
    let mut topology = activity.subscribe_topology();
    let mut revisions = app.agents.subscribe_revisions();
    let mut workspace = app.chat.workspace_changed_tx.subscribe();
    let mut shutdown = hub.shutdown_receiver();
    let _ = hub.replace(
        Partition::Project,
        project_key(gcx, Topic::AgentsStatus),
        &serde_json::json!({"count": null}),
    );
    let mut previous = BTreeSet::new();
    while !gcx.shutdown_flag.load(Ordering::Acquire) && !*shutdown.borrow() {
        let raw = crate::files_correction::get_raw_project_dirs(gcx.clone()).await;
        let roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone()).await;
        let bindings = activity.bindings();
        let records = app.agents.list_all().await;
        let mut scoped = BTreeMap::new();
        for (id, binding) in &bindings {
            let root_id = root_for(&records, id);
            let root = bindings.get(root_id);
            if visible(binding, &roots) {
                if let Some(root) =
                    root.filter(|root| visible(root, &roots) && root.root == binding.root)
                {
                    scoped.insert(
                        id.clone(),
                        (binding.clone(), root_id.to_string(), root.clone()),
                    );
                }
            }
            if scoped.len() == MAX_SCOPES {
                break;
            }
        }
        let desired = scoped.keys().cloned().collect::<BTreeSet<_>>();
        *access.write() = Access {
            raw_roots: raw,
            chats: scoped.clone(),
        };
        for id in previous.difference(&desired) {
            hub.revoke_key(&chat_key(gcx, Topic::AgentsStatus, id));
        }
        let mut by_root = BTreeMap::new();
        for (id, (_, root_id, _)) in scoped {
            let rows = by_root.entry(root_id.clone()).or_insert_with(|| {
                crate::agents::roster::records_from_chats(&records, [root_id.as_str()])
                    .iter()
                    .map(|(record, _)| BackgroundAgentSummary::from(record))
                    .collect::<Vec<_>>()
            });
            let key = chat_key(gcx, Topic::AgentsStatus, &id);
            if hub.replace(Partition::Project, key.clone(), rows).is_err() {
                hub.invalidate(
                    Partition::Project,
                    key.clone(),
                    refact_runtime_api::event_bus::GapReason::RetentionBoundary,
                );
                hub.topic_error(&key, ErrorCode::Unavailable);
            }
        }
        previous = desired;
        tokio::select! {
            _ = shutdown.changed() => break,
            result = topology.changed() => if result.is_err() { break; },
            result = revisions.changed() => if result.is_err() { break; },
            result = workspace.recv() => if matches!(result, Err(RecvError::Closed)) { break; },
        }
    }
}
