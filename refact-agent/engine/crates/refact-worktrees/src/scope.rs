use std::path::{Component, Path, PathBuf};

use crate::types::WorktreeMeta;

use refact_core::worktree_meta::moved;
pub use refact_core::worktree_meta::WorktreeThread;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedPath {
    pub path: PathBuf,
    pub raw: PathBuf,
    pub used_absolute_path: bool,
    pub remapped_from: Option<PathBuf>,
    pub outside_absolute_path: bool,
    pub privacy_check_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionScope {
    worktree: WorktreeMeta,
    root: PathBuf,
    source_workspace_root: PathBuf,
    repo_root: PathBuf,
    /// Of the worktree and of the main checkout.
    tops: (PathBuf, PathBuf),
}

struct PathCandidate {
    path: PathBuf,
    used_absolute_path: bool,
    remapped_from: Option<PathBuf>,
    outside_absolute_path: bool,
}

impl ExecutionScope {
    pub fn from_worktree(worktree: &WorktreeMeta) -> Self {
        let mut real = worktree.clone();
        for path in [
            &mut real.root,
            &mut real.source_workspace_root,
            &mut real.repo_root,
        ] {
            *path = normalize_existing_or_lexical(path);
        }
        let (top, main) = real.tops();
        Self {
            worktree: worktree.clone(),
            tops: (top.to_path_buf(), main.to_path_buf()),
            root: real.root,
            source_workspace_root: real.source_workspace_root,
            repo_root: real.repo_root,
        }
    }

    pub fn from_thread<T: WorktreeThread + ?Sized>(thread: &T) -> Option<Self> {
        thread.worktree().map(Self::from_worktree)
    }

    pub fn is_enforced(&self) -> bool {
        self.worktree.enforce
    }

    pub fn worktree(&self) -> &WorktreeMeta {
        &self.worktree
    }

    pub fn effective_root(&self) -> &Path {
        self.root.as_path()
    }

    pub fn effective_project_dirs(&self) -> Vec<PathBuf> {
        vec![self.root.clone()]
    }

    /// The top of the checkout. For an editor's worktree and a project in a subfolder, it is above the root.
    pub fn checkout_root(&self) -> &Path {
        &self.tops.0
    }

    /// Where the worktree has the project, with its settings and skills.
    pub fn project_dir(&self) -> PathBuf {
        let (top, main) = &self.tops;
        moved(&self.source_workspace_root, main, top).unwrap_or_else(|| self.root.clone())
    }

    /// The project's folder below the root. The root of a worktree that Refact made is the top of the
    /// repository, and the project may be in a subfolder.
    fn project_folder(&self) -> &Path {
        let folder = self.source_workspace_root.strip_prefix(&self.repo_root);
        let folder = folder.ok().filter(|_| !self.worktree.is_adopted());
        folder.unwrap_or(Path::new(""))
    }

    /// The place in the worktree of what the main checkout has at `path`. Paths are normalized.
    pub fn in_worktree(&self, path: &Path) -> Option<PathBuf> {
        let (top, main) = &self.tops;
        // The worktree may lie in the main checkout.
        match path.starts_with(top) {
            true => Some(path.to_path_buf()),
            false => moved(path, main, top),
        }
    }

    /// The place in the main checkout of a path in the worktree.
    pub fn in_main_checkout(&self, path: &Path) -> Option<PathBuf> {
        moved(path, &self.tops.0, &self.tops.1)
    }

    pub fn repo_root(&self) -> &Path {
        self.repo_root.as_path()
    }

    pub fn source_workspace_root(&self) -> &Path {
        self.source_workspace_root.as_path()
    }

    pub fn ensure_active_root(&self) -> Result<(), String> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(self.active_root_missing_error())
        }
    }

    fn active_root_missing_error(&self) -> String {
        let root = self.root.display();
        if self.worktree.is_adopted() {
            return format!(
                "This chat's worktree '{root}' no longer exists. Refact did not create it and does not restore it: whoever removed it can bring it back. Do not continue editing; tell the user."
            );
        }
        format!(
            "This chat's worktree '{root}' no longer exists; it was merged or removed. Do not continue editing; report back or ask your parent to resume you."
        )
    }

    pub fn is_engine_state_path(&self, path: &Path) -> bool {
        path.starts_with(self.source_workspace_root.join(".refact"))
    }

    pub fn resolve_path(&self, raw: &Path) -> Result<ScopedPath, String> {
        let candidate = self.candidate_for_raw_path(raw)?;
        self.finalize_candidate(raw, candidate, false, false, false)
    }

    pub fn resolve_creatable_path(&self, raw: &Path) -> Result<ScopedPath, String> {
        let candidate = self.candidate_for_raw_path(raw)?;
        self.finalize_candidate(raw, candidate, false, false, true)
    }

    pub fn resolve_existing_path(&self, raw: &Path) -> Result<ScopedPath, String> {
        let candidate = self.candidate_for_raw_path(raw)?;
        self.finalize_candidate(raw, candidate, true, false, false)
    }

    pub fn resolve_workdir(&self, raw: Option<&str>) -> Result<ScopedPath, String> {
        let raw_path = raw.map(PathBuf::from).unwrap_or_else(|| self.root.clone());
        let candidate = self.candidate_for_raw_path(&raw_path)?;
        self.finalize_candidate(&raw_path, candidate, true, true, false)
    }

    /// Where a command of the project runs: in the folder that is configured, or in the project's. One
    /// of the main checkout stands for the same one in the worktree.
    pub fn resolve_command_folder(&self, configured: Option<&str>) -> Result<ScopedPath, String> {
        let mut folder = self.project_folder().join(configured.unwrap_or_default());
        if folder.is_absolute() {
            folder = normalize_existing_or_lexical(&folder);
            if !self.is_engine_state_path(&folder) {
                folder = self.in_worktree(&folder).unwrap_or(folder);
            }
        }
        let candidate = self.candidate_for_raw_path(&folder)?;
        self.finalize_candidate(&folder, candidate, true, true, false)
    }

    fn candidate_for_raw_path(&self, raw: &Path) -> Result<PathCandidate, String> {
        self.ensure_active_root()?;
        let used_absolute_path = raw.is_absolute();
        if !used_absolute_path {
            return Ok(PathCandidate {
                path: self.root.join(raw),
                used_absolute_path,
                remapped_from: None,
                outside_absolute_path: false,
            });
        }

        let normalized_raw = normalize_existing_or_lexical(raw);
        if self.is_engine_state_path(&normalized_raw) {
            return Ok(PathCandidate {
                path: normalized_raw,
                used_absolute_path,
                remapped_from: None,
                outside_absolute_path: true,
            });
        }

        if normalized_raw.starts_with(&self.root) {
            return Ok(PathCandidate {
                path: normalized_raw,
                used_absolute_path,
                remapped_from: None,
                outside_absolute_path: false,
            });
        }

        // An editor may keep its worktrees in the project's folder.
        let is_of_project = normalized_raw.starts_with(&self.source_workspace_root)
            && !normalized_raw.starts_with(self.checkout_root());
        if let Some(path) = self.in_worktree(&normalized_raw).filter(|_| is_of_project) {
            return Ok(PathCandidate {
                path,
                used_absolute_path,
                remapped_from: Some(normalized_raw),
                outside_absolute_path: false,
            });
        }

        Ok(PathCandidate {
            path: normalized_raw,
            used_absolute_path,
            remapped_from: None,
            outside_absolute_path: true,
        })
    }

    fn finalize_candidate(
        &self,
        raw: &Path,
        candidate: PathCandidate,
        require_existing: bool,
        require_dir: bool,
        allow_missing_parent: bool,
    ) -> Result<ScopedPath, String> {
        let engine_state_path = self.is_engine_state_path(&candidate.path);
        let path =
            if allow_missing_parent && (!candidate.outside_absolute_path || engine_state_path) {
                resolve_creatable_final_path(&candidate.path)?
            } else {
                resolve_final_path(&candidate.path, require_existing)?
            };
        if require_dir && !path.is_dir() {
            return Err(format!("Path '{}' is not a directory", path.display()));
        }
        if !candidate.outside_absolute_path && !path.starts_with(&self.root) {
            return Err(format!(
                "Path '{}' escapes active worktree root '{}'",
                path.display(),
                self.root.display()
            ));
        }
        Ok(ScopedPath {
            path,
            raw: raw.to_path_buf(),
            used_absolute_path: candidate.used_absolute_path,
            remapped_from: candidate.remapped_from,
            outside_absolute_path: candidate.outside_absolute_path,
            privacy_check_required: candidate.outside_absolute_path,
        })
    }
}

fn resolve_final_path(path: &Path, require_existing: bool) -> Result<PathBuf, String> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(simplify_path(&canonical)),
        Err(e) if require_existing => Err(format!(
            "Path '{}' does not exist or cannot be resolved: {}",
            path.display(),
            e
        )),
        Err(_) => {
            let parent = path.parent().ok_or_else(|| {
                format!(
                    "Path '{}' has no parent directory to validate",
                    path.display()
                )
            })?;
            let file_name = path
                .file_name()
                .ok_or_else(|| format!("Path '{}' has no file name to create", path.display()))?;
            let parent = std::fs::canonicalize(parent).map_err(|e| {
                format!(
                    "Parent directory '{}' does not exist or cannot be resolved: {}",
                    parent.display(),
                    e
                )
            })?;
            if !parent.is_dir() {
                return Err(format!(
                    "Parent path '{}' is not a directory",
                    parent.display()
                ));
            }
            Ok(simplify_path(&parent).join(file_name))
        }
    }
}

fn resolve_creatable_final_path(path: &Path) -> Result<PathBuf, String> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Ok(simplify_path(&canonical));
    }

    let mut missing = Vec::new();
    let mut cursor = path.to_path_buf();
    while !cursor.exists() {
        let file_name = cursor
            .file_name()
            .ok_or_else(|| format!("Path '{}' has no file name to create", cursor.display()))?
            .to_os_string();
        missing.push(file_name);
        let parent = cursor.parent().ok_or_else(|| {
            format!(
                "Path '{}' has no parent directory to validate",
                cursor.display()
            )
        })?;
        cursor = parent.to_path_buf();
    }

    let mut resolved = std::fs::canonicalize(&cursor).map_err(|e| {
        format!(
            "Parent directory '{}' does not exist or cannot be resolved: {}",
            cursor.display(),
            e
        )
    })?;
    if !resolved.is_dir() {
        return Err(format!(
            "Parent path '{}' is not a directory",
            resolved.display()
        ));
    }
    resolved = simplify_path(&resolved);
    for component in missing.iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

fn normalize_existing_or_lexical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .map(|path| simplify_path(&path))
        .unwrap_or_else(|_| {
            normalize_lexical(path)
                .map(|path| simplify_path(&path))
                .unwrap_or_else(|_| simplify_path(path))
        })
}

fn simplify_path(path: &Path) -> PathBuf {
    dunce::simplified(path).to_path_buf()
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, String> {
    let mut normalized = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().map_err(|e| format!("Failed to read current dir: {}", e))?
    };

    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }

    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn make_scope(root: &Path, source_root: &Path, repo_root: &Path) -> ExecutionScope {
        ExecutionScope::from_worktree(&WorktreeMeta {
            id: "wt-1".to_string(),
            kind: "chat".to_string(),
            root: root.to_path_buf(),
            source_workspace_root: source_root.to_path_buf(),
            repo_root: repo_root.to_path_buf(),
            branch: Some("feature".to_string()),
            base_branch: Some("main".to_string()),
            base_commit: Some("base".to_string()),
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: true,
        })
    }

    fn setup_dirs() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("worktree");
        let source = temp.path().join("source");
        let outside = temp.path().join("outside");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(source.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        let root = simplify_path(&fs::canonicalize(root).unwrap());
        let source = simplify_path(&fs::canonicalize(source).unwrap());
        let outside = simplify_path(&fs::canonicalize(outside).unwrap());
        let repo = source.clone();
        (temp, root, source, repo, outside)
    }

    #[test]
    fn a_missing_folder_is_explained_by_who_created_it() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let mut scope = make_scope(&root, &source, &repo);
        fs::remove_dir_all(&root).unwrap();
        let own = scope.ensure_active_root().unwrap_err();
        assert!(own.contains("merged or removed"), "{own}");
        scope.worktree.kind = refact_core::worktree_meta::ADOPTED_WORKTREE_KIND.into();
        let adopted = scope.ensure_active_root().unwrap_err();
        assert!(adopted.contains("Refact did not create it"), "{adopted}");
        assert!(!adopted.contains("merged"), "{adopted}");
    }

    #[test]
    fn worktree_execution_scope_remaps_absolute_source_path() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        let raw = source.join("src").join("main.rs");
        let resolved = scope.resolve_existing_path(&raw).unwrap();
        assert_eq!(resolved.path, root.join("src").join("main.rs"));
        assert!(resolved.used_absolute_path);
        assert_eq!(resolved.remapped_from, Some(raw));
        assert!(!resolved.outside_absolute_path);
        assert!(!resolved.privacy_check_required);
    }

    #[test]
    fn worktree_execution_scope_keeps_engine_state_paths_literal() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        fs::create_dir_all(source.join(".refact/tasks/task")).unwrap();
        let raw = source.join(".refact/tasks/task/report.md");
        let resolved = scope.resolve_creatable_path(&raw).unwrap();
        assert_eq!(resolved.path, raw);
        assert!(resolved.outside_absolute_path);
        assert!(resolved.remapped_from.is_none());
    }

    #[test]
    fn worktree_execution_scope_marks_outside_absolute_existing_path() {
        let (_temp, root, source, repo, outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        let raw = outside.join("secret.txt");
        let resolved = scope.resolve_existing_path(&raw).unwrap();
        assert_eq!(resolved.path, raw);
        assert!(resolved.used_absolute_path);
        assert!(resolved.outside_absolute_path);
        assert!(resolved.privacy_check_required);
        assert!(resolved.remapped_from.is_none());
    }

    #[test]
    fn worktree_execution_scope_marks_outside_absolute_create_path() {
        let (_temp, root, source, repo, outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        let raw = outside.join("new.txt");
        let resolved = scope.resolve_path(&raw).unwrap();
        assert_eq!(resolved.path, raw);
        assert!(resolved.used_absolute_path);
        assert!(resolved.outside_absolute_path);
        assert!(resolved.privacy_check_required);
    }

    #[test]
    fn worktree_execution_scope_rejects_relative_traversal() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        let result = scope.resolve_path(Path::new("../escaped.txt"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("escapes active worktree"));
    }

    #[test]
    fn worktree_execution_scope_resolves_creatable_nested_path() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        let resolved = scope
            .resolve_creatable_path(Path::new("nested/new/file.rs"))
            .unwrap();
        assert_eq!(
            resolved.path,
            root.join("nested").join("new").join("file.rs")
        );
        assert!(!resolved.outside_absolute_path);
        let escaped = scope.resolve_creatable_path(Path::new("../escaped/file.rs"));
        assert!(escaped.is_err());
    }

    #[test]
    fn worktree_execution_scope_missing_root_fails_closed() {
        let (_temp, root, source, repo, _outside) = setup_dirs();
        let scope = make_scope(&root, &source, &repo);
        fs::remove_dir_all(&root).unwrap();

        let result = scope.resolve_existing_path(Path::new("src/main.rs"));
        let error = result.unwrap_err();

        assert!(error.contains("This chat's worktree"));
        assert!(error.contains("Do not continue editing"));
        assert!(error.contains(&root.to_string_lossy().to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn worktree_execution_scope_rejects_symlink_escape() {
        let (_temp, root, source, repo, outside) = setup_dirs();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let scope = make_scope(&root, &source, &repo);
        let result = scope.resolve_existing_path(Path::new("link/secret.txt"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("escapes active worktree"));
    }

    #[cfg(windows)]
    #[test]
    fn worktree_execution_scope_rejects_symlink_escape() {
        let (_temp, root, source, repo, outside) = setup_dirs();
        if std::os::windows::fs::symlink_dir(&outside, root.join("link")).is_err() {
            return;
        }
        let scope = make_scope(&root, &source, &repo);
        let result = scope.resolve_existing_path(Path::new("link").join("secret.txt").as_path());
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("escapes active worktree"));
    }
}
