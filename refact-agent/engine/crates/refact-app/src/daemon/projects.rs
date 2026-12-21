use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::daemon::state::{now_ms, DaemonState};
use crate::daemon::supervisor::{WorkerInfo, WorkspaceBusyInfo};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    #[serde(default = "default_true")]
    pub ast: bool,
    #[serde(default = "default_ast_max_files")]
    pub ast_max_files: usize,
}

fn default_true() -> bool {
    true
}
fn default_ast_max_files() -> usize {
    50000
}

impl Default for ProjectSettings {
    fn default() -> Self {
        Self {
            ast: true,
            ast_max_files: 50000,
        }
    }
}

#[cfg(test)]
mod legacy_settings_tests {
    use super::*;

    #[test]
    fn vecdb_open_project_settings_are_accepted_but_not_persisted() {
        let settings: ProjectSettings = serde_json::from_value(json!({
            "ast": false,
            "ast_max_files": 17,
            "vecdb": true,
            "vecdb_max_files": 999,
        }))
        .unwrap();
        assert!(!settings.ast);
        assert_eq!(settings.ast_max_files, 17);
        assert_eq!(
            serde_json::to_value(settings).unwrap(),
            json!({
                "ast": false,
                "ast_max_files": 17,
            })
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub id: String,
    pub slug: String,
    pub root: PathBuf,
    pub pinned: bool,
    /// Durable explicit-stop intent; idle stops and crashes do not change it.
    #[serde(default)]
    pub automation_suspended: bool,
    pub last_active_ms: u64,
    pub settings: ProjectSettings,
}

/// Wire shape of a project row: the stored entry plus daemon-side runtime facts that are not
/// persisted in projects.json. Flattening keeps the JSON identical to a bare `ProjectEntry`
/// whenever the workspace is not busy, so older clients keep deserialising it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectView {
    #[serde(flatten)]
    pub entry: ProjectEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_busy: Option<WorkspaceBusyInfo>,
}

pub struct ProjectRegistry {
    entries: HashMap<String, ProjectEntry>,
    path: PathBuf,
}

impl ProjectRegistry {
    pub fn empty(path: PathBuf) -> Self {
        Self {
            entries: HashMap::new(),
            path,
        }
    }

    pub async fn load(path: PathBuf) -> Self {
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => match serde_json::from_str::<HashMap<String, ProjectEntry>>(&content) {
                Ok(entries) => {
                    return Self {
                        entries,
                        path,
                    }
                }
                Err(error) => {
                    tracing::error!("failed to parse {}: {error}", path.display());
                    let bad = path.with_extension("json.bad");
                    let _ = tokio::fs::rename(&path, &bad).await;
                }
            },
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::error!("failed to read {}: {error}", path.display());
            }
        }
        Self {
            entries: HashMap::new(),
            path,
        }
    }

    async fn save_entries(&self, entries: &HashMap<String, ProjectEntry>) -> Result<(), String> {
        crate::daemon::state::write_daemon_state_json_atomic(&self.path, entries, "projects").await
    }

    pub async fn open(&mut self, root: PathBuf) -> Result<ProjectEntry, String> {
        self.open_with_settings(root, None).await
    }

    pub async fn open_with_settings(
        &mut self,
        root: PathBuf,
        settings: Option<ProjectSettings>,
    ) -> Result<ProjectEntry, String> {
        let id = self.id_for_open(&root);
        let now = now_ms();
        if let Some(existing) = self.entries.get(&id) {
            if existing.root != root {
                return Err("project id collision detected".to_string());
            }
            let mut entries = self.entries.clone();
            let entry = entries
                .get_mut(&id)
                .expect("existing project entry missing");
            entry.last_active_ms = now;
            if let Some(settings) = settings {
                entry.settings = settings;
            }
            let entry = entry.clone();
            self.save_entries(&entries).await?;
            self.entries = entries;
            return Ok(entry);
        }
        let slug = make_slug(&root, self.entries.values().map(|e| e.slug.as_str()));
        let entry = ProjectEntry {
            id: id.clone(),
            slug,
            root,
            pinned: false,
            automation_suspended: false,
            last_active_ms: now,
            settings: settings.unwrap_or_default(),
        };
        let mut entries = self.entries.clone();
        entries.insert(id.clone(), entry.clone());
        self.save_entries(&entries).await?;
        self.entries = entries;
        Ok(entry)
    }

    pub fn list(&self) -> Vec<ProjectEntry> {
        self.entries.values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<&ProjectEntry> {
        self.entries.get(id)
    }

    pub(super) fn project_log_owner(&self, id: &str) -> Option<&ProjectEntry> {
        let entry = self.entries.get(id)?;
        (!id.is_empty()
            && entry.id == id
            && entry.root.is_absolute()
            && !self
                .entries
                .iter()
                .any(|(key, other)| key != id && other.id == id))
        .then_some(entry)
    }

    pub(super) fn project_log_path(&self, daemon_dir: &Path, id: &str) -> Option<PathBuf> {
        let entry = self.project_log_owner(id)?;
        Some(super::paths::project_worker_log_path(
            daemon_dir,
            id,
            &entry.root,
        ))
    }

    pub async fn set_automation_suspended(
        &mut self,
        id: &str,
        suspended: bool,
    ) -> Result<Option<ProjectEntry>, String> {
        let mut entries = self.entries.clone();
        let Some(entry) = entries.get_mut(id) else {
            return Ok(None);
        };
        entry.automation_suspended = suspended;
        let entry = entry.clone();
        self.save_entries(&entries).await?;
        self.entries = entries;
        Ok(Some(entry))
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub async fn forget(&mut self, id: &str) -> Result<bool, String> {
        if self.entries.contains_key(id) {
            let mut entries = self.entries.clone();
            entries.remove(id);
            self.save_entries(&entries).await?;
            self.entries = entries;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn set_pinned(
        &mut self,
        id: &str,
        pinned: bool,
    ) -> Result<Option<ProjectEntry>, String> {
        if self.entries.contains_key(id) {
            let mut entries = self.entries.clone();
            let entry = entries.get_mut(id).expect("existing project entry missing");
            entry.pinned = pinned;
            let entry = entry.clone();
            self.save_entries(&entries).await?;
            self.entries = entries;
            return Ok(Some(entry));
        }
        Ok(None)
    }

    pub(super) fn id_for_open(&self, root: &Path) -> String {
        self.entries
            .iter()
            .find_map(|(id, entry)| (entry.root == root).then(|| id.clone()))
            .unwrap_or_else(|| project_id(root))
    }
}

fn project_id(root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(root.to_string_lossy().as_bytes());
    hex::encode(hasher.finalize())
}

fn make_slug<'a>(root: &Path, existing: impl Iterator<Item = &'a str>) -> String {
    let existing: std::collections::HashSet<String> = existing.map(|s| s.to_string()).collect();
    let raw = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_lowercase();
    let base: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let base = if base.is_empty() {
        "project".to_string()
    } else {
        base
    };
    if !existing.contains(&base) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}-{n}");
        if !existing.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn canonicalize_root(cache_dir: &Path, root_str: &str) -> Result<PathBuf, String> {
    let path =
        refact_lsp::privacy::resolve_submitted_workspace_root(cache_dir, Path::new(root_str))?;
    if !path.exists() {
        return Err(format!("path does not exist: {root_str}"));
    }
    if !path.is_dir() {
        return Err(format!("path is not a directory: {}", path.display()));
    }
    Ok(path)
}

#[derive(Debug, Serialize)]
struct OpenResponse {
    project_id: String,
    slug: String,
    root: PathBuf,
    pinned: bool,
    worker: Option<WorkerInfo>,
    cron_pending: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_busy: Option<WorkspaceBusyInfo>,
}

#[derive(Deserialize)]
pub struct OpenRequest {
    root: String,
    #[serde(default)]
    pub client_kind: Option<String>,
    #[serde(default)]
    pub settings: Option<ProjectSettings>,
}

#[derive(Deserialize)]
pub struct PinRequest {
    pub pinned: bool,
}

pub async fn open_project(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    Json(request): Json<OpenRequest>,
) -> impl IntoResponse {
    let root = match canonicalize_root(&super::paths::cache_root(), &request.root) {
        Ok(p) => p,
        Err(message) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response();
        }
    };
    let entry = match state.open_registered_project(root, request.settings).await {
        Ok(entry) => entry,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
                .into_response();
        }
    };
    state.sync_project_liveness(&entry).await;
    let worker = match state.supervisor.ensure_ready_worker(&entry).await {
        Ok(worker) => worker,
        Err(error) => {
            if let Some(busy) = state.supervisor.workspace_busy(&entry.id) {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({"error": error, "workspace_busy": busy})),
                )
                    .into_response();
            }
            return (StatusCode::BAD_GATEWAY, Json(json!({"error": error}))).into_response();
        }
    };
    let cron_pending = state.cron_pending(&entry.id).await;
    let workspace_busy = state.supervisor.workspace_busy(&entry.id);
    let _ = state
        .events
        .emit(
            "project_opened",
            Some(entry.id.clone()),
            json!({"root": entry.root.to_string_lossy()}),
        )
        .await;
    Json(OpenResponse {
        project_id: entry.id,
        slug: entry.slug,
        root: entry.root,
        pinned: entry.pinned,
        worker: Some(worker),
        cron_pending,
        workspace_busy,
    })
    .into_response()
}

pub async fn list_projects(State((state, _)): State<(Arc<DaemonState>, u16)>) -> impl IntoResponse {
    let entries = {
        let registry = state.projects.read().await;
        registry.list()
    };
    let mut busy = state
        .supervisor
        .busy_workspaces()
        .into_iter()
        .map(|row| (row.project_id.clone(), row))
        .collect::<HashMap<_, _>>();
    let rows = entries
        .into_iter()
        .map(|entry| ProjectView {
            workspace_busy: busy.remove(&entry.id),
            entry,
        })
        .collect::<Vec<_>>();
    Json(rows).into_response()
}

pub async fn restart_project_worker(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let entry = {
        let mut registry = state.projects.write().await;
        match registry.set_automation_suspended(&id, false).await {
            Ok(Some(entry)) => {
                state.supervisor.set_automation_suspended(&id, false);
                entry
            }
            Ok(None) => {
                return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"})))
                    .into_response();
            }
            Err(error) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": error})),
                )
                    .into_response()
            }
        }
    };
    match state.supervisor.restart_worker(&entry).await {
        Ok(worker) => Json(worker).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

pub async fn stop_project_worker(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    // Serialize intent changes with open/restart through the actual stop.
    let mut registry = state.projects.write().await;
    match registry.set_automation_suspended(&id, true).await {
        Ok(Some(_)) => state.supervisor.set_automation_suspended(&id, true),
        Ok(None) => {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response()
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
                .into_response()
        }
    }
    match state.supervisor.stop_worker(&id).await {
        Ok(Some(worker)) => Json(worker).into_response(),
        Ok(None) => Json(json!({"project_id": id, "state": "stopped"})).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

pub async fn forget_project(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    match state.forget_registered_project(id).await {
        Ok(true) => Json(json!({"success": true})).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

pub async fn pin_project(
    State((state, _)): State<(Arc<DaemonState>, u16)>,
    AxumPath(id): AxumPath<String>,
    Json(request): Json<PinRequest>,
) -> impl IntoResponse {
    let result = {
        let mut registry = state.projects.write().await;
        registry.set_pinned(&id, request.pinned).await
    };
    match result {
        Ok(Some(entry)) => {
            state.sync_project_liveness(&entry).await;
            let _ = state
                .events
                .emit(
                    "project_pinned",
                    Some(entry.id.clone()),
                    json!({"pinned": entry.pinned}),
                )
                .await;
            Json(entry).into_response()
        }
        Ok(None) => (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": error})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[tokio::test]
    async fn project_log_lookup_validates_persisted_ownership_before_using_the_safe_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let root = dir.path().join("root");
        let another_root = dir.path().join("another");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&another_root).unwrap();
        let mut registry = ProjectRegistry::empty(path.clone());
        let mut entry = registry.open(root.clone()).await.unwrap();
        let id = "../../stored/id";
        entry.id = id.to_string();
        let load = |entries: HashMap<&str, &ProjectEntry>| {
            std::fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
            ProjectRegistry::load(path.clone())
        };
        let registry = load(HashMap::from([(id, &entry)])).await;
        let log = registry.project_log_path(dir.path(), id).unwrap();
        assert_eq!(log.parent().unwrap(), dir.path().join("logs"));
        let name = log.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), "project-worker-".len() + 64 + ".log".len());
        assert!(crate::daemon::paths::is_project_worker_log_name(name));
        assert_ne!(
            log,
            crate::daemon::paths::project_worker_log_path(dir.path(), id, &another_root)
        );
        assert_ne!(
            log,
            crate::daemon::paths::project_worker_log_path(dir.path(), "unrelated-id", &root)
        );

        let registry = load(HashMap::from([("mismatch", &entry)])).await;
        assert!(registry.project_log_path(dir.path(), id).is_none());
        assert!(registry.project_log_path(dir.path(), "mismatch").is_none());
        let registry = load(HashMap::from([(id, &entry), ("alias", &entry)])).await;
        assert!(registry.project_log_path(dir.path(), id).is_none());
        assert!(registry.project_log_path(dir.path(), "alias").is_none());

        for invalid in [PathBuf::from("relative"), PathBuf::new()] {
            entry.root = invalid;
            let registry = load(HashMap::from([(id, &entry)])).await;
            assert!(registry.project_log_owner(id).is_none());
            assert!(registry.project_log_path(dir.path(), id).is_none());
        }
        entry.root = dir.path().join("missing-absolute-root");
        assert!(!entry.root.exists());
        let registry = load(HashMap::from([(id, &entry)])).await;
        assert_eq!(registry.project_log_owner(id), Some(&entry));
        assert!(registry.project_log_path(dir.path(), id).is_some());
    }

    struct EnvGuard {
        keys: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn fake_worker() -> Option<Self> {
            let python = "python3";
            if std::process::Command::new(python)
                .arg("--version")
                .output()
                .is_err()
            {
                return None;
            }
            let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("tests")
                .join("fake_worker.py");
            let keys = vec![
                (
                    "REFACT_DAEMON_WORKER_CMD",
                    std::env::var("REFACT_DAEMON_WORKER_CMD").ok(),
                ),
                (
                    "REFACT_DAEMON_SUPERVISOR_BACKOFF_MS",
                    std::env::var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS").ok(),
                ),
                ("FAKE_WORKER_CRASH", std::env::var("FAKE_WORKER_CRASH").ok()),
            ];
            std::env::set_var(
                "REFACT_DAEMON_WORKER_CMD",
                shell_words::join([python, script.to_string_lossy().as_ref()]),
            );
            std::env::set_var("REFACT_DAEMON_SUPERVISOR_BACKOFF_MS", "1");
            std::env::remove_var("FAKE_WORKER_CRASH");
            Some(Self {
                keys,
            })
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (key, value) in self.keys.drain(..) {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn make_registry(dir: &tempfile::TempDir) -> ProjectRegistry {
        ProjectRegistry::empty(dir.path().join("projects.json"))
    }

    #[tokio::test]
    async fn project_id_collision_is_rejected() {
        let dir = tempdir().unwrap();
        let root_a = dir.path().join("a");
        let root_b = dir.path().join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let id = project_id(&root_a);
        let mut reg = make_registry(&dir);
        reg.entries.insert(
            id.clone(),
            ProjectEntry {
                id,
                slug: "b".to_string(),
                root: root_b,
                pinned: false,
                automation_suspended: false,
                last_active_ms: 0,
                settings: ProjectSettings::default(),
            },
        );

        let error = reg.open(root_a).await.unwrap_err();

        assert!(error.contains("collision"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn daemon_open_does_not_canonicalize_a_managed_alias_into_an_ordinary_project() {
        let temp = tempdir().unwrap();
        let cache = temp.path().join("cache");
        let ordinary = temp.path().join("ordinary");
        std::fs::create_dir(&ordinary).unwrap();
        let alias = cache.join("worktrees/0123456789abcdef/linked");
        refact_lsp::privacy::scope_refusal_tests::link_workspace_dir(&ordinary, &alias);

        let error = canonicalize_root(&cache, alias.to_str().unwrap()).unwrap_err();
        assert!(
            error.contains("resolves outside the managed worktrees directory"),
            "{error}"
        );
        assert_eq!(
            canonicalize_root(&cache, ordinary.to_str().unwrap()).unwrap(),
            dunce::canonicalize(&ordinary).unwrap()
        );
    }

    #[tokio::test]
    async fn persistence_roundtrip() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();

        let path = dir.path().join("projects.json");
        {
            let mut reg = ProjectRegistry::empty(path.clone());
            reg.open(root.clone()).await.unwrap();
        }
        let reg2 = ProjectRegistry::load(path).await;
        let list = reg2.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].root, root);
    }

    #[tokio::test]
    async fn explicit_stop_survives_reload_and_operator_resume_clears_it() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects.json");
        let mut registry = ProjectRegistry::empty(path.clone());
        let entry = registry.open(dir.path().to_path_buf()).await.unwrap();
        registry.set_pinned(&entry.id, true).await.unwrap();
        registry
            .set_automation_suspended(&entry.id, true)
            .await
            .unwrap();
        let mut reloaded = ProjectRegistry::load(path.clone()).await;
        let held = reloaded.open(entry.root.clone()).await.unwrap();
        let supervisor = crate::daemon::supervisor::Supervisor::new(
            crate::daemon::events::EventBus::new(dir.path().join("events.jsonl")),
            dir.path().join("daemon"),
            0,
        );
        supervisor.set_automation_suspended(&held.id, held.automation_suspended);
        assert!(supervisor.ensure_worker_auto(&held).await.is_err());
        assert!(held.pinned);
        let resumed = reloaded
            .set_automation_suspended(&entry.id, false)
            .await
            .unwrap()
            .unwrap();
        supervisor.set_automation_suspended(&entry.id, false);
        assert!(!resumed.automation_suspended);
        assert!(
            !ProjectRegistry::load(path)
                .await
                .get(&entry.id)
                .unwrap()
                .automation_suspended
        );
    }

    #[test]
    fn legacy_project_registry_defaults_to_unsuspended() {
        let row: ProjectEntry = serde_json::from_value(json!({
            "id": "legacy", "slug": "legacy", "root": "/legacy", "pinned": true,
            "last_active_ms": 0, "settings": ProjectSettings::default()
        }))
        .unwrap();
        assert!(!row.automation_suspended);
        assert!(row.pinned);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persistence_sets_permissions_on_create_and_overwrite() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let path = dir.path().join("projects.json");
        let mut reg = ProjectRegistry::empty(path.clone());

        reg.open(root.clone()).await.unwrap();
        assert_eq!(file_mode(&path), 0o600);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        reg.open(root).await.unwrap();

        assert_eq!(file_mode(&path), 0o600);
    }

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn corrupt_file_recovery() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("projects.json");
        tokio::fs::write(&path, b"not valid json{{{").await.unwrap();

        let reg = ProjectRegistry::load(path.clone()).await;
        assert!(reg.list().is_empty());
        assert!(dir.path().join("projects.json.bad").exists());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn save_failure_leaves_registry_memory_unchanged() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(&root).unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"not a directory").unwrap();

        let mut new_reg = ProjectRegistry::empty(blocked.join("projects.json"));
        assert!(new_reg.open(root.clone()).await.is_err());
        assert!(new_reg.list().is_empty());

        let mut reg = make_registry(&dir);
        let entry = reg.open(root.clone()).await.unwrap();
        let original = reg.list();
        reg.path = blocked.join("projects.json");

        assert!(reg.set_pinned(&entry.id, true).await.is_err());
        assert_eq!(reg.list(), original);

        let settings = ProjectSettings {
            ast: false,
            ast_max_files: 1,
        };
        assert!(reg.open_with_settings(root, Some(settings)).await.is_err());
        assert_eq!(reg.list(), original);

        assert!(reg.forget(&entry.id).await.is_err());
        assert_eq!(reg.list(), original);
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn open_list_get_pin_forget_flow() {
        use crate::daemon::{chat_client, config::DaemonConfig, events::EventBus, server};
        use crate::daemon::{state::WorkerRow, supervisor::WorkerState};
        use futures::{stream::BoxStream, FutureExt, StreamExt};
        use refact_runtime_api::event_bus::{Cursor, DataEnvelope, DataType, Interest, Scope, Topic};
        use reqwest::{Method, StatusCode};
        use serde::de::DeserializeOwned;
        use std::{panic::AssertUnwindSafe, time::Duration};

        type Feed = BoxStream<'static, Result<DataEnvelope, chat_client::ChatClientError>>;

        #[derive(Debug, Default)]
        struct Rows {
            projects: Option<(Cursor, Vec<ProjectView>)>,
            workers: Option<(Cursor, Vec<WorkerRow>)>,
        }

        fn set_rows<T: DeserializeOwned>(rows: &mut Option<(Cursor, Vec<T>)>, data: DataEnvelope) {
            if let Some((previous, _)) = rows.as_ref() {
                assert_eq!(data.epoch, previous.epoch, "{} epoch", data.topic.name());
                assert!(data.seq > previous.seq, "{} sequence", data.topic.name());
            }
            *rows = Some((
                Cursor {
                    epoch: data.epoch,
                    seq: data.seq,
                },
                serde_json::from_value(data.payload).expect("daemon snapshot rows"),
            ));
        }

        impl Rows {
            async fn wait_for(
                &mut self,
                feed: &mut Feed,
                stage: &str,
                matches: impl Fn(&[ProjectView], &[WorkerRow]) -> bool,
            ) {
                let result = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let data = feed
                            .next()
                            .await
                            .expect("root bus ended")
                            .expect("root bus");
                        assert_eq!(data.scope, Scope::Daemon);
                        assert_eq!(data.subscription_revision, 1);
                        match (data.topic, data.data_type) {
                            (Topic::DaemonProjects, DataType::Snapshot) => {
                                set_rows(&mut self.projects, data);
                            }
                            (Topic::DaemonWorkers, DataType::Snapshot) => {
                                set_rows(&mut self.workers, data);
                            }
                            (Topic::DaemonProjects, DataType::Unavailable)
                                if self.projects.is_none() => {}
                            (Topic::DaemonWorkers, DataType::Unavailable)
                                if self.workers.is_none() => {}
                            _ => panic!("{stage}: unexpected root bus record {data:?}"),
                        }
                        if let (Some((_, projects)), Some((_, workers))) =
                            (&self.projects, &self.workers)
                        {
                            if matches(projects, workers) {
                                return;
                            }
                        }
                    }
                })
                .await;
                assert!(result.is_ok(), "{stage}: last root bus rows: {self:?}");
            }
        }

        let Some(mut env) = EnvGuard::fake_worker() else {
            return;
        };
        let dir = tempdir().unwrap();
        let cache_key = "REFACT_DAEMON_CACHE_DIR";
        // Core honours the daemon root overrides only in test mode.
        refact_lsp::test_mode::activate();
        // This test serves a whole daemon: give it every runtime the binary installs.
        crate::install_runtimes();
        env.keys.push((cache_key, std::env::var(cache_key).ok()));
        std::env::set_var(cache_key, dir.path().join("cache"));
        let proj = dir.path().join("myproject");
        std::fs::create_dir(&proj).unwrap();
        let canonical_root =
            canonicalize_root(&super::super::paths::cache_root(), proj.to_str().unwrap()).unwrap();
        let token = crate::daemon::auth::generate_token();
        let mut config = DaemonConfig {
            bind: "127.0.0.1".into(),
            port: 0,
            ..DaemonConfig::default()
        };
        config.auth.enabled = true;
        config.auth.token = Some(token.clone());
        let listener = server::bind_listener(&config).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = DaemonState::new_with_daemon_dir(
            config,
            EventBus::new(dir.path().join("events.jsonl")),
            Some(token.clone()),
            dir.path().join("daemon"),
            port,
        );
        let projects_path = dir.path().join("projects.json");
        state.load_projects(projects_path.clone()).await;
        let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
            server::prepare(listener, state.clone(), port)
                .unwrap()
                .serve(
                    server::make_router(state.clone(), port)
                        .into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .with_graceful_shutdown(server::wait_for_shutdown(state.clone())),
        ));

        let result = AssertUnwindSafe(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let base = format!("http://127.0.0.1:{port}/daemon/v1");
            let request = |method, path: &str| {
                client
                    .request(method, format!("{base}{path}"))
                    .bearer_auth(&token)
                    .timeout(Duration::from_secs(125))
            };
            let interests = [Topic::DaemonProjects, Topic::DaemonWorkers]
                .into_iter()
                .map(|topic| Interest {
                    topic,
                    scope: Scope::Daemon,
                    cursor: None,
                    credits: None,
                })
                .collect();
            let mut feed = chat_client::subscribe_bus(
                &client,
                &format!("{base}/event-bus"),
                Some(&token),
                interests,
            )
            .await
            .expect("subscribe on the authenticated root bus");
            let mut rows = Rows::default();
            rows.wait_for(&mut feed, "initial", |projects, workers| {
                projects.is_empty() && workers.is_empty()
            })
            .await;

            let response = request(Method::POST, "/projects/open")
                .json(&json!({"root": proj}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let opened: serde_json::Value = response.json().await.unwrap();
            let project_id = opened["project_id"].as_str().unwrap();
            assert_eq!(project_id, super::project_id(&canonical_root));
            let opened_worker: WorkerInfo =
                serde_json::from_value(opened["worker"].clone()).unwrap();
            assert_eq!(opened_worker.state, WorkerState::Ready);
            assert!(opened_worker.pid.is_some());
            let project_path = format!("/projects/{project_id}");
            let is_project = |projects: &[ProjectView], pinned, suspended| {
                matches!(projects, [row] if row.entry.id == project_id
                    && row.entry.root == canonical_root && row.entry.pinned == pinned
                    && row.entry.automation_suspended == suspended)
            };
            let is_worker = |workers: &[WorkerRow], state, pid| {
                matches!(workers, [row] if row.project_id == project_id
                    && row.root == canonical_root && row.state == state && row.pid == pid)
            };
            rows.wait_for(&mut feed, "registered and ready", |projects, workers| {
                is_project(projects, false, false)
                    && is_worker(workers, WorkerState::Ready, opened_worker.pid)
            })
            .await;

            for (path, expected) in [
                ("/projects", StatusCode::NOT_FOUND),
                (project_path.as_str(), StatusCode::METHOD_NOT_ALLOWED),
            ] {
                let response = request(Method::GET, path).send().await.unwrap();
                assert_eq!(response.status(), expected, "retired GET {path}");
            }

            let response = request(Method::POST, &format!("{project_path}/pin"))
                .json(&json!({"pinned": true}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let pinned: ProjectEntry = response.json().await.unwrap();
            assert!(pinned.pinned);
            rows.wait_for(&mut feed, "pinned", |projects, _| {
                is_project(projects, true, false)
            })
            .await;

            let restart_path = format!("{project_path}/restart");
            let response = request(Method::POST, &restart_path).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let restarted: WorkerInfo = response.json().await.unwrap();
            assert_eq!(restarted.state, WorkerState::Ready);
            assert!(restarted.pid.is_some());
            assert_ne!(restarted.pid, opened_worker.pid);
            rows.wait_for(&mut feed, "restarted and ready", |projects, workers| {
                is_project(projects, true, false)
                    && is_worker(workers, WorkerState::Ready, restarted.pid)
            })
            .await;

            let response = request(Method::POST, &format!("{project_path}/stop"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let stopped: WorkerInfo = response.json().await.unwrap();
            assert_eq!(stopped.state, WorkerState::Stopped);
            rows.wait_for(&mut feed, "explicitly stopped", |projects, workers| {
                is_project(projects, true, true) && is_worker(workers, WorkerState::Stopped, None)
            })
            .await;
            let held = state.projects.read().await.get(project_id).unwrap().clone();
            assert!(held.automation_suspended);
            assert!(state.supervisor.ensure_worker_auto(&held).await.is_err());
            let persisted = ProjectRegistry::load(projects_path).await;
            assert!(persisted.get(project_id).unwrap().automation_suspended);

            let response = request(Method::POST, &restart_path).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let resumed: WorkerInfo = response.json().await.unwrap();
            assert!(resumed.pid.is_some());
            rows.wait_for(&mut feed, "resumed and ready", |projects, workers| {
                is_project(projects, true, false)
                    && is_worker(workers, WorkerState::Ready, resumed.pid)
            })
            .await;
            assert!(
                !state
                    .projects
                    .read()
                    .await
                    .get(project_id)
                    .unwrap()
                    .automation_suspended
            );
            assert_eq!(
                state
                    .supervisor
                    .worker_info(project_id)
                    .await
                    .unwrap()
                    .state,
                WorkerState::Ready
            );

            let response = request(Method::DELETE, &project_path).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(state.supervisor.worker_info(project_id).await.is_none());
            rows.wait_for(&mut feed, "forgotten", |projects, workers| {
                projects.is_empty() && workers.is_empty()
            })
            .await;
        })
        .catch_unwind()
        .await;
        state.request_shutdown("test".into());
        let result_workers =
            tokio::time::timeout(Duration::from_secs(30), state.supervisor.stop_all()).await;
        let result_server = tokio::time::timeout(Duration::from_secs(10), server).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        result_workers.expect("worker shutdown timed out");
        result_server
            .expect("daemon shutdown timed out")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial(daemon)]
    async fn forget_project_stops_running_worker() {
        let Some(_env) = EnvGuard::fake_worker() else {
            return;
        };
        use crate::daemon::{config::DaemonConfig, events::EventBus, state::DaemonState};
        use axum::body::Body;
        use hyper::{Request, StatusCode};
        use tower::ServiceExt;

        let dir = tempdir().unwrap();
        let project_root = dir.path().join("project");
        std::fs::create_dir_all(&project_root).unwrap();
        let state = DaemonState::new_with_daemon_dir(
            DaemonConfig::default(),
            EventBus::new(dir.path().join("events.jsonl")),
            None,
            dir.path().to_path_buf(),
            0,
        );
        state.load_projects(dir.path().join("projects.json")).await;
        let entry = {
            let mut registry = state.projects.write().await;
            registry.open(project_root).await.unwrap()
        };
        state.sync_project_liveness(&entry).await;
        let (router, _server) = crate::daemon::test_support::serve_worker_callbacks(&state).await;
        let worker = state.supervisor.ensure_worker(&entry).await.unwrap();
        assert_eq!(worker.state, crate::daemon::supervisor::WorkerState::Ready);

        let response = router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/daemon/v1/projects/{}", entry.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(state.supervisor.worker_info(&entry.id).await.is_none());
        assert!(state.projects.read().await.get(&entry.id).is_none());
        state.supervisor.stop_all().await;
    }
}
