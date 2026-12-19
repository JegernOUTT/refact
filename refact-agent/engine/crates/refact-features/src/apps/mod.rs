mod actions;
pub(crate) mod automation_channels;
mod capabilities;
pub(crate) use capabilities::VIEW_DENIED;
mod commands;
pub mod context;
pub mod details;
mod document;
mod icon;
pub mod privacy;
pub mod process_sources;
pub mod protocol;
mod resources;
mod studio;
#[cfg(test)]
mod tests;
mod views;
pub use commands::{execute, Caller, Command};
#[cfg(test)]
pub(crate) use tests::subscribe_view;
pub use views::EventEnvelope;
pub(crate) use views::Views;
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::sync::Mutex;
use refact_apps_core::AppStore;

use crate::owned::SharedOutcome;

/// The engine's app runtimes: one per project, started on first use.
#[derive(Default)]
pub struct AppRuntimes {
    projects: Arc<Mutex<Projects>>,
}

/// The running projects and the starts in flight.
#[derive(Default)]
struct Projects {
    running: HashMap<PathBuf, Arc<AppRuntime>>,
    /// One start per project: a task of its own that publishes its runtime in `running` (or
    /// forgets a failed start) whether or not anyone still waits for it.
    starting: HashMap<PathBuf, SharedOutcome<Arc<AppRuntime>>>,
}

#[cfg(all(test, not(unix)))]
impl Projects {
    fn is_empty(&self) -> bool {
        self.running.is_empty() && self.starting.is_empty()
    }
}

/// The engine's app runtimes, kept in a `GlobalContext` slot (core cannot name the type).
pub fn runtimes(gcx: &crate::global_context::GlobalContext) -> Arc<AppRuntimes> {
    gcx.slots.get_or_default()
}

pub struct AppRuntime {
    pub store: AppStore,
    pub root: PathBuf,
    pub views: Arc<Mutex<views::Views>>,
    pub events: Arc<views::EventJournal>,
    pub activation: Mutex<()>,
    pub actions: Mutex<actions::ActionRuntime>,
    pub automation: Arc<refact_scheduler_core::sources::AutomationService>,
    pub generic: Arc<crate::scheduler::generic_runtime::GenericAutomationRuntime>,
    forwarder: Mutex<Option<tokio::task::JoinHandle<()>>>,
    _store_watcher: Option<notify::RecommendedWatcher>,
    pub process_sources: Arc<process_sources::ProcessSourceAdapter>,
    process_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}
impl AppRuntimes {
    /// The project's app runtime, started on first use. Every caller for a project joins its one
    /// start, which runs as a task of its own: a cancelled caller neither abandons a start halfway
    /// nor lets a retry construct the project's services a second time next to it.
    pub async fn get(
        &self,
        root: PathBuf,
        gcx: crate::global_context::SharedGlobalContext,
    ) -> Result<Arc<AppRuntime>, String> {
        let root = tokio::fs::canonicalize(root)
            .await
            .map_err(|e| e.to_string())?;
        let started = {
            let mut projects = self.projects.lock().await;
            if gcx.shutdown_flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err("app runtime is shutting down".into());
            }
            if let Some(runtime) = projects.running.get(&root) {
                return Ok(runtime.clone());
            }
            match projects.starting.get(&root) {
                Some(started) => started.clone(),
                None => {
                    if projects.running.len() + projects.starting.len() >= 32 {
                        return Err("app runtime project capacity reached".into());
                    }
                    let started = crate::owned::spawn_shared(start_and_publish(
                        self.projects.clone(),
                        root.clone(),
                        gcx,
                    ));
                    projects.starting.insert(root, started.clone());
                    started
                }
            }
        };
        crate::owned::wait(started).await
    }
    pub async fn shutdown(&self) {
        // Starts in flight publish their runtimes first: they go on without their callers. How a
        // start ended is its callers' business; the shared outcome never panics here.
        let starting: Vec<_> = self
            .projects
            .lock()
            .await
            .starting
            .values()
            .cloned()
            .collect();
        for started in starting {
            let _ = started.await;
        }
        let projects = std::mem::take(&mut self.projects.lock().await.running);
        // Approvals first: admission closes for every project before any drain waits (a project
        // waited for must not keep another one admitting), then the approvals admitted before end
        // (their writes, checks and rollbacks) while the source services they write to still run.
        for runtime in projects.values() {
            runtime.generic.close_approval_admission();
        }
        for runtime in projects.values() {
            runtime.generic.drain_approvals().await;
        }
        for runtime in projects.values() {
            runtime.views.lock().await.clear();
            runtime.process_sources.shutdown().await;
            if let Some(handle) = runtime.process_task.lock().await.take() {
                let _ = handle.await;
            }
            runtime.automation.shutdown().await;
            runtime.generic.shutdown().await;
            if let Some(handle) = runtime.forwarder.lock().await.take() {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
}

/// Starts `root`'s runtime and publishes it in `projects`, or forgets the start when it fails.
async fn start_and_publish(
    projects: Arc<Mutex<Projects>>,
    root: PathBuf,
    gcx: crate::global_context::SharedGlobalContext,
) -> Result<Arc<AppRuntime>, String> {
    let started = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        AppRuntime::start(root.clone(), gcx),
    ))
    .await;
    let mut projects = projects.lock().await;
    projects.starting.remove(&root);
    match started {
        Ok(Ok(runtime)) => {
            projects.running.insert(root, runtime.clone());
            Ok(runtime)
        }
        Ok(Err(error)) => Err(error),
        Err(panic) => {
            drop(projects);
            std::panic::resume_unwind(panic)
        }
    }
}

impl AppRuntime {
    /// Opens `root`'s app store, automation service and journals and starts its tasks.
    async fn start(
        root: PathBuf,
        gcx: crate::global_context::SharedGlobalContext,
    ) -> Result<Arc<AppRuntime>, String> {
        let store = AppStore::open(&root).await?;
        // The automation service, the credential store and the journals open SQLite databases (an
        // fsync each): they open on the blocking pool, never on this async worker.
        let (automation, credentials) = crate::owned::blocking({
            let root = root.clone();
            move || {
                let automation =
                    refact_scheduler_core::sources::AutomationService::new_suspended(&root)?;
                #[cfg(test)]
                start_hooks::reached(&root, start_hooks::Stage::AutomationOpened);
                let credentials =
                    crate::scheduler::credentials::AutomationCredentialStore::open(&root, None)?;
                Ok((automation, credentials))
            }
        })
        .await?;
        automation
            .set_credential_resolver(Some(Arc::new(credentials)))
            .await?;
        #[cfg(test)]
        start_hooks::reached(&root, start_hooks::Stage::CredentialsInstalled);
        // Published manifests, not a first UI fetch, are the source of desired App collectors.
        let listing = store.list().await?;
        let mut published_ids = std::collections::HashSet::new();
        for record in listing.apps {
            if record.active_revision.is_none() {
                continue;
            }
            let bundle = store.published(&record.slug).await?;
            let id = bundle.manifest.app_id.to_string();
            published_ids.insert(id.clone());
            automation
                .configure(&id, bundle.revision, bundle.manifest.sources)
                .await?;
        }
        let recorded = crate::owned::blocking({
            let root = root.clone();
            move || {
                refact_scheduler_core::automation::AutomationJournal::open(&root)?.list_sources()
            }
        })
        .await?;
        for source in recorded {
            if source.app_id != crate::scheduler::generic_runtime::PROJECT_SOURCE_OWNER
                && !published_ids.contains(&source.app_id)
            {
                automation.unconfigure(&source.app_id).await?;
            }
        }
        let generic = crate::owned::blocking({
            let (root, gcx, automation) = (root.clone(), gcx.clone(), automation.clone());
            move || {
                #[cfg(test)]
                start_hooks::reached(&root, start_hooks::Stage::GenericStarting);
                let generic = crate::scheduler::generic_runtime::GenericAutomationRuntime::new(
                    root.clone(),
                    &gcx,
                    automation,
                );
                #[cfg(test)]
                start_hooks::reached(&root, start_hooks::Stage::GenericStarted);
                generic
            }
        })
        .await?;
        generic.tick().await?;
        let process_sources = process_sources::ProcessSourceAdapter::new(
            gcx.clone(),
            root.clone(),
            automation.clone(),
        );
        let process_task = process_sources.start();
        let mut subscription = automation.subscribe();
        automation.activate().await?;
        let events = Arc::new(views::EventJournal::new());
        let forward_events = events.clone();
        let views = Arc::new(Mutex::new(views::Views::default()));
        let demand_views = views.clone();
        let demand_automation = automation.clone();
        let closed = gcx.client_state.cancellation();
        let mut interests = gcx.event_bus.interest_changes();
        let mut membership = crate::event_bus_core::signals::apps::MEMBERSHIP.subscribe();
        let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
        let forwarder = tokio::spawn(async move {
            let mut demands = std::collections::HashSet::new();
            let mut dirty = true;
            loop {
                if dirty {
                    let active = demand_views.lock().await.active();
                    let mut next = std::collections::HashSet::new();
                    for (id, view) in active {
                        if !view.live() {
                            continue;
                        }
                        for source in view.source_ids {
                            next.insert((view.app_id.to_string(), source, format!("view:{id}")));
                        }
                    }
                    for (app, source, consumer) in demands.difference(&next) {
                        let _ = demand_automation
                            .set_demand(app, source, consumer, false)
                            .await;
                    }
                    let mut applied = std::collections::HashSet::new();
                    for (app, source, consumer) in next {
                        if demands.contains(&(app.clone(), source.clone(), consumer.clone()))
                            || demand_automation
                                .set_demand(&app, &source, &consumer, true)
                                .await
                                .is_ok()
                        {
                            applied.insert((app, source, consumer));
                        }
                    }
                    demands = applied;
                    dirty = false;
                }
                tokio::select! {
                    _ = closed.cancelled() => break,
                    changed = workspace_signal(&mut workspace) => {
                        if !changed { break; }
                        demand_views.lock().await.clear();
                        crate::event_bus_core::signals::apps::CHANGE.bump();
                        dirty = true;
                    }
                    changed = interests.changed() => if changed.is_err() { break; } else { dirty = true; },
                    changed = membership.changed() => if changed.is_err() { break; } else { dirty = true; },
                    event = subscription.recv() => match event {
                        Ok(event) => forward_events.emit_source(event),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => { forward_events.emit("reset", serde_json::json!({"reason":"source_gap"})); },
                        Err(_) => break,
                    },
                }
            }
        });
        let store_watcher = watch_store(&root);
        let runtime = Arc::new(AppRuntime {
            store,
            root: root.clone(),
            views,
            events,
            activation: Mutex::new(()),
            actions: Mutex::new(actions::ActionRuntime::default()),
            automation,
            generic,
            forwarder: Mutex::new(Some(forwarder)),
            _store_watcher: store_watcher,
            process_sources,
            process_task: Mutex::new(Some(process_task)),
        });
        Ok(runtime)
    }
}

/// The stages of an app runtime's start, for tests that hold a start at one of them.
#[cfg(test)]
pub(crate) mod start_hooks {
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Stage {
        /// The project's automation service is open (on the blocking pool).
        AutomationOpened,
        /// The start installed its credential resolver in that service.
        CredentialsInstalled,
        /// The generic automation runtime is about to be constructed (on the blocking pool).
        GenericStarting,
        /// It is constructed and installed the service's authority validator.
        GenericStarted,
    }

    type Hook = Arc<dyn Fn(&Path, Stage) + Send + Sync>;

    static HOOKS: Mutex<Vec<(u64, Hook)>> = Mutex::new(Vec::new());

    /// Calls `hook` at every stage of every start until the guard drops; a hook checks the root it
    /// is about.
    pub(crate) fn on_stage(hook: impl Fn(&Path, Stage) + Send + Sync + 'static) -> StageHook {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, Arc::new(hook)));
        StageHook(id)
    }

    /// Removes its hook when dropped.
    pub(crate) struct StageHook(u64);

    impl Drop for StageHook {
        fn drop(&mut self) {
            HOOKS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(id, _)| *id != self.0);
        }
    }

    pub(super) fn reached(root: &Path, stage: Stage) {
        let hooks: Vec<Hook> = HOOKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, hook)| hook.clone())
            .collect();
        for hook in hooks {
            hook(root, stage);
        }
    }
}

async fn workspace_signal(source: &mut Option<tokio::sync::broadcast::Receiver<()>>) -> bool {
    match source {
        Some(source) => !matches!(
            source.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ),
        None => std::future::pending().await,
    }
}

fn watch_store(root: &std::path::Path) -> Option<notify::RecommendedWatcher> {
    use notify::{RecursiveMode, Watcher};
    let store = root.join(".refact/apps");
    let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_err()
            || event.is_ok_and(|event| !matches!(event.kind, notify::EventKind::Access(_)))
        {
            crate::event_bus_core::signals::apps::store_changed();
        }
    })
    .and_then(|mut watcher| {
        watcher.watch(&store, RecursiveMode::Recursive)?;
        Ok(watcher)
    });
    match watcher {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            tracing::warn!(%error, "could not watch app store");
            None
        }
    }
}

pub(crate) async fn catalog(runtime: &AppRuntime) -> Result<serde_json::Value, String> {
    let (listing, mut artwork) = runtime.store.list_projected(icon::project).await?;
    let mut result = serde_json::to_value(&listing).map_err(|e| e.to_string())?;
    if let Some(apps) = result["apps"].as_array_mut() {
        for (value, record) in apps.iter_mut().zip(&listing.apps) {
            if let Some(Some(icon)) = artwork.remove(&record.slug) {
                value["icon_artwork"] = serde_json::to_value(icon).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(result)
}

fn published_ui_path(path: &str) -> bool {
    path.starts_with("ui/") || path.starts_with("assets/")
}

pub(crate) async fn published_catalog(store: &AppStore) -> Result<serde_json::Value, String> {
    use serde_json::json;

    let mut apps = store
        .list_published_projected(|bundle| {
            let manifest = &bundle.manifest;
            if !published_ui_path(&manifest.entrypoint) {
                return None;
            }
            let icon = manifest
                .icon
                .as_deref()
                .filter(|path| path.starts_with("lucide:") || published_ui_path(path));
            Some(json!({
                "slug": manifest.app_id,
                "manifest": {
                    "schema_version": manifest.schema_version,
                    "app_id": manifest.app_id,
                    "name": manifest.name,
                    "description": manifest.description,
                    "icon": icon,
                    "entrypoint": manifest.entrypoint,
                    "sources": [], "actions": [], "permissions": [],
                },
                "icon_artwork": icon.and_then(|_| icon::project(bundle)),
                "revision": bundle.revision,
                "active_revision": bundle.revision,
            }))
        })
        .await?;
    apps.sort_by(|a, b| {
        a["manifest"]["name"]
            .as_str()
            .cmp(&b["manifest"]["name"].as_str())
    });
    Ok(json!({"apps": apps, "diagnostics": []}))
}

pub(crate) async fn published_ui(
    store: &AppStore,
    id: uuid::Uuid,
    revision: &str,
) -> Result<String, String> {
    let mut bundle = store.published_by_id(id, revision).await?;
    bundle.files.retain(|path, _| published_ui_path(path));
    tokio::task::spawn_blocking(move || document::inline(&bundle))
        .await
        .map_err(|error| error.to_string())?
}

pub(crate) async fn work_caller(
    app: &crate::app_state::AppState,
    caller: &Caller,
) -> Result<crate::coordination::scope::WorkCaller, String> {
    let caller = match caller {
        Caller::Host => crate::coordination::scope::operator_caller(app)
            .await
            .map_err(|e| e.message)?,
        Caller::HostChat {
            chat_id,
        } => {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(chat_id)
                .cloned()
                .ok_or("host chat unavailable")?;
            let model = session.lock().await.thread.model.clone();
            crate::coordination::scope::model_caller(app, chat_id, &model)
                .await
                .map_err(|e| e.message)?
        }
        Caller::Tool {
            chat_id,
            model,
        } => {
            let model = match model {
                Some(model) => model.clone(),
                None => {
                    let session = app
                        .chat
                        .sessions
                        .read()
                        .await
                        .get(chat_id)
                        .cloned()
                        .ok_or("caller chat unavailable")?;
                    let model = session.lock().await.thread.model.clone();
                    model
                }
            };
            crate::coordination::scope::model_caller(app, chat_id, &model)
                .await
                .map_err(|e| e.message)?
        }
    };
    Ok(caller)
}

pub async fn runtime(
    app: &crate::app_state::AppState,
    caller: &Caller,
) -> Result<Arc<AppRuntime>, String> {
    let caller = work_caller(app, caller).await?;
    crate::apps::runtimes(&app.gcx)
        .get(caller.source_root, app.gcx.clone())
        .await
}

pub async fn validate_binding(
    app: &crate::app_state::AppState,
    runtime: &AppRuntime,
    app_id: uuid::Uuid,
    chat_id: Option<&str>,
    binding_id: Option<uuid::Uuid>,
) -> Result<(), String> {
    match (chat_id, binding_id) {
        (None, None) => Ok(()),
        (Some(chat_id), Some(binding_id)) => {
            let session = app
                .chat
                .sessions
                .read()
                .await
                .get(chat_id)
                .cloned()
                .ok_or("binding chat unavailable")?;
            let session = session.lock().await;
            if session.closed {
                return Err("binding chat unavailable".into());
            }
            let workspace = session
                .thread
                .app_workspace
                .as_ref()
                .and_then(|w| w.supported())
                .cloned()
                .ok_or("unsupported or missing app workspace")?;
            workspace.validate()?;
            let model = session.thread.model.clone();
            drop(session);
            let scope = crate::coordination::scope::model_caller(app, chat_id, &model)
                .await
                .map_err(|e| e.message)?;
            if tokio::fs::canonicalize(&scope.source_root)
                .await
                .map_err(|_| "binding root unavailable")?
                != runtime.root
            {
                return Err("binding belongs to another project".into());
            }
            if !workspace
                .bindings
                .iter()
                .any(|b| b.binding_id == binding_id && b.app_id == app_id)
            {
                return Err("binding does not target app".into());
            }
            Ok(())
        }
        _ => Err("chat_id and binding_id must be supplied together".into()),
    }
}

pub async fn document(
    app: &crate::app_state::AppState,
    app_id: uuid::Uuid,
    chat_id: Option<String>,
    binding_id: Option<uuid::Uuid>,
) -> Result<serde_json::Value, String> {
    document_at_revision(app, app_id, chat_id, binding_id, None).await
}

pub(crate) async fn document_at_revision(
    app: &crate::app_state::AppState,
    app_id: uuid::Uuid,
    chat_id: Option<String>,
    binding_id: Option<uuid::Uuid>,
    expected_revision: Option<&str>,
) -> Result<serde_json::Value, String> {
    let host = chat_id
        .as_ref()
        .map(|chat_id| Caller::HostChat {
            chat_id: chat_id.clone(),
        })
        .unwrap_or(Caller::Host);
    let runtime = runtime(app, &host).await?;
    validate_binding(
        app,
        &runtime,
        app_id,
        if binding_id.is_some() {
            chat_id.as_deref()
        } else {
            None
        },
        binding_id,
    )
    .await?;
    let _activation = runtime.activation.lock().await;
    let record = runtime.store.get_by_id(app_id).await?;
    let bundle = runtime.store.published(&record.slug).await?;
    if expected_revision.is_some_and(|expected| expected != bundle.revision) {
        return Err("published revision conflict".into());
    }
    runtime
        .automation
        .configure(
            &app_id.to_string(),
            bundle.revision.clone(),
            bundle.manifest.sources.clone(),
        )
        .await?;
    let html = document::inline(&bundle)?;
    let files: std::collections::BTreeMap<_, _> = bundle
        .files
        .iter()
        .filter_map(|(k, v)| String::from_utf8(v.clone()).ok().map(|v| (k.clone(), v)))
        .collect();
    let state = runtime
        .store
        .read_state(
            &record.slug,
            binding_id
                .map(|binding_id| refact_apps_core::StateScope::Binding {
                    binding_id,
                })
                .unwrap_or(refact_apps_core::StateScope::Standalone),
        )
        .await?;
    Ok(
        serde_json::json!({"app_id":app_id,"revision":bundle.revision,"html":html,"files":files,"state":state,"sources":bundle.manifest.sources,"manifest":bundle.manifest}),
    )
}

pub async fn preflight_tool_records(
    app: &crate::app_state::AppState,
    caller: &Caller,
) -> Result<(), String> {
    let runtime = runtime(app, caller).await?;
    privacy::preflight_metadata(app, &runtime, caller).await
}

pub async fn execute_tool_source_control(
    app: &crate::app_state::AppState,
    caller: Caller,
    app_id: uuid::Uuid,
    source_id: String,
    operation: String,
    expected_revision: &str,
) -> Result<serde_json::Value, String> {
    if !matches!(caller, Caller::Tool { .. }) {
        return Err("source grants require tool invocation".into());
    }
    let runtime = runtime(app, &caller).await?;
    // The operation runs under the runtime's activation lock as a task of its own: once it
    // starts it finishes (a source grant authorizes the bindings and then grants the source),
    // whatever became of the caller, and later operations wait for it.
    let (app, expected_revision) = (app.clone(), expected_revision.to_string());
    let approvals = runtime.generic.approvals.clone();
    crate::owned::finish_detached("app source control", &approvals, |ticket| async move {
        control_source(
            &app,
            &runtime,
            &caller,
            app_id,
            &source_id,
            &operation,
            &expected_revision,
            &ticket,
        )
        .await
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn control_source(
    app: &crate::app_state::AppState,
    runtime: &AppRuntime,
    caller: &Caller,
    app_id: uuid::Uuid,
    source_id: &str,
    operation: &str,
    expected_revision: &str,
    ticket: &crate::owned::Ticket,
) -> Result<serde_json::Value, String> {
    let _activation = runtime.activation.lock().await;
    privacy::preflight_metadata(app, runtime, caller).await?;
    let record = runtime.store.get_by_id(app_id).await?;
    let bundle = runtime.store.published(&record.slug).await?;
    if bundle.revision != expected_revision {
        return Err("active revision conflict".into());
    }
    let source = bundle
        .manifest
        .sources
        .iter()
        .find(|s| s.source_id == source_id)
        .ok_or("source not declared")?;
    runtime
        .automation
        .configure(
            &app_id.to_string(),
            bundle.revision.clone(),
            bundle.manifest.sources.clone(),
        )
        .await?;
    // What a grant approves: the source as configured here, under the activation lock (the
    // published revision's definition with the policy the host applied to it, by the digest of
    // that compiled configuration). The policy changes independently of publication, by this or
    // another engine sharing the source service.
    let approved_digest = if operation == "grant" {
        Some(
            runtime
                .automation
                .source_config_digest(&app_id.to_string(), source_id)
                .await?,
        )
    } else {
        None
    };
    if matches!(
        source.driver,
        refact_apps_core::SourceDriver::Process { .. }
    ) && operation == "grant"
    {
        let Caller::Tool {
            chat_id, ..
        } = caller
        else {
            unreachable!()
        };
        runtime
            .process_sources
            .sync(
                &app_id.to_string(),
                &bundle.revision,
                std::slice::from_ref(source),
                chat_id,
            )
            .await?;
    }
    if operation == "revoke" {
        runtime
            .process_sources
            .revoke(&app_id.to_string(), &source_id)
            .await;
    }
    match operation {
        // The bindings and the grant hold for exactly the published revision approved, its
        // definition of the source and the policy applied to it (the configuration digest read
        // above): a source another engine configured differently before the approval read it
        // (another revision, even with the same definition, or another policy at the same
        // revision), or removed or replaced before the grant, gets neither.
        "grant" => {
            crate::scheduler::source_authorization::authorize_source_bindings(
                &runtime.root,
                &runtime.automation,
                &app_id.to_string(),
                &source_id,
                crate::scheduler::source_authorization::Approved::Published {
                    revision: bundle.revision.clone(),
                    definition: source.clone(),
                    digest: approved_digest.ok_or("source grant without its configuration")?,
                },
                crate::scheduler::source_authorization::FinalGrant::Source,
                ticket,
            )
            .await?
        }
        "revoke" => {
            runtime
                .automation
                .set_grant(&app_id.to_string(), &source_id, false)
                .await?
        }
        "pause" => {
            runtime
                .automation
                .pause(&app_id.to_string(), &source_id, true)
                .await?
        }
        "resume" => {
            runtime
                .automation
                .pause(&app_id.to_string(), &source_id, false)
                .await?
        }
        "start" => {
            let digest = runtime
                .automation
                .source_config_digest(&app_id.to_string(), &source_id)
                .await?;
            runtime
                .automation
                .set_source_control(
                    &app_id.to_string(),
                    &source_id,
                    &digest,
                    refact_scheduler_core::automation::SourceControl {
                        background: true,
                        resume_after_restart: true,
                        ..Default::default()
                    },
                )
                .await?
        }
        "stop" => {
            let digest = runtime
                .automation
                .source_config_digest(&app_id.to_string(), &source_id)
                .await?;
            runtime
                .automation
                .set_source_control(
                    &app_id.to_string(),
                    &source_id,
                    &digest,
                    refact_scheduler_core::automation::SourceControl::default(),
                )
                .await?
        }
        _ => return Err("unsupported source operation".into()),
    }
    Ok(serde_json::json!({"status":"applied","source_id":source_id,"operation":operation}))
}

pub async fn execute_tool_endpoint_grant(
    app: &crate::app_state::AppState,
    caller: Caller,
    app_id: uuid::Uuid,
    source_id: String,
    expected_revision: &str,
    origin: String,
    allowed_private_ips: Vec<std::net::IpAddr>,
) -> Result<serde_json::Value, String> {
    if !matches!(caller, Caller::Tool { .. }) {
        return Err("endpoint grant requires tool invocation".into());
    }
    let runtime = runtime(app, &caller).await?;
    let _activation = runtime.activation.lock().await;
    privacy::preflight_metadata(app, &runtime, &caller).await?;
    let record = runtime.store.get_by_id(app_id).await?;
    let bundle = runtime.store.published(&record.slug).await?;
    if bundle.revision != expected_revision {
        return Err("active revision conflict".into());
    }
    let source = bundle
        .manifest
        .sources
        .iter()
        .find(|s| s.source_id == source_id)
        .ok_or("source not declared")?;
    let url = match &source.driver {
        refact_apps_core::SourceDriver::HttpPoll {
            url, ..
        }
        | refact_apps_core::SourceDriver::Sse {
            url,
        }
        | refact_apps_core::SourceDriver::Websocket {
            url,
        } => url,
        _ => return Err("source is not network driven".into()),
    };
    let actual = reqwest::Url::parse(url)
        .map_err(|_| "invalid source endpoint")?
        .origin()
        .ascii_serialization();
    if actual != origin {
        return Err("granted origin does not match source endpoint".into());
    }
    runtime
        .automation
        .configure(
            &app_id.to_string(),
            bundle.revision,
            bundle.manifest.sources.clone(),
        )
        .await?;
    runtime
        .automation
        .set_endpoint_grant(
            &app_id.to_string(),
            &source_id,
            Some(refact_scheduler_core::sources::EndpointGrant {
                origin: origin.clone(),
                allowed_private_ips,
            }),
        )
        .await?;
    runtime
        .automation
        .set_grant(&app_id.to_string(), &source_id, true)
        .await?;
    Ok(serde_json::json!({"status":"applied","source_id":source_id,"origin":origin}))
}
