//! Compare complete pack snapshots without reading files, fetching, or mutating live state.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use sha2::{Digest, Sha256};

use crate::identity::portable_component;
use crate::provenance::{
    InstalledSkill, InstalledSkillId, ProvenanceError, RequestedSelector, ResolvedRevision,
    Sha256Digest, UpdateTracking,
};

/// Entries in a bounded, contained snapshot supplied by the caller. Only regular
/// files and directories are representable; the reader must reject links and
/// other unsupported entries rather than skipping them.
#[derive(Debug, Clone, Copy)]
pub enum TreeEntry<'a> {
    Directory {
        path: &'a str,
    },
    File {
        path: &'a str,
        bytes: &'a [u8],
        executable: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryDigest {
    Directory,
    File { digest: [u8; 32], executable: bool },
}

/// Canonical in-memory manifest; does not retain file bytes. Paths use `/` and
/// exact UTF-8 spelling. Parent directories are inferred when not explicit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeSnapshot {
    entries: BTreeMap<String, EntryDigest>,
    digest: Sha256Digest,
}

impl TreeSnapshot {
    pub fn from_entries<'a>(
        entries: impl IntoIterator<Item = TreeEntry<'a>>,
    ) -> Result<Self, TreeError> {
        let mut tree = BTreeMap::new();
        let mut parents = BTreeSet::new();
        for entry in entries {
            let (path, kind) = match entry {
                TreeEntry::Directory {
                    path,
                } => (path, EntryDigest::Directory),
                TreeEntry::File {
                    path,
                    bytes,
                    executable,
                } => (
                    path,
                    EntryDigest::File {
                        digest: Sha256::digest(bytes).into(),
                        executable,
                    },
                ),
            };
            if !valid_path(path) {
                return Err(TreeError::InvalidPath);
            }
            if tree.insert(path, kind).is_some() {
                return Err(TreeError::DuplicatePath);
            }
            parents.extend(path.match_indices('/').map(|(n, _)| &path[..n]));
        }
        for parent in parents {
            if matches!(
                tree.entry(parent).or_insert(EntryDigest::Directory),
                EntryDigest::File { .. }
            ) {
                return Err(TreeError::FileIsParent);
            }
        }

        let mut hash = Sha256::new();
        hash.update(b"refact-skill-tree-v1\0");
        let mut folded_paths = BTreeSet::new();
        for (&path, entry) in &tree {
            if !folded_paths.insert(path.to_ascii_lowercase()) {
                return Err(TreeError::CaseCollision);
            }
            hash.update((path.len() as u32).to_be_bytes()); // valid_path bounds the length
            hash.update(path.as_bytes());
            match entry {
                EntryDigest::Directory => hash.update([0]),
                EntryDigest::File {
                    digest,
                    executable,
                } => {
                    hash.update([1, u8::from(*executable)]);
                    hash.update(digest);
                }
            }
        }

        Ok(Self {
            entries: tree
                .into_iter()
                .map(|(path, kind)| (path.to_owned(), kind))
                .collect(),
            digest: Sha256Digest::from_bytes(hash.finalize().into()),
        })
    }

    pub fn digest(&self) -> Sha256Digest {
        self.digest
    }
}

fn valid_path(path: &str) -> bool {
    path.len() <= 4096
        && path.split('/').all(|name| {
            !name.chars().any(|c| {
                c.is_control() || matches!(c, '\\' | ':' | '"' | '*' | '?' | '<' | '>' | '|')
            }) && portable_component(name)
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeError {
    InvalidPath,
    DuplicatePath,
    FileIsParent,
    CaseCollision,
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidPath => "invalid relative path in skill snapshot",
            Self::DuplicatePath => "duplicate path in skill snapshot",
            Self::FileIsParent => "a skill snapshot file is also a parent directory",
            Self::CaseCollision => "case-colliding paths in skill snapshot",
        })
    }
}

impl std::error::Error for TreeError {}

/// A validated selector/revision pair plus the exact resulting tree. The
/// caller still owns source verification, staging, and pack format validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedSkill {
    requested: RequestedSelector,
    resolved: ResolvedRevision,
    tree: TreeSnapshot,
}

impl StagedSkill {
    pub fn new(
        requested: RequestedSelector,
        resolved: ResolvedRevision,
        tree: TreeSnapshot,
    ) -> Result<Self, StageError> {
        requested
            .validate_resolution(&resolved)
            .map_err(StageError::Provenance)?;
        if !matches!(tree.entries.get("SKILL.md"), Some(EntryDigest::File { .. })) {
            return Err(StageError::MissingSkillFile);
        }
        Ok(Self {
            requested,
            resolved,
            tree,
        })
    }

    /// Prepare the first record for an explicit install, to be persisted only
    /// if the corresponding bytes were installed successfully. This does not
    /// check for an existing pack or authorize overwriting one.
    pub fn initial_record(&self, id: InstalledSkillId, now_ms: u64) -> InstalledSkill {
        InstalledSkill::new(
            id,
            self.requested.clone(),
            self.resolved.clone(),
            self.tree.digest(),
            now_ms,
            now_ms,
        )
        .expect("staged selector and revision were validated")
    }

    /// Explicit replacement after reviewing the installed baseline, including a changed upstream.
    pub fn replacement_record(&self, prior: &InstalledSkill, now_ms: u64) -> InstalledSkill {
        InstalledSkill::new(
            prior.id().clone(),
            self.requested.clone(),
            self.resolved.clone(),
            self.tree.digest(),
            prior.installed_at_ms(),
            now_ms.max(prior.updated_at_ms()),
        )
        .expect("validated staged selector and ordered timestamps")
    }

    pub fn requested(&self) -> &RequestedSelector {
        &self.requested
    }

    pub fn resolved(&self) -> &ResolvedRevision {
        &self.resolved
    }

    pub fn tree(&self) -> &TreeSnapshot {
        &self.tree
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageError {
    Provenance(ProvenanceError),
    MissingSkillFile,
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provenance(error) => error.fmt(f),
            Self::MissingSkillFile => f.write_str("staged skill has no root SKILL.md file"),
        }
    }
}

impl std::error::Error for StageError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateConflict {
    MissingProvenance,
    WrongInstallSlot,
    MissingLocalTree,
    SelectorMismatch,
    PinnedContentChanged,
    ResolvedContentChanged,
    ClockWentBackwards,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePlan {
    /// Replace the entire pack with the staged tree. Never overlay files.
    Replace(Box<ReplacementPlan>),
    /// Nothing should be written, including the provenance record.
    Unchanged,
    Conflict(UpdateConflict),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacementPlan {
    /// Baseline for the caller to recheck immediately before committing.
    pub expected_local_digest: Sha256Digest,
    /// Receipt for the staged bytes, preserving the original selector and timestamp.
    pub next_record: InstalledSkill,
    pub changes: TreeChanges,
}

/// A deterministic review of the whole-tree swap, not a recipe for applying
/// per-file edits. A file/directory kind change is both a removal and an addition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChanges {
    /// Parent before child, sorted by exact path.
    pub added: Vec<String>,
    /// Same-path file changes (including executable-bit changes), sorted by exact path.
    pub modified: Vec<String>,
    /// Every absent or kind-changed installed path, including directories;
    /// sorted in reverse path order (children before parents).
    pub removed: Vec<String>,
}

/// Validate the scoped receipt and the local baseline *before* staging upstream.
/// `None` means verified absence; read errors must be surfaced by the caller.
pub fn prepare_update<'a>(
    id: &InstalledSkillId,
    installed: Option<&'a InstalledSkill>,
    local: Option<&'a TreeSnapshot>,
) -> Result<UpdateBaseline<'a>, UpdateConflict> {
    use UpdateConflict::*;

    let installed = installed.ok_or(MissingProvenance)?;
    if installed.id() != id {
        return Err(WrongInstallSlot);
    }
    let local = local.ok_or(MissingLocalTree)?;
    Ok(UpdateBaseline {
        installed,
        local,
    })
}

#[derive(Debug)]
pub struct UpdateBaseline<'a> {
    installed: &'a InstalledSkill,
    local: &'a TreeSnapshot,
}

impl UpdateBaseline<'_> {
    /// The only locator a normal update may resolve. Missing receipts never
    /// reach this step, and pinned tags yield the recorded commit, not the tag.
    pub fn selector(&self) -> RequestedSelector {
        self.installed.update_selector()
    }

    /// Compare the staged pack against the actual local tree, which may have edits. `now_ms` is Unix
    /// epoch milliseconds for the proposed replacement's receipt.
    #[must_use]
    pub fn plan(&self, staged: &StagedSkill, now_ms: u64) -> UpdatePlan {
        use UpdateConflict::*;
        use UpdatePlan::*;

        let Self {
            installed,
            local,
        } = self;
        if staged.requested != self.selector() {
            return Conflict(SelectorMismatch);
        }
        let same_revision = &staged.resolved == installed.resolved();
        let same_imported_tree = staged.tree.digest() == installed.tree_digest();
        if installed.requested().tracking() == UpdateTracking::Pinned
            && (!same_revision || !same_imported_tree)
        {
            return Conflict(PinnedContentChanged);
        }
        if same_revision
            && !same_imported_tree
            && !matches!(staged.resolved, ResolvedRevision::Snapshot { .. })
        {
            return Conflict(ResolvedContentChanged);
        }
        if same_imported_tree && staged.tree.digest() == local.digest() {
            return Unchanged;
        }
        if now_ms < installed.updated_at_ms() {
            return Conflict(ClockWentBackwards);
        }

        let next_record = InstalledSkill::new(
            installed.id().clone(),
            installed.requested().clone(),
            staged.resolved.clone(),
            staged.tree.digest(),
            installed.installed_at_ms(),
            now_ms,
        )
        .expect("the staged resolution matches the floating selector and timestamps were checked");

        Replace(Box::new(ReplacementPlan {
            expected_local_digest: local.digest(),
            next_record,
            changes: changes_between(local, &staged.tree),
        }))
    }
}

fn changes_between(local: &TreeSnapshot, staged: &TreeSnapshot) -> TreeChanges {
    let mut changes = TreeChanges {
        added: vec![],
        modified: vec![],
        removed: vec![],
    };
    for (path, current) in local.entries.iter().rev() {
        match staged.entries.get(path) {
            Some(next) if same_kind(current, next) => (),
            _ => changes.removed.push(path.clone()),
        }
    }
    for (path, next) in &staged.entries {
        match local.entries.get(path) {
            Some(current) if current == next => (),
            Some(current) if same_kind(current, next) => changes.modified.push(path.clone()),
            _ => changes.added.push(path.clone()),
        }
    }
    changes
}

fn same_kind(a: &EntryDigest, b: &EntryDigest) -> bool {
    matches!(
        (a, b),
        (EntryDigest::File { .. }, EntryDigest::File { .. })
            | (EntryDigest::Directory, EntryDigest::Directory)
    )
}
