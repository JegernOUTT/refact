use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::registry::SessionStatus;
use super::workspace::PythonWorkspace;
use super::ProjectSettingsRead;
use crate::app_state::AppState;
use crate::chat::types::ChatSession;
use crate::http::routers::v1::chat_activity::ChatBinding;

#[derive(Debug, Serialize)]
pub struct WorkspaceView {
    pub schema: u32,
    pub chat_id: String,
    pub exists: bool,
    pub workspace_dir: String,
    pub artifacts_dir: String,
    pub session: SessionView,
    pub artifacts: Vec<ArtifactView>,
    pub artifacts_truncated: bool,
    pub runs: Vec<RunView>,
    pub runs_truncated: bool,
    /// Newest displays across the listed runs, newest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<WorkspaceDisplay>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub displays_truncated: bool,
    pub disk: DiskView,
}
#[derive(Debug, Serialize)]
pub struct WorkspaceDisplay {
    #[serde(flatten)]
    pub display: refact_chat_api::PythonDisplay,
    pub run_id: String,
    pub started_at_ms: u64,
}
#[derive(Debug, Default, Serialize)]
pub struct SessionView {
    pub status: String,
    pub live: bool,
    pub state_persisted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_save_status: Option<&'static str>,
    pub state_bytes: u64,
    pub saved_at_ms: Option<u64>,
    pub last_run_id: Option<String>,
    pub reset_reason: Option<String>,
    pub variables: Vec<VariableView>,
    pub variables_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variables_total: Option<u64>,
    /// The variables could not be listed; an empty list then says nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub variables_unknown: bool,
    pub last_run_restored: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct VariableView {
    pub name: String,
    pub type_name: String,
    pub preview: String,
}
#[derive(Debug, Serialize)]
pub struct ArtifactView {
    pub path: String,
    pub rel_path: String,
    pub bytes: u64,
    pub modified_at_ms: u64,
}
#[derive(Debug, Serialize)]
pub struct RunView {
    pub run_id: String,
    pub status: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub calls_total: u64,
    pub background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_preview: Option<String>,
    /// Model calls among `calls_total`; omitted when zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displays_total: Option<u64>,
    /// Applied engine changes; omitted when zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_changes: Option<u64>,
    /// Scripts of this run could write only under ARTIFACTS_DIR; omitted otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
}
#[derive(Debug, Default, Serialize)]
pub struct DiskView {
    pub workspace_bytes: u64,
    pub quota_bytes: u64,
}

pub async fn workspace_view(app: &AppState, chat_id: &str) -> Result<WorkspaceView, String> {
    workspace_view_with_policy(app, chat_id, ProjectSettingsRead::Strict).await
}

pub(crate) async fn workspace_view_with_policy(
    app: &AppState,
    chat_id: &str,
    policy: ProjectSettingsRead<'_>,
) -> Result<WorkspaceView, String> {
    let workspace = PythonWorkspace::for_chat_with_policy(app, chat_id, policy).await?;
    let mut quota = 0;
    for root in crate::files_correction::get_project_dirs(app.gcx.clone()).await {
        if workspace.dir().starts_with(&root) {
            quota = policy.resolve(app, &root)
                .await?
                .python_disk_quota_bytes;
            break;
        }
    }
    let status = app.python_tool.registry.session_status(chat_id);
    let reset_reason = app.python_tool.registry.reset_reason(chat_id).await;
    let last_run_restored = app.python_tool.registry.last_run_restored(chat_id);
    let active = app.python_tool.active_run_ids(chat_id);
    let live_counts = if let Some(session) = app.chat.sessions.read().await.get(chat_id).cloned() {
        live_counts(&*session.lock().await)
    } else {
        Default::default()
    };
    let state_save_status = app.python_tool.registry.state_save_status(chat_id);
    let chat_id = chat_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut view = collect_in(
            Storage::resolve(&workspace),
            &workspace,
            &chat_id,
            quota,
            status,
            &active,
            WorkspaceAudience::Agent,
        );
        apply_live_counts(&mut view, &live_counts);
        view.session.reset_reason = reset_reason;
        view.session.last_run_restored = last_run_restored;
        view.session.state_save_status = state_save_status;
        view
    })
    .await
    .map_err(|e| e.to_string())
}

fn live_counts(session: &ChatSession) -> std::collections::HashMap<String, u64> {
    session
        .runtime
        .python_runs
        .iter()
        .map(|run| {
            (
                run.run_id.clone(),
                run.calls
                    .iter()
                    .map(|call| u64::from(call.seq))
                    .max()
                    .unwrap_or(0),
            )
        })
        .collect()
}

fn matches_binding(chat: &ChatSession, id: &str, binding: &ChatBinding) -> bool {
    !binding.closed
        && !chat.closed
        && chat.chat_id == id
        && chat.delivery_save_id == binding.incarnation
        && chat.work_project_root == binding.root
        && chat.thread.worktree == binding.worktree
        && chat.thread.task_meta.is_some() == binding.task
}

pub(crate) async fn bus_view(
    app: &AppState,
    chat_id: &str,
    binding: &ChatBinding,
) -> Result<WorkspaceView, String> {
    let unavailable = || "Python workspace ownership is unavailable".to_owned();
    let project = binding.root.as_ref().ok_or_else(unavailable)?;
    let roots = crate::files_correction::get_project_dirs(app.gcx.clone()).await;
    if !roots.contains(project)
        || binding
            .worktree
            .as_ref()
            .is_some_and(|tree| &tree.source_workspace_root != project)
        || app.chat.sessions.1.activity.binding(chat_id).as_ref() != Some(binding)
    {
        return Err(unavailable());
    }
    let session = app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .cloned()
        .ok_or_else(unavailable)?;
    let (workspace, live_counts) = {
        let chat = session.lock().await;
        if !matches_binding(&chat, chat_id, binding) {
            return Err(unavailable());
        }
        (
            PythonWorkspace::for_bus_chat(app, &chat, project)?,
            live_counts(&chat),
        )
    };
    let (status, reset, restored) = app
        .python_tool
        .registry
        .bus_status(chat_id, binding.incarnation, workspace.dir())
        .unwrap_or_default();
    let live_counts = if status.running {
        live_counts
    } else {
        Default::default()
    };
    let active: Vec<_> = live_counts.keys().cloned().collect();
    let state_save_status = app.python_tool.registry.state_save_status(chat_id);
    let project_path = project.clone();
    let expected_dir = workspace.dir().to_owned();
    let id = chat_id.to_owned();
    let mut view = tokio::task::spawn_blocking(move || {
        let storage = Storage::for_bus_project(&project_path)?;
        match storage.open_dir(workspace.dir()) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("Python workspace storage is unavailable".to_owned()),
        }
        let quota = storage.project_quota()?;
        let mut view = collect_in(
            Some(storage),
            &workspace,
            &id,
            quota,
            status,
            &active,
            WorkspaceAudience::User,
        );
        apply_live_counts(&mut view, &live_counts);
        view.session.reset_reason = reset.then(|| "Session reset".into());
        view.session.last_run_restored = restored;
        view.session.state_save_status = state_save_status;
        Ok::<_, String>(view)
    })
    .await
    .map_err(|error| error.to_string())??;
    let chat = session.lock().await;
    if !matches_binding(&chat, chat_id, binding)
        || PythonWorkspace::for_bus_chat(app, &chat, project)?.dir() != expected_dir
        || app.chat.sessions.1.activity.binding(chat_id).as_ref() != Some(binding)
    {
        return Err(unavailable());
    }
    drop(chat);
    if !app
        .chat
        .sessions
        .read()
        .await
        .get(chat_id)
        .is_some_and(|live| std::sync::Arc::ptr_eq(live, &session))
        || crate::files_correction::get_project_dirs(app.gcx.clone()).await != roots
    {
        return Err(unavailable());
    }
    for variable in &mut view.session.variables {
        variable.preview.clear();
    }
    for run in &mut view.runs {
        run.code_preview = None;
    }
    view.displays.clear();
    view.displays_truncated = false;
    Ok(view)
}

struct Storage {
    root: PathBuf,
    dir: cap_std::fs::Dir,
}
impl Storage {
    fn resolve(workspace: &PythonWorkspace) -> Option<Self> {
        let root = workspace.storage_root();
        let real = std::fs::canonicalize(&root).ok()?;
        let dir = cap_std::fs::Dir::open_ambient_dir(real, cap_std::ambient_authority()).ok()?;
        Some(Self {
            root,
            dir,
        })
    }

    fn for_bus_project(project: &Path) -> Result<Self, String> {
        let canonical = dunce::canonicalize(project).map_err(|_| "Python project unavailable")?;
        if canonical != project {
            return Err("Python project ownership changed".into());
        }
        let root = project
            .ancestors()
            .last()
            .ok_or("Python project has no root")?;
        let base = cap_std::fs::Dir::open_ambient_dir(root, cap_std::ambient_authority())
            .map_err(|_| "Python project unavailable")?;
        let dir = Self {
            root: root.into(),
            dir: base,
        }
        .open_dir(project)
        .map_err(|_| "Python project unavailable")?;
        Ok(Self {
            root: canonical,
            dir,
        })
    }

    fn open_dir(&self, path: &Path) -> std::io::Result<cap_std::fs::Dir> {
        use cap_fs_ext::DirExt;
        let relative = path
            .strip_prefix(&self.root)
            .map_err(std::io::Error::other)?;
        let mut dir = self.dir.try_clone()?;
        for component in relative.components() {
            let std::path::Component::Normal(name) = component else {
                return Err(std::io::Error::other("Invalid Python workspace path"));
            };
            dir = dir.open_dir_nofollow(name)?;
        }
        Ok(dir)
    }

    fn project_quota(&self) -> Result<u64, String> {
        use crate::runtime_settings::{current, resolve_coordination, CoordinationOverride};
        let config = self.root.join(".refact/coordination.yaml");
        let overrides: CoordinationOverride = match self
            .open_dir(config.parent().unwrap())
            .and_then(|dir| read_file(&dir, config.file_name().unwrap(), 1024 * 1024))
        {
            Ok(raw) if !raw.iter().all(u8::is_ascii_whitespace) => {
                serde_yaml::from_slice(&raw).map_err(|_| "Python project quota is invalid")?
            }
            Ok(_) => Default::default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(_) => return Err("Python project quota is unavailable".into()),
        };
        Ok(resolve_coordination(&current().coordination, &overrides)?.python_disk_quota_bytes)
    }
}

fn read_file(
    dir: &cap_std::fs::Dir,
    name: &std::ffi::OsStr,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use std::io::Read;
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = dir.open_with(name, &options)?;
    let metadata = file.metadata()?;
    if !regular_file(&metadata) || metadata.len() > limit {
        return Err(std::io::Error::other("Invalid Python workspace file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("Python workspace file exceeds limit"));
    }
    Ok(bytes)
}

fn read_json_file(dir: &cap_std::fs::Dir, name: &std::ffi::OsStr, limit: u64) -> Option<Value> {
    serde_json::from_slice(&read_file(dir, name, limit).ok()?).ok()
}
fn modified(meta: &cap_std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.into_std().duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default()
        .as_millis() as u64
}
fn children(dir: &cap_std::fs::Dir) -> Vec<std::ffi::OsString> {
    dir.entries()
        .into_iter()
        .flatten()
        .take(10001)
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect()
}
fn regular_file(meta: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    meta.is_file()
}

#[cfg(test)]
fn collect(
    workspace: &PythonWorkspace,
    chat_id: &str,
    quota: u64,
    status: SessionStatus,
    active: &[String],
) -> WorkspaceView {
    collect_in(
        Storage::resolve(workspace),
        workspace,
        chat_id,
        quota,
        status,
        active,
        WorkspaceAudience::Agent,
    )
}
enum WorkspaceAudience {
    Agent,
    User,
}

/// Every read, listing and walk goes through `storage`, the base checked once.
fn collect_in(
    storage: Option<Storage>,
    workspace: &PythonWorkspace,
    chat_id: &str,
    quota: u64,
    status: SessionStatus,
    active: &[String],
    audience: WorkspaceAudience,
) -> WorkspaceView {
    use cap_fs_ext::DirExt;
    let dir = storage
        .as_ref()
        .and_then(|storage| storage.open_dir(workspace.dir()).ok());
    let exists = dir.is_some();
    let mut view = WorkspaceView {
        schema: 1,
        chat_id: chat_id.into(),
        exists,
        workspace_dir: workspace.dir().to_string_lossy().into(),
        artifacts_dir: workspace.artifacts_dir().to_string_lossy().into(),
        session: SessionView {
            status: "none".into(),
            ..Default::default()
        },
        artifacts: vec![],
        artifacts_truncated: false,
        runs: vec![],
        runs_truncated: false,
        displays: vec![],
        displays_truncated: false,
        disk: DiskView::default(),
    };
    let (Some(storage), Some(dir)) = (storage, dir) else {
        return view;
    };
    view.disk.quota_bytes = quota;
    view.session.live = status.live;
    view.session.status = if status.background {
        "background"
    } else if status.running || !active.is_empty() {
        "running"
    } else {
        "idle"
    }
    .into();
    if let Some(meta) = read_json_file(&dir, "state.json".as_ref(), 4 * 1024 * 1024) {
        view.session.state_persisted = true;
        view.session.state_bytes = meta["bytes"].as_u64().unwrap_or_default();
        view.session.saved_at_ms = meta["saved_at_ms"].as_u64();
        view.session.last_run_id = meta["last_run_id"].as_str().map(str::to_owned);
        view.session.variables_unknown = meta["variables_unknown"] == true;

        if let Some(vars) = meta["variables"].as_array() {
            view.session.variables_truncated =
                vars.len() > 200 || meta["variables_truncated"] == true;
            view.session.variables_total = meta["variables_total"]
                .as_u64()
                .or_else(|| (vars.len() > 200).then_some(vars.len() as u64));
            view.session.variables = vars
                .iter()
                .take(200)
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect();
        }
    }
    let artifacts = workspace.artifacts_dir();
    let for_agent = matches!(audience, WorkspaceAudience::Agent);
    let mut pending = children(&dir)
        .into_iter()
        .map(|name| (workspace.dir().join(name), 1usize))
        .collect::<Vec<_>>();
    let mut visited = 0usize;
    while let Some((path, depth)) = pending.pop() {
        visited += 1;
        if visited > 10000 || depth > 16 {
            view.artifacts_truncated = true;
            view.runs_truncated = true;
            continue;
        }
        let parent = if path.parent() == Some(workspace.dir()) {
            dir.try_clone()
        } else {
            storage.open_dir(path.parent().unwrap())
        };
        let Ok(parent) = parent else { continue };
        let name = path.file_name().unwrap();
        let Ok(meta) = parent.symlink_metadata(name) else {
            continue;
        };
        if meta.is_dir() {
            let Ok(child_dir) = parent.open_dir_nofollow(name) else {
                continue;
            };
            for child in children(&child_dir) {
                if pending.len() + visited >= 10000 {
                    view.artifacts_truncated = true;
                    view.runs_truncated = true;
                    break;
                }
                pending.push((path.join(child), depth + 1));
            }
        } else if regular_file(&meta) {
            view.disk.workspace_bytes = view.disk.workspace_bytes.saturating_add(meta.len());
            if let Ok(rel) = path.strip_prefix(&artifacts) {
                view.artifacts.push(ArtifactView {
                    path: path.to_string_lossy().into(),
                    rel_path: rel.to_string_lossy().replace('\\', "/"),
                    bytes: meta.len(),
                    modified_at_ms: modified(&meta),
                });
            }
        }
    }
    view.artifacts.sort_by(|a, b| {
        b.modified_at_ms
            .cmp(&a.modified_at_ms)
            .then(a.rel_path.cmp(&b.rel_path))
    });
    view.artifacts_truncated |= view.artifacts.len() > 500;
    view.artifacts.truncate(500);
    if let Ok(runs_dir) = dir.open_dir_nofollow("runs") {
        // Select using directory metadata, before opening any run.json. At
        // most 500 bounded metadata payloads are decoded per view request.
        let mut directories = std::collections::BinaryHeap::new();
        if let Ok(entries) = runs_dir.entries() {
            for entry in entries.take(10001).filter_map(Result::ok) {
                let name = entry.file_name();
                let Ok(meta) = runs_dir.symlink_metadata(&name) else {
                    continue;
                };
                if !meta.is_dir() {
                    continue;
                }
                directories.push(std::cmp::Reverse((modified(&meta), name)));
                if directories.len() > 500 {
                    directories.pop();
                    view.runs_truncated = true;
                }
            }
        }
        for std::cmp::Reverse((_, name)) in directories {
            let Ok(run_dir) = runs_dir.open_dir_nofollow(&name) else {
                continue;
            };
            let Ok(meta) = run_dir.dir_metadata() else {
                continue;
            };
            let run_id = name.to_string_lossy().into_owned();
            let data = read_json_file(
                &run_dir,
                super::workspace::RUN_SUMMARY_FILE.as_ref(),
                64 * 1024,
            )
            .or_else(|| read_json_file(&run_dir, "run.json".as_ref(), 64 * 1024));
            let valid = data.as_ref().filter(|d| d["status"].is_string());
            view.runs.push(RunView {
                status: valid
                    .and_then(|d| d["status"].as_str())
                    .unwrap_or(if active.contains(&run_id) {
                        "running"
                    } else {
                        "failed"
                    })
                    .into(),
                started_at_ms: valid
                    .and_then(|d| d["started_at_ms"].as_u64())
                    .unwrap_or_else(|| modified(&meta)),
                finished_at_ms: valid.and_then(|d| d["finished_at_ms"].as_u64()),
                calls_total: valid
                    .and_then(|d| d["calls_total"].as_u64())
                    .unwrap_or_default(),
                background: valid
                    .and_then(|d| d["background"].as_bool())
                    .unwrap_or(false)
                    || (status.background && active.contains(&run_id)),
                description: valid
                    .and_then(|d| d["description"].as_str())
                    .map(Into::into),
                code_preview: valid
                    .and_then(|d| d["code_preview"].as_str())
                    .map(Into::into),
                llm_calls: valid
                    .and_then(|d| d["llm"]["calls"].as_u64())
                    .filter(|n| *n > 0),
                displays_total: valid
                    .and_then(|d| d["displays_total"].as_u64())
                    .filter(|n| *n > 0),
                engine_changes: valid
                    .and_then(|d| d["engine_changes_total"].as_u64())
                    .filter(|n| *n > 0),
                read_only: valid
                    .and_then(|d| d["read_only"].as_bool())
                    .filter(|read_only| *read_only),
                run_id,
            });
        }
    }
    view.runs.sort_by(|a, b| {
        b.started_at_ms
            .cmp(&a.started_at_ms)
            .then(a.run_id.cmp(&b.run_id))
    });
    view.runs_truncated |= view.runs.len() > 500;
    view.runs.truncate(500);
    if for_agent {
        collect_displays(workspace, &storage, &mut view);
    }
    view
}

const WORKSPACE_DISPLAYS: usize = 8;
const DISPLAY_FILE_LIMIT: u64 = 16 * 1024 * 1024;

fn collect_displays(workspace: &PythonWorkspace, storage: &Storage, view: &mut WorkspaceView) {
    for run in &view.runs {
        let dir = workspace.run_dir(&run.run_id).join("displays");
        let Ok(real_dir) = storage.open_dir(&dir) else {
            continue;
        };
        let mut files: Vec<(u32, std::path::PathBuf)> = children(&real_dir)
            .into_iter()
            .filter_map(|name| {
                let path = Path::new(&name);
                let index = path.file_stem()?.to_str()?.parse::<u32>().ok()?;
                (path.extension()? == "json").then_some((index, name.into()))
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));
        for (index, path) in files {
            let Some((stored, display)) =
                read_json_file(&real_dir, path.as_os_str(), DISPLAY_FILE_LIMIT)
                    .as_ref()
                    .and_then(super::display::from_file)
            else {
                continue;
            };
            let Some(path) = path.file_name().map(|name| dir.join(name)) else {
                continue;
            };
            if stored != index {
                continue;
            }
            if view.displays.len() == WORKSPACE_DISPLAYS {
                view.displays_truncated = true;
                return;
            }
            view.displays.push(WorkspaceDisplay {
                display: super::display::inline(&display, index, &path),
                run_id: run.run_id.clone(),
                started_at_ms: run.started_at_ms,
            });
        }
    }
}

#[cfg(test)]
#[path = "workspace_view_tests.rs"]
mod tests;

#[cfg(test)]
mod bounded_run_tests {
    use super::*;

    #[test]
    fn newest_directories_are_selected_before_reading_run_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let ws = PythonWorkspace::from_trajectory(
            &temp.path().join("chat.json"),
            "chat",
            temp.path().join("key"),
        );
        for n in 0..501 {
            let dir = ws.run_dir(&format!("r{n:03}"));
            std::fs::create_dir_all(&dir).unwrap();
            // Old directory metadata must not win selection through a forged start time.
            std::fs::write(
                dir.join("run.json"),
                serde_json::json!({"status":"completed","started_at_ms":501-n}).to_string(),
            )
            .unwrap();
            filetime::set_file_mtime(&dir, filetime::FileTime::from_unix_time(n as i64 + 1, 0))
                .unwrap();
        }
        let v = collect(
            &ws,
            "chat",
            0,
            SessionStatus {
                live: false,
                running: false,
                background: false,
            },
            &[],
        );
        assert_eq!(v.runs.len(), 500);
        assert!(v.runs_truncated);
        assert!(!v.runs.iter().any(|r| r.run_id == "r000"));
        assert!(v.runs.iter().any(|r| r.run_id == "r500"));
    }

    #[test]
    fn run_metadata_larger_than_64k_is_not_loaded() {
        let temp = tempfile::tempdir().unwrap();
        let ws = PythonWorkspace::from_trajectory(
            &temp.path().join("chat.json"),
            "chat",
            temp.path().join("key"),
        );
        std::fs::create_dir_all(ws.run_dir("large")).unwrap();
        std::fs::write(
            ws.run_dir("large").join("run.json"),
            serde_json::json!({"status":"completed","padding":"x".repeat(65536)}).to_string(),
        )
        .unwrap();
        let v = collect(
            &ws,
            "chat",
            0,
            SessionStatus {
                live: false,
                running: false,
                background: false,
            },
            &[],
        );
        assert_eq!(v.runs[0].status, "failed");
    }

    #[test]
    fn a_finished_run_with_large_metadata_is_listed_from_its_summary() {
        let temp = tempfile::tempdir().unwrap();
        let ws = PythonWorkspace::from_trajectory(
            &temp.path().join("chat.json"),
            "chat",
            temp.path().join("key"),
        );
        let dir = ws.run_dir("big");
        std::fs::create_dir_all(&dir).unwrap();
        let calls: Vec<serde_json::Value> = (0..200)
            .map(|i| serde_json::json!({"seq":i,"tool":"cat","args_preview":"a".repeat(1000)}))
            .collect();
        let meta = serde_json::json!({"schema":1,"run_id":"big","status":"completed","started_at_ms":5,"finished_at_ms":9,"background":false,"calls":calls,"calls_total":200,"description":"zone big run","llm":{"calls":3,"input_tokens":10},"displays_total":2,"engine_changes_total":4});
        std::fs::write(dir.join("run.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        assert!(std::fs::metadata(dir.join("run.json")).unwrap().len() > 64 * 1024);
        std::fs::write(
            dir.join(super::super::workspace::RUN_SUMMARY_FILE),
            serde_json::to_vec(&super::super::workspace::run_summary(&meta)).unwrap(),
        )
        .unwrap();
        let v = collect(
            &ws,
            "chat",
            0,
            SessionStatus {
                live: false,
                running: false,
                background: false,
            },
            &[],
        );
        let run = &v.runs[0];
        assert_eq!(run.status, "completed");
        assert_eq!(run.calls_total, 200);
        assert_eq!(run.finished_at_ms, Some(9));
        assert_eq!(run.llm_calls, Some(3));
        assert_eq!(run.displays_total, Some(2));
        assert_eq!(run.engine_changes, Some(4));
        assert_eq!(run.description.as_deref(), Some("zone big run"));
    }
}

fn apply_live_counts(view: &mut WorkspaceView, counts: &std::collections::HashMap<String, u64>) {
    for run in &mut view.runs {
        if let Some(count) = counts.get(&run.run_id) {
            run.calls_total = *count;
        }
    }
}
