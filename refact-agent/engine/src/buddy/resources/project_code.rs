use super::memory::fingerprint;
use super::ResourceError;
use crate::worktrees::service::WorktreeService;

/// Read-only current-version lookup for an already registered isolated checkout. Callers must
/// establish chat ownership separately; this helper neither registers nor mutates a worktree.
pub async fn registered_candidate_version(
    worktrees: &WorktreeService,
    worktree_id: &str,
) -> Result<String, ResourceError> {
    worktrees
        .validate_registered_worktree_checkout(worktree_id)
        .await
        .map_err(ResourceError::ValidationFailed)?;
    let view = worktrees
        .get_worktree(worktree_id)
        .await
        .map_err(ResourceError::Io)?;
    if view.meta.source_workspace_root != worktrees.source_workspace_root()
        || view.meta.root == view.meta.source_workspace_root
        || !view.status.path_exists
        || !view.status.is_git_worktree
        || view.status.conflicted
        || view.status.error.is_some()
    {
        return Err(ResourceError::ValidationFailed(
            "candidate is not a healthy isolated checkout".into(),
        ));
    }
    let diff = worktrees
        .diff_worktree(worktree_id)
        .await
        .map_err(ResourceError::Io)?;
    if diff.patch_truncated {
        return Err(ResourceError::ValidationFailed(
            "candidate diff is truncated".into(),
        ));
    }
    let mut contents = std::collections::BTreeMap::new();
    for file in &diff.files {
        let relative = std::path::Path::new(&file.path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(ResourceError::PathEscapesProject);
        }
        let path = relative
            .components()
            .fold(view.meta.root.clone(), |path, part| path.join(part));
        let bytes = match tokio::fs::symlink_metadata(&path).await {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || dunce::simplified(&tokio::fs::canonicalize(&path).await?) != path
                {
                    return Err(ResourceError::SymlinkNotAllowed);
                }
                Some(tokio::fs::read(&path).await?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        contents.insert(file.path.clone(), bytes);
    }
    fingerprint(&(view.meta, view.status, diff, contents))
}
