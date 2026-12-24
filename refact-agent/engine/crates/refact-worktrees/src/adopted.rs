//! Linked worktrees that somebody else created, such as an editor for one of its sessions. Chats
//! work in them as in Refact's own, but Refact never merges, moves or removes them, and keeps their
//! records while their folders are gone: whoever took a folder away may bring it back.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedWorktree {
    pub top: PathBuf,
    /// The top of the main checkout of its repository.
    pub main: PathBuf,
}

/// The linked worktree around `path`, unless its repository has no main checkout, as a bare one.
pub fn linked_worktree(path: &Path) -> Option<LinkedWorktree> {
    let repo = git2::Repository::discover(path).ok()?;
    if !repo.is_worktree() {
        return None;
    }
    let main = git2::Repository::open(repo.commondir()).ok()?;
    let top = |repo: &git2::Repository| canonicalize_existing_dir(repo.workdir()?).ok();
    Some(LinkedWorktree {
        top: top(&repo)?,
        main: top(&main)?,
    })
}

/// The same root always has the same id, so its chats find it again even after a lost record.
pub fn adopted_worktree_id(root: &Path) -> String {
    format!("{ADOPTED_WORKTREE_KIND}-{}", project_hash_for_path(root))
}

impl WorktreeService {
    /// Registers the linked worktree around `path`, which Refact did not create, or brings its record
    /// up to date, because its branch may have been switched. Writes nothing into the worktree.
    pub async fn adopt_worktree(&self, path: &Path) -> Result<WorktreeMeta, String> {
        self.adopt(path, None).await
    }

    /// `adopt_worktree` for the worktree that a chat already has. Its folder may be a leftover by now,
    /// in another worktree, which is not the chat's.
    pub async fn confirm_adopted(&self, saved: &WorktreeMeta) -> Result<WorktreeMeta, String> {
        self.adopt(&saved.root, Some(&saved.id)).await
    }

    async fn adopt(&self, path: &Path, id: Option<&str>) -> Result<WorktreeMeta, String> {
        let registry = self.load_registry_unlocked().await?;
        let meta = self.examine_adopted(path, id, &registry).await?;
        if registry.records.iter().any(|record| record.meta == meta) {
            return Ok(meta);
        }
        let guard = self.registry_write_lock().await?;
        let mut registry = self.load_registry_unlocked().await?;
        let meta = self.examine_adopted(path, id, &registry).await?;
        let now = Utc::now().to_rfc3339();
        let known = registry
            .records
            .iter_mut()
            .find(|record| record.meta.id == meta.id);
        match known {
            Some(record) => {
                record.meta = meta.clone();
                record.updated_at = now.clone();
                record.last_seen_at = Some(now);
            }
            None => registry.records.push(WorktreeRegistryRecord {
                creator_chat_id: None,
                meta: meta.clone(),
                created_at: now.clone(),
                updated_at: now.clone(),
                last_seen_at: Some(now),
                references: Vec::new(),
                last_known_status: None,
            }),
        }
        self.save_registry_unlocked(&registry, &guard).await?;
        Ok(meta)
    }

    /// The adopted worktree that a saved chat names. It stays with the chat whatever is wrong with the
    /// registry or the folder, because without it the chat would go on in the main checkout. No turn
    /// starts there before `confirm_adopted` agrees.
    pub async fn find_adopted(&self, saved: &WorktreeMeta) -> Result<WorktreeMeta, String> {
        if let Ok(registry) = self.load_registry_unlocked().await {
            let known = registry.records.into_iter().map(|record| record.meta);
            let mut adopted = known.filter(WorktreeMeta::is_adopted);
            if let Some(known) = adopted.find(|it| it.id == saved.id && it.root == saved.root) {
                return Ok(known);
            }
        }
        let is_ours = saved.source_workspace_root == self.source_workspace_root
            && is_registered_place(&self.registry_dir(), saved);
        // The registry is in the cache, which may have been emptied.
        match self.confirm_adopted(saved).await {
            Err(_) if is_ours => Ok(saved.clone()),
            confirmed => confirmed,
        }
    }

    /// Refuses a worktree that Refact did not create, before anything is done for a merge of it.
    pub async fn ensure_owned(&self, id: &str) -> Result<(), String> {
        let registry = self.load_registry_unlocked().await?;
        let mut known = registry.records.iter().map(|record| &record.meta);
        known
            .find(|meta| meta.id == id)
            .map_or(Ok(()), WorktreeMeta::ensure_owned)
    }

    async fn examine_adopted(
        &self,
        path: &Path,
        id: Option<&str>,
        registry: &WorktreeRegistry,
    ) -> Result<WorktreeMeta, String> {
        let service = self.clone();
        let examined = path.to_path_buf();
        let known = registry
            .records
            .iter()
            .map(|record| record.meta.clone())
            .collect::<Vec<_>>();
        let meta = tokio::task::spawn_blocking(move || {
            service.examine_adopted_blocking(&examined, &known)
        })
        .await
        .map_err(|e| format!("Worktree examination task failed: {e}"))??;
        if id.is_some_and(|id| id != meta.id) {
            return Err(format!(
                "'{}' is not a worktree any more, but a folder in the worktree '{}'",
                path.display(),
                meta.root.display()
            ));
        }
        Ok(meta)
    }

    fn examine_adopted_blocking(
        &self,
        path: &Path,
        known: &[WorktreeMeta],
    ) -> Result<WorktreeMeta, String> {
        let refused = |reason: &str| {
            let path = path.display();
            Err(format!(
                "Worktree path '{path}' cannot be adopted: it {reason}"
            ))
        };
        let path = match dunce::canonicalize(path) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return refused("does not exist")
            }
            Err(error) => return refused(&format!("cannot be examined: {error}")),
        };
        let repo = match git2::Repository::discover(&path) {
            Ok(repo) if repo.is_worktree() => repo,
            _ => return refused("is not in a linked Git worktree"),
        };
        let source = git::discover_repo(&self.source_workspace_root)?;
        if git::canonical_common_dir(&repo)? != git::canonical_common_dir(&source)? {
            return refused("belongs to a different repository");
        }
        let top = canonicalize_existing_dir(&git::repo_root(&repo)?)?;
        if self.source_workspace_root.starts_with(&top) {
            return refused("is the project itself");
        }
        if top.starts_with(self.cache_dir.join("worktrees")) {
            return refused("is one of Refact's own");
        }
        let repo_root = canonicalize_existing_dir(&git::repo_root(&source)?)?;
        let folder = self
            .source_workspace_root
            .strip_prefix(&repo_root)
            .map_err(|_| "The project is not in its repository")?;
        // Not `join`, which ends in a slash for a project that is the whole repository.
        let root: PathBuf = top.iter().chain(folder).collect();
        if !dunce::canonicalize(&root).is_ok_and(|real| real == root && real.is_dir()) {
            return refused(&format!("has no folder {}", folder.display()));
        }
        let branch_of =
            |repo| git::current_branch(repo).filter(|name| validate_branch_name(name).is_ok());
        let id = adopted_worktree_id(&root);
        // With a base branch, a diff starts where the worktree's branch leaves it, wherever that is
        // by then.
        let base_branch = known
            .iter()
            .find(|meta| meta.id == id)
            .and_then(|meta| meta.base_branch.clone())
            .filter(|name| source.find_branch(name, git2::BranchType::Local).is_ok())
            .or_else(|| branch_of(&source));
        let base_commit = match base_branch {
            Some(_) => None,
            None => common_ancestor(&repo, &source),
        };
        Ok(WorktreeMeta {
            id,
            kind: ADOPTED_WORKTREE_KIND.into(),
            source_workspace_root: self.source_workspace_root.clone(),
            repo_root,
            branch: branch_of(&repo),
            root,
            base_branch,
            base_commit,
            task_id: None,
            card_id: None,
            agent_id: None,
            enforce: true,
        })
    }
}

fn common_ancestor(repo: &git2::Repository, source: &git2::Repository) -> Option<String> {
    let head = |repo: &git2::Repository| repo.head().ok()?.target();
    let ancestor = source.merge_base(head(repo)?, head(source)?).ok()?;
    Some(ancestor.to_string())
}

#[cfg(test)]
#[path = "adopted_tests.rs"]
mod tests;
