//! Workspace files, git and worktree topics (moved from `event_bus::workspace_topics`).

use std::path::Path;

use notify::event::{AccessKind, AccessMode, EventKind};
use notify::Event;

use crate::event_bus_core::keyed::ChangeSignal;

pub static FILES_CHANGED: ChangeSignal = ChangeSignal::new();
pub static GIT_CHANGED: ChangeSignal = ChangeSignal::new();
pub static WORKTREE_REGISTRY_CHANGED: ChangeSignal = ChangeSignal::new();
pub static WORKTREES_CHANGED: ChangeSignal = ChangeSignal::new();
pub static SYNC_CHANGED: ChangeSignal = ChangeSignal::new();
pub static WATCH_PLAN_CHANGED: ChangeSignal = ChangeSignal::new();

pub fn file_inventory_changed() {
    FILES_CHANGED.bump();
}

pub struct GitMutation;

impl Drop for GitMutation {
    fn drop(&mut self) {
        git_changed();
    }
}

pub struct WorktreeMutation;

impl Drop for WorktreeMutation {
    fn drop(&mut self) {
        worktrees_changed();
    }
}

pub fn git_changed() {
    GIT_CHANGED.bump();
    WORKTREES_CHANGED.bump();
    SYNC_CHANGED.bump();
}

pub fn worktrees_changed() {
    WORKTREE_REGISTRY_CHANGED.bump();
    WATCH_PLAN_CHANGED.bump();
    git_changed();
}

fn is_config_path(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".gitignore" | "indexing.yaml" | "privacy.yaml" | ".refact")
    )
}

pub fn paths_changed(event: &Event) {
    if !writes(event) {
        return;
    }
    let mut git = false;
    let mut files = false;
    for path in &event.paths {
        if path
            .file_name()
            .is_some_and(|name| name == ".git" || name == ".refact")
        {
            WATCH_PLAN_CHANGED.bump();
        }
        if path.components().any(|part| part.as_os_str() == ".git") {
            continue;
        }
        if path.components().any(|part| part.as_os_str() == ".refact") && !is_config_path(path) {
            continue;
        }
        git = true;
        files = true;
    }
    if git {
        GIT_CHANGED.bump();
    }
    if files {
        FILES_CHANGED.bump();
    }
    if event.need_rescan() {
        WATCH_PLAN_CHANGED.bump();
    }
}

pub fn writes(event: &Event) -> bool {
    event.need_rescan()
        || matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(_)
                | EventKind::Access(AccessKind::Close(AccessMode::Write))
        )
}
