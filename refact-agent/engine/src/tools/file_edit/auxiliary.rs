use crate::at_commands::at_commands::AtCommandsContext;
use crate::at_commands::at_file::{file_repair_candidates, return_one_candidate_or_a_good_error};
use crate::call_validation::DiffChunk;
use crate::files_correction::{
    canonicalize_normalized_path, check_if_its_inside_a_workspace_or_config,
    correct_to_nearest_dir_path, get_unscoped_project_dirs, preprocess_path_for_normalization,
    registered_worktree_path_mappings, resolve_codegraph_queue_path,
};
use crate::editor_link::OpenFile;
use crate::file_activity::{WriteGuard, WriteIntent};
use crate::files_in_workspace::{
    create_in_chat_editor, get_file_text_for_edit, get_file_text_from_memory_or_disk,
    open_in_chat_editor, remove_memory_document_for_path, reported_buffer_text,
};
use crate::global_context::GlobalContext;
use crate::privacy::{check_file_privacy, FilePrivacyLevel, PrivacySettings};
use crate::worktrees::scope::ExecutionScope;
use regex::{Match, Regex};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex as AMutex;
use tracing::warn;

pub use refact_file_edit_core::text_edit::{
    edit_result_summary, find_match_lines, insert_at_anchor, normalize_line_endings,
    parse_bool_arg, parse_line_ranges, parse_string_arg, replace_between_anchors,
    restore_line_endings, strip_line_number_prefixes, AnchorMode, LineRange,
};
pub use refact_scope_utils::{
    append_scope_warnings, scope_warnings_to_tool_message, scoped_path_warnings,
};

#[derive(Debug, Clone)]
pub struct ResolvedToolPath {
    pub path: PathBuf,
    pub warnings: Vec<String>,
}

pub fn active_execution_scope(scope: Option<&ExecutionScope>) -> Option<&ExecutionScope> {
    scope.filter(|scope| scope.is_enforced())
}

pub fn protected_config_root(gcx: &GlobalContext, scope: Option<&ExecutionScope>) -> PathBuf {
    scope
        .map(|scope| scope.effective_root().to_path_buf())
        .or_else(|| {
            gcx.documents_state
                .workspace_folders
                .lock()
                .unwrap()
                .first()
                .cloned()
        })
        .unwrap_or_else(|| gcx.config_dir.clone())
}

fn normalized_config_path(path: PathBuf) -> PathBuf {
    let absolute = canonicalize_normalized_path(path);
    for ancestor in absolute.ancestors() {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            if let Ok(suffix) = absolute.strip_prefix(ancestor) {
                return canonicalize_normalized_path(canonical.join(suffix));
            }
        }
    }
    absolute
}

pub fn protected_config_locations(gcx: &GlobalContext, root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    roots.extend(
        gcx.documents_state
            .workspace_folders
            .lock()
            .unwrap()
            .iter()
            .cloned(),
    );
    let mut locations: Vec<PathBuf> = roots
        .iter()
        .flat_map(|r| {
            [
                r.join(".refact").join("privacy.yaml"),
                r.join(".refact").join("integrations.d"),
                r.join(".refact").join("coordination.yaml"),
                r.join(".refact").join("shell_policy.yaml"),
            ]
        })
        .collect();
    locations.push(gcx.config_dir.join("privacy.yaml"));
    locations.push(gcx.config_dir.join("integrations.d"));
    for custom in [&gcx.cmdline.privacy_yaml, &gcx.cmdline.integrations_yaml] {
        if !custom.is_empty() {
            locations.push(PathBuf::from(custom));
        }
    }
    locations.into_iter().map(normalized_config_path).collect()
}

/// Coordination and shell policy files of a project: editing them changes what agents and
/// commands may do, so a person confirms every edit like the privacy policy.
pub(crate) fn is_project_policy_file(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        name == "coordination.yaml" || name == "shell_policy.yaml"
    }) && path
        .parent()
        .and_then(|parent| parent.file_name())
        .is_some_and(|dir| dir.to_string_lossy().eq_ignore_ascii_case(".refact"))
}

pub fn is_protected_config_path(gcx: &GlobalContext, root: &Path, path: &Path) -> bool {
    let named = |p: &Path| {
        is_project_policy_file(p)
            || p.file_name()
                .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("privacy.yaml"))
            || p.components().any(|c| {
                c.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("integrations.d")
            })
    };
    let path = PathBuf::from(preprocess_path_for_normalization(
        path.to_string_lossy().trim().replace('\\', "/"),
    ));
    let absolute = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    let canonical = normalized_config_path(absolute.clone());
    let global = if gcx.cmdline.privacy_yaml.is_empty() {
        gcx.config_dir.join("privacy.yaml")
    } else {
        PathBuf::from(&gcx.cmdline.privacy_yaml)
    };
    named(&absolute)
        || named(&canonical)
        || absolute
            .ancestors()
            .any(|p| std::fs::canonicalize(p).ok().is_some_and(|p| named(&p)))
        || [
            Some(global),
            (!gcx.cmdline.integrations_yaml.is_empty())
                .then(|| PathBuf::from(&gcx.cmdline.integrations_yaml)),
        ]
        .into_iter()
        .flatten()
        .any(|p| canonical == normalized_config_path(p))
        || protected_config_locations(gcx, root)
            .iter()
            .any(|location| location.starts_with(&canonical))
}

pub fn refuse_protected_path_repair(
    gcx: &GlobalContext,
    scope: Option<&ExecutionScope>,
    raw: &str,
    resolved: &Path,
) -> Result<(), String> {
    let root = protected_config_root(gcx, scope);
    if is_protected_config_path(gcx, &root, resolved) {
        let raw = PathBuf::from(preprocess_path_for_normalization(raw.trim().to_string()));
        let exact = if raw.is_absolute() {
            raw
        } else {
            root.join(raw)
        };
        if normalized_config_path(exact) != normalized_config_path(resolved.to_path_buf()) {
            return Err(format!("Protected configuration path repair refused; provide the exact path '{}' so it can be confirmed", resolved.display()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod protected_config_tests {
    use super::*;
    #[tokio::test]
    async fn custom_config_paths_and_aliases_are_protected() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut gcx = Arc::try_unwrap(gcx).ok().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let privacy = temp.path().join("custom-policy.yml");
        let integrations = temp.path().join("custom-tools.yml");
        std::fs::write(&privacy, "").unwrap();
        std::fs::write(&integrations, "").unwrap();
        gcx.cmdline.privacy_yaml = privacy.to_string_lossy().into_owned();
        gcx.cmdline.integrations_yaml = integrations.to_string_lossy().into_owned();
        for path in [&privacy, &integrations] {
            assert!(is_protected_config_path(&gcx, temp.path(), path));
            assert!(refuse_protected_path_repair(&gcx, None, "wrong.yml", path).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&privacy, temp.path().join("alias.yml")).unwrap();
            assert!(is_protected_config_path(
                &gcx,
                temp.path(),
                Path::new("alias.yml")
            ));
        }
    }

    #[tokio::test]
    async fn enclosing_directories_of_protected_config_are_protected() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ws");
        std::fs::create_dir_all(root.join(".refact/integrations.d")).unwrap();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        for path in [
            root.join(".refact"),
            PathBuf::from(".refact"),
            PathBuf::from("./.refact/"),
            root.clone(),
            temp.path().to_path_buf(),
            gcx.config_dir.clone(),
            gcx.config_dir.parent().unwrap().to_path_buf(),
        ] {
            assert!(is_protected_config_path(&gcx, &root, &path), "{path:?}");
        }
        for path in [
            root.join("src"),
            root.join("src/nested"),
            PathBuf::from("src"),
        ] {
            assert!(!is_protected_config_path(&gcx, &root, &path), "{path:?}");
        }
        assert!(
            refuse_protected_path_repair(&gcx, None, ".refac", &root.join(".refact"))
                .unwrap_err()
                .contains("exact path")
        );
        assert!(refuse_protected_path_repair(&gcx, None, ".refact", &root.join(".refact")).is_ok());
        assert!(refuse_protected_path_repair(&gcx, None, "sr", &root.join("src")).is_ok());
    }

    #[tokio::test]
    async fn coordination_and_shell_policy_files_are_protected() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("ws");
        std::fs::create_dir_all(root.join(".refact")).unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        for path in [
            PathBuf::from(".refact/coordination.yaml"),
            PathBuf::from(".refact/Shell_Policy.YAML"),
            root.join(".refact/shell_policy.yaml"),
        ] {
            assert!(is_protected_config_path(&gcx, &root, &path), "{path:?}");
        }
        assert!(protected_config_locations(&gcx, &root)
            .iter()
            .any(|p| p.ends_with(".refact/coordination.yaml")));
        std::fs::create_dir_all(root.join(".refact/trajectories")).unwrap();
        for path in [
            PathBuf::from(".refact/trajectories/../coordination.yaml"),
            PathBuf::from("src/../.refact/./shell_policy.yaml"),
            root.join("nowhere/../.refact/coordination.yaml"),
        ] {
            assert!(is_protected_config_path(&gcx, &root, &path), "{path:?}");
        }
        for path in [
            PathBuf::from("src/coordination.yaml"),
            PathBuf::from("shell_policy.yaml"),
        ] {
            assert!(!is_protected_config_path(&gcx, &root, &path), "{path:?}");
        }
        #[cfg(unix)]
        {
            std::fs::write(root.join(".refact/coordination.yaml"), "").unwrap();
            std::os::unix::fs::symlink(root.join(".refact/coordination.yaml"), root.join("c.yaml"))
                .unwrap();
            assert!(is_protected_config_path(&gcx, &root, Path::new("c.yaml")));
        }
    }

    #[tokio::test]
    async fn protected_repair_requires_exact_workspace_path() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        let protected = root.join(".refact/integrations.d/mcp_stdio_x.yaml");
        std::fs::create_dir_all(protected.parent().unwrap()).unwrap();
        std::fs::write(&protected, "config").unwrap();
        assert!(
            refuse_protected_path_repair(&gcx, None, "mcp_stdio_x.yaml", &protected)
                .unwrap_err()
                .contains("exact path")
        );
        assert!(refuse_protected_path_repair(
            &gcx,
            None,
            " .refact/integrations.d/./mcp_stdio_x.yaml ",
            &protected
        )
        .is_ok());
        assert!(
            refuse_protected_path_repair(&gcx, None, "main.rs", &root.join("src/main.rs")).is_ok()
        );
        assert!(is_protected_config_path(
            &gcx,
            root,
            &gcx.config_dir.join("privacy.yaml")
        ));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(".refact/integrations.d"), root.join("alias"))
                .unwrap();
            assert!(is_protected_config_path(
                &gcx,
                root,
                Path::new("alias/mcp_stdio_x.yaml")
            ));
            assert!(is_protected_config_path(
                &gcx,
                root,
                Path::new("alias/new.yaml")
            ));
        }
    }
}

pub fn resolve_path_with_scope(
    raw_path: &Path,
    privacy_settings: Arc<PrivacySettings>,
    execution_scope: Option<&ExecutionScope>,
    require_existing: bool,
) -> Option<Result<ResolvedToolPath, String>> {
    if let Some(scope) = execution_scope {
        if let Err(error) = scope.ensure_active_root() {
            return Some(Err(error));
        }
    }
    let scope = active_execution_scope(execution_scope)?;
    let scoped = if require_existing {
        scope.resolve_existing_path(raw_path)
    } else {
        scope.resolve_creatable_path(raw_path)
    };
    let scoped = match scoped {
        Ok(scoped) => scoped,
        Err(e) => {
            return Some(Err(format!(
                "⚠️ Cannot resolve '{}' in active worktree '{}': {}",
                raw_path.display(),
                scope.effective_root().display(),
                e
            )))
        }
    };
    if let Err(e) = check_file_privacy(
        privacy_settings,
        &scoped.path,
        &FilePrivacyLevel::AllowToSendAnywhere,
    ) {
        return Some(Err(format!(
            "⚠️ Cannot access '{}' (blocked by privacy: {}). Active worktree root: '{}'",
            scoped.path.display(),
            e,
            scope.effective_root().display()
        )));
    }
    let warnings = scoped_path_warnings(&scoped, scope);
    Some(Ok(ResolvedToolPath {
        path: scoped.path,
        warnings,
    }))
}

pub async fn check_scope_guard(
    ccx: &Arc<AMutex<AtCommandsContext>>,
    edit_path: &Path,
) -> Result<(), String> {
    use crate::agents::path_scope::{self, ScopeOutcome};

    let (app, chat_id) = {
        let context = ccx.lock().await;
        context.check_native_edit_scope(edit_path)?;
        (context.app.clone(), context.chat_id.clone())
    };
    if Box::pin(crate::python_tool::workspace::is_own_artifact_path(
        &app, &chat_id, edit_path,
    ))
    .await
    {
        return Ok(());
    }

    let (app, task_id, card_id, root) = {
        let ccx_lock = ccx.lock().await;
        let meta = match ccx_lock.task_meta.as_ref() {
            Some(meta) if meta.role == "agents" => meta.clone(),
            _ => return Ok(()),
        };
        let card_id = match meta.card_id.as_ref() {
            Some(card_id) => card_id.clone(),
            None => return Ok(()),
        };
        let root = active_execution_scope(ccx_lock.execution_scope.as_ref())
            .map(|scope| scope.effective_root().to_path_buf())
            .or_else(|| {
                ccx_lock
                    .app
                    .gcx
                    .documents_state
                    .workspace_folders
                    .lock()
                    .unwrap()
                    .first()
                    .cloned()
            });
        (ccx_lock.app.clone(), meta.task_id, card_id, root)
    };

    let board = crate::tasks::storage::load_board(app.gcx.clone(), &task_id).await?;
    let card = match board.get_card(&card_id) {
        Some(card) => card,
        None => return Ok(()),
    };

    let limits = crate::file_activity::settings();
    let declared = path_scope::scope_for_mode(card.scope_guard_mode, &card.target_files, &limits);
    let effective = app
        .agent_executions
        .narrow_path_scope(&format!("{task_id}/{card_id}"), declared);
    let root = match root {
        Some(root) => root,
        None if effective.is_enforced() => {
            return Err(
                "an enforced path scope needs an active project or worktree root, and none is available"
                    .into(),
            )
        }
        None => return Ok(()),
    };

    match path_scope::decide(card.scope_guard_mode, &effective, &root, edit_path, &limits)? {
        ScopeOutcome::Allowed => Ok(()),
        ScopeOutcome::Warned {
            path, ..
        } => {
            tracing::warn!(
                "Scope warning: edited {} not in target_files for card {}",
                path,
                card_id
            );
            Ok(())
        }
        ScopeOutcome::Refused {
            path,
            scope,
        } => Err(path_scope::refusal_message(&path, &scope, effective.strict)),
    }
}

pub async fn parse_path_for_update(
    gcx: Arc<GlobalContext>,
    args: &HashMap<String, Value>,
    privacy_settings: Arc<PrivacySettings>,
    execution_scope: Option<&ExecutionScope>,
) -> Result<ResolvedToolPath, String> {
    let s = parse_string_arg(args, "path", "Provide absolute path to file")?;
    let raw_path = preprocess_path_for_normalization(s.trim().to_string());
    if let Some(resolved) = resolve_path_with_scope(
        Path::new(&raw_path),
        privacy_settings.clone(),
        execution_scope,
        true,
    ) {
        let resolved = resolved?;
        refuse_protected_path_repair(&gcx, execution_scope, &s, &resolved.path)?;
        return Ok(resolved);
    }

    let candidates = file_repair_candidates(gcx.clone(), &raw_path, 3, false).await;
    let path = return_one_candidate_or_a_good_error(
        gcx.clone(),
        &raw_path,
        &candidates,
        &get_unscoped_project_dirs(gcx.clone()).await,
        false,
    )
    .await
    .map(|f| canonicalize_normalized_path(PathBuf::from(f)))?;

    refuse_protected_path_repair(&gcx, execution_scope, &s, &path)?;
    if check_file_privacy(
        privacy_settings,
        &path,
        &FilePrivacyLevel::AllowToSendAnywhere,
    )
    .is_err()
    {
        return Err(format!(
            "⚠️ Cannot update {:?} (blocked by privacy). 💡 Choose file in allowed directory",
            path
        ));
    }
    if !path.exists() {
        return Err(format!(
            "⚠️ File {:?} not found. 💡 Use create_textdoc() for new files",
            path
        ));
    }
    Ok(ResolvedToolPath {
        path,
        warnings: Vec::new(),
    })
}

pub async fn parse_path_for_create(
    gcx: Arc<GlobalContext>,
    args: &HashMap<String, Value>,
    privacy_settings: Arc<PrivacySettings>,
    execution_scope: Option<&ExecutionScope>,
) -> Result<ResolvedToolPath, String> {
    let s = parse_string_arg(args, "path", "Provide absolute path for new file")?;
    let raw_string = preprocess_path_for_normalization(s.trim().to_string());
    let raw_path = PathBuf::from(&raw_string);

    raw_path.file_name().ok_or_else(|| {
        format!(
            "⚠️ Path '{}' has no filename. 💡 Include filename: /path/to/file.ext",
            s.trim()
        )
    })?;

    if let Some(resolved) =
        resolve_path_with_scope(&raw_path, privacy_settings.clone(), execution_scope, false)
    {
        let resolved = resolved?;
        refuse_protected_path_repair(&gcx, execution_scope, &s, &resolved.path)?;
        return Ok(resolved);
    }

    let filename = raw_path
        .file_name()
        .ok_or_else(|| {
            format!(
                "⚠️ Path '{}' has no filename. 💡 Include filename: /path/to/file.ext",
                s.trim()
            )
        })?
        .to_string_lossy()
        .to_string();

    let path = if !raw_path.is_absolute() {
        if let Some(parent) = raw_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let parent_str = parent.to_string_lossy().to_string();
            let candidates = correct_to_nearest_dir_path(gcx.clone(), &parent_str, false, 3).await;
            let parent_dir = return_one_candidate_or_a_good_error(
                gcx.clone(),
                &parent_str,
                &candidates,
                &get_unscoped_project_dirs(gcx.clone()).await,
                true,
            )
            .await?;
            canonicalize_normalized_path(PathBuf::from(parent_dir).join(&filename))
        } else {
            return Err(format!(
                "⚠️ Path '{}' is not absolute. 💡 Use full path like /project/src/file.ext",
                s.trim()
            ));
        }
    } else {
        let path = canonicalize_normalized_path(raw_path);
        check_if_its_inside_a_workspace_or_config(gcx.clone(), &path).await?;
        path
    };

    refuse_protected_path_repair(&gcx, execution_scope, &s, &path)?;
    if check_file_privacy(
        privacy_settings,
        &path,
        &FilePrivacyLevel::AllowToSendAnywhere,
    )
    .is_err()
    {
        return Err(format!(
            "⚠️ Cannot create {:?} (blocked by privacy). 💡 Choose path in allowed directory",
            path
        ));
    }
    Ok(ResolvedToolPath {
        path,
        warnings: Vec::new(),
    })
}

pub fn convert_edit_to_diffchunks(
    path: PathBuf,
    before: &String,
    after: &String,
) -> Result<Vec<DiffChunk>, String> {
    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();
    let mut old_line = 0usize;
    let mut new_line = 0usize;
    let mut start = None;
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut chunks = Vec::new();

    let flush = |start: &mut Option<(usize, usize)>,
                 removed: &mut Vec<String>,
                 added: &mut Vec<String>,
                 chunks: &mut Vec<DiffChunk>| {
        let Some((old_start, new_start)) = start.take() else {
            return;
        };
        chunks.push(DiffChunk {
            file_name: path.to_string_lossy().to_string(),
            file_action: "edit".to_string(),
            line1: old_start + 1,
            line2: old_start + removed.len() + 1,
            lines_remove: removed.concat(),
            lines_add: added.concat(),
            lines_before: old_start
                .checked_sub(1)
                .and_then(|index| before_lines.get(index))
                .map(|line| format!("{line}\n")),
            lines_after: after_lines
                .get(new_start + added.len())
                .map(|line| format!("{line}\n")),
            ..Default::default()
        });
        removed.clear();
        added.clear();
    };

    for change in diff::lines(before, after) {
        match change {
            diff::Result::Left(line) => {
                start.get_or_insert((old_line, new_line));
                removed.push(format!("{line}\n"));
                old_line += 1;
            }
            diff::Result::Right(line) => {
                start.get_or_insert((old_line, new_line));
                added.push(format!("{line}\n"));
                new_line += 1;
            }
            diff::Result::Both(_, _) => {
                flush(&mut start, &mut removed, &mut added, &mut chunks);
                old_line += 1;
                new_line += 1;
            }
        }
    }
    flush(&mut start, &mut removed, &mut added, &mut chunks);
    Ok(chunks)
}

pub async fn fast_enqueue_for_edit(
    gcx: Arc<GlobalContext>,
    docs: &[PathBuf],
) -> Result<(), String> {
    if docs.is_empty() {
        return Ok(());
    }
    let codegraph_mb = gcx.codegraph.lock().await.clone();
    if let Some(service) = codegraph_mb {
        let worktree_mappings = registered_worktree_path_mappings(gcx.cache_dir.as_path());
        let paths: Vec<_> = docs
            .iter()
            .map(|doc| resolve_codegraph_queue_path(doc, &worktree_mappings))
            .collect();
        service.enqueue_paths_with_read_paths(&paths);
    }
    Ok(())
}

/// An agent is shown an unsaved editor buffer instead of the disk bytes, so no
/// reread could make its view match the disk and the freshness check would
/// keep refusing the write as stale. Report the real cause first. Applies
/// only to tracked actors; without buffer evidence it does not refuse.
///
/// A chat with a linked editor needs this only for changes that happen on
/// disk, such as deletes and moves; see [`begin_edit`] for the others.
pub async fn refuse_unsaved_editor_buffer(
    gcx: Arc<GlobalContext>,
    actor: Option<&str>,
    path: &Path,
) -> Result<(), String> {
    if actor.is_none_or(str::is_empty) {
        return Ok(());
    }
    if gcx.editor_links.current().is_some() {
        let open = open_in_chat_editor(&gcx, path).await?;
        if open.is_some_and(|file| file.is_unsaved()) {
            return Err(unsaved_editor_changes(path));
        }
        let disk = tokio::fs::read_to_string(path).await.ok();
        let buffer = reported_buffer_text(&gcx, path).await;
        return match buffer {
            Some(buffer) if disk.is_some_and(|disk| disk != buffer) => {
                Err(unsaved_editor_changes(path))
            }
            _ => Ok(()),
        };
    }
    let Ok(disk) = tokio::fs::read_to_string(path).await else {
        return Ok(());
    };
    match get_file_text_from_memory_or_disk(gcx, &path.to_path_buf()).await {
        Ok(visible) if visible != disk => Err(unsaved_editor_changes(path)),
        _ => Ok(()),
    }
}

fn unsaved_editor_changes(path: &Path) -> String {
    format!(
        "⚠️ {:?} has unsaved editor changes that differ from disk, so it cannot be changed safely. 💡 Ask the user to save or revert the editor buffer, then cat() the file again",
        path
    )
}

/// Another editor, which reports its buffers to the engine, may hold text of its own.
pub(super) async fn refuse_second_editor(
    gcx: &GlobalContext,
    path: &Path,
    file: &OpenFile,
) -> Result<(), String> {
    match reported_buffer_text(gcx, path).await {
        Some(buffer) if !file.accounts_for(&buffer) => Err(unsaved_editor_changes(path)),
        _ => Ok(()),
    }
}

/// Locks `path` and admits a write that replaces its text. With an [`OpenFile`] the text goes
/// through the chat's editor and is based on what the user sees there, saved or not.
pub(super) async fn begin_edit(
    gcx: &Arc<GlobalContext>,
    actor: Option<&str>,
    path: &Path,
    intent: WriteIntent,
    tool: &str,
) -> Result<(WriteGuard, Option<OpenFile>), String> {
    if gcx.editor_links.current().is_none() {
        refuse_unsaved_editor_buffer(gcx.clone(), actor, path).await?;
        let guard = crate::file_activity::begin_write(actor, path, intent, tool).await?;
        return Ok((guard, None));
    }
    let target = [(path.to_path_buf(), intent)];
    let locks = crate::file_activity::lock_paths(&target).await?;
    let file = open_in_chat_editor(gcx, path).await?;
    match &file {
        Some(file) => refuse_second_editor(gcx, path, file).await?,
        None => refuse_unsaved_editor_buffer(gcx.clone(), actor, path).await?,
    }
    let shown = file
        .iter()
        .map(|file| Ok((path.to_path_buf(), file.view()?)))
        .collect::<Result<_, String>>()?;
    let mut guards =
        crate::file_activity::begin_locked_writes(actor, &target, tool, locks, &shown).await?;
    drop(shown);
    let guard = guards.pop().ok_or("missing file write guard")?;
    Ok((guard, file))
}

/// Creates the folder of a new file, but never a worktree that somebody else created and has removed.
pub(super) async fn create_parent_dir(gcx: &GlobalContext, path: &Path) -> Result<(), String> {
    let parent = path.parent().ok_or("The path has no parent folder")?;
    let worktrees = registered_worktree_path_mappings(&gcx.cache_dir);
    let mut adopted = worktrees.iter().filter(|it| it.adopted).map(|it| &it.root);
    if let Some(root) = adopted.find(|root| parent.starts_with(root) && !root.exists()) {
        return Err(format!("The worktree {} no longer exists", root.display()));
    }
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| error.to_string())
}

pub async fn write_file(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    file_text: &String,
    dry: bool,
    expected_preimage: Option<&str>,
) -> Result<(String, String), String> {
    let intent = if expected_preimage.is_some() {
        crate::file_activity::WriteIntent::Contextual
    } else {
        crate::file_activity::WriteIntent::Overwrite {
            authorized: false,
        }
    };
    write_file_with_intent(gcx, path, file_text, dry, expected_preimage, intent).await
}

pub async fn write_file_with_intent(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    file_text: &String,
    dry: bool,
    expected_preimage: Option<&str>,
    intent: crate::file_activity::WriteIntent,
) -> Result<(String, String), String> {
    use crate::tools::file_edit::undo_history::record_edit;

    let parent = path.parent().ok_or(format!(
        "Failed to Add: {:?}. Path is invalid.\nReason: path must have had a parent directory",
        path
    ))?;

    if !parent.exists() {
        if !dry {
            create_parent_dir(&gcx, path).await.map_err(|e| {
                let err = format!("Failed to Add: {:?}; Its parent dir {:?} did not exist and attempt to create it failed.\nERROR: {}", path, parent, e);
                warn!("{err}");
                err
            })?;
        }
    }

    let actor = crate::file_activity::current_actor();
    let write_guard = if dry {
        None
    } else {
        let intent = if actor.is_some() || matches!(intent, WriteIntent::Create) {
            intent
        } else {
            WriteIntent::Contextual
        };
        let (mut guard, file) =
            begin_edit(&gcx, actor.as_deref(), path, intent, "file_edit").await?;
        if let Some(mut file) = file {
            if expected_preimage.is_some_and(|expected| {
                normalize_line_endings(file.text()) != normalize_line_endings(expected)
            }) {
                return Err(format!(
                    "⚠️ {:?} was modified since last read. 💡 Use cat() to re-read the file and retry",
                    path
                ));
            }
            let before = file.text().to_string();
            file.write(&mut guard, file_text).await?;
            record_edit(path, Some(&before), Some(file.text()));
            remove_memory_document_for_path(gcx, path).await;
            return Ok((before, file.text().to_string()));
        }
        if expected_preimage.is_none() && !path.exists() {
            if let Some(mut file) = create_in_chat_editor(&gcx, path, file_text).await? {
                file.write(&mut guard, file_text).await?;
                record_edit(path, None, Some(file.text()));
                remove_memory_document_for_path(gcx, path).await;
                return Ok((String::new(), file.text().to_string()));
            }
        }
        Some(guard)
    };
    let disk_preimage = if dry {
        None
    } else {
        match tokio::fs::read_to_string(path).await {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Failed to inspect file: {:?}\nERROR: {}", path, e)),
        }
    };
    let before_text = if path.exists() {
        get_file_text_from_memory_or_disk(gcx.clone(), path).await?
    } else {
        "".to_string()
    };

    if !dry {
        let disk_text = disk_preimage.as_deref().unwrap_or("");
        if before_text != disk_text
            || expected_preimage.is_some_and(|expected| {
                normalize_line_endings(disk_text) != normalize_line_endings(expected)
            })
        {
            return Err(format!(
                "⚠️ {:?} was modified since last read or its buffer differs from disk. 💡 Use cat() to re-read the file and retry",
                path
            ));
        }
    }

    if let Some(expected) = expected_preimage {
        if normalize_line_endings(&before_text) != normalize_line_endings(expected) {
            return Err(format!(
                "⚠️ {:?} was modified since last read. 💡 Use cat() to re-read the file and retry",
                path
            ));
        }
    }

    if let Some(write_guard) = write_guard {
        let mode = if disk_preimage.is_some() {
            crate::file_activity::ReplaceMode::Replace
        } else {
            crate::file_activity::ReplaceMode::CreateNew
        };
        crate::file_activity::write_file_durably(path, file_text.as_bytes(), mode)
            .await
            .map_err(|e| {
                let err = format!("Failed to write file: {:?}\nERROR: {}", path, e);
                warn!("{err}");
                err
            })?;
        record_edit(path, disk_preimage.as_deref(), Some(file_text));
        remove_memory_document_for_path(gcx.clone(), path).await;
        write_guard.commit(
            if disk_preimage.is_some() {
                crate::file_activity::WriteKind::Modified
            } else {
                crate::file_activity::WriteKind::Created
            },
            Some(file_text),
        );
    }

    Ok((before_text, file_text.to_string()))
}

pub async fn str_replace(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    old_str: &String,
    new_str: &String,
    replace_multiple: bool,
    dry: bool,
) -> Result<(String, String), String> {
    if old_str.is_empty() {
        return Err("⚠️ old_str cannot be empty. 💡 Provide the exact text to replace".to_string());
    }
    let file_content = get_file_text_for_edit(gcx.clone(), path).await?;
    let has_crlf = file_content.contains("\r\n");

    let normalized_content = normalize_line_endings(&file_content);
    let normalized_old_str = strip_line_number_prefixes(&normalize_line_endings(old_str));
    if normalized_old_str.is_empty() {
        return Err("⚠️ old_str is empty after stripping line-number prefixes. 💡 Provide actual source content, not just line numbers".to_string());
    }

    let occurrences = normalized_content.matches(&normalized_old_str).count();
    if occurrences == 0 {
        let trimmed_old = normalized_old_str.trim();
        let trimmed_match = normalized_content.contains(trimmed_old) && !trimmed_old.is_empty();
        let hint = if trimmed_match {
            "Whitespace mismatch detected. 💡 Check leading/trailing spaces, or use update_textdoc_anchored()"
        } else {
            "💡 Use cat() to verify content, or try update_textdoc_anchored() with shorter anchors"
        };
        return Err(format!("⚠️ old_str not found in {:?}. {}", path, hint));
    }
    if !replace_multiple && occurrences > 1 {
        let lines = find_match_lines(&normalized_content, &normalized_old_str);
        return Err(format!(
            "⚠️ {} occurrences at lines {:?}. 💡 Add surrounding context to make unique, or set multiple:true",
            occurrences, lines
        ));
    }

    let normalized_new_str = normalize_line_endings(new_str);
    let new_content = if replace_multiple {
        normalized_content.replace(&normalized_old_str, &normalized_new_str)
    } else {
        normalized_content.replacen(&normalized_old_str, &normalized_new_str, 1)
    };
    let new_file_content = restore_line_endings(&new_content, has_crlf);
    let (_, written) = write_file(
        gcx.clone(),
        path,
        &new_file_content,
        dry,
        Some(&file_content),
    )
    .await?;
    Ok((file_content, written))
}

pub async fn str_replace_anchored(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    mode: AnchorMode,
    anchor1: &str,
    anchor2: Option<&str>,
    content: &str,
    multiple: bool,
    dry: bool,
) -> Result<(String, String), String> {
    if anchor1.is_empty() {
        return Err(
            "⚠️ Anchor cannot be empty. 💡 Provide unique text to locate edit position".to_string(),
        );
    }
    let file_content = get_file_text_for_edit(gcx.clone(), path).await?;
    let has_crlf = file_content.contains("\r\n");

    let normalized = normalize_line_endings(&file_content);
    let anchor1_n = normalize_line_endings(anchor1);
    let content_n = normalize_line_endings(content);

    let result = match mode {
        AnchorMode::ReplaceBetween => {
            let anchor2_str = anchor2.ok_or("⚠️ anchor_after required for replace_between mode")?;
            if anchor2_str.is_empty() {
                return Err("⚠️ anchor_after cannot be empty".to_string());
            }
            let anchor2_n = normalize_line_endings(anchor2_str);
            replace_between_anchors(&normalized, &anchor1_n, &anchor2_n, &content_n, multiple)?
        }
        AnchorMode::InsertAfter => {
            insert_at_anchor(&normalized, &anchor1_n, &content_n, multiple, true)?
        }
        AnchorMode::InsertBefore => {
            insert_at_anchor(&normalized, &anchor1_n, &content_n, multiple, false)?
        }
    };

    let new_file_content = restore_line_endings(&result, has_crlf);
    let (_, written) = write_file(
        gcx.clone(),
        path,
        &new_file_content,
        dry,
        Some(&file_content),
    )
    .await?;
    Ok((file_content, written))
}

pub async fn str_replace_lines(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    new_content: &String,
    ranges_str: &str,
    dry: bool,
) -> Result<(String, String), String> {
    let file_content = get_file_text_for_edit(gcx.clone(), path).await?;
    let has_crlf = file_content.contains("\r\n");

    let normalized_content = normalize_line_endings(&file_content);
    let mut lines: Vec<String> = normalized_content.lines().map(|s| s.to_string()).collect();
    let total_lines = lines.len();

    let ranges = parse_line_ranges(ranges_str, total_lines)?;
    let normalized_new_content = normalize_line_endings(new_content);

    if ranges.len() == 1 {
        let range = &ranges[0];
        if range.end > total_lines && !(total_lines == 0 && range.start == 1) {
            return Err(format!(
                "⚠️ Range end {} exceeds file length ({} lines). 💡 Use cat() to check file, or ':' for end",
                range.end, total_lines
            ));
        }
        let start_idx = range.start - 1;
        let end_idx = range.end.min(total_lines);
        let new_lines: Vec<String> = normalized_new_content
            .lines()
            .map(|s| s.to_string())
            .collect();
        lines.splice(start_idx..end_idx, new_lines);
    } else {
        let content_parts: Vec<&str> = normalized_new_content
            .split("---RANGE_SEPARATOR---")
            .collect();

        if content_parts.len() != ranges.len() {
            return Err(format!(
                "⚠️ {} content parts but {} ranges. 💡 Separate content with '---RANGE_SEPARATOR---'",
                content_parts.len(), ranges.len()
            ));
        }

        let mut indexed: Vec<(usize, LineRange)> = ranges.into_iter().enumerate().collect();
        indexed.sort_by(|a, b| b.1.start.cmp(&a.1.start));

        for (orig_idx, range) in indexed {
            if range.end > lines.len() {
                return Err(format!(
                    "⚠️ Range {}:{} exceeds current length ({} lines). 💡 Check ranges",
                    range.start,
                    range.end,
                    lines.len()
                ));
            }
            let start_idx = range.start - 1;
            let end_idx = range.end;
            let new_lines: Vec<String> = content_parts[orig_idx]
                .lines()
                .map(|s| s.to_string())
                .collect();
            lines.splice(start_idx..end_idx, new_lines);
        }
    }

    let new_content_joined = lines.join("\n");
    let new_file_content = if normalized_content.ends_with('\n') {
        restore_line_endings(&format!("{}\n", new_content_joined), has_crlf)
    } else {
        restore_line_endings(&new_content_joined, has_crlf)
    };

    let (_, written) = write_file(
        gcx.clone(),
        path,
        &new_file_content,
        dry,
        Some(&file_content),
    )
    .await?;
    Ok((file_content, written))
}

pub async fn str_replace_regex(
    gcx: Arc<GlobalContext>,
    path: &PathBuf,
    pattern: &Regex,
    replacement: &String,
    multiple: bool,
    expected_matches: Option<usize>,
    literal_replacement: bool,
    dry: bool,
) -> Result<(String, String), String> {
    let file_content = get_file_text_for_edit(gcx.clone(), path).await?;
    let has_crlf = file_content.contains("\r\n");

    let normalized_content = normalize_line_endings(&file_content);
    let normalized_replacement = normalize_line_endings(replacement);
    let matches: Vec<Match> = pattern.find_iter(&normalized_content).collect();
    let occurrences = matches.len();

    if occurrences == 0 {
        return Err(format!(
            "⚠️ Pattern not found in {:?}. 💡 Use cat() to check content, try update_textdoc_anchored()",
            path
        ));
    }
    if let Some(expected) = expected_matches {
        if occurrences != expected {
            return Err(format!(
                "⚠️ Expected {} matches, found {}. 💡 Adjust pattern or expected_matches",
                expected, occurrences
            ));
        }
    }
    if !multiple && occurrences > 1 {
        let lines: Vec<usize> = matches
            .iter()
            .map(|m| normalized_content[..m.start()].lines().count() + 1)
            .collect();
        return Err(format!(
            "⚠️ {} matches at lines {:?}. 💡 Make pattern more specific, or set multiple:true",
            occurrences, lines
        ));
    }

    let new_content = if literal_replacement {
        let rep = regex::NoExpand(normalized_replacement.as_str());
        if multiple {
            pattern.replace_all(&normalized_content, rep).to_string()
        } else {
            pattern.replace(&normalized_content, rep).to_string()
        }
    } else if multiple {
        pattern
            .replace_all(&normalized_content, normalized_replacement.as_str())
            .to_string()
    } else {
        pattern
            .replace(&normalized_content, normalized_replacement.as_str())
            .to_string()
    };
    let new_file_content = restore_line_endings(&new_content, has_crlf);
    let (_, written) = write_file(
        gcx.clone(),
        path,
        &new_file_content,
        dry,
        Some(&file_content),
    )
    .await?;
    Ok((file_content, written))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_insertions_keep_original_coordinates_and_adjacent_context() {
        let before = "head\nfirst\nmiddle\nsecond\ntail\n".to_string();
        let after = "head\nadded-a\nadded-b\nfirst\nmiddle\nadded-c\nsecond\ntail\n".to_string();
        let chunks = convert_edit_to_diffchunks("file".into(), &before, &after).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1].line1, 4);
        assert_eq!(chunks[1].line2, 4);
        assert_eq!(chunks[1].lines_before.as_deref(), Some("middle\n"));
        assert_eq!(chunks[1].lines_after.as_deref(), Some("second\n"));
        assert_eq!(chunks[1].lines_add, "added-c\n");
    }

    #[test]
    fn subprocess_stale_edit() {
        let Ok(root) = std::env::var("REFACT_TEST_FILE_RACE_ROOT") else {
            return;
        };
        let id = std::env::var("REFACT_TEST_FILE_RACE_ID").unwrap();
        let root = PathBuf::from(root);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            let path = root.join("contended.txt");
            std::fs::write(root.join(format!("ready-{id}")), "ready").unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !root.join("go").exists() {
                assert!(std::time::Instant::now() < deadline);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let result = write_file(gcx, &path, &format!("edit-{id}"), false, Some("before")).await;
            std::fs::write(
                root.join(format!("result-{id}")),
                match result {
                    Ok(_) => "won".to_string(),
                    Err(error) => format!("refused: {error}"),
                },
            )
            .unwrap();
        });
    }

    #[test]
    fn cooperating_processes_cannot_both_apply_one_stale_edit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("contended.txt");
        std::fs::write(&path, "before").unwrap();
        let locks = root.path().join("locks");
        let spawn = |id: &str| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::file_edit::auxiliary::tests::subprocess_stale_edit",
                    "--nocapture",
                ])
                .env("REFACT_TEST_FILE_RACE_ROOT", root.path())
                .env("REFACT_TEST_FILE_RACE_ID", id)
                .env("REFACT_FILE_ACTIVITY_LOCK_DIR", &locks)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        let mut a = spawn("a");
        let mut b = spawn("b");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !root.path().join("ready-a").exists() || !root.path().join("ready-b").exists() {
            if std::time::Instant::now() >= deadline {
                let _ = a.kill();
                let _ = b.kill();
                let _ = a.wait();
                let _ = b.wait();
                panic!("file edit subprocesses did not reach barrier");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::write(root.path().join("go"), "go").unwrap();
        assert!(a.wait().unwrap().success());
        assert!(b.wait().unwrap().success());
        let a = std::fs::read_to_string(root.path().join("result-a")).unwrap();
        let b = std::fs::read_to_string(root.path().join("result-b")).unwrap();
        let (winner, refusal) = match (a.as_str(), b.as_str()) {
            ("won", refusal) => ("a", refusal.to_string()),
            (refusal, "won") => ("b", refusal.to_string()),
            _ => panic!("expected exactly one winner: {a} / {b}"),
        };
        assert!(refusal.contains("modified since last read"), "{refusal}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("edit-{winner}")
        );
        assert!(std::fs::read_dir(&locks).unwrap().next().is_some());
    }

    #[tokio::test]
    async fn write_file_serializes_cooperative_writers() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("contended.txt");
        std::fs::write(&path, "before").unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let writer = |after: String| {
            let gcx = gcx.clone();
            let path = path.clone();
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                write_file(gcx, &path, &after, false, Some("before")).await
            }
        };
        let (first, second) = tokio::join!(writer("first".into()), writer("second".into()));
        assert_ne!(first.is_ok(), second.is_ok());
        let (success, failure) = if first.is_ok() {
            (first.unwrap(), second.unwrap_err())
        } else {
            (second.unwrap(), first.unwrap_err())
        };
        assert!(failure.contains("modified since last read"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), success.1);
        let observations = crate::file_activity::observations(Some(&path.to_string_lossy()));
        assert_eq!(observations.writes.len(), 1);
        assert_eq!(
            observations.writes[0].kind,
            crate::file_activity::WriteKind::Modified
        );
    }

    #[tokio::test]
    async fn write_file_rechecks_preimage_after_waiting_for_guard() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("locked.txt");
        std::fs::write(&path, "before").unwrap();
        let guard = crate::file_activity::begin_write(
            None,
            &path,
            crate::file_activity::WriteIntent::Contextual,
            "test_writer",
        )
        .await
        .unwrap();
        let after = "after".to_string();
        let pending = write_file(gcx, &path, &after, false, Some("before"));
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        std::fs::write(&path, "other").unwrap();
        guard.commit(crate::file_activity::WriteKind::Modified, Some("other"));
        assert!(pending
            .await
            .unwrap_err()
            .contains("modified since last read"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "other");
        let observations = crate::file_activity::observations(Some(&path.to_string_lossy()));
        assert_eq!(observations.writes.len(), 1);
        assert_eq!(observations.writes[0].tool, "test_writer");
    }

    #[tokio::test]
    async fn write_file_rejects_buffer_disk_divergence() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("buffer.txt");
        std::fs::write(&path, "disk").unwrap();
        let key = crate::files_correction::canonical_path(path.to_string_lossy());
        gcx.documents_state.memory_document_map.lock().await.insert(
            key.clone(),
            Arc::new(tokio::sync::RwLock::new(
                crate::files_in_workspace::Document {
                    doc_path: key,
                    doc_text: Some(ropey::Rope::from_str("buffer")),
                },
            )),
        );
        let error = write_file(gcx, &path, &"after".into(), false, Some("buffer"))
            .await
            .unwrap_err();
        assert!(error.contains("buffer differs from disk"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk");
        assert!(
            crate::file_activity::observations(Some(&path.to_string_lossy()))
                .writes
                .is_empty()
        );
    }

    #[tokio::test]
    async fn agent_write_over_an_unsaved_buffer_reports_the_buffer_not_a_stale_read() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("buffer.txt");
        std::fs::write(&path, "disk").unwrap();
        let key = crate::files_correction::canonical_path(path.to_string_lossy());
        gcx.documents_state.memory_document_map.lock().await.insert(
            key.clone(),
            Arc::new(tokio::sync::RwLock::new(
                crate::files_in_workspace::Document {
                    doc_path: key,
                    doc_text: Some(ropey::Rope::from_str("buffer")),
                },
            )),
        );
        let actor = format!("buffer-{}", uuid::Uuid::new_v4());
        // What the agent was shown is the buffer, which no reread can change.
        crate::file_activity::record_read(Some(&actor), &path, "buffer", 1, 1, 1, None);
        let error = crate::file_activity::TOOL_ACTOR
            .scope(
                actor,
                write_file(gcx, &path, &"after".into(), false, Some("buffer")),
            )
            .await
            .unwrap_err();
        assert!(error.contains("unsaved editor changes"), "{error}");
        assert!(!error.contains("changed since this chat"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "disk");
    }

    #[tokio::test]
    async fn write_file_failed_operation_is_not_recorded() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("directory");
        std::fs::create_dir(&path).unwrap();
        assert!(write_file(gcx, &path, &"after".into(), false, None)
            .await
            .is_err());
        assert!(path.is_dir());
        assert!(
            crate::file_activity::observations(Some(&path.to_string_lossy()))
                .writes
                .is_empty()
        );
    }

    #[tokio::test]
    async fn write_file_dry_does_not_create_or_record() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing").join("new.txt");
        let result = write_file(gcx.clone(), &path, &"after".into(), true, None)
            .await
            .unwrap();
        assert_eq!(result, (String::new(), "after".into()));
        assert!(!path.parent().unwrap().exists());
        assert!(
            crate::file_activity::observations(Some(&path.to_string_lossy()))
                .writes
                .is_empty()
        );
        write_file(gcx, &path, &"after".into(), false, None)
            .await
            .unwrap();
        let observations = crate::file_activity::observations(Some(&path.to_string_lossy()));
        assert_eq!(observations.writes.len(), 1);
        assert_eq!(
            observations.writes[0].kind,
            crate::file_activity::WriteKind::Created
        );
    }

    mod worktree_scope_tools {
        use crate::at_commands::at_commands::AtCommandsContext;
        use crate::call_validation::{ChatContent, ContextEnum};
        use crate::chat::types::TaskMeta;
        use crate::global_context::GlobalContext;
        use crate::privacy::{FilePrivacySettings, PrivacySettings};
        use crate::tasks::types::{BoardCard, ScopeGuardMode, TaskBoard};
        use crate::tools::file_edit::auxiliary::check_scope_guard;
        use crate::tools::file_edit::tool_apply_patch::tool_apply_patch_exec;
        use crate::tools::file_edit::tool_create_textdoc::tool_create_text_doc_exec;
        use crate::tools::file_edit::tool_undo_textdoc::{tool_undo_text_doc_exec, ToolUndoTextDoc};
        use crate::tools::file_edit::tool_update_textdoc::tool_update_text_doc_exec;
        use crate::tools::file_edit::tool_update_textdoc_anchored::tool_update_text_doc_anchored_exec;
        use crate::tools::file_edit::tool_update_textdoc_by_lines::tool_update_text_doc_by_lines_exec;
        use crate::tools::file_edit::tool_update_textdoc_regex::tool_update_text_doc_regex_exec;
        use crate::tools::tool_mv::ToolMv;
        use crate::tools::tool_rm::ToolRm;
        use crate::tools::tools_description::Tool;

        use crate::worktrees::scope::ExecutionScope;
        use crate::worktrees::types::WorktreeMeta;
        use serde_json::{json, Value};
        use std::collections::HashMap;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use tokio::sync::Mutex as AMutex;

        struct Fixture {
            _temp: tempfile::TempDir,
            root: PathBuf,
            source: PathBuf,
            outside: PathBuf,
            scope: ExecutionScope,
            worktree: WorktreeMeta,
            gcx: Arc<GlobalContext>,
        }

        fn now_plus_hour() -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 3600
        }

        async fn set_privacy(gcx: Arc<GlobalContext>, blocked: Vec<String>) {
            gcx.privacy_policy_load.write().unwrap().policy =
                Arc::new(crate::privacy::PrivacyPolicy {
                    blocked: blocked.clone(),
                    ..Default::default()
                });
            crate::privacy::publish_test_filename_inputs(&gcx);
            *gcx.privacy_settings.write().unwrap() = Arc::new(PrivacySettings {
                privacy_rules: FilePrivacySettings {
                    only_send_to_servers_I_control: Vec::new(),
                    blocked,
                },
                loaded_ts: now_plus_hour(),
            });
        }

        async fn fixture() -> Fixture {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("worktree");
            let source = temp.path().join("source");
            let outside = temp.path().join("outside");
            fs::create_dir_all(root.join("src")).unwrap();
            fs::create_dir_all(source.join("src")).unwrap();
            fs::create_dir_all(&outside).unwrap();
            let root = dunce::simplified(&fs::canonicalize(root).unwrap()).to_path_buf();
            let source = dunce::simplified(&fs::canonicalize(source).unwrap()).to_path_buf();
            let outside = dunce::simplified(&fs::canonicalize(outside).unwrap()).to_path_buf();
            let worktree = WorktreeMeta {
                id: "wt-tools".to_string(),
                kind: "task_agent".to_string(),
                root: root.clone(),
                source_workspace_root: source.clone(),
                repo_root: source.clone(),
                branch: Some("feature".to_string()),
                base_branch: Some("main".to_string()),
                base_commit: Some("base".to_string()),
                task_id: Some("task".to_string()),
                card_id: Some("card".to_string()),
                agent_id: Some("agent".to_string()),
                enforce: true,
            };
            let scope = ExecutionScope::from_worktree(&worktree);
            let gcx = crate::global_context::tests::make_test_gcx().await;
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![source.clone()];
            set_privacy(gcx.clone(), Vec::new()).await;
            Fixture {
                _temp: temp,
                root,
                source,
                outside,
                scope,
                worktree,
                gcx,
            }
        }

        fn path_value(path: &Path) -> Value {
            json!(path.to_string_lossy().to_string())
        }

        fn args(entries: Vec<(&str, Value)>) -> HashMap<String, Value> {
            entries
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect()
        }

        async fn ccx(f: &Fixture) -> Arc<AMutex<AtCommandsContext>> {
            Arc::new(AMutex::new(
                AtCommandsContext::new_from_app(
                    crate::app_state::AppState::from_gcx(f.gcx.clone()).await,
                    4096,
                    20,
                    false,
                    Vec::new(),
                    "chat".to_string(),
                    None,
                    "model".to_string(),
                    None,
                    Some(f.worktree.clone()),
                )
                .await,
            ))
        }

        fn tool_text(messages: &[ContextEnum]) -> String {
            messages
                .iter()
                .filter_map(|message| match message {
                    ContextEnum::ChatMessage(message) => match &message.content {
                        ChatContent::SimpleText(text) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        }

        fn scope_guard_card(mode: ScopeGuardMode) -> BoardCard {
            BoardCard {
                id: "card".to_string(),
                title: "Card".to_string(),
                column: "doing".to_string(),
                priority: "P1".to_string(),
                depends_on: vec![],
                instructions: String::new(),
                assignee: None,
                agent_chat_id: Some("chat".to_string()),
                status_updates: vec![],
                comments: vec![],
                final_report: None,
                final_report_structured: None,
                verifier_report: None,
                created_at: "2026-05-22T00:00:00Z".to_string(),
                started_at: None,
                last_heartbeat_at: None,
                paused_at: None,
                paused_by: None,
                completed_at: None,
                agent_branch: None,
                agent_worktree: None,
                agent_worktree_name: None,
                base_branch: None,
                base_commit: None,
                ab_variants: None,
                team_members: vec![],
                target_files: vec!["src/allowed.rs".to_string()],
                scope_guard_mode: mode,
                attention: None,
                deliverable: None,
                verification: Vec::new(),
            }
        }

        async fn scope_guard_ccx(
            f: &Fixture,
            mode: ScopeGuardMode,
            target_files: Vec<String>,
            role: &str,
        ) -> Arc<AMutex<AtCommandsContext>> {
            let mut card = scope_guard_card(mode);
            card.target_files = target_files;
            let board = TaskBoard {
                cards: vec![card],
                ..TaskBoard::default()
            };
            let task_dir = f.source.join(".refact").join("tasks").join("task");
            tokio::fs::create_dir_all(&task_dir).await.unwrap();
            tokio::fs::write(
                task_dir.join("board.yaml"),
                serde_yaml::to_string(&board).unwrap(),
            )
            .await
            .unwrap();
            Arc::new(AMutex::new(
                AtCommandsContext::new_from_app(
                    crate::app_state::AppState::from_gcx(f.gcx.clone()).await,
                    4096,
                    20,
                    false,
                    Vec::new(),
                    "chat".to_string(),
                    None,
                    "model".to_string(),
                    Some(TaskMeta {
                        task_id: "task".to_string(),
                        role: role.to_string(),
                        agent_id: Some("agent".to_string()),
                        card_id: Some("card".to_string()),
                        planner_chat_id: None,
                    }),
                    Some(f.worktree.clone()),
                )
                .await,
            ))
        }

        #[tokio::test]
        async fn worktree_scope_tools_edit_helpers_modify_scoped_files() {
            let f = fixture().await;

            fs::write(f.root.join("src/update.txt"), "old\n").unwrap();
            fs::write(f.source.join("src/update.txt"), "source\n").unwrap();
            fs::write(f.outside.join("update.txt"), "sibling\n").unwrap();
            let update_args = args(vec![
                ("path", json!("src/update.txt")),
                ("old_str", json!("old")),
                ("replacement", json!("new")),
            ]);
            tool_update_text_doc_exec(f.gcx.clone(), &update_args, false, Some(&f.scope), None)
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(f.root.join("src/update.txt")).unwrap(),
                "new\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/update.txt")).unwrap(),
                "source\n"
            );
            assert_eq!(
                fs::read_to_string(f.outside.join("update.txt")).unwrap(),
                "sibling\n"
            );
            let update_source_args = args(vec![
                ("path", path_value(&f.source.join("src/update.txt"))),
                ("old_str", json!("new")),
                ("replacement", json!("mapped")),
            ]);

            let (_, _, _, summary) = tool_update_text_doc_exec(
                f.gcx.clone(),
                &update_source_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/update.txt")).unwrap(),
                "mapped\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/update.txt")).unwrap(),
                "source\n"
            );

            let create_args = args(vec![
                ("path", json!("src/create_relative.txt")),
                ("content", json!("created")),
            ]);

            tool_create_text_doc_exec(f.gcx.clone(), &create_args, false, Some(&f.scope), None)
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(f.root.join("src/create_relative.txt")).unwrap(),
                "created\n"
            );
            let nested_create_args = args(vec![
                ("path", json!("new_dir/deep/file.rs")),
                ("content", json!("nested")),
            ]);

            tool_create_text_doc_exec(
                f.gcx.clone(),
                &nested_create_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                fs::read_to_string(f.root.join("new_dir/deep/file.rs")).unwrap(),
                "nested\n"
            );
            let escaped_create_args = args(vec![
                ("path", json!("../escaped/file.rs")),
                ("content", json!("escaped")),
            ]);

            assert!(tool_create_text_doc_exec(
                f.gcx.clone(),
                &escaped_create_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .is_err());
            let create_source_args = args(vec![
                ("path", path_value(&f.source.join("src/create_source.txt"))),
                ("content", json!("created source")),
            ]);

            let (_, _, _, summary) = tool_create_text_doc_exec(
                f.gcx.clone(),
                &create_source_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/create_source.txt")).unwrap(),
                "created source\n"
            );
            assert!(!f.source.join("src/create_source.txt").exists());

            fs::write(f.root.join("src/anchored.txt"), "A\nanchor\nB\n").unwrap();
            fs::write(f.source.join("src/anchored.txt"), "source\n").unwrap();
            let anchored_args = args(vec![
                ("path", json!("src/anchored.txt")),
                ("mode", json!("insert_after")),
                ("anchor", json!("anchor")),
                ("content", json!("\nrelative")),
            ]);

            tool_update_text_doc_anchored_exec(
                f.gcx.clone(),
                &anchored_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            let anchored_source_args = args(vec![
                ("path", path_value(&f.source.join("src/anchored.txt"))),
                ("mode", json!("insert_before")),
                ("anchor", json!("anchor")),
                ("content", json!("source\n")),
            ]);

            let (_, _, _, summary) = tool_update_text_doc_anchored_exec(
                f.gcx.clone(),
                &anchored_source_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert!(fs::read_to_string(f.root.join("src/anchored.txt"))
                .unwrap()
                .contains("source\nanchor\nrelative"));
            assert_eq!(
                fs::read_to_string(f.source.join("src/anchored.txt")).unwrap(),
                "source\n"
            );

            fs::write(f.root.join("src/regex.txt"), "alpha\n").unwrap();
            fs::write(f.source.join("src/regex.txt"), "source\n").unwrap();
            let regex_args = args(vec![
                ("path", json!("src/regex.txt")),
                ("pattern", json!("alpha")),
                ("replacement", json!("beta")),
            ]);

            tool_update_text_doc_regex_exec(
                f.gcx.clone(),
                &regex_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            let regex_source_args = args(vec![
                ("path", path_value(&f.source.join("src/regex.txt"))),
                ("pattern", json!("beta")),
                ("replacement", json!("gamma")),
            ]);

            let (_, _, _, summary) = tool_update_text_doc_regex_exec(
                f.gcx.clone(),
                &regex_source_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/regex.txt")).unwrap(),
                "gamma\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/regex.txt")).unwrap(),
                "source\n"
            );

            fs::write(f.root.join("src/lines.txt"), "one\ntwo\n").unwrap();
            fs::write(f.source.join("src/lines.txt"), "source\n").unwrap();
            let lines_args = args(vec![
                ("path", json!("src/lines.txt")),
                ("content", json!("TWO")),
                ("ranges", json!("2")),
            ]);

            tool_update_text_doc_by_lines_exec(
                f.gcx.clone(),
                &lines_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            let lines_source_args = args(vec![
                ("path", path_value(&f.source.join("src/lines.txt"))),
                ("content", json!("ONE")),
                ("ranges", json!("1")),
            ]);

            let (_, _, _, summary) = tool_update_text_doc_by_lines_exec(
                f.gcx.clone(),
                &lines_source_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/lines.txt")).unwrap(),
                "ONE\nTWO\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/lines.txt")).unwrap(),
                "source\n"
            );

            fs::write(f.root.join("src/undo.txt"), "base\n").unwrap();
            fs::write(f.source.join("src/undo.txt"), "source\n").unwrap();
            let undo_update_args = args(vec![
                ("path", json!("src/undo.txt")),
                ("old_str", json!("base")),
                ("replacement", json!("changed")),
            ]);

            tool_update_text_doc_exec(
                f.gcx.clone(),
                &undo_update_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            let undo_args = args(vec![("path", path_value(&f.source.join("src/undo.txt")))]);
            let (_, _, _, summary) =
                tool_undo_text_doc_exec(f.gcx.clone(), &undo_args, Some(&f.scope))
                    .await
                    .unwrap();
            assert!(summary.contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/undo.txt")).unwrap(),
                "base\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/undo.txt")).unwrap(),
                "source\n"
            );
        }

        /// Another actor's managed write: it reads the current bytes first, so
        /// its own view is fresh, then records the change the way an edit tool
        /// does. Creates the file when it is absent.
        async fn peer_writes(peer: &str, path: &Path, content: &str) {
            let existed = path.exists();
            if existed {
                let current = fs::read_to_string(path).unwrap();
                let lines = current.lines().count();
                crate::file_activity::record_read(
                    Some(peer),
                    path,
                    &current,
                    1,
                    lines,
                    lines,
                    None,
                );
            }
            let guard = crate::file_activity::begin_write(
                Some(peer),
                path,
                if existed {
                    crate::file_activity::WriteIntent::Contextual
                } else {
                    crate::file_activity::WriteIntent::Create
                },
                "peer_edit",
            )
            .await
            .unwrap();
            fs::write(path, content).unwrap();
            guard.commit(
                if existed {
                    crate::file_activity::WriteKind::Modified
                } else {
                    crate::file_activity::WriteKind::Created
                },
                Some(content),
            );
        }

        async fn run_mutation_family(f: &Fixture, actor: &str, kind: usize) -> Result<(), String> {
            if kind >= 7 {
                let context = ccx(f).await;
                context.lock().await.chat_id = actor.to_string();
                let result = if kind == 7 {
                    let mut remove = ToolRm {
                        config_path: String::new(),
                    };
                    remove
                        .tool_execute(
                            context,
                            &"rm".into(),
                            &args(vec![("path", json!("src/stale.txt"))]),
                        )
                        .await
                } else {
                    let mut mover = ToolMv {
                        config_path: String::new(),
                    };
                    mover
                        .tool_execute(
                            context,
                            &"mv".into(),
                            &args(vec![
                                ("source", json!("src/stale.txt")),
                                ("destination", json!("src/destination.txt")),
                            ]),
                        )
                        .await
                };
                return result.map(|_| ());
            }
            let path = ("path", json!("src/stale.txt"));
            let request = match kind {
                0 => args(vec![path, ("content", json!("replacement"))]),
                1 => args(vec![
                    path,
                    ("old_str", json!("body")),
                    ("replacement", json!("replacement")),
                ]),
                2 => args(vec![
                    path,
                    ("pattern", json!("body")),
                    ("replacement", json!("replacement")),
                ]),
                3 => args(vec![
                    path,
                    ("mode", json!("insert_after")),
                    ("anchor", json!("anchor")),
                    ("content", json!("replacement")),
                ]),
                4 => args(vec![
                    path,
                    ("ranges", json!("3")),
                    ("content", json!("replacement")),
                ]),
                5 => args(vec![(
                    "patch",
                    json!("*** Begin Patch\n*** Update File: src/stale.txt\n@@\n-body\n+replacement\n*** End Patch"),
                )]),
                _ => args(vec![(
                    "patch",
                    json!("*** Begin Patch\n*** Delete File: src/stale.txt\n*** End Patch"),
                )]),
            };
            crate::file_activity::TOOL_ACTOR
                .scope(actor.to_string(), async {
                    match kind {
                        0 => tool_create_text_doc_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                        1 => tool_update_text_doc_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                        2 => tool_update_text_doc_regex_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                        3 => tool_update_text_doc_anchored_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                        4 => tool_update_text_doc_by_lines_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                        _ => tool_apply_patch_exec(
                            f.gcx.clone(),
                            &request,
                            false,
                            Some(&f.scope),
                            None,
                        )
                        .await
                        .map(|_| ()),
                    }
                })
                .await
        }

        async fn update_as(
            f: &Fixture,
            actor: &str,
            path: &str,
            old: &str,
            new: &str,
        ) -> Result<(), String> {
            let request = args(vec![
                ("path", json!(path)),
                ("old_str", json!(old)),
                ("replacement", json!(new)),
            ]);
            crate::file_activity::TOOL_ACTOR
                .scope(
                    actor.to_string(),
                    tool_update_text_doc_exec(f.gcx.clone(), &request, false, Some(&f.scope), None),
                )
                .await
                .map(|_| ())
        }

        /// The shared-workspace contract: once a file an agent has seen is
        /// changed by someone else, every managed mutation family refuses that
        /// agent's write — naming the other writer and leaving the newer bytes
        /// in place — until the agent reads the file again.
        #[tokio::test]
        async fn every_mutation_family_refuses_a_stale_view_until_the_actor_rereads() {
            let f = fixture().await;
            let path = f.root.join("src/stale.txt");
            let actor = format!("mutation-{}", uuid::Uuid::new_v4());
            let peer = format!("peer-{}", uuid::Uuid::new_v4());
            let old = "head\nanchor\nbody\nend\n";
            let new = "head\nanchor\nbody\nexternal\n";
            fs::write(&path, old).unwrap();
            crate::file_activity::record_read(Some(&actor), &path, old, 1, 4, 4, None);
            let names = [
                "create_textdoc",
                "update_textdoc",
                "update_textdoc_regex",
                "update_textdoc_anchored",
                "update_textdoc_by_lines",
                "apply_patch update",
                "apply_patch delete",
                "rm",
                "mv",
            ];
            for (kind, name) in names.iter().enumerate() {
                peer_writes(&peer, &path, new).await;
                let refused = run_mutation_family(&f, &actor, kind)
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{name} overwrote a change it never saw"));
                assert!(
                    refused.contains("changed since this chat last"),
                    "{name}: {refused}"
                );
                assert!(
                    refused.contains(&format!("written by {peer} using peer_edit")),
                    "{name} must name the other writer: {refused}"
                );
                assert!(
                    refused.contains("cat()"),
                    "{name} must ask for a reread: {refused}"
                );
                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    new,
                    "{name} touched the file"
                );
                assert!(!f.root.join("src/destination.txt").exists());

                crate::file_activity::record_read(Some(&actor), &path, new, 1, 4, 4, None);
                run_mutation_family(&f, &actor, kind)
                    .await
                    .unwrap_or_else(|error| panic!("{name} after a reread: {error}"));
                let expected = match kind {
                    0 => Some("replacement\n"),
                    3 => Some("head\nanchorreplacement\nbody\nexternal\n"),
                    1 | 2 | 4 | 5 => Some("head\nanchor\nreplacement\nexternal\n"),
                    _ => None,
                };
                assert_eq!(
                    fs::read_to_string(&path).ok().as_deref(),
                    expected,
                    "{name}"
                );
            }
            assert_eq!(
                fs::read_to_string(f.root.join("src/destination.txt")).unwrap(),
                new
            );
        }

        /// The actor's own edits keep it fresh, but undo cannot revert over a
        /// collaborator's later change, and an agent that never saw a file or a
        /// non-agent writer is not blocked.
        #[tokio::test]
        async fn self_edits_stay_fresh_and_undo_cannot_clobber_a_later_peer_change() {
            let f = fixture().await;
            let path = f.root.join("src/own.txt");
            let actor = format!("own-{}", uuid::Uuid::new_v4());
            let peer = format!("peer-{}", uuid::Uuid::new_v4());
            fs::write(&path, "one\ntwo\n").unwrap();
            crate::file_activity::record_read(Some(&actor), &path, "one\ntwo\n", 1, 2, 2, None);
            update_as(&f, &actor, "src/own.txt", "one", "uno")
                .await
                .unwrap();
            update_as(&f, &actor, "src/own.txt", "two", "dos")
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "uno\ndos\n");

            peer_writes(&peer, &path, "uno\ndos\ntres\n").await;
            let undo = crate::file_activity::TOOL_ACTOR
                .scope(
                    actor.clone(),
                    tool_undo_text_doc_exec(
                        f.gcx.clone(),
                        &args(vec![("path", json!("src/own.txt"))]),
                        Some(&f.scope),
                    ),
                )
                .await
                .unwrap_err();
            assert!(
                undo.contains("changed since this chat last wrote it"),
                "{undo}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "uno\ndos\ntres\n");

            let stranger = format!("stranger-{}", uuid::Uuid::new_v4());
            update_as(&f, &stranger, "src/own.txt", "tres", "three")
                .await
                .unwrap();
            fs::write(&path, "external\n").unwrap();
            crate::tools::file_edit::auxiliary::write_file(
                f.gcx.clone(),
                &path,
                &"human\n".to_string(),
                false,
                Some("external\n"),
            )
            .await
            .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "human\n");
        }

        /// A successful write that makes other agents' copies stale tells the
        /// writer who they are — actor ids, what they did and when, never the
        /// content — inside the model-visible tool result.
        #[tokio::test]
        async fn overlap_warning_reaches_the_tool_result_and_names_only_other_viewers() {
            let f = fixture().await;
            let path = f.root.join("src/overlap.txt");
            let reader = format!("reader-{}", uuid::Uuid::new_v4());
            let writer = format!("writer-{}", uuid::Uuid::new_v4());
            fs::write(&path, "secret-body\n").unwrap();
            crate::file_activity::record_read(Some(&reader), &path, "secret-body\n", 1, 1, 1, None);
            crate::file_activity::record_read(Some(&writer), &path, "secret-body\n", 1, 1, 1, None);
            let context = ccx(&f).await;
            context.lock().await.chat_id = writer.clone();
            let mut tool = crate::tools::file_edit::tool_update_textdoc::ToolUpdateTextDoc {
                config_path: String::new(),
            };
            let (_, messages) = crate::file_activity::TOOL_ACTOR
                .scope(
                    writer.clone(),
                    tool.tool_execute(
                        context,
                        &"call".to_string(),
                        &args(vec![
                            ("path", json!("src/overlap.txt")),
                            ("old_str", json!("secret-body")),
                            ("replacement", json!("changed")),
                        ]),
                    ),
                )
                .await
                .unwrap();
            let notices: Vec<String> = messages
                .iter()
                .filter_map(|message| match message {
                    ContextEnum::ChatMessage(message)
                        if message.content.content_text_only().contains("Overlap") =>
                    {
                        Some(message.content.content_text_only())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(notices.len(), 1, "{messages:?}");
            assert!(notices[0].contains(&reader), "{}", notices[0]);
            assert!(notices[0].contains("read it"), "{}", notices[0]);
            assert!(!notices[0].contains(&writer), "{}", notices[0]);
            assert!(!notices[0].contains("secret-body"), "{}", notices[0]);
            let model_visible = messages.iter().any(|message| match message {
                ContextEnum::ChatMessage(message) => message
                    .extra
                    .get("edit_result")
                    .and_then(|result| result["model_content"].as_str())
                    .is_some_and(|content| content.contains(&reader)),
                _ => false,
            });
            assert!(
                model_visible,
                "the warning must reach the model: {messages:?}"
            );

            // The reader is now refused until it rereads; the writer stays fresh.
            let refused = update_as(&f, &reader, "src/overlap.txt", "changed", "reader")
                .await
                .unwrap_err();
            assert!(
                refused.contains(&format!("written by {writer} using file_edit")),
                "{refused}"
            );
        }

        #[tokio::test]
        async fn whole_replacement_allows_partial_reads_and_new_file_race_has_one_winner() {
            let f = fixture().await;
            let path = f.root.join("src/whole.txt");
            fs::write(&path, "one\ntwo\n").unwrap();
            let actor = format!("partial-{}", uuid::Uuid::new_v4());
            crate::file_activity::record_read(
                Some(&actor),
                &path,
                "one\ntwo\n",
                1,
                1,
                2,
                Some("partial".into()),
            );
            let request = args(vec![
                ("path", json!("src/whole.txt")),
                ("content", json!("new")),
            ]);
            crate::file_activity::TOOL_ACTOR
                .scope(
                    actor.clone(),
                    tool_create_text_doc_exec(f.gcx.clone(), &request, false, Some(&f.scope), None),
                )
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
            let path = f.root.join("src/race.txt");
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let write = |text: &'static str| {
                let barrier = barrier.clone();
                let path = path.clone();
                let gcx = f.gcx.clone();
                async move {
                    barrier.wait().await;
                    crate::tools::file_edit::auxiliary::write_file_with_intent(
                        gcx,
                        &path,
                        &text.into(),
                        false,
                        None,
                        crate::file_activity::WriteIntent::Create,
                    )
                    .await
                }
            };
            let (one, two) = tokio::join!(write("one"), write("two"));
            assert_ne!(one.is_ok(), two.is_ok());
        }

        #[tokio::test]
        async fn worktree_scope_tools_absolute_warnings_and_privacy() {
            let f = fixture().await;
            fs::write(f.root.join("src/absolute.txt"), "old\n").unwrap();
            let absolute_args = args(vec![
                ("path", path_value(&f.root.join("src/absolute.txt"))),
                ("old_str", json!("old")),
                ("replacement", json!("absolute")),
            ]);
            let (_, _, _, summary) = tool_update_text_doc_exec(
                f.gcx.clone(),
                &absolute_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(!summary.contains("absolute path was used"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/absolute.txt")).unwrap(),
                "absolute\n"
            );

            let outside_file = f.outside.join("outside.txt");
            fs::write(&outside_file, "old\n").unwrap();
            let outside_args = args(vec![
                ("path", path_value(&outside_file)),
                ("old_str", json!("old")),
                ("replacement", json!("outside")),
            ]);

            let (_, _, _, summary) = tool_update_text_doc_exec(
                f.gcx.clone(),
                &outside_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(summary.contains("outside active worktree"));
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "outside\n");

            let blocked_file = f.outside.join("blocked.txt");
            fs::write(&blocked_file, "old\n").unwrap();
            set_privacy(
                f.gcx.clone(),
                vec![blocked_file.to_string_lossy().to_string()],
            )
            .await;
            let blocked_args = args(vec![
                ("path", path_value(&blocked_file)),
                ("old_str", json!("old")),
                ("replacement", json!("blocked")),
            ]);

            let error = tool_update_text_doc_exec(
                f.gcx.clone(),
                &blocked_args,
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap_err();
            assert!(error.contains("blocked by privacy"));
        }

        #[tokio::test]
        async fn worktree_scope_tools_apply_patch_resolves_all_path_kinds() {
            let f = fixture().await;
            fs::write(f.root.join("src/patch_source.txt"), "old\n").unwrap();
            fs::write(f.source.join("src/patch_source.txt"), "source\n").unwrap();
            let patch = format!(
                "*** Begin Patch\n*** Update File: {}\n@@\n-old\n+mapped\n*** End Patch",
                f.source.join("src/patch_source.txt").display()
            );

            let result = tool_apply_patch_exec(
                f.gcx.clone(),
                &args(vec![("patch", json!(patch))]),
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(result
                .warnings
                .join("\n")
                .contains("mapped to active worktree"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/patch_source.txt")).unwrap(),
                "mapped\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/patch_source.txt")).unwrap(),
                "source\n"
            );

            let patch = format!(
                "*** Begin Patch\n*** Add File: {}\n+absolute\n*** End Patch",
                f.root.join("src/patch_absolute.txt").display()
            );

            let result = tool_apply_patch_exec(
                f.gcx.clone(),
                &args(vec![("patch", json!(patch))]),
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(!result
                .warnings
                .join("\n")
                .contains("absolute path was used"));
            assert_eq!(
                fs::read_to_string(f.root.join("src/patch_absolute.txt")).unwrap(),
                "absolute\n"
            );

            fs::write(f.root.join("src/patch_move.txt"), "move old\n").unwrap();
            fs::write(f.source.join("src/patch_move.txt"), "source\n").unwrap();
            let patch = format!(
                "*** Begin Patch\n*** Update File: {}\n*** Move to: {}\n@@\n-move old\n+move new\n*** End Patch",
                f.source.join("src/patch_move.txt").display(),
                f.source.join("src/patch_moved.txt").display()
            );

            let result = tool_apply_patch_exec(
                f.gcx.clone(),
                &args(vec![("patch", json!(patch))]),
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(result
                .warnings
                .join("\n")
                .contains("mapped to active worktree"));
            assert!(!f.root.join("src/patch_move.txt").exists());
            assert_eq!(
                fs::read_to_string(f.root.join("src/patch_moved.txt")).unwrap(),
                "move new\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/patch_move.txt")).unwrap(),
                "source\n"
            );
            assert!(!f.source.join("src/patch_moved.txt").exists());

            let outside_file = f.outside.join("patch_outside.txt");
            fs::write(&outside_file, "outside old\n").unwrap();
            let patch = format!(
                "*** Begin Patch\n*** Update File: {}\n@@\n-outside old\n+outside new\n*** End Patch",
                outside_file.display()
            );

            let result = tool_apply_patch_exec(
                f.gcx.clone(),
                &args(vec![("patch", json!(patch))]),
                false,
                Some(&f.scope),
                None,
            )
            .await
            .unwrap();
            assert!(result
                .warnings
                .join("\n")
                .contains("outside active worktree"));
            assert_eq!(fs::read_to_string(&outside_file).unwrap(), "outside new\n");
        }

        const MUTATION_FAMILIES: &[&str] = &[
            "create", "replace", "regex", "anchored", "line", "patch", "rename", "delete", "undo",
        ];

        const GUARDED: &str = "head\nanchor\nbody\n";

        async fn prepare_family(family: &str, path: &Path) {
            let _ = fs::remove_file(path);
            if family != "create" {
                fs::write(path, GUARDED).unwrap();
            }
            if family == "undo" {
                crate::tools::file_edit::undo_history::record_edit(
                    &path.to_path_buf(),
                    Some("older\n"),
                    Some(GUARDED),
                );
            }
        }

        async fn run_family(
            f: &Fixture,
            ccx: &Arc<AMutex<AtCommandsContext>>,
            family: &str,
            path: &Path,
        ) -> Result<(), String> {
            let value = path_value(path);
            let destination = path_value(&path.with_extension("moved"));
            match family {
                "create" => tool_create_text_doc_exec(
                    f.gcx.clone(),
                    &args(vec![("path", value), ("content", json!("created"))]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "replace" => tool_update_text_doc_exec(
                    f.gcx.clone(),
                    &args(vec![
                        ("path", value),
                        ("old_str", json!("body")),
                        ("replacement", json!("changed")),
                    ]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "regex" => tool_update_text_doc_regex_exec(
                    f.gcx.clone(),
                    &args(vec![
                        ("path", value),
                        ("pattern", json!("body")),
                        ("replacement", json!("changed")),
                    ]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "anchored" => tool_update_text_doc_anchored_exec(
                    f.gcx.clone(),
                    &args(vec![
                        ("path", value),
                        ("mode", json!("insert_after")),
                        ("anchor", json!("anchor")),
                        ("content", json!("\nchanged")),
                    ]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "line" => tool_update_text_doc_by_lines_exec(
                    f.gcx.clone(),
                    &args(vec![
                        ("path", value),
                        ("content", json!("changed")),
                        ("ranges", json!("3")),
                    ]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "patch" => tool_apply_patch_exec(
                    f.gcx.clone(),
                    &args(vec![(
                        "patch",
                        json!(format!(
                            "*** Begin Patch\n*** Update File: {}\n@@\n-body\n+changed\n*** End Patch",
                            path.display()
                        )),
                    )]),
                    false,
                    Some(&f.scope),
                    Some(ccx),
                )
                .await
                .map(|_| ()),
                "rename" => ToolMv {
                    config_path: String::new(),
                }
                .tool_execute(
                    ccx.clone(),
                    &"mv".to_string(),
                    &args(vec![("source", value), ("destination", destination)]),
                )
                .await
                .map(|_| ()),
                "delete" => ToolRm {
                    config_path: String::new(),
                }
                .tool_execute(
                    ccx.clone(),
                    &"rm".to_string(),
                    &args(vec![("path", value)]),
                )
                .await
                .map(|_| ()),
                "undo" => ToolUndoTextDoc {
                    config_path: String::new(),
                }
                .tool_execute(ccx.clone(), &"undo".to_string(), &args(vec![("path", value)]))
                .await
                .map(|_| ()),
                other => panic!("unknown mutation family {other}"),
            }
        }

        #[tokio::test]
        async fn artifacts_strict_scope_allows_only_own_native_mutations() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec!["src/scoped".into()],
                "agents",
            )
            .await;
            let app = {
                let mut context = ccx.lock().await;
                context.execution_scope = None;
                context.app.clone()
            };
            let dir = f.source.join(".refact/trajectories");
            fs::create_dir_all(&dir).unwrap();
            for id in ["chat", "other"] {
                fs::write(
                    dir.join(format!("{id}.json")),
                    format!(r#"{{"id":"{id}","messages":[]}}"#),
                )
                .unwrap();
            }
            let own =
                crate::python_tool::workspace::PythonWorkspace::existing_for_chat(&app, "chat")
                    .await
                    .unwrap()
                    .unwrap();
            let other =
                crate::python_tool::workspace::PythonWorkspace::existing_for_chat(&app, "other")
                    .await
                    .unwrap()
                    .unwrap();
            fs::create_dir_all(own.artifacts_dir()).unwrap();
            let supervised = native_scope_ccx(
                &f,
                "chat",
                crate::supervision::authority::SUPERVISED_WORKTREE_KIND,
            )
            .await;
            assert!(
                check_scope_guard(&supervised, &own.artifacts_dir().join("denied.rs"))
                    .await
                    .unwrap_err()
                    .contains("supervised edit authority is unavailable")
            );
            for family in ["create", "replace", "rename", "delete", "patch"] {
                let path = own.artifacts_dir().join(format!("{family}.rs"));
                prepare_family(family, &path).await;
                check_scope_guard(&ccx, &path).await.unwrap();
                match family {
                    "rename" | "delete" => run_family(&f, &ccx, family, &path).await.map(|_| ()),
                    "create" => tool_create_text_doc_exec(f.gcx.clone(), &args(vec![("path", path_value(&path)), ("content", json!("artifact"))]), false, None, Some(&ccx)).await.map(|_| ()),
                    "replace" => tool_update_text_doc_exec(f.gcx.clone(), &args(vec![("path", path_value(&path)), ("old_str", json!("body")), ("replacement", json!("changed"))]), false, None, Some(&ccx)).await.map(|_| ()),
                    "patch" => tool_apply_patch_exec(f.gcx.clone(), &args(vec![("patch", json!(format!("*** Begin Patch\n*** Update File: {}\n@@\n-body\n+changed\n*** End Patch", path.display())))]), false, None, Some(&ccx)).await.map(|_| ()),
                    _ => unreachable!(),
                }.unwrap_or_else(|e| panic!("own artifact {family}: {e}"));
            }
            assert!(check_scope_guard(&ccx, &f.source.join("random.rs"))
                .await
                .is_err());
            assert!(check_scope_guard(&ccx, &other.artifacts_dir().join("file"))
                .await
                .is_err());
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&f.outside, own.artifacts_dir().join("escape")).unwrap();
                assert!(
                    check_scope_guard(&ccx, &own.artifacts_dir().join("escape/file"))
                        .await
                        .is_err()
                );
            }
        }

        #[tokio::test]
        async fn strict_scope_admits_and_refuses_every_built_in_mutation_family() {
            let f = fixture().await;
            fs::create_dir_all(f.root.join("src/scoped")).unwrap();
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec!["src/scoped".to_string()],
                "agents",
            )
            .await;

            for family in MUTATION_FAMILIES.iter().copied() {
                let inside = f.root.join(format!("src/scoped/{family}.rs"));
                prepare_family(family, &inside).await;
                run_family(&f, &ccx, family, &inside)
                    .await
                    .unwrap_or_else(|error| panic!("in-scope {family} was refused: {error}"));

                let outside = f.root.join(format!("src/out_{family}.rs"));
                prepare_family(family, &outside).await;
                let error = run_family(&f, &ccx, family, &outside)
                    .await
                    .expect_err(family);
                assert!(
                    error.contains("enforced path scope"),
                    "{family}: refusal did not name enforcement: {error}"
                );
                assert!(
                    error.contains("src/scoped"),
                    "{family}: refusal did not name the violated scope: {error}"
                );
                if family == "create" {
                    assert!(!outside.exists(), "{family} created an out-of-scope file");
                } else {
                    assert_eq!(
                        fs::read_to_string(&outside).unwrap(),
                        GUARDED,
                        "{family} mutated an out-of-scope file"
                    );
                }
                assert!(
                    !outside.with_extension("moved").exists(),
                    "{family} produced an out-of-scope destination"
                );
            }
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn strict_scope_cannot_be_escaped_through_a_symlink_alias() {
            let f = fixture().await;
            fs::create_dir_all(f.root.join("src/scoped")).unwrap();
            fs::write(f.outside.join("secret.rs"), GUARDED).unwrap();
            std::os::unix::fs::symlink(
                f.outside.join("secret.rs"),
                f.root.join("src/scoped/alias.rs"),
            )
            .unwrap();
            std::os::unix::fs::symlink(&f.outside, f.root.join("src/scoped/gate")).unwrap();
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec!["src/scoped".to_string()],
                "agents",
            )
            .await;

            let aliased = run_family(&f, &ccx, "replace", &f.root.join("src/scoped/alias.rs"))
                .await
                .unwrap_err();
            assert!(aliased.contains("enforced path scope"), "{aliased}");
            assert_eq!(
                fs::read_to_string(f.outside.join("secret.rs")).unwrap(),
                GUARDED
            );

            // A symlinked directory is already refused one layer earlier, by
            // worktree path resolution, so the escape never reaches the scope
            // guard at all. Assert the refusal and that nothing was written.
            let through_dir = tool_create_text_doc_exec(
                f.gcx.clone(),
                &args(vec![
                    ("path", path_value(&f.root.join("src/scoped/gate/new.rs"))),
                    ("content", json!("escaped")),
                ]),
                false,
                Some(&f.scope),
                Some(&ccx),
            )
            .await
            .unwrap_err();
            assert!(
                through_dir.contains("escapes active worktree root"),
                "{through_dir}"
            );
            assert!(!f.outside.join("new.rs").exists());

            // Without the worktree layer the path scope guard alone still
            // refuses the same escape.
            assert!(matches!(
                crate::agents::path_scope::decide(
                    ScopeGuardMode::Strict,
                    &crate::agents::path_scope::PathScope::declared(
                        vec!["src/scoped".to_string()],
                        true,
                    ),
                    &f.root,
                    &f.root.join("src/scoped/gate/new.rs"),
                    &refact_work_core::CoordinationSettings::default(),
                )
                .unwrap(),
                crate::agents::path_scope::ScopeOutcome::Refused { .. }
            ));
        }

        #[tokio::test]
        async fn resume_may_narrow_the_enforced_scope_but_not_widen_it() {
            let f = fixture().await;
            fs::create_dir_all(f.root.join("src/scoped")).unwrap();
            fs::create_dir_all(f.root.join("src/extra")).unwrap();
            fs::write(f.root.join("src/scoped/a.rs"), GUARDED).unwrap();
            fs::write(f.root.join("src/extra/b.rs"), GUARDED).unwrap();

            let accepted = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec!["src/scoped".to_string(), "src/extra".to_string()],
                "agents",
            )
            .await;
            run_family(&f, &accepted, "replace", &f.root.join("src/extra/b.rs"))
                .await
                .unwrap();

            fs::write(f.root.join("src/extra/b.rs"), GUARDED).unwrap();
            let narrowed = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec!["src/scoped".to_string()],
                "agents",
            )
            .await;
            assert!(
                run_family(&f, &narrowed, "replace", &f.root.join("src/extra/b.rs"))
                    .await
                    .unwrap_err()
                    .contains("enforced path scope")
            );

            fs::create_dir_all(f.root.join("src/widened")).unwrap();
            fs::write(f.root.join("src/widened/c.rs"), GUARDED).unwrap();
            let widened = scope_guard_ccx(
                &f,
                ScopeGuardMode::Strict,
                vec![
                    "src/scoped".to_string(),
                    "src/extra".to_string(),
                    "src/widened".to_string(),
                ],
                "agents",
            )
            .await;
            for path in ["src/extra/b.rs", "src/widened/c.rs"] {
                assert!(
                    run_family(&f, &widened, "replace", &f.root.join(path))
                        .await
                        .unwrap_err()
                        .contains("enforced path scope"),
                    "{path} was re-granted by a widening resume"
                );
            }
            run_family(&f, &widened, "replace", &f.root.join("src/scoped/a.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn a_run_without_a_declared_scope_is_unchanged_by_strict_mode() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(&f, ScopeGuardMode::Strict, vec![], "agents").await;
            let path = f.root.join("src/anywhere.rs");
            fs::write(&path, GUARDED).unwrap();

            run_family(&f, &ccx, "replace", &path).await.unwrap();
            assert!(fs::read_to_string(&path).unwrap().contains("changed"));
        }

        #[tokio::test]
        async fn scope_guard_off_allows_outside_target_files() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Off,
                vec!["src/allowed.rs".to_string()],
                "agents",
            )
            .await;
            fs::write(f.root.join("src/outside.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/outside.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn scope_guard_reject_errors_outside_target_files() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Reject,
                vec!["src/allowed.rs".to_string()],
                "agents",
            )
            .await;
            fs::write(f.root.join("src/outside.rs"), "old\n").unwrap();

            let error = check_scope_guard(&ccx, &f.root.join("src/outside.rs"))
                .await
                .unwrap_err();

            assert!(error.contains("outside the card's target_files scope"));
        }

        #[tokio::test]
        async fn scope_guard_warn_allows_outside_target_files() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Warn,
                vec!["src/allowed.rs".to_string()],
                "agents",
            )
            .await;
            fs::write(f.root.join("src/outside.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/outside.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn scope_guard_reject_allows_inside_target_files() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Reject,
                vec!["src/allowed.rs".to_string()],
                "agents",
            )
            .await;
            fs::write(f.root.join("src/allowed.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/allowed.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn scope_guard_reject_allows_test_files() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Reject,
                vec!["src/allowed.rs".to_string()],
                "agents",
            )
            .await;
            fs::write(f.root.join("src/allowed_test.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/allowed_test.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn scope_guard_skips_non_agent_context() {
            let f = fixture().await;
            let ccx = scope_guard_ccx(
                &f,
                ScopeGuardMode::Reject,
                vec!["src/allowed.rs".to_string()],
                "planner",
            )
            .await;
            fs::write(f.root.join("src/outside.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/outside.rs"))
                .await
                .unwrap();
        }

        async fn native_scope_ccx(
            f: &Fixture,
            chat_id: &str,
            worktree_kind: &str,
        ) -> Arc<AMutex<AtCommandsContext>> {
            let mut worktree = f.worktree.clone();
            worktree.kind = worktree_kind.to_string();
            Arc::new(AMutex::new(
                AtCommandsContext::new_from_app(
                    crate::app_state::AppState::from_gcx(f.gcx.clone()).await,
                    4096,
                    20,
                    false,
                    Vec::new(),
                    chat_id.to_string(),
                    None,
                    "model".to_string(),
                    None,
                    Some(worktree),
                )
                .await,
            ))
        }

        #[tokio::test]
        async fn native_edit_scope_fails_closed_for_supervised_chat_without_live_grant() {
            let f = fixture().await;
            let ccx = native_scope_ccx(&f, "subchat-supervised-unbound", "task_agent").await;
            fs::write(f.root.join("src/allowed.rs"), "old\n").unwrap();
            fs::write(f.root.join("src/allowed_test.rs"), "old\n").unwrap();

            for path in ["src/allowed.rs", "src/allowed_test.rs"] {
                let error = check_scope_guard(&ccx, &f.root.join(path))
                    .await
                    .unwrap_err();
                assert!(
                    error.contains("supervised edit authority is unavailable"),
                    "{path}: {error}"
                );
            }
        }

        #[tokio::test]
        async fn native_edit_scope_fails_closed_in_supervised_worktree_without_live_grant() {
            let f = fixture().await;
            let ccx = native_scope_ccx(
                &f,
                "chat",
                crate::supervision::authority::SUPERVISED_WORKTREE_KIND,
            )
            .await;
            fs::write(f.root.join("src/allowed.rs"), "old\n").unwrap();

            let error = check_scope_guard(&ccx, &f.root.join("src/allowed.rs"))
                .await
                .unwrap_err();
            assert!(
                error.contains("supervised edit authority is unavailable"),
                "{error}"
            );
        }

        #[tokio::test]
        async fn native_edit_scope_leaves_unsupervised_subchat_untouched() {
            let f = fixture().await;
            let ccx = native_scope_ccx(&f, "subchat-plain", "subagent").await;
            fs::write(f.root.join("src/outside.rs"), "old\n").unwrap();

            check_scope_guard(&ccx, &f.root.join("src/outside.rs"))
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn worktree_scope_tools_rm_mv_resolve_and_warn() {
            let f = fixture().await;
            let ccx = ccx(&f).await;
            let tool_call_id = "tool".to_string();

            fs::write(f.root.join("src/remove.txt"), "remove\n").unwrap();
            fs::write(f.source.join("src/remove.txt"), "source\n").unwrap();
            let mut rm = ToolRm {
                config_path: String::new(),
            };
            let (_, messages) = rm
                .tool_execute(
                    ccx.clone(),
                    &tool_call_id,
                    &args(vec![
                        ("path", path_value(&f.source.join("src/remove.txt"))),
                        ("dry_run", json!(true)),
                    ]),
                )
                .await
                .unwrap();
            assert!(tool_text(&messages).contains("mapped to active worktree"));
            assert!(f.root.join("src/remove.txt").exists());
            let (_, messages) = rm
                .tool_execute(
                    ccx.clone(),
                    &tool_call_id,
                    &args(vec![("path", path_value(&f.source.join("src/remove.txt")))]),
                )
                .await
                .unwrap();
            assert!(tool_text(&messages).contains("mapped to active worktree"));
            assert!(!f.root.join("src/remove.txt").exists());
            assert_eq!(
                fs::read_to_string(f.source.join("src/remove.txt")).unwrap(),
                "source\n"
            );

            fs::write(f.root.join("src/move.txt"), "move\n").unwrap();
            fs::write(f.source.join("src/move.txt"), "source\n").unwrap();
            let mut mv = ToolMv {
                config_path: String::new(),
            };
            let (_, messages) = mv
                .tool_execute(
                    ccx.clone(),
                    &tool_call_id,
                    &args(vec![
                        ("source", path_value(&f.source.join("src/move.txt"))),
                        ("destination", path_value(&f.source.join("src/moved.txt"))),
                    ]),
                )
                .await
                .unwrap();
            assert!(tool_text(&messages).contains("mapped to active worktree"));
            assert!(!f.root.join("src/move.txt").exists());
            assert_eq!(
                fs::read_to_string(f.root.join("src/moved.txt")).unwrap(),
                "move\n"
            );
            assert_eq!(
                fs::read_to_string(f.source.join("src/move.txt")).unwrap(),
                "source\n"
            );
            assert!(!f.source.join("src/moved.txt").exists());

            let outside_src = f.outside.join("outside_move.txt");
            let outside_dst = f.outside.join("outside_moved.txt");
            fs::write(&outside_src, "outside\n").unwrap();
            let (_, messages) = mv
                .tool_execute(
                    ccx,
                    &tool_call_id,
                    &args(vec![
                        ("source", path_value(&outside_src)),
                        ("destination", path_value(&outside_dst)),
                    ]),
                )
                .await
                .unwrap();
            assert!(tool_text(&messages).contains("outside active worktree"));
            assert!(!outside_src.exists());
            assert_eq!(fs::read_to_string(&outside_dst).unwrap(), "outside\n");
        }
    }
}
