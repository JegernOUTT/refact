use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use refact_runtime_api::event_bus::{ErrorCode, Scope, Topic, TopicKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{app_state::AppState, apps, global_context::GlobalContext};

use crate::event_bus_core::keyed::{
    self, chat_id, decode_variant, encode_variant, scoped_key, variant, Producer, Projection,
};

use crate::event_bus_core::signals::apps::{CATALOG, CHANGE, MEMBERSHIP};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ViewSelector {
    view_id: Uuid,
    app_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding_id: Option<Uuid>,
}

pub(crate) fn validate(key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        resource_id, ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    match key.topic {
        Topic::AppsCatalog if chat_id(key).is_none() && variant(key).is_none() => Ok(()),
        Topic::AppsViews if resource_id.is_none() => match variant(key) {
            None => Ok(()),
            Some(raw)
                if decode_variant::<ViewSelector>(raw, "view").is_some_and(|selector| {
                    !selector.view_id.is_nil()
                        && !selector.app_id.is_nil()
                        && selector
                            .binding_id
                            .is_none_or(|id| !id.is_nil() && chat_id(key).is_some())
                }) =>
            {
                Ok(())
            }
            _ => Err(ErrorCode::InvalidScope),
        },
        _ => Err(ErrorCode::InvalidScope),
    }
}

pub(crate) fn view_key(
    gcx: &GlobalContext,
    host_chat: Option<&str>,
    view_id: Uuid,
    app_id: Uuid,
    binding_id: Option<Uuid>,
) -> TopicKey {
    let selector = ViewSelector {
        view_id,
        app_id,
        binding_id,
    };
    let variant = encode_variant("view", &selector).expect("bounded UUID selector");
    scoped_key(gcx, Topic::AppsViews, host_chat, None, Some(&variant))
}

fn host_chat_visible(
    session: &crate::chat::types::ChatSession,
    roots: &[std::path::PathBuf],
) -> bool {
    !session.closed
        && session.work_project_root.as_ref().map_or_else(
            || roots.is_empty() && session.thread.task_meta.is_none(),
            |root| roots.contains(root),
        )
}

fn hubs() -> &'static parking_lot::Mutex<Vec<Weak<crate::event_bus_core::hub::Hub>>> {
    static HUBS: OnceLock<parking_lot::Mutex<Vec<Weak<crate::event_bus_core::hub::Hub>>>> =
        OnceLock::new();
    HUBS.get_or_init(Default::default)
}

pub(crate) fn binding_workspace_changed(id: &str) {
    use crate::event_bus_core::hub::Partition;
    for hub in hubs().lock().iter().filter_map(Weak::upgrade) {
        for (partition, key) in hub.interests() {
            if partition == Partition::Project
                && key.topic == Topic::AppsViews
                && chat_id(&key) == Some(id)
            {
                hub.forget(partition, &key);
            }
        }
    }
    CHANGE.bump();
}

async fn watch_host_lifecycle(
    gcx: Weak<GlobalContext>,
    hub: Arc<crate::event_bus_core::hub::Hub>,
    closed: tokio_util::sync::CancellationToken,
) {
    use crate::event_bus_core::hub::Partition;
    use tokio::sync::broadcast::error::RecvError;
    use tokio_util::task::AbortOnDropHandle;

    let mut interests = hub.interest_changes();
    let mut watches: HashMap<String, AbortOnDropHandle<()>> = HashMap::new();
    let mut changes = CHANGE.subscribe();
    loop {
        let Some(context) = gcx.upgrade() else {
            return;
        };
        let wanted: HashSet<String> = hub
            .interests()
            .into_iter()
            .filter_map(|(partition, key)| {
                if partition == Partition::Project && key.topic == Topic::AppsViews {
                    chat_id(&key).map(str::to_owned)
                } else {
                    None
                }
            })
            .collect();
        watches.retain(|id, watch| wanted.contains(id) && !watch.is_finished());
        for id in wanted {
            if watches.contains_key(&id) {
                continue;
            }
            let session = context.chat_sessions.read().await.get(&id).cloned();
            let Some(session) = session else {
                continue;
            };
            let mut rx = {
                let guard = session.lock().await;
                if guard.closed {
                    continue;
                }
                guard.subscribe()
            };
            let cancel = closed.clone();
            let watch_hub = hub.clone();
            let watched_id = id.clone();
            watches.insert(id, AbortOnDropHandle::new(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        event = rx.recv() => match event {
                            Ok(event) if event.contains("\"worktree\"") => CHANGE.bump(),
                            Ok(_) => {},
                            Err(RecvError::Lagged(_)) => CHANGE.bump(),
                            Err(RecvError::Closed) => {
                                for (partition,key) in watch_hub.interests() {
                                    if partition == Partition::Project && key.topic == Topic::AppsViews && chat_id(&key) == Some(watched_id.as_str()) {
                                        watch_hub.forget(partition, &key);
                                    }
                                }
                                CHANGE.bump();
                                return;
                            }
                        }
                    }
                }
            })));
        }
        drop(context);
        tokio::select! {
            _ = closed.cancelled() => return,
            next = interests.changed() => if next.is_err() { return; },
            next = changes.changed() => if next.is_err() { return; },
        }
    }
}

fn event_uuid(event: &Value, field: &str) -> Option<Uuid> {
    event[field]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
}

pub(crate) async fn publish_open(
    app: &AppState,
    origin: &apps::AppRuntime,
    host_chat: Option<&str>,
    event: &apps::EventEnvelope,
) {
    use crate::event_bus_core::hub::Partition;

    let key = scoped_key(&app.gcx, Topic::AppsViews, host_chat, None, None);
    let hub = &app.gcx.event_bus;
    if !hub.interests().contains(&(Partition::Project, key.clone())) {
        return;
    }
    let caller = host_chat.map_or(apps::Caller::Host, |id| apps::Caller::HostChat {
        chat_id: id.into(),
    });
    let Ok(scope) = apps::work_caller(app, &caller).await else {
        return;
    };
    if scope.source_root != origin.root {
        return;
    }
    if let Some(app_id) = event_uuid(&event.data, "app_id") {
        if apps::validate_binding(
            app,
            origin,
            app_id,
            host_chat,
            event_uuid(&event.data, "binding_id"),
        )
        .await
        .is_err()
        {
            return;
        }
    } else {
        return;
    }
    let Projection::Snapshot(mut snapshot) = view_projection(app.gcx.clone(), key.clone()).await
    else {
        return;
    };
    if hub
        .publish(Partition::Project, key.clone(), &snapshot, Some(event))
        .is_ok()
    {
        snapshot["open_watermark"] = json!(event.seq);
        let _ = hub.replace(Partition::Project, key, &snapshot);
    }
}

type ViewCandidates = HashMap<Uuid, (Uuid, Uuid)>;
type Session = Arc<tokio::sync::Mutex<crate::chat::types::ChatSession>>;

struct HostCut {
    session: Session,
    roots: Vec<PathBuf>,
    source_root: PathBuf,
}

enum CutBusy {
    Sessions,
    Session,
    Views,
    Sources,
}

struct ViewCut(Projection, bool);

impl From<Projection> for ViewCut {
    fn from(projection: Projection) -> Self {
        Self(projection, false)
    }
}

fn empty_view_projection() -> Projection {
    Projection::Snapshot(json!({"views": [], "events": [], "sources": []}))
}

async fn capture_views(
    runtime: &apps::AppRuntime,
    key: &TopicKey,
    selector: Option<&ViewSelector>,
) -> ViewCandidates {
    runtime
        .views
        .lock()
        .await
        .projection_candidates(key, selector.map(|selector| selector.view_id))
        .filter(|(_, view)| view.live())
        .map(|(id, view)| (*id, (view.app_id, view.generation)))
        .collect()
}

async fn view_projection(gcx: Arc<GlobalContext>, key: TopicKey) -> Projection {
    let app = AppState::from_gcx(gcx.clone()).await;
    let host = chat_id(&key);
    let selector = variant(&key).and_then(|raw| decode_variant::<ViewSelector>(raw, "view"));
    let host_cut = if let Some(id) = host {
        let roots = crate::files_correction::get_unscoped_project_dirs(gcx.clone()).await;
        let Some(session) = gcx.chat_sessions.read().await.get(id).cloned() else {
            return Projection::Revoked;
        };
        let source_root = {
            let session = session.lock().await;
            if !host_chat_visible(&session, &roots) {
                return Projection::Revoked;
            }
            let Some(root) = crate::coordination::scope::session_source_root(&session) else {
                return Projection::Revoked;
            };
            root
        };
        Some(Arc::new(HostCut {
            session,
            roots,
            source_root,
        }))
    } else {
        None
    };
    let caller = host.map_or(apps::Caller::Host, |id| apps::Caller::HostChat {
        chat_id: id.into(),
    });
    let Ok(runtime) = apps::runtime(&app, &caller).await else {
        return Projection::Unavailable;
    };
    if let Some(host) = &host_cut {
        if !tokio::fs::canonicalize(&host.source_root)
            .await
            .is_ok_and(|root| root == runtime.root)
        {
            return Projection::Revoked;
        }
    }
    let candidates = capture_views(&runtime, &key, selector.as_ref()).await;
    finish_view_projection(
        gcx,
        runtime,
        key,
        host_cut,
        selector.map(Arc::new),
        candidates,
    )
    .await
}

async fn finish_view_projection(
    gcx: Arc<GlobalContext>,
    runtime: Arc<apps::AppRuntime>,
    key: TopicKey,
    host_cut: Option<Arc<HostCut>>,
    selector: Option<Arc<ViewSelector>>,
    candidates: ViewCandidates,
) -> Projection {
    let ids: BTreeSet<_> = candidates.values().map(|(id, _)| *id).collect();
    let candidates = Arc::new(candidates);
    loop {
        let interests: HashSet<_> = gcx
            .event_bus
            .interests()
            .into_iter()
            .filter_map(|(partition, key)| {
                (partition == crate::event_bus_core::hub::Partition::Project).then_some(key)
            })
            .collect();
        let journal = if selector.is_some() && !candidates.is_empty() {
            runtime.events.snapshot()
        } else {
            vec![]
        };
        let (gcx_for_cut, runtime_for_cut, key, host_for_cut, selector, candidates) = (
            gcx.clone(),
            runtime.clone(),
            key.clone(),
            host_cut.clone(),
            selector.clone(),
            candidates.clone(),
        );
        let result = runtime
            .store
            .with_active_app_revisions(ids.clone(), move |revisions| {
                cut_views(
                    &gcx_for_cut,
                    &runtime_for_cut,
                    &key,
                    host_for_cut.as_deref(),
                    selector.as_deref(),
                    &candidates,
                    revisions,
                    &interests,
                    journal,
                )
            })
            .await;
        match result {
            Ok(Ok(ViewCut(projection, removed))) => {
                if removed {
                    MEMBERSHIP.bump();
                    CHANGE.bump();
                }
                return projection;
            }
            Err(_) => return Projection::Unavailable,
            Ok(Err(CutBusy::Sessions)) => drop(gcx.chat_sessions.read().await),
            Ok(Err(CutBusy::Session)) => {
                if let Some(host) = &host_cut {
                    drop(host.session.lock().await);
                }
            }
            Ok(Err(CutBusy::Views)) => drop(runtime.views.lock().await),
            Ok(Err(CutBusy::Sources)) => runtime.automation.wait_for_view_snapshot_access().await,
        }
    }
}

fn cut_views(
    gcx: &GlobalContext,
    runtime: &apps::AppRuntime,
    key: &TopicKey,
    host: Option<&HostCut>,
    selector: Option<&ViewSelector>,
    candidates: &ViewCandidates,
    revisions: &BTreeMap<Uuid, String>,
    interests: &HashSet<TopicKey>,
    journal: Vec<apps::EventEnvelope>,
) -> Result<ViewCut, CutBusy> {
    let sessions = host
        .map(|_| gcx.chat_sessions.try_read())
        .transpose()
        .map_err(|_| CutBusy::Sessions)?;
    let session = if let Some(host) = host {
        let current = sessions
            .as_ref()
            .and_then(|sessions| sessions.get(chat_id(key)?));
        if !current.is_some_and(|session| Arc::ptr_eq(session, &host.session)) {
            return Ok(Projection::Revoked.into());
        }
        Some(host.session.try_lock().map_err(|_| CutBusy::Session)?)
    } else {
        None
    };
    let host_visible = host.zip(session.as_ref()).is_none_or(|(host, session)| {
        host_chat_visible(session, &host.roots)
            && crate::coordination::scope::session_source_root(session).as_ref()
                == Some(&host.source_root)
    });
    let workspace = session
        .as_ref()
        .and_then(|session| session.thread.app_workspace.as_ref())
        .and_then(|stored| stored.supported())
        .filter(|workspace| workspace.validate().is_ok());
    let binding_allowed = |app_id, binding_id: Option<Uuid>| {
        binding_id.is_none_or(|id| {
            workspace.is_some_and(|workspace| {
                workspace
                    .bindings
                    .iter()
                    .any(|b| b.app_id == app_id && b.binding_id == id)
            })
        })
    };
    let mut registry = runtime.views.try_lock().map_err(|_| CutBusy::Views)?;
    if !host_visible
        || selector.is_some_and(|selector| !binding_allowed(selector.app_id, selector.binding_id))
    {
        let removed = selector
            .and_then(|selector| {
                candidates
                    .get(&selector.view_id)
                    .map(|candidate| (selector, candidate))
            })
            .is_some_and(|(selector, (_, generation))| {
                registry.remove_generation_without_signal(key, selector.view_id, *generation)
            });
        return Ok(ViewCut(Projection::Revoked, removed));
    }
    let mut rows = registry
        .projection_candidates(key, selector.map(|selector| selector.view_id))
        .filter(|(id, view)| {
            candidates.get(*id) == Some(&(view.app_id, view.generation))
                && interests.contains(&view.key)
                && revisions.get(&view.app_id) == Some(&view.revision)
                && binding_allowed(view.app_id, view.binding_id)
        });
    let Some(selector) = selector else {
        return Ok(Projection::Snapshot(
            json!({"views":apps::Views::rows(rows),"events":[],"sources":[]}),
        )
        .into());
    };
    let Some((id, view)) = rows.next() else {
        drop(rows);
        let stale = registry
            .projection_candidates(key, Some(selector.view_id))
            .find(|(id, view)| {
                candidates.get(*id) == Some(&(view.app_id, view.generation))
                    && revisions.get(&view.app_id) != Some(&view.revision)
            })
            .map(|(_, view)| view.generation);
        let removed = stale.is_some_and(|generation| {
            registry.remove_generation_without_signal(key, selector.view_id, generation)
        });
        return Ok(ViewCut(empty_view_projection(), removed));
    };
    let views = apps::Views::rows(std::iter::once((id, view)));
    let sources = if view.source_ids.is_empty() {
        vec![]
    } else {
        runtime
            .automation
            .try_view_snapshot(&view.app_id.to_string(), &view.revision, &view.source_ids)
            .ok_or(CutBusy::Sources)?
    };
    let grants: HashMap<_, _> = sources
        .iter()
        .filter_map(|source| {
            source
                .view_stamp()
                .map(|stamp| (source.source_id.as_str(), stamp))
        })
        .collect();
    let events: Vec<_> = journal
        .into_iter()
        .filter_map(|mut event| {
            if event.seq <= view.events_after {
                return None;
            }
            let data = &event.data;
            let allowed = match event.kind.as_str() {
                "view_request" => {
                    event_uuid(data, "view_id") == Some(selector.view_id)
                        && event_uuid(data, "generation") == Some(view.generation)
                }
                "source" => {
                    if event_uuid(data, "app_id") != Some(view.app_id) {
                        return None;
                    }
                    let current = data["source_id"].as_str().and_then(|id| grants.get(id))?;
                    let stamp = event
                        .source_view_stamp
                        .filter(|stamp| stamp.same_grant(*current))?;
                    stamp.project_health(&mut event.data["health"]);
                    true
                }
                "state_changed" => {
                    event_uuid(data, "app_id") == Some(view.app_id)
                        && event_uuid(&data["scope"], "binding_id") == view.binding_id
                        && data["scope"]["type"] != "shared"
                        && (view.binding_id.is_none() || data["chat_id"].as_str() == chat_id(key))
                }
                "app_event" => {
                    event_uuid(data, "app_id") == Some(view.app_id)
                        && event_uuid(data, "binding_id") == view.binding_id
                        && (view.binding_id.is_none() || data["chat_id"].as_str() == chat_id(key))
                }
                "reset" => true,
                _ => false,
            };
            allowed.then_some(event)
        })
        .collect();
    Ok(Projection::Snapshot(json!({"views":views,"events":events,"sources":sources})).into())
}

/// Starts the apps topics. Only the event bus's full start calls it, core's own or refact-server's,
/// both behind core's guarded `event_bus::start`; it is public only for refact-server.
#[doc(hidden)]
pub fn start(gcx: &Arc<GlobalContext>) {
    {
        let mut hubs = hubs().lock();
        hubs.retain(|hub| hub.strong_count() > 0);
        hubs.push(Arc::downgrade(&gcx.event_bus));
    }

    keyed::spawn(
        gcx,
        watch_host_lifecycle(
            Arc::downgrade(gcx),
            gcx.event_bus.clone(),
            gcx.client_state.cancellation(),
        ),
    );
    if let Some(tx) = &gcx.trajectory_events_tx {
        keyed::forward_broadcast(gcx, tx.subscribe(), &CHANGE, |_| true);
    }
    keyed::spawn_producer(
        gcx,
        Producer {
            owns: |key| key.topic == Topic::AppsCatalog,
            eager: |gcx| vec![scoped_key(gcx, Topic::AppsCatalog, None, None, None)],
            coalesce: Duration::from_millis(20),
            changes: CATALOG.subscribe(),
            compute: Arc::new(|gcx, key| {
                Box::pin(async move {
                    let app = AppState::from_gcx(gcx).await;
                    let Ok(runtime) = apps::runtime(&app, &apps::Caller::Host).await else {
                        return Projection::Unavailable;
                    };
                    let catalog = if keyed::resource_id(&key).is_some() {
                        apps::published_catalog(&runtime.store).await
                    } else {
                        apps::catalog(&runtime).await
                    };
                    match catalog {
                        Ok(value) => Projection::Snapshot(value),
                        Err(error) => {
                            tracing::warn!(%error, "app catalog projection failed");
                            Projection::Unavailable
                        }
                    }
                })
            }),
        },
    );
    keyed::spawn_producer(
        gcx,
        Producer {
            owns: |key| key.topic == Topic::AppsViews,
            eager: |_| vec![],
            coalesce: Duration::from_millis(6),
            changes: CHANGE.subscribe(),
            compute: Arc::new(|gcx, key| Box::pin(view_projection(gcx, key))),
        },
    );
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn published(
        runtime: &apps::AppRuntime,
        slug: &str,
    ) -> refact_apps_core::PublishedBundle {
        let draft = runtime.store.create(slug, slug).await.unwrap();
        runtime.store.publish(slug, &draft.revision).await.unwrap()
    }

    fn snapshot(projection: Projection) -> Value {
        let Projection::Snapshot(value) = projection else {
            panic!("expected a view snapshot");
        };
        value
    }

    #[tokio::test]
    async fn apps_views_final_cut_rejects_replaced_registration_and_inactive_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let runtime = apps::runtime(&app, &apps::Caller::Host).await.unwrap();
        let a = published(&runtime, "alpha").await;
        let b = published(&runtime, "beta").await;
        let a_id = a.manifest.app_id;
        let b_id = b.manifest.app_id;
        let (_a_stream, view_id, key) = apps::subscribe_view(&app, None, a_id, None).await;
        let (_b_stream, b_view_id, b_key) = apps::subscribe_view(&app, None, b_id, None).await;
        let register = |view_id, app_id| {
            apps::execute(
                &app,
                apps::Caller::Host,
                apps::Command::ViewRegister {
                    view_id,
                    app_id,
                    chat_id: None,
                    binding_id: None,
                },
            )
        };
        let original = register(view_id, a_id).await.unwrap();
        register(b_view_id, b_id).await.unwrap();
        runtime.events.emit(
            "app_event",
            json!({"app_id": a_id, "fixture": "old registration"}),
        );
        let initial = snapshot(view_projection(gcx.clone(), key.clone()).await);
        assert_eq!(initial["views"][0]["generation"], original["generation"]);
        assert_eq!(initial["events"][0]["data"]["fixture"], "old registration");

        let selector = Arc::new(ViewSelector {
            view_id,
            app_id: a_id,
            binding_id: None,
        });
        let old_generation = capture_views(&runtime, &key, Some(&selector)).await;
        runtime.views.lock().await.remove(view_id);
        let replacement = register(view_id, a_id).await.unwrap();
        assert_ne!(replacement["generation"], original["generation"]);
        let stale = snapshot(
            finish_view_projection(
                gcx.clone(),
                runtime.clone(),
                key.clone(),
                None,
                Some(selector.clone()),
                old_generation,
            )
            .await,
        );
        assert_eq!(stale, json!({"views": [], "events": [], "sources": []}));
        let current = snapshot(view_projection(gcx.clone(), key.clone()).await);
        assert_eq!(current["views"][0]["generation"], replacement["generation"]);
        assert_eq!(current["events"], json!([]));

        let host_key = scoped_key(&gcx, Topic::AppsViews, None, None, None);
        let aggregate = capture_views(&runtime, &host_key, None).await;
        let scoped = capture_views(&runtime, &key, Some(&selector)).await;
        let other_store = refact_apps_core::AppStore::open(&runtime.root)
            .await
            .unwrap();
        let update = other_store
            .write_file("alpha", "README.md", b"New bundle".to_vec(), &a.revision)
            .await
            .unwrap();
        other_store
            .publish("alpha", &update.revision)
            .await
            .unwrap();
        other_store
            .write_file("beta", "README.md", b"Draft only".to_vec(), &b.revision)
            .await
            .unwrap();
        assert!(runtime.views.lock().await.lookup(view_id).is_ok());
        let list = snapshot(
            finish_view_projection(
                gcx.clone(),
                runtime.clone(),
                host_key,
                None,
                None,
                aggregate,
            )
            .await,
        );
        let rows = list["views"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["view_id"], json!(b_view_id));
        let stale = snapshot(
            finish_view_projection(
                gcx.clone(),
                runtime.clone(),
                key,
                None,
                Some(selector),
                scoped,
            )
            .await,
        );
        assert_eq!(stale, json!({"views": [], "events": [], "sources": []}));
        assert!(runtime.views.lock().await.lookup(view_id).is_err());
        let continuing = snapshot(view_projection(gcx.clone(), b_key).await);
        assert_eq!(continuing["views"][0]["view_id"], json!(b_view_id));
        crate::apps::runtimes(&gcx).shutdown().await;
    }

    #[tokio::test]
    async fn apps_views_final_cut_filters_detached_and_invalid_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![dir.path().into()];
        let app = AppState::from_gcx(gcx.clone()).await;
        let runtime = apps::runtime(&app, &apps::Caller::Host).await.unwrap();
        let bundle = published(&runtime, "fixture").await;
        let app_id = bundle.manifest.app_id;
        let chat = "bound-apps";
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let workspace = |bindings: &[Uuid]| {
            serde_json::from_value(json!({
            "schema_version": 1,
            "revision": 1,
            "bindings": bindings.iter().map(|id| json!({"binding_id": id, "app_id": app_id})).collect::<Vec<_>>(),
            "layout": {"kind": "leaf", "tabs": std::iter::once(json!({"kind": "chat", "ref": "self"}))
                .chain(bindings.iter().map(|id| json!({"kind": "app", "binding_id": id}))).collect::<Vec<_>>()}
        })).unwrap()
        };
        let mut chat_session = crate::chat::types::ChatSession::new(chat.into());
        chat_session.work_project_root = Some(runtime.root.clone());
        chat_session.thread.app_workspace = Some(workspace(&[a, b]));
        let session = Arc::new(tokio::sync::Mutex::new(chat_session));
        gcx.chat_sessions
            .write()
            .await
            .insert(chat.into(), session.clone());
        let host = Arc::new(HostCut {
            session: session.clone(),
            roots: vec![runtime.root.clone()],
            source_root: runtime.root.clone(),
        });
        let (_a_stream, view_id, key) =
            apps::subscribe_view(&app, Some(chat), app_id, Some(a)).await;
        let (_b_stream, b_view_id, b_key) =
            apps::subscribe_view(&app, Some(chat), app_id, Some(b)).await;
        for (id, view_key, binding) in [(view_id, key.clone(), a), (b_view_id, b_key.clone(), b)] {
            runtime
                .views
                .lock()
                .await
                .register(
                    id,
                    app_id,
                    Some(chat.into()),
                    Some(binding),
                    bundle.revision.clone(),
                    view_key,
                    vec![],
                    runtime.events.watermark(),
                    &gcx.event_bus,
                )
                .unwrap();
        }
        let host_key = scoped_key(&gcx, Topic::AppsViews, Some(chat), None, None);
        let aggregate = capture_views(&runtime, &host_key, None).await;
        assert_eq!(aggregate.len(), 2);
        let selector = Arc::new(ViewSelector {
            view_id,
            app_id,
            binding_id: Some(a),
        });
        let scoped = capture_views(&runtime, &key, Some(&selector)).await;
        session.lock().await.thread.app_workspace = Some(workspace(&[b]));
        let list = snapshot(
            finish_view_projection(
                gcx.clone(),
                runtime.clone(),
                host_key,
                Some(host.clone()),
                None,
                aggregate,
            )
            .await,
        );
        let rows = list["views"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["view_id"], json!(b_view_id));
        assert!(matches!(
            finish_view_projection(
                gcx.clone(),
                runtime.clone(),
                key,
                Some(host.clone()),
                Some(selector),
                scoped
            )
            .await,
            Projection::Revoked
        ));
        assert!(runtime.views.lock().await.lookup(view_id).is_err());
        assert!(runtime.views.lock().await.lookup(b_view_id).is_ok());

        let selector = Arc::new(ViewSelector {
            view_id: b_view_id,
            app_id,
            binding_id: Some(b),
        });
        let scoped = capture_views(&runtime, &b_key, Some(&selector)).await;
        {
            let mut session = session.lock().await;
            let stored = session.thread.app_workspace.as_mut().unwrap();
            let mut invalid = stored.supported().unwrap().clone();
            invalid.schema_version += 1;
            *stored = refact_chat_api::app_workspace::StoredAppWorkspace::Supported(invalid);
        }
        assert!(matches!(
            finish_view_projection(
                gcx.clone(),
                runtime,
                b_key,
                Some(host),
                Some(selector),
                scoped
            )
            .await,
            Projection::Revoked
        ));
        crate::apps::runtimes(&gcx).shutdown().await;
    }
}
