use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use refact_scope_utils::{
    dedup_notices, format_scope_notices, path_with_sep, scoped_path_notices, ScopedFiles,
    ScopedResolvedPath, ScopedScopeFilter,
};

use crate::at_commands::at_file::{file_repair_candidates, return_one_candidate_or_a_good_error};
use crate::call_validation::ContextFile;
use crate::files_correction::{canonical_path, correct_to_nearest_dir_path, get_unscoped_project_dirs};
use crate::files_in_workspace::{
    check_file_privacy_for_model_context, check_file_privacy_for_send,
    filter_privacy_allowed_files, filter_privacy_allowed_files_for_model_context, ls_files_limited,
    LsFilesLimited,
};
use crate::global_context::GlobalContext;
use crate::worktrees::scope::ExecutionScope;

/// Convert a PathBuf to a String with forward slashes on all platforms.
fn path_to_string(p: &Path) -> String {
    refact_core::chat_types::normalize_file_name(p.to_string_lossy().into_owned())
}

async fn get_workspace_files(gcx: Arc<GlobalContext>) -> Vec<PathBuf> {
    let files = gcx.documents_state.workspace_files.lock().unwrap().clone();
    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
    files
        .into_iter()
        .filter(|file| project_dirs.iter().any(|dir| file.starts_with(dir)))
        .collect()
}

async fn resolve_scope_legacy_limited(
    gcx: Arc<GlobalContext>,
    scope: &str,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedFiles, String> {
    if abort.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
        return Err("⚠️ File listing aborted before completion (cancelled by caller).".to_string());
    }
    let mut files = resolve_scope_legacy(gcx, scope).await?;
    let truncated = files.len() > max_entries;
    files.truncate(max_entries);
    Ok(ScopedFiles {
        files,
        notices: truncated
            .then(|| truncation_notice(max_entries))
            .into_iter()
            .collect(),
    })
}

pub async fn resolve_existing_path_with_execution_scope(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    raw: &str,
) -> Result<Option<ScopedResolvedPath>, String> {
    resolve_existing_path_with_execution_scope_impl(gcx, execution_scope, raw, false).await
}

pub async fn resolve_existing_path_with_execution_scope_for_model_context(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    raw: &str,
) -> Result<Option<ScopedResolvedPath>, String> {
    resolve_existing_path_with_execution_scope_impl(gcx, execution_scope, raw, true).await
}

async fn resolve_existing_path_with_execution_scope_impl(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    raw: &str,
    for_model_context: bool,
) -> Result<Option<ScopedResolvedPath>, String> {
    let Some(scope) = execution_scope else {
        return Ok(None);
    };
    scope.ensure_active_root()?;
    if !scope.is_enforced() {
        return Ok(None);
    }
    let scoped = scope.resolve_existing_path(&PathBuf::from(raw))?;
    if scoped.path.is_file() {
        if for_model_context {
            check_file_privacy_for_model_context(gcx, &scoped.path).await?;
        } else {
            check_file_privacy_for_send(gcx, &scoped.path).await?;
        }
    }
    Ok(Some(ScopedResolvedPath {
        path: scoped.path.clone(),
        notices: scoped_path_notices(&scoped),
        outside_absolute_path: scoped.outside_absolute_path,
    }))
}

pub fn is_worktree_root_alias(scope: &str) -> bool {
    let scope = scope.trim().trim_end_matches(&['/', '\\'][..]);
    scope.is_empty() || scope == "." || scope == "workspace"
}

pub struct ScopedListingLimited {
    pub files: Vec<PathBuf>,
    pub truncated: bool,
}

pub fn truncation_notice(max_entries: usize) -> String {
    format!(
        "⚠️ Listing truncated after examining {} directory entries. 💡 Narrow the scope to a subdirectory to see the rest.",
        max_entries
    )
}

async fn list_files_under_dir_limited(
    gcx: Arc<GlobalContext>,
    dir: &PathBuf,
    recursive: bool,
    privacy_filter: bool,
    for_model_context: bool,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedListingLimited, String> {
    let indexing_everywhere =
        crate::files_blocklist::reload_indexing_everywhere_if_needed(gcx.clone()).await;
    let LsFilesLimited {
        files,
        truncated,
        aborted,
    } = ls_files_limited(&indexing_everywhere, dir, recursive, max_entries, abort)?;
    if aborted {
        return Err(format!(
            "⚠️ Directory listing of '{}' was aborted before completion.",
            dir.display()
        ));
    }
    let files = if for_model_context {
        filter_privacy_allowed_files_for_model_context(gcx, files).await
    } else if privacy_filter {
        filter_privacy_allowed_files(gcx, files).await
    } else {
        files
    };
    Ok(ScopedListingLimited {
        files,
        truncated,
    })
}

async fn list_files_under_dir_limited_for_model_context(
    gcx: Arc<GlobalContext>,
    dir: &PathBuf,
    recursive: bool,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedListingLimited, String> {
    list_files_under_dir_limited(gcx, dir, recursive, true, true, max_entries, abort).await
}

pub async fn list_scoped_files_under_dir_limited(
    gcx: Arc<GlobalContext>,
    dir: &PathBuf,
    recursive: bool,
    privacy_filter: bool,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedListingLimited, String> {
    list_files_under_dir_limited(
        gcx,
        dir,
        recursive,
        privacy_filter,
        false,
        max_entries,
        abort,
    )
    .await
}

pub async fn list_scoped_files_under_dir_limited_for_model_context(
    gcx: Arc<GlobalContext>,
    dir: &PathBuf,
    recursive: bool,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedListingLimited, String> {
    list_files_under_dir_limited_for_model_context(gcx, dir, recursive, max_entries, abort).await
}

pub async fn list_execution_scope_root_limited(
    gcx: Arc<GlobalContext>,
    execution_scope: &ExecutionScope,
    recursive: bool,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedListingLimited, String> {
    execution_scope.ensure_active_root()?;
    list_files_under_dir_limited(
        gcx,
        &execution_scope.effective_root().to_path_buf(),
        recursive,
        true,
        false,
        max_entries,
        abort,
    )
    .await
}

async fn resolve_scope_legacy(gcx: Arc<GlobalContext>, scope: &str) -> Result<Vec<String>, String> {
    if scope == "workspace" {
        return Ok(get_workspace_files(gcx)
            .await
            .into_iter()
            .map(|f| path_to_string(&f))
            .collect());
    }

    let project_dirs = get_unscoped_project_dirs(gcx.clone()).await;
    let scope_string = scope.to_string();
    let scope_is_dir = scope.ends_with('/') || scope.ends_with('\\');

    if scope_is_dir {
        let dir_path = return_one_candidate_or_a_good_error(
            gcx.clone(),
            &scope_string,
            &correct_to_nearest_dir_path(gcx.clone(), &scope_string, false, 10).await,
            &project_dirs,
            true,
        )
        .await?;

        let dir_path_with_sep = if dir_path.ends_with(std::path::MAIN_SEPARATOR) {
            dir_path.clone()
        } else {
            format!("{}{}", dir_path, std::path::MAIN_SEPARATOR)
        };
        return Ok(get_workspace_files(gcx)
            .await
            .into_iter()
            .filter(|f| {
                f.to_string_lossy().starts_with(&dir_path_with_sep)
                    || f.to_string_lossy() == dir_path
            })
            .map(|f| path_to_string(&f))
            .collect());
    }

    match return_one_candidate_or_a_good_error(
        gcx.clone(),
        &scope_string,
        &file_repair_candidates(gcx.clone(), &scope_string, 10, false).await,
        &project_dirs,
        false,
    )
    .await
    {
        Ok(file_path) => Ok(vec![file_path]),
        Err(file_err) => {
            match return_one_candidate_or_a_good_error(
                gcx.clone(),
                &scope_string,
                &correct_to_nearest_dir_path(gcx.clone(), &scope_string, false, 10).await,
                &project_dirs,
                true,
            )
            .await
            {
                Ok(dir_path) => {
                    let dir_path_with_sep = if dir_path.ends_with(std::path::MAIN_SEPARATOR) {
                        dir_path.clone()
                    } else {
                        format!("{}{}", dir_path, std::path::MAIN_SEPARATOR)
                    };
                    Ok(get_workspace_files(gcx)
                        .await
                        .into_iter()
                        .filter(|f| {
                            f.to_string_lossy().starts_with(&dir_path_with_sep)
                                || f.to_string_lossy() == dir_path
                        })
                        .map(|f| path_to_string(&f))
                        .collect())
                }
                Err(_) => Err(file_err),
            }
        }
    }
}

pub async fn resolve_scope_with_execution_scope_limited(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    scope: &str,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedFiles, String> {
    resolve_scope_with_execution_scope_limited_impl(
        gcx,
        execution_scope,
        scope,
        max_entries,
        abort,
        false,
    )
    .await
}

pub async fn resolve_scope_with_execution_scope_limited_for_model_context(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    scope: &str,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
) -> Result<ScopedFiles, String> {
    resolve_scope_with_execution_scope_limited_impl(
        gcx,
        execution_scope,
        scope,
        max_entries,
        abort,
        true,
    )
    .await
}

async fn resolve_scope_with_execution_scope_limited_impl(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    scope: &str,
    max_entries: usize,
    abort: Option<&std::sync::atomic::AtomicBool>,
    for_model_context: bool,
) -> Result<ScopedFiles, String> {
    let Some(execution_scope) = execution_scope else {
        if for_model_context {
            let scoped =
                resolve_scope_legacy_limited(gcx.clone(), scope, max_entries, abort).await?;
            let files = filter_privacy_allowed_files_for_model_context(
                gcx,
                scoped.files.into_iter().map(PathBuf::from).collect(),
            )
            .await
            .into_iter()
            .map(|path| path_to_string(&path))
            .collect();
            return Ok(ScopedFiles {
                files,
                notices: scoped.notices,
            });
        }
        return resolve_scope_legacy_limited(gcx, scope, max_entries, abort).await;
    };
    execution_scope.ensure_active_root()?;
    if !execution_scope.is_enforced() {
        if for_model_context {
            let scoped =
                resolve_scope_legacy_limited(gcx.clone(), scope, max_entries, abort).await?;
            let files = filter_privacy_allowed_files_for_model_context(
                gcx,
                scoped.files.into_iter().map(PathBuf::from).collect(),
            )
            .await
            .into_iter()
            .map(|path| path_to_string(&path))
            .collect();
            return Ok(ScopedFiles {
                files,
                notices: scoped.notices,
            });
        }
        return resolve_scope_legacy_limited(gcx, scope, max_entries, abort).await;
    }

    if is_worktree_root_alias(scope) {
        execution_scope.ensure_active_root()?;
        let root = execution_scope.effective_root().to_path_buf();
        let listing = if for_model_context {
            list_files_under_dir_limited_for_model_context(gcx, &root, true, max_entries, abort)
                .await?
        } else {
            list_files_under_dir_limited(gcx, &root, true, true, false, max_entries, abort).await?
        };
        let mut notices = vec![];
        if listing.truncated {
            notices.push(truncation_notice(max_entries));
        }
        return Ok(ScopedFiles {
            files: listing
                .files
                .into_iter()
                .map(|file| path_to_string(&file))
                .collect(),
            notices,
        });
    }

    let scope_is_dir = scope.ends_with('/') || scope.ends_with('\\');
    let scoped = execution_scope.resolve_existing_path(&PathBuf::from(scope))?;
    if scoped.path.is_file() {
        if scope_is_dir {
            return Err(format!(
                "⚠️ '{}' is a file, not a directory. 💡 Remove the trailing slash or use a directory scope",
                scope
            ));
        }
        if for_model_context {
            check_file_privacy_for_model_context(gcx, &scoped.path).await?;
        } else {
            check_file_privacy_for_send(gcx, &scoped.path).await?;
        }
        return Ok(ScopedFiles {
            files: vec![path_to_string(&scoped.path)],
            notices: scoped_path_notices(&scoped),
        });
    }
    if !scoped.path.is_dir() {
        return Err(format!(
            "Path '{}' is not a file or directory",
            scoped.path.display()
        ));
    }

    let listing = if for_model_context {
        list_files_under_dir_limited_for_model_context(gcx, &scoped.path, true, max_entries, abort)
            .await?
    } else {
        list_files_under_dir_limited(gcx, &scoped.path, true, true, false, max_entries, abort)
            .await?
    };
    let mut notices = scoped_path_notices(&scoped);
    if listing.truncated {
        notices.push(truncation_notice(max_entries));
    }

    Ok(ScopedFiles {
        files: listing
            .files
            .into_iter()
            .map(|file| path_to_string(&file))
            .collect(),
        notices,
    })
}

pub async fn remap_context_file_for_execution_scope(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    context_file: ContextFile,
) -> Result<Option<(ContextFile, Vec<String>)>, String> {
    remap_context_file_for_execution_scope_impl(gcx, execution_scope, context_file, false).await
}

pub async fn remap_context_file_for_execution_scope_for_model_context(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    context_file: ContextFile,
) -> Result<Option<(ContextFile, Vec<String>)>, String> {
    remap_context_file_for_execution_scope_impl(gcx, execution_scope, context_file, true).await
}

async fn remap_context_file_for_execution_scope_impl(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    mut context_file: ContextFile,
    for_model_context: bool,
) -> Result<Option<(ContextFile, Vec<String>)>, String> {
    let Some(execution_scope) = execution_scope else {
        if for_model_context {
            check_file_privacy_for_model_context(gcx, &PathBuf::from(&context_file.file_name))
                .await?;
        }
        return Ok(Some((context_file, vec![])));
    };
    execution_scope.ensure_active_root()?;
    if !execution_scope.is_enforced() {
        if for_model_context {
            check_file_privacy_for_model_context(gcx, &PathBuf::from(&context_file.file_name))
                .await?;
        }
        return Ok(Some((context_file, vec![])));
    }

    execution_scope.ensure_active_root()?;
    let raw_path = PathBuf::from(&context_file.file_name);
    if !raw_path.is_absolute() {
        return Ok(Some((context_file, vec![])));
    }
    let normalized_path =
        dunce::simplified(&canonical_path(context_file.file_name.clone())).to_path_buf();

    if normalized_path.starts_with(execution_scope.effective_root()) {
        if for_model_context {
            check_file_privacy_for_model_context(gcx.clone(), &normalized_path).await?;
        } else {
            check_file_privacy_for_send(gcx.clone(), &normalized_path).await?;
        }
        context_file.file_name = path_to_string(&normalized_path);
        return Ok(Some((context_file, vec![])));
    }

    if execution_scope.is_engine_state_path(&normalized_path) {
        if for_model_context {
            check_file_privacy_for_model_context(gcx, &normalized_path).await?;
        } else {
            check_file_privacy_for_send(gcx, &normalized_path).await?;
        }
        context_file.file_name = path_to_string(&normalized_path);
        return Ok(Some((context_file, vec![])));
    }

    for source_root in [
        execution_scope.source_workspace_root().to_path_buf(),
        execution_scope.repo_root().to_path_buf(),
    ] {
        if normalized_path.starts_with(&source_root) {
            if let Ok(relative) = normalized_path.strip_prefix(&source_root) {
                let worktree_path = execution_scope.effective_root().join(relative);
                if worktree_path.is_file() {
                    let worktree_path = dunce::simplified(&canonical_path(
                        worktree_path.to_string_lossy().to_string(),
                    ))
                    .to_path_buf();
                    if for_model_context {
                        check_file_privacy_for_model_context(gcx.clone(), &worktree_path).await?;
                    } else {
                        check_file_privacy_for_send(gcx.clone(), &worktree_path).await?;
                    }
                    let notice = format!(
                        "⚠️ Indexed result was mapped from source checkout to active worktree: {} -> {}",
                        normalized_path.display(),
                        worktree_path.display()
                    );
                    context_file.file_name = path_to_string(&worktree_path);
                    return Ok(Some((context_file, vec![notice])));
                }
            }
            return Ok(None);
        }
    }

    if for_model_context {
        check_file_privacy_for_model_context(gcx, &normalized_path).await?;
    } else {
        check_file_privacy_for_send(gcx, &normalized_path).await?;
    }
    context_file.file_name = path_to_string(&normalized_path);
    Ok(Some((
        context_file,
        vec![format!(
            "⚠️ STRONG NOTICE: result path is outside active worktree; content comes from outside active worktree: {}",
            normalized_path.display()
        )],
    )))
}

pub async fn remap_context_files_for_execution_scope_for_model_context(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    context_files: Vec<ContextFile>,
) -> Result<(Vec<ContextFile>, Vec<String>), String> {
    remap_context_files_for_execution_scope_impl(gcx, execution_scope, context_files, true).await
}

async fn remap_context_files_for_execution_scope_impl(
    gcx: Arc<GlobalContext>,
    execution_scope: Option<&ExecutionScope>,
    context_files: Vec<ContextFile>,
    for_model_context: bool,
) -> Result<(Vec<ContextFile>, Vec<String>), String> {
    let mut remapped = Vec::new();
    let mut notices = Vec::new();
    let mut seen = HashSet::new();

    for context_file in context_files {
        if let Some((context_file, mut file_notices)) = remap_context_file_for_execution_scope_impl(
            gcx.clone(),
            execution_scope,
            context_file,
            for_model_context,
        )
        .await?
        {
            let key = format!(
                "{}:{}:{}:{:?}",
                context_file.file_name,
                context_file.line1,
                context_file.line2,
                context_file.symbols
            );
            if seen.insert(key) {
                remapped.push(context_file);
            }
            notices.append(&mut file_notices);
        }
    }

    Ok((remapped, dedup_notices(notices)))
}

pub fn validate_scope_files(files: Vec<String>, scope: &str) -> Result<Vec<String>, String> {
    if files.is_empty() {
        Err(format!(
            "⚠️ No files found in scope '{}'. 💡 Use 'workspace' for all files, 'dir/' (trailing slash) for directories, or check path exists",
            scope
        ))
    } else {
        Ok(files)
    }
}

pub fn filter_filename_candidates<T>(
    files: &mut Vec<T>,
    gcx: &Arc<GlobalContext>,
    model: &str,
    path: impl Fn(&T) -> &Path,
) {
    files
        .retain(|file| crate::privacy::filename_filter::check_path(gcx, model, path(file)).is_ok());
}
