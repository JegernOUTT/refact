use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use crate::chat_types::{serialize_path, deserialize_path};

pub trait WorktreeThread {
    fn worktree(&self) -> Option<&WorktreeMeta>;
}

fn default_enforce() -> bool {
    false
}

/// The place below `to` that `path` has below `from`.
pub fn moved(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let place = path.strip_prefix(from).ok()?;
    // Not `join`, which ends in a slash for the folder itself.
    Some(to.iter().chain(place).collect())
}

/// The kind of a linked worktree that somebody else created, such as an editor for one of its
/// sessions. Chats work in it, but it is not Refact's.
pub const ADOPTED_WORKTREE_KIND: &str = "adopted";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeMeta {
    pub id: String,
    pub kind: String,
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub root: PathBuf,
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub source_workspace_root: PathBuf,
    #[serde(
        serialize_with = "serialize_path",
        deserialize_with = "deserialize_path"
    )]
    pub repo_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default = "default_enforce")]
    pub enforce: bool,
}

impl WorktreeMeta {
    pub fn is_adopted(&self) -> bool {
        self.kind == ADOPTED_WORKTREE_KIND
    }

    /// The top of the checkout. The `root` of an adopted worktree is the project's folder there,
    /// which lies deeper for a project in a subfolder of its repository.
    pub fn checkout_root(&self) -> &Path {
        self.tops().0
    }

    /// The folder of the main checkout that has the files of `root`.
    pub fn copied_folder(&self) -> PathBuf {
        let (top, main) = self.tops();
        moved(&self.root, top, main).unwrap_or_else(|| self.source_workspace_root.clone())
    }

    /// The top of this checkout and of the main one, which have the same folders.
    pub fn tops(&self) -> (&Path, &Path) {
        let Ok(folder) = self.source_workspace_root.strip_prefix(&self.repo_root) else {
            return (&self.root, &self.source_workspace_root);
        };
        let depth = match self.is_adopted() {
            true => folder.components().count(),
            false => 0,
        };
        let top = self.root.ancestors().nth(depth);
        (top.unwrap_or(&self.root), &self.repo_root)
    }

    /// The branch into which the worktree is merged if nobody names one.
    pub fn default_merge_target(&self) -> Result<String, String> {
        self.base_branch
            .clone()
            .ok_or_else(|| self.no_merge_target())
    }

    /// Why there is no such branch, and how to go on.
    pub fn no_merge_target(&self) -> String {
        format!(
            "Worktree '{}' started from a commit and not from a branch, so there is no branch to merge it into by default. To go on, put the checkout that is to get the changes on a branch, for example with `git switch -c <name>`, and merge the worktree with `target_branch` set to that branch.",
            self.id
        )
    }

    /// What Refact may do with its own worktrees only, refused with a reason for people.
    pub fn ensure_owned(&self) -> Result<(), String> {
        if !self.is_adopted() {
            return Ok(());
        }
        Err(format!(
            "Refact did not create the worktree {}, so it does not merge, update or remove it. Use Git, or the program that created it.",
            self.root.display()
        ))
    }
}
