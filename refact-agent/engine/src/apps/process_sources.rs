use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Weak},
};
use refact_apps_core::{Permission, SourceDefinition, SourceDriver};
use refact_scheduler_core::sources::AutomationService;
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};
use crate::{
    exec::{ExecProcessId, ExecProcessSnapshot},
    global_context::GlobalContext,
};

const MAX_TARGETS: usize = 1024;
const MAX_TEXT: usize = 32 * 1024;

struct Target {
    app: String,
    source: String,
    revision: String,
    config_digest: String,
    generation: String,
    process: ExecProcessId,
    caller: String,
    checkout: PathBuf,
    cursor: u64,
    terminal_sent: bool,
}
#[derive(Default)]
struct State {
    targets: HashMap<(String, String), Target>,
    by_process: HashMap<ExecProcessId, HashSet<(String, String)>>,
}

pub struct ProcessSourceAdapter {
    gcx: Weak<GlobalContext>,
    root: PathBuf,
    service: Arc<AutomationService>,
    state: Mutex<State>,
    cancel: watch::Sender<bool>,
    wake: tokio::sync::Notify,
    started: std::sync::atomic::AtomicBool,
}
async fn recv_update<T: Clone>(source: &mut Option<tokio::sync::broadcast::Receiver<T>>) -> bool {
    match source {
        Some(source) => !matches!(
            source.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Closed)
        ),
        None => std::future::pending().await,
    }
}

impl ProcessSourceAdapter {
    pub fn new(
        gcx: Arc<GlobalContext>,
        root: PathBuf,
        service: Arc<AutomationService>,
    ) -> Arc<Self> {
        let (cancel, _) = watch::channel(false);
        Arc::new(Self {
            gcx: Arc::downgrade(&gcx),
            root,
            service,
            state: Mutex::new(State::default()),
            cancel,
            wake: tokio::sync::Notify::new(),
            started: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The runtime owns and joins the returned task. Only confirmed tool code calls sync.
    pub fn start(self: &Arc<Self>) -> JoinHandle<()> {
        let this = self.clone();
        let mut cancel = this.cancel.subscribe();
        // Subscribe before returning so initial output cannot fall between registration and startup.
        let Some(gcx) = this.gcx.upgrade() else {
            return tokio::spawn(async {});
        };
        let mut output = gcx.exec_registry.subscribe_output();
        let mut completion = gcx.exec_registry.subscribe_completion();
        let mut spawn = gcx.exec_registry.subscribe_spawn();
        let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
        let mut trajectory = gcx.trajectory_events_tx.as_ref().map(|tx| tx.subscribe());
        let mut sources = this.service.subscribe();
        let already_started = this.started.swap(true, std::sync::atomic::Ordering::AcqRel);
        tokio::spawn(async move {
            if already_started {
                return;
            }
            loop {
                if *cancel.borrow() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel.changed() => break,
                    event = output.recv() => match event {
                        Ok(chunk) => this.pump(Some(&chunk.process_id), false).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => this.pump(None, true).await,
                        Err(_) => break,
                    },
                    event = completion.recv() => match event {
                        Ok(event) => this.pump(Some(&event.process_id), false).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => this.pump(None, true).await,
                        Err(_) => break,
                    },
                    event = spawn.recv() => match event {
                        Ok(event) => this.pump(Some(&event.process_id), false).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => this.pump(None, true).await,
                        Err(_) => break,
                    },
                    _ = this.wake.notified() => this.pump(None, false).await,
                    event = recv_update(&mut workspace) => if event { this.pump(None, false).await; } else { break; },
                    event = recv_update(&mut trajectory) => if event { this.pump(None, false).await; } else { break; },
                    event = sources.recv() => match event {
                        Ok(event) if matches!(event.status, refact_scheduler_core::sources::SourceStatus::Running) => this.pump(None, false).await,
                        Ok(_) => {},
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => this.pump(None, true).await,
                        Err(_) => break,
                    },
                }
            }
        })
    }

    pub async fn sync(
        &self,
        app: &str,
        revision: &str,
        defs: &[SourceDefinition],
        approved_caller_chat: &str,
    ) -> Result<(), String> {
        if *self.cancel.borrow() {
            return Err("process adapter shut down".into());
        }
        if approved_caller_chat.is_empty() {
            return Err("process source requires an owning caller chat".into());
        }
        let snapshots = self.service.snapshot(app).await;
        let mut targets = Vec::new();
        for def in defs {
            let SourceDriver::Process {
                process_id,
                chat_id,
            } = &def.driver
            else {
                continue;
            };
            if !def
                .permissions
                .iter()
                .any(|p| matches!(p, Permission::Process))
            {
                return Err("process source requires process permission".into());
            }
            if chat_id
                .as_deref()
                .is_some_and(|chat| chat != approved_caller_chat)
            {
                return Err("manifest chat identity is not process authority".into());
            }
            let process = ExecProcessId(process_id.clone());
            let checkout = self.owner_checkout(approved_caller_chat).await?;
            self.authorize(&process, approved_caller_chat, &checkout)
                .await?;
            let generation = snapshots
                .iter()
                .find(|s| s.source_id == def.source_id)
                .ok_or("process source must first be configured")?
                .generation
                .clone();
            targets.push(Target {
                app: app.into(),
                source: def.source_id.clone(),
                revision: revision.into(),
                config_digest: self
                    .service
                    .source_config_digest(app, &def.source_id)
                    .await?,
                generation,
                process,
                caller: approved_caller_chat.into(),
                checkout,
                cursor: 0,
                terminal_sent: false,
            });
        }
        let mut state = self.state.lock().await;
        if state.targets.len() + targets.len() > MAX_TARGETS {
            return Err("process source capacity reached".into());
        }
        state
            .targets
            .retain(|(a, _), t| a != app || t.revision == revision);
        for target in targets {
            let key = (target.app.clone(), target.source.clone());
            let unchanged = state.targets.get(&key).is_some_and(|old| {
                old.revision == target.revision
                    && old.config_digest == target.config_digest
                    && old.generation == target.generation
                    && old.process == target.process
                    && old.caller == target.caller
                    && old.checkout == target.checkout
            });
            if !unchanged {
                state.targets.insert(key, target);
            }
        }
        state.by_process.clear();
        let indexed: Vec<_> = state
            .targets
            .iter()
            .map(|(k, t)| (t.process.clone(), k.clone()))
            .collect();
        for (process, key) in indexed {
            state.by_process.entry(process).or_default().insert(key);
        }
        self.wake.notify_one();
        Ok(())
    }

    async fn owner_checkout(&self, caller: &str) -> Result<PathBuf, String> {
        let gcx = self.gcx.upgrade().ok_or("process runtime unavailable")?;
        let session = gcx
            .chat_sessions
            .read()
            .await
            .get(caller)
            .cloned()
            .ok_or("process owner session unavailable")?;
        let (source, checkout, worktree_id) = {
            let session = session
                .try_lock()
                .map_err(|_| "process owner session busy")?;
            let source = crate::coordination::scope::session_source_root(&session)
                .ok_or("process owner project unavailable")?;
            let checkout = session
                .thread
                .worktree
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_else(|| source.clone());
            (
                source,
                checkout,
                session.thread.worktree.as_ref().map(|w| w.id.clone()),
            )
        };
        let source =
            crate::coordination::roots::resolve_source_workspace_root(gcx.clone(), source.to_str())
                .await
                .map_err(|_| "process owner project unavailable")?;
        if crate::exec::types::normalize_workspace_path(&source)
            != crate::exec::types::normalize_workspace_path(&self.root)
        {
            return Err("process owner project changed".into());
        }
        let checkout = tokio::fs::canonicalize(checkout)
            .await
            .map_err(|_| "process owner checkout unavailable")?;
        if let Some(id) = worktree_id {
            let roots = crate::coordination::roots::load_project_roots(gcx, source).await;
            let registered = roots
                .get(&id)
                .and_then(|r| r.path.as_ref())
                .ok_or("process owner worktree not registered")?;
            if tokio::fs::canonicalize(registered)
                .await
                .map_err(|_| "process owner checkout unavailable")?
                != checkout
            {
                return Err("process owner checkout not registered".into());
            }
        }
        Ok(crate::exec::types::normalize_workspace_path(&checkout))
    }

    async fn authorize(
        &self,
        process: &ExecProcessId,
        caller: &str,
        checkout: &std::path::Path,
    ) -> Result<ExecProcessSnapshot, String> {
        if tokio::fs::canonicalize(&self.root)
            .await
            .map_err(|_| "process source root unavailable")?
            != self.root
        {
            return Err("process source root changed".into());
        }
        if self.owner_checkout(caller).await? != checkout {
            return Err("process owner checkout changed".into());
        }
        let gcx = self.gcx.upgrade().ok_or("process runtime unavailable")?;
        let snapshot = gcx
            .exec_registry
            .authorize_process_access(process, caller, Some(checkout))
            .await?;
        if snapshot.meta.owner.chat_id.as_deref() != Some(caller)
            || snapshot
                .meta
                .owner
                .workspace
                .as_ref()
                .map(|p| crate::exec::types::normalize_workspace_path(p))
                != Some(crate::exec::types::normalize_workspace_path(checkout))
        {
            return Err("process source owner or checkout mismatch".into());
        }
        Ok(snapshot)
    }

    async fn pump(&self, process: Option<&ExecProcessId>, lagged: bool) {
        let mut state = self.state.lock().await;
        let keys: Vec<_> = match process {
            Some(process) => state
                .by_process
                .get(process)
                .map(|keys| keys.iter().cloned().collect())
                .unwrap_or_default(),
            None => state.targets.keys().cloned().collect(),
        };
        for key in keys {
            let Some(mut target) = state.targets.remove(&key) else {
                continue;
            };
            if *self.cancel.borrow() {
                state.targets.insert(key, target);
                break;
            }
            if let Err(error) = self.read_target(&mut target, lagged).await {
                tracing::debug!(%error, process_id = %target.process, "process source read failed");
            }
            state.targets.insert(key, target);
        }
    }

    async fn read_target(
        &self,
        target: &mut Target,
        lagged: bool,
    ) -> Result<(), String> {
        let snapshot = self
            .authorize(&target.process, &target.caller, &target.checkout)
            .await?;
        let current = self.service.snapshot(&target.app).await;
        let Some(current) = current.iter().find(|s| s.source_id == target.source) else {
            return Ok(());
        };
        // Read the digest AFTER the generation snapshot: a concurrent config
        // change must either fail this check or invalidate publication's generation.
        // Only lifecycle churn of this exact trusted registration may rebind;
        // a changed definition/policy needs a fresh trusted sync.
        if self
            .service
            .source_config_digest(&target.app, &target.source)
            .await?
            != target.config_digest
        {
            return Ok(());
        }
        target.generation = current.generation.clone();
        let gcx = self.gcx.upgrade().ok_or("process runtime unavailable")?;
        let read = gcx
            .exec_registry
            .read(&target.process, target.cursor, Some(64))
            .await;
        if !read.found {
            return Err("process expired".into());
        }
        let original_cursor = target.cursor;
        let mut cursor = original_cursor;
        for chunk in read.chunks {
            let gap = lagged || chunk.seq != cursor;
            let (text, truncated) = bounded_text(&chunk.text);
            let data = serde_json::json!({"process_id":target.process.as_str(),"seq":chunk.seq,
                "stream":chunk.stream,"text":text,"gap":gap,"truncated":truncated,
                "timestamp_ms":chunk.timestamp_ms,"status":snapshot.status});
            if self
                .service
                .publish_process_generation(
                    &target.app,
                    &target.source,
                    target.process.as_str(),
                    &target.generation,
                    data,
                )
                .await
                .is_err()
            {
                return Ok(());
            }
            cursor = chunk.seq.saturating_add(1);
            target.cursor = cursor;
        }
        if target.cursor > original_cursor && target.cursor < read.latest_seq {
            self.wake.notify_one();
        }
        if snapshot.status.is_terminal()
            && target.cursor >= read.latest_seq
            && !target.terminal_sent
        {
            let data = serde_json::json!({"process_id":target.process.as_str(),"seq":target.cursor,
                "stream":"status","text":"","status":snapshot.status,"gap":lagged});
            if self
                .service
                .publish_process_generation(
                    &target.app,
                    &target.source,
                    target.process.as_str(),
                    &target.generation,
                    data,
                )
                .await
                .is_ok()
            {
                target.terminal_sent = true;
            }
        }
        Ok(())
    }

    pub async fn registered_source_ids(&self, app: &str) -> Vec<String> {
        self.state
            .lock()
            .await
            .targets
            .keys()
            .filter(|(a, _)| a == app)
            .map(|(_, s)| s.clone())
            .collect()
    }

    pub async fn revoke(&self, app: &str, source: &str) {
        let mut state = self.state.lock().await;
        state.targets.remove(&(app.into(), source.into()));
        for targets in state.by_process.values_mut() {
            targets.remove(&(app.into(), source.into()));
        }
    }

    pub async fn unconfigure(&self, app: &str) {
        let mut state = self.state.lock().await;
        state.targets.retain(|(a, _), _| a != app);
        for targets in state.by_process.values_mut() {
            targets.retain(|(a, _)| a != app);
        }
    }
    pub async fn shutdown(&self) {
        self.cancel.send_replace(true);
        self.wake.notify_waiters();
        self.state.lock().await.targets.clear();
    }
}

fn bounded_text(text: &str) -> (&str, bool) {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], end < text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_apps_core::AppStore;
    #[cfg(unix)]
    #[tokio::test]
    async fn adapter_rejects_forged_owner_and_joins_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = tokio::fs::canonicalize(temp.path()).await.unwrap();
        let store = AppStore::open(&root).await.unwrap();
        let created = store.create("monitor", "Build monitor").await.unwrap();
        store.publish("monitor", &created.revision).await.unwrap();
        let app_id = created.manifest.app_id.to_string();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let mut owner = crate::chat::types::ChatSession::new("owner".into());
        owner.work_project_root = Some(root.clone());
        gcx.chat_sessions
            .write()
            .await
            .insert("owner".into(), Arc::new(tokio::sync::Mutex::new(owner)));
        let service = AutomationService::new(&root).unwrap();
        let adapter = ProcessSourceAdapter::new(gcx.clone(), root.clone(), service.clone());
        let process = gcx
            .exec_registry
            .register(
                crate::exec::ExecProcessMeta::new(crate::exec::ExecMode::Background, "test".into())
                    .with_chat_id("owner")
                    .with_workspace(root),
                1024,
            )
            .await;
        let def = SourceDefinition {
            source_id: "build".into(),
            channel: "logs".into(),
            permissions: vec![Permission::Process],
            driver: SourceDriver::Process {
                process_id: process.meta.process_id.to_string(),
                chat_id: Some("owner".into()),
            },
        };
        service
            .configure(&app_id, "rev".into(), vec![def.clone()])
            .await
            .unwrap();
        assert!(adapter
            .sync(&app_id, "rev", &[def.clone()], "other")
            .await
            .is_err());
        adapter.sync(&app_id, "rev", &[def], "owner").await.unwrap();
        gcx.exec_registry
            .append_output(
                &process.meta.process_id,
                crate::exec::ExecOutputStream::Stdout,
                "build ready".into(),
            )
            .await
            .unwrap();
        adapter.pump(Some(&process.meta.process_id), false).await;
        assert!(
            service.snapshot(&app_id).await[0].data.is_none(),
            "passive source leaked output"
        );
        service.set_grant(&app_id, "build", true).await.unwrap();
        service
            .set_demand(&app_id, "build", "test", true)
            .await
            .unwrap();
        adapter.pump(Some(&process.meta.process_id), false).await;
        let event = service.snapshot(&app_id).await.remove(0);
        assert_eq!(event.data.as_ref().unwrap()["text"], "build ready");
        for pause in [true, false] {
            if pause {
                service.pause(&app_id, "build", true).await.unwrap();
            } else {
                service
                    .set_demand(&app_id, "build", "test", false)
                    .await
                    .unwrap();
            }
            let cursor =
                adapter.state.lock().await.targets[&(app_id.clone(), "build".into())].cursor;
            gcx.exec_registry
                .append_output(
                    &process.meta.process_id,
                    crate::exec::ExecOutputStream::Stdout,
                    format!("resumed {pause}"),
                )
                .await
                .unwrap();
            adapter.pump(Some(&process.meta.process_id), false).await;
            assert_eq!(
                adapter.state.lock().await.targets[&(app_id.clone(), "build".into())].cursor,
                cursor,
                "passive adapter advanced past undelivered output"
            );
            if pause {
                service.pause(&app_id, "build", false).await.unwrap();
            } else {
                service
                    .set_demand(&app_id, "build", "test", true)
                    .await
                    .unwrap();
            }
            adapter.pump(Some(&process.meta.process_id), false).await;
            let resumed = service.snapshot(&app_id).await.remove(0);
            assert_eq!(
                resumed.data.as_ref().unwrap()["text"],
                format!("resumed {pause}")
            );
            assert_eq!(resumed.data.as_ref().unwrap()["seq"], cursor);
            adapter.pump(Some(&process.meta.process_id), false).await;
            assert_eq!(
                service.snapshot(&app_id).await[0].seq,
                resumed.seq,
                "resume replayed output"
            );
        }
        service.set_grant(&app_id, "build", false).await.unwrap();
        gcx.exec_registry
            .append_output(
                &process.meta.process_id,
                crate::exec::ExecOutputStream::Stdout,
                "revoked secret".into(),
            )
            .await
            .unwrap();
        adapter.pump(Some(&process.meta.process_id), false).await;
        assert_ne!(
            service.snapshot(&app_id).await[0]
                .data
                .as_ref()
                .and_then(|d| d["text"].as_str()),
            Some("revoked secret")
        );
        // Even the same process identity cannot silently adopt a changed policy.
        let retained = service.snapshot(&app_id).await[0].data.clone();
        service
            .set_policy(
                &app_id,
                "build",
                refact_scheduler_core::sources::SourcePolicy {
                    stale_after_ms: 12345,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        service.set_grant(&app_id, "build", true).await.unwrap();
        service
            .set_demand(&app_id, "build", "test", true)
            .await
            .unwrap();
        adapter.pump(Some(&process.meta.process_id), false).await;
        assert_ne!(retained, service.snapshot(&app_id).await[0].data);
        assert!(
            service.snapshot(&app_id).await[0].data.is_none(),
            "changed policy reused trusted process registration"
        );
        // A moved owner cannot adopt the previously authorized process stream.
        adapter
            .authorize(&process.meta.process_id, "owner", &adapter.root)
            .await
            .expect("original pinned owner must be authorized before movement");
        let other = tempfile::tempdir().unwrap();
        {
            let owner = gcx
                .chat_sessions
                .read()
                .await
                .get("owner")
                .cloned()
                .unwrap();
            owner.lock().await.work_project_root = Some(other.path().to_path_buf());
        }
        assert!(adapter
            .authorize(&process.meta.process_id, "owner", &adapter.root)
            .await
            .is_err());
        let mut task = adapter.start();
        tokio::task::yield_now().await;
        assert!(
            futures::poll!(&mut task).is_pending(),
            "feeder did not remain live before shutdown"
        );
        adapter.shutdown().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(adapter.sync(&app_id, "rev", &[], "owner").await.is_err());
    }
}
