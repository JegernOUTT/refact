use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use refact_runtime_api::event_bus::{ErrorCode, GapReason, Scope, Topic, TopicKey};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{hub::Partition, project_key};
use crate::global_context::GlobalContext;
use crate::http::routers::v1::mcp_config_sharing::{project_mcp_configs, ProjectMcpConfig};
use crate::integrations::setting_up_integrations::{
    get_config_dirs, integrations_all, IntegrationRecord,
};

const MAX_CATALOG_ROWS: usize = 512;

type RevisionKey = (String, String);
type Revisions = BTreeMap<RevisionKey, ([u8; 32], String)>;

#[derive(Serialize)]
struct Catalog<'a> {
    integrations: Vec<CatalogRow<'a>>,
    project_configs: Vec<ProjectMcpConfig>,
    truncated: bool,
}

#[derive(Serialize)]
struct CatalogRow<'a> {
    project_path: &'a str,
    integr_name: &'a str,
    integr_config_path: &'a str,
    integr_config_exists: bool,
    icon_path: &'a str,
    on_your_laptop: bool,
    when_isolated: bool,
    revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    oauth_resource_id: Option<String>,
}

fn project_catalog<'a>(
    rows: &'a [IntegrationRecord],
    revisions: &mut Revisions,
) -> Vec<CatalogRow<'a>> {
    let previous = std::mem::take(revisions);
    rows.iter()
        .take(MAX_CATALOG_ROWS)
        .map(|row| {
            let key = (row.integr_config_path.clone(), row.integr_name.clone());
            let mut hasher = Sha256::new();
            hasher.update([u8::from(row.integr_config_exists)]);
            if let Ok(bytes) = serde_json::to_vec(&row.config_unparsed) {
                hasher.update(bytes);
            }
            let digest: [u8; 32] = hasher.finalize().into();
            let revision = previous
                .get(&key)
                .filter(|(old, _)| old == &digest)
                .map(|(_, revision)| revision.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            revisions.insert(key, (digest, revision.clone()));
            CatalogRow {
                project_path: &row.project_path,
                integr_name: &row.integr_name,
                integr_config_path: &row.integr_config_path,
                integr_config_exists: row.integr_config_exists,
                icon_path: &row.icon_path,
                on_your_laptop: row.on_your_laptop,
                when_isolated: row.when_isolated,
                revision,
                oauth_resource_id: (row.integr_config_exists
                    && row.integr_name.starts_with("mcp_")
                    && row.integr_name != "mcp_operator_tools")
                    .then(|| format!("{:x}", Sha256::digest(row.integr_config_path.as_bytes()))),
            }
        })
        .collect()
}

fn relevant_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    matches!(
        name,
        ".refact" | "integrations.d" | "mcp-servers.json" | "variables.yaml" | "secrets.yaml"
    ) || (path.extension().is_some_and(|ext| ext == "yaml")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|parent| parent == "integrations.d"))
}

fn add_watch_paths(paths: &mut BTreeSet<PathBuf>, path: PathBuf) {
    for parent in [Some(path.as_path()), path.parent()].into_iter().flatten() {
        if std::fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir()) {
            paths.insert(parent.to_owned());
        }
    }
}

#[derive(PartialEq, Eq)]
struct WorkspaceFingerprint {
    folders: Vec<PathBuf>,
    vcs_roots: Vec<PathBuf>,
}

fn workspace_fingerprint(gcx: &GlobalContext) -> WorkspaceFingerprint {
    WorkspaceFingerprint {
        folders: gcx
            .documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .clone(),
        vcs_roots: gcx
            .documents_state
            .workspace_vcs_roots
            .lock()
            .unwrap()
            .clone(),
    }
}

pub(crate) fn authorizes(gcx: &GlobalContext, key: &TopicKey) -> Result<(), ErrorCode> {
    let Scope::Project {
        resource_id: Some(id),
        ..
    } = &key.scope
    else {
        return Err(ErrorCode::InvalidScope);
    };
    if !uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == *id) {
        return Err(ErrorCode::InvalidScope);
    }
    gcx.provider_oauth_attempts
        .recent
        .lock()
        .iter()
        .any(|attempt| &attempt.id == id)
        .then_some(())
        .ok_or(ErrorCode::NotFound)
}

pub(crate) fn start(gcx: &Arc<GlobalContext>) -> JoinHandle<()> {
    let weak = Arc::downgrade(gcx);
    let published = Arc::new(parking_lot::Mutex::new(None));
    let snapshot_fingerprint = published.clone();
    let guard_gc = weak.clone();
    gcx.event_bus.set_key_delivery_guard(move |key| {
        if !matches!(
            key.topic,
            Topic::IntegrationsCatalog | Topic::ProviderOauthAttempt
        ) {
            return true;
        }
        let Some(gcx) = guard_gc.upgrade() else {
            return false;
        };
        if key.topic == Topic::ProviderOauthAttempt {
            return authorizes(&gcx, key).is_ok();
        }
        let current = workspace_fingerprint(&gcx);
        snapshot_fingerprint.lock().as_ref() == Some(&current)
    });
    let mut closed = gcx.event_bus.shutdown_receiver();
    let shutdown = gcx.shutdown_flag.clone();
    let mut workspace = gcx.workspace_changed_tx.as_ref().map(|tx| tx.subscribe());
    let wake = Arc::new(Notify::new());
    let explicit_paths = [
        &gcx.cmdline.integrations_yaml,
        &gcx.cmdline.secrets_yaml,
        &gcx.cmdline.variables_yaml,
    ]
    .into_iter()
    .filter(|path| !path.is_empty())
    .map(|path| crate::files_correction::canonical_path(path))
    .collect::<BTreeSet<_>>();
    tokio::spawn(async move {
        let callback_wake = wake.clone();
        let callback_paths = explicit_paths.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| match event {
                Ok(event)
                    if !matches!(event.kind, EventKind::Access(_))
                        && (event.need_rescan()
                            || event.paths.iter().any(|path| {
                                relevant_file(path) || callback_paths.contains(path)
                            })) =>
                {
                    callback_wake.notify_one()
                }
                Ok(_) => {}
                Err(_) => callback_wake.notify_one(),
            },
            Config::default().with_follow_symlinks(false),
        )
        .ok();
        if watcher.is_none() {
            tracing::warn!("Could not start integration catalog file watcher");
        }
        let mut watched = BTreeSet::new();
        let mut revisions = Revisions::new();
        loop {
            if shutdown.load(Ordering::Acquire) || *closed.borrow() {
                return;
            }
            {
                let Some(gcx) = weak.upgrade() else { return };
                let fingerprint = workspace_fingerprint(&gcx);
                let (projects, global) = get_config_dirs(gcx.clone(), &None).await;
                if let Some(watcher) = watcher.as_mut() {
                    let mut wanted = BTreeSet::new();
                    for config in projects.into_iter().chain([global]) {
                        add_watch_paths(&mut wanted, config.clone());
                        add_watch_paths(&mut wanted, config.join("integrations.d"));
                    }
                    let workspace_folders = gcx
                        .documents_state
                        .workspace_folders
                        .lock()
                        .unwrap()
                        .clone();
                    for root in workspace_folders {
                        add_watch_paths(&mut wanted, root.join(".refact"));
                    }
                    for file in &explicit_paths {
                        if let Some(parent) = file.parent() {
                            add_watch_paths(&mut wanted, parent.to_owned());
                        }
                    }
                    for path in watched.difference(&wanted) {
                        let _ = watcher.unwatch(path);
                    }
                    watched.retain(|path| wanted.contains(path));
                    for path in wanted.difference(&watched).cloned().collect::<Vec<_>>() {
                        if watcher.watch(&path, RecursiveMode::NonRecursive).is_ok() {
                            watched.insert(path);
                        } else {
                            tracing::warn!(
                                "Could not watch an integration configuration directory"
                            );
                        }
                    }
                }
                use crate::integrations::mcp::event_state;
                let mcp_revision = event_state::configured_oauth_revision(&gcx);
                let result = integrations_all(gcx.clone(), true).await;
                if !event_state::refresh_configured_oauth(
                    &gcx,
                    mcp_revision,
                    result
                        .integrations
                        .iter()
                        .filter(|row| {
                            row.integr_config_exists && row.integr_name.starts_with("mcp_")
                        })
                        .map(|row| (row.integr_config_path.as_str(), &row.config_unparsed))
                        .collect(),
                ).await {
                    wake.notify_one();
                } else {
                    event_state::refresh_admitted_sessions(&gcx).await;
                }
                let project_configs = project_mcp_configs(&gcx).await;
                if workspace_fingerprint(&gcx) != fingerprint {
                    continue;
                }
                let key = project_key(&gcx, Topic::IntegrationsCatalog);
                let snapshot = Catalog {
                    integrations: project_catalog(&result.integrations, &mut revisions),
                    project_configs,
                    truncated: result.integrations.len() > MAX_CATALOG_ROWS,
                };
                let mut published = published.lock();
                let changed_workspace = published.as_ref() != Some(&fingerprint);
                let outcome = if changed_workspace {
                    gcx.event_bus
                        .reset(Partition::Project, key.clone(), &snapshot)
                } else {
                    gcx.event_bus
                        .replace(Partition::Project, key.clone(), &snapshot)
                };
                if outcome.is_ok() {
                    *published = Some(fingerprint);
                } else {
                    *published = None;
                    gcx.event_bus
                        .invalidate(Partition::Project, key, GapReason::SourceLag);
                    tracing::warn!("Integration catalog projection could not be published");
                }
            }
            tokio::select! {
                _ = closed.changed() => return,
                _ = wake.notified() => {},
                result = async {
                    if let Some(workspace) = &mut workspace { workspace.recv().await }
                    else { std::future::pending().await }
                } => {
                    if matches!(result, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return;
                    }
                }
            }
        }
    })
}

const MAX_OAUTH_ATTEMPTS: usize = 16;
const OAUTH_ATTEMPT_TTL: std::time::Duration = std::time::Duration::from_secs(900);

#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OAuthPhase {
    Pending,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

#[derive(Default)]
pub(crate) struct OAuthAttempts {
    active: tokio::sync::Mutex<BTreeMap<String, OAuthAttempt>>,
    recent: parking_lot::Mutex<VecDeque<RecentAttempt>>,
}

struct RecentAttempt {
    id: String,
    phase: OAuthPhase,
}

impl OAuthAttempts {
    fn record(&self, id: &str, phase: OAuthPhase) {
        const MAX_RECENT: usize = 64;
        let mut recent = self.recent.lock();
        if let Some(attempt) = recent.iter_mut().find(|entry| entry.id == id) {
            attempt.phase = phase;
            return;
        }
        if recent.len() >= MAX_RECENT {
            if let Some(index) = recent
                .iter()
                .position(|entry| entry.phase != OAuthPhase::Pending)
            {
                recent.remove(index);
            }
        }
        recent.push_back(RecentAttempt {
            id: id.to_owned(),
            phase,
        });
    }
}

struct OAuthAttempt {
    id: String,
    session: String,
    phase: OAuthPhase,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Serialize)]
struct OAuthAttemptProjection {
    phase: OAuthPhase,
}

fn publish_oauth_attempt(gcx: &GlobalContext, id: &str, phase: OAuthPhase) {
    gcx.provider_oauth_attempts.record(id, phase);
    let key = TopicKey {
        topic: Topic::ProviderOauthAttempt,
        scope: Scope::Project {
            project_id: super::project_id(gcx).to_owned(),
            chat_id: None,
            resource_id: Some(id.to_owned()),
            variant: None,
        },
    };
    if gcx
        .event_bus
        .replace(
            Partition::Project,
            key.clone(),
            &OAuthAttemptProjection {
                phase,
            },
        )
        .is_err()
    {
        gcx.event_bus
            .invalidate(Partition::Project, key, GapReason::SourceLag);
    }
}

impl OAuthAttempts {
    pub(crate) async fn start<
        T: Send + 'static,
        F: std::future::Future<Output = bool> + Send + 'static,
    >(
        &self,
        gcx: &Arc<GlobalContext>,
        provider: String,
        session: String,
        run: impl std::future::Future<Output = Result<T, OAuthPhase>> + Send + 'static,
        commit: impl FnOnce(Arc<GlobalContext>, T) -> F + Send + 'static,
    ) -> Result<String, &'static str> {
        let mut active = self.active.lock().await;
        if gcx.shutdown_flag.load(Ordering::Acquire) {
            return Err("Engine is shutting down");
        }
        if let Some(displaced) = active.remove(&provider) {
            displaced.cancel.cancel();
            if displaced.phase == OAuthPhase::Pending {
                publish_oauth_attempt(gcx, &displaced.id, OAuthPhase::Cancelled);
            }
        }
        active.retain(|_, attempt| attempt.phase == OAuthPhase::Pending);
        if active.len() >= MAX_OAUTH_ATTEMPTS {
            return Err("Too many OAuth attempts in progress");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let cancel = tokio_util::sync::CancellationToken::new();
        active.insert(
            provider.clone(),
            OAuthAttempt {
                id: id.clone(),
                session,
                phase: OAuthPhase::Pending,
                cancel: cancel.clone(),
            },
        );
        publish_oauth_attempt(gcx, &id, OAuthPhase::Pending);
        let weak = Arc::downgrade(gcx);
        let mut shutdown = gcx.event_bus.shutdown_receiver();
        let active_id = id.clone();
        gcx.event_bus.keep_producer(tokio::spawn(async move {
            if *shutdown.borrow() { return; }
            let result = tokio::select! {
                biased;
                _ = shutdown.changed() => return,
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(OAUTH_ATTEMPT_TTL, run) => result.unwrap_or(Err(OAuthPhase::Expired)),
            };
            let Some(gcx) = weak.upgrade() else { return };
            if gcx.shutdown_flag.load(Ordering::Acquire) { return; }
            let mut active = gcx.provider_oauth_attempts.active.lock().await;
            let Some(attempt) = active.get_mut(&provider).filter(|attempt| attempt.id == active_id) else { return };
            let phase = match result {
                Ok(data) => if commit(gcx.clone(), data).await { OAuthPhase::Completed } else { OAuthPhase::Failed },
                Err(phase) => phase,
            };
            attempt.phase = phase;
            publish_oauth_attempt(&gcx, &active_id, phase);
        }));
        Ok(id)
    }

    pub(crate) async fn cancel(
        &self,
        gcx: &GlobalContext,
        provider: &str,
        session: Option<&str>,
    ) -> bool {
        let mut active = self.active.lock().await;
        if !active.get(provider).is_some_and(|attempt| {
            session.is_none_or(|id| id == attempt.session || id == attempt.id)
        }) {
            return false;
        }
        let Some(attempt) = active.remove(provider) else {
            return false;
        };
        attempt.cancel.cancel();
        if attempt.phase == OAuthPhase::Pending {
            publish_oauth_attempt(gcx, &attempt.id, OAuthPhase::Cancelled);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replacing_or_canceling_an_attempt_fences_late_completion() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        let commits = Arc::new(AtomicUsize::new(0));
        let (first_tx, first_rx) = oneshot::channel::<()>();
        let first_commits = commits.clone();
        let first = gcx
            .provider_oauth_attempts
            .start(
                &gcx,
                "first".into(),
                "PRIVATE_SESSION_SENTINEL".into(),
                async move { first_rx.await.map_err(|_| OAuthPhase::Failed) },
                move |_, ()| async move {
                    first_commits.fetch_add(1, Ordering::SeqCst);
                    true
                },
            )
            .await
            .unwrap();
        let (next_tx, next_rx) = oneshot::channel::<()>();
        let next_commits = commits.clone();
        let next = gcx
            .provider_oauth_attempts
            .start(
                &gcx,
                "first".into(),
                "SECOND_SESSION_SENTINEL".into(),
                async move { next_rx.await.map_err(|_| OAuthPhase::Failed) },
                move |_, ()| async move {
                    next_commits.fetch_add(1, Ordering::SeqCst);
                    true
                },
            )
            .await
            .unwrap();
        assert_ne!(first, next);
        assert!(
            !gcx.provider_oauth_attempts
                .cancel(&gcx, "first", Some("PRIVATE_SESSION_SENTINEL"))
                .await
        );
        assert!(
            gcx.provider_oauth_attempts
                .cancel(&gcx, "first", Some(&next))
                .await
        );
        let _ = first_tx.send(());
        let _ = next_tx.send(());
        tokio::task::yield_now().await;
        assert_eq!(commits.load(Ordering::SeqCst), 0);
        assert_eq!(
            serde_json::to_value(OAuthAttemptProjection {
                phase: OAuthPhase::Cancelled
            })
            .unwrap(),
            serde_json::json!({"phase":"cancelled"})
        );
    }

    #[tokio::test]
    async fn issuer_terminal_phases_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        for (name, run, expected) in [
            ("success", Ok(()), OAuthPhase::Completed),
            ("timed-out", Err(OAuthPhase::Expired), OAuthPhase::Expired),
            ("failed", Err(OAuthPhase::Failed), OAuthPhase::Failed),
        ] {
            gcx.provider_oauth_attempts
                .start(
                    &gcx,
                    name.into(),
                    "private".into(),
                    async move { run },
                    |_, ()| async { true },
                )
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                loop {
                    let phase = gcx
                        .provider_oauth_attempts
                        .active
                        .lock()
                        .await
                        .get(name)
                        .unwrap()
                        .phase;
                    if phase != OAuthPhase::Pending {
                        assert_eq!(phase, expected);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[test]
    fn catalog_publishes_only_allowlisted_fields_and_rotates_only_changed_rows() {
        let mut rows = [
            IntegrationRecord {
                integr_name: "mcp_http_one".into(),
                integr_config_path: "/project/.refact/integrations.d/mcp_http_one.yaml".into(),
                integr_config_exists: true,
                config_unparsed: serde_json::json!({"headers":{"Authorization":"SECRET_SENTINEL"}}),
                ask_user: vec!["ASK_SENTINEL".into()],
                deny: vec!["DENY_SENTINEL".into()],
                ..Default::default()
            },
            IntegrationRecord {
                integr_name: "mcp_http_other".into(),
                ..Default::default()
            },
        ];
        let mut cache = Revisions::new();
        let initial: Vec<_> = project_catalog(&rows, &mut cache)
            .into_iter()
            .map(|row| row.revision)
            .collect();
        let encoded = serde_json::to_string(&project_catalog(&rows, &mut cache)).unwrap();
        assert!(!encoded.contains("SENTINEL"));
        assert!(encoded.contains(&initial[0]));
        assert!(encoded.contains(&initial[1]));
        rows[0].config_unparsed["headers"]["Authorization"] = serde_json::json!("NEW_SENTINEL");
        let changed = project_catalog(&rows, &mut cache);
        assert_ne!(changed[0].revision, initial[0]);
        assert_eq!(changed[1].revision, initial[1]);
    }
}
