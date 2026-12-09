//! The workspace root set: canonical (sorted, deduplicated) roots and the add/remove/apply edits
//! the LSP, the HTTP folder handlers and the workspace-folder tool make to it.

use std::path::PathBuf;

pub fn canonical_workspace_roots(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical = folders.to_vec();
    canonical.sort();
    canonical.dedup();
    canonical
}

pub fn workspace_roots_changed(current: &[PathBuf], next: &[PathBuf]) -> bool {
    canonical_workspace_roots(current) != canonical_workspace_roots(next)
}

pub fn add_workspace_root_to_set(folders: &mut Vec<PathBuf>, resolved: PathBuf) -> bool {
    let before = canonical_workspace_roots(folders);
    let mut next = before.clone();
    next.push(resolved);
    let next = canonical_workspace_roots(&next);
    *folders = next.clone();
    before != next
}

pub fn remove_workspace_root_from_set(folders: &mut Vec<PathBuf>, path: &PathBuf) -> bool {
    let before = canonical_workspace_roots(folders);
    let canonical_path =
        crate::files_correction::canonical_path(path.to_string_lossy().into_owned());
    let next = before
        .iter()
        .filter(|folder| *folder != &canonical_path)
        .cloned()
        .collect::<Vec<_>>();
    *folders = next.clone();
    before != next
}

pub fn apply_workspace_root_changes(
    folders: &mut Vec<PathBuf>,
    added: &[PathBuf],
    removed: &[PathBuf],
) -> bool {
    let before = canonical_workspace_roots(folders);
    let mut next = before.clone();
    next.extend_from_slice(added);
    next = canonical_workspace_roots(&next);
    for path in removed {
        let canonical_path =
            crate::files_correction::canonical_path(path.to_string_lossy().into_owned());
        next.retain(|folder| folder != &canonical_path);
    }
    next = canonical_workspace_roots(&next);
    *folders = next.clone();
    before != next
}
