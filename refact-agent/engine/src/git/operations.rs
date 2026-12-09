use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub use refact_git::operations::*;

pub fn stage_changes(
    repository: &git2::Repository,
    changes: &[crate::git::FileChange],
    abort: &Arc<AtomicBool>,
) -> Result<usize, String> {
    let result = refact_git::operations::stage_changes(repository, changes, abort);
    crate::event_bus_core::signals::workspace::git_changed();
    result
}

pub fn unstage_changes(repository: &git2::Repository, paths: &[PathBuf]) -> Result<usize, String> {
    let result = refact_git::operations::unstage_changes(repository, paths);
    crate::event_bus_core::signals::workspace::git_changed();
    result
}

pub fn commit(
    repository: &git2::Repository,
    branch: &git2::Branch,
    message: &str,
    author_name: &str,
    author_email: &str,
) -> Result<git2::Oid, String> {
    let result =
        refact_git::operations::commit(repository, branch, message, author_name, author_email);
    crate::event_bus_core::signals::workspace::git_changed();
    result
}
