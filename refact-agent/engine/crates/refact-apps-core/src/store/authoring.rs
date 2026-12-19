//! Draft authoring: journaled multi-file edit batches, draft validation and preview
//! snapshots, and the draft's difference from the active published revision.

use super::*;
use serde_json::Value;
use std::io::ErrorKind;

/// Prior bytes of an edit batch in flight, under the app's `.local`. Present only while a
/// batch is being applied; finding it later means the batch was interrupted.
const JOURNAL: &str = "draft-journal.json";
const STAGING_PREFIX: &str = "draft-staging-";
const MAX_DRAFT_EDITS: usize = 512;

/// Resource bytes on the wire: UTF-8 text as is, any other bytes as standard base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceContent {
    Text(String),
    Base64(String),
}

impl ResourceContent {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self::Text(text),
            Err(error) => {
                Self::Base64(base64::engine::general_purpose::STANDARD.encode(error.into_bytes()))
            }
        }
    }
    pub fn into_bytes(self) -> AppResult<Vec<u8>> {
        match self {
            Self::Text(text) => Ok(text.into_bytes()),
            Self::Base64(encoded) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| "invalid base64 resource content".into()),
        }
    }
}

/// One operation of a draft edit batch. A batch applies completely or not at all.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DraftEdit {
    Write {
        path: String,
        content: ResourceContent,
    },
    Delete {
        path: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftProblem {
    pub path: Option<String>,
    pub message: String,
}

/// Whether the draft passes the store's publish checks. `revision` is present whenever the
/// draft files can be read, so a draft with a broken manifest can still be repaired with a
/// batch edit against that revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftValidation {
    pub slug: String,
    pub app_id: Option<Uuid>,
    pub revision: Option<String>,
    pub active_revision: Option<String>,
    pub valid: bool,
    pub problems: Vec<DraftProblem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftChangeStatus {
    Added,
    Removed,
    Modified,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftFileChange {
    pub path: String,
    pub status: DraftChangeStatus,
    pub old_size: Option<u64>,
    pub new_size: Option<u64>,
}

/// A changed entry of a manifest list keyed by `<kind>_id`, such as a source or an action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftDeclarationChange {
    pub kind: String,
    pub id: String,
    pub status: DraftChangeStatus,
}

/// A declared permission and where it is declared: `app` or `<kind>/<id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftScopedPermission {
    pub scope: String,
    pub permission: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DraftPermissionChanges {
    pub added: Vec<DraftScopedPermission>,
    pub removed: Vec<DraftScopedPermission>,
}

/// The draft compared with the active published revision, or with nothing when the app is
/// unpublished. `requires_review` is set when publishing would declare a new permission or
/// add or change a source. Declarations never grant authority by themselves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DraftDiff {
    pub slug: String,
    pub app_id: Uuid,
    pub draft_revision: String,
    pub published_revision: Option<String>,
    pub files: Vec<DraftFileChange>,
    pub manifest_fields: Vec<String>,
    pub declarations: Vec<DraftDeclarationChange>,
    pub permissions: DraftPermissionChanges,
    pub requires_review: bool,
}

/// Resource path to new bytes, or `None` to delete it.
pub(super) type Changes = BTreeMap<String, Option<Vec<u8>>>;

/// The draft of one catalog app as an edit batch sees it.
pub(super) struct Draft {
    pub(super) dir: Dir,
    pub(super) id: Uuid,
    pub(super) revision: String,
    pub(super) files: BTreeMap<String, Vec<u8>>,
}

impl AppStore {
    /// Apply every edit or none, against the draft revision the caller last read. The
    /// resulting draft must keep the app_id and pass the publish checks.
    pub async fn edit_draft(
        &self,
        slug: &str,
        edits: Vec<DraftEdit>,
        expected_revision: &str,
    ) -> AppResult<AppRecord> {
        let (slug, expected_revision) = (slug.to_owned(), expected_revision.to_owned());
        self.transaction(move |root| {
            let changes = edit_changes(edits)?;
            edit_draft_in(root, &slug, &expected_revision, |_| Ok(changes))
        })
        .await
    }
    /// Report every publish check the draft fails, without publishing or activating it.
    pub async fn validate_draft(&self, slug: &str) -> AppResult<DraftValidation> {
        let slug = slug.to_owned();
        self.transaction(move |root| validation(root, &slug)).await
    }
    /// The validated draft bundle for previews. Nothing is published or activated.
    pub async fn draft_snapshot(
        &self,
        slug: &str,
        expected_revision: Option<&str>,
    ) -> AppResult<PublishedBundle> {
        let (slug, expected_revision) = (slug.to_owned(), expected_revision.map(str::to_owned));
        self.transaction(move |root| {
            let (record, b) = unique_with_bundle(root, &slug)?;
            if let Some(expected) = &expected_revision {
                expect(&record.revision, expected)?;
            }
            Ok(b)
        })
        .await
    }
    pub async fn draft_diff(&self, slug: &str) -> AppResult<DraftDiff> {
        let slug = slug.to_owned();
        self.transaction(move |root| diff(root, &slug)).await
    }
}

fn edit_changes(edits: Vec<DraftEdit>) -> AppResult<Changes> {
    if edits.is_empty() {
        return Err("edit batch is empty".into());
    }
    if edits.len() > MAX_DRAFT_EDITS {
        return Err(format!("edit batch exceeds {MAX_DRAFT_EDITS} operations"));
    }
    let mut changes = Changes::new();
    for edit in edits {
        let (path, content) = match edit {
            DraftEdit::Write {
                path,
                content,
            } => (path, Some(content)),
            DraftEdit::Delete {
                path,
            } => (path, None),
        };
        validate_resource_path(&path).map_err(|e| format!("{e}: {path:?}"))?;
        if changes.contains_key(&path) {
            return Err(format!("duplicate path in edit batch: {path:?}"));
        }
        let bytes = content
            .map(ResourceContent::into_bytes)
            .transpose()
            .map_err(|e| format!("{e}: {path:?}"))?;
        changes.insert(path, bytes);
    }
    Ok(changes)
}

/// The editable draft of one catalog app. Unlike `unique_with_bundle` it needs only the
/// app's identity, not a valid draft manifest, so a batch can repair a broken draft.
fn editable_draft(root: &Dir, slug: &str) -> AppResult<Draft> {
    slug_ok(slug)?;
    let others = other_slugs(root, slug)?;
    let dir = child(root, slug, false)?;
    recover_interrupted_edit(&dir)?;
    let id = identity(root, slug)?;
    if others
        .iter()
        .any(|name| identity(root, name).ok() == Some(id))
    {
        return Err("duplicate app_id".into());
    }
    let files = draft_files(&dir)?;
    Ok(Draft {
        revision: digest(&files),
        dir,
        id,
        files,
    })
}

/// Validate the draft that `plan` produces from the current one and apply it atomically.
pub(super) fn edit_draft_in(
    root: &Dir,
    slug: &str,
    expected_revision: &str,
    plan: impl FnOnce(&Draft) -> AppResult<Changes>,
) -> AppResult<AppRecord> {
    let draft = editable_draft(root, slug)?;
    expect(&draft.revision, expected_revision)?;
    let mut changes = plan(&draft)?;
    if let Some((path, _)) = changes
        .iter()
        .find(|(path, bytes)| bytes.is_none() && !draft.files.contains_key(*path))
    {
        return Err(format!("cannot delete missing resource: {path:?}"));
    }
    changes.retain(|path, bytes| draft.files.get(path) != bytes.as_ref());
    let mut next = draft.files.clone();
    for (path, bytes) in &changes {
        match bytes {
            Some(bytes) => next.insert(path.clone(), bytes.clone()),
            None => next.remove(path),
        };
    }
    if manifest_of(&next)?.app_id != draft.id {
        return Err("app_id is immutable".into());
    }
    check_path_conflicts(&next)?;
    if !changes.is_empty() {
        commit(&draft.dir, &draft.files, &changes)?;
    }
    record(root, slug)
}

/// Refuse a file set holding both `a` and `a/...`, which no directory tree can hold.
pub(super) fn check_path_conflicts(files: &BTreeMap<String, Vec<u8>>) -> AppResult<()> {
    for path in files.keys() {
        let prefix = format!("{path}/");
        if files
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(next, _)| next.starts_with(&prefix))
        {
            return Err(format!(
                "resource path is both a file and a directory: {path:?}"
            ));
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    /// Directory under `.local` holding the new contents until they are renamed into place.
    staging: String,
    /// Directories the batch may create, parents first; rollback removes them when empty.
    created_dirs: Vec<String>,
    /// Deletions first, then writes, in application order.
    entries: Vec<JournalEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalEntry {
    path: String,
    delete: bool,
    /// Standard base64 of the bytes `path` held before the batch; absent for a new file.
    previous: Option<String>,
}

impl Journal {
    fn check(&self) -> AppResult<()> {
        let staging = self
            .staging
            .strip_prefix(STAGING_PREFIX)
            .is_some_and(|id| Uuid::parse_str(id).is_ok());
        if self.version != 1 || !staging {
            return Err("invalid draft edit journal".into());
        }
        for entry in &self.entries {
            validate_resource_path(&entry.path)?;
        }
        for created in &self.created_dirs {
            validate_resource_path(&format!("{created}/entry"))?;
        }
        Ok(())
    }
}

/// Journal the prior bytes, stage the new ones, then rename them into place. Any failure
/// restores the prior draft; a crash leaves the journal for `recover_interrupted_edit`.
fn commit(dir: &Dir, current: &BTreeMap<String, Vec<u8>>, changes: &Changes) -> AppResult<()> {
    let ordered = changes
        .iter()
        .filter(|(_, bytes)| bytes.is_none())
        .chain(changes.iter().filter(|(_, bytes)| bytes.is_some()))
        .map(|(path, bytes)| (path.as_str(), bytes.as_deref()))
        .collect::<Vec<_>>();
    let journal = Journal {
        version: 1,
        staging: format!("{STAGING_PREFIX}{}", Uuid::new_v4()),
        created_dirs: missing_dirs(dir, changes)?,
        entries: ordered
            .iter()
            .map(|(path, bytes)| JournalEntry {
                path: (*path).to_owned(),
                delete: bytes.is_none(),
                previous: current
                    .get(*path)
                    .map(|b| base64::engine::general_purpose::STANDARD.encode(b)),
            })
            .collect(),
    };
    let local = child(dir, ".local", true)?;
    atomic(&local, JOURNAL, &serde_json::to_vec(&journal).map_err(err)?)?;
    let Err(error) = apply(dir, &local, &journal, &ordered).and_then(|()| finish(&local, &journal))
    else {
        return Ok(());
    };
    #[cfg(test)]
    if fault::crashed() {
        return Err(error);
    }
    match restore(dir, &journal) {
        Ok(()) => Err(error),
        Err(rollback) => Err(format!(
            "{error}; rollback incomplete, recovery pending: {rollback}"
        )),
    }
}

fn apply(
    dir: &Dir,
    local: &Dir,
    journal: &Journal,
    ordered: &[(&str, Option<&[u8]>)],
) -> AppResult<()> {
    local.create_dir(&journal.staging).map_err(err)?;
    let staging = local.open_dir_nofollow(&journal.staging).map_err(err)?;
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    for (index, (_, bytes)) in ordered.iter().enumerate() {
        if let Some(bytes) = bytes {
            let mut file = staging
                .open_with(index.to_string(), &options)
                .map_err(err)?;
            file.write_all(bytes).map_err(err)?;
            file.sync_all().map_err(err)?;
        }
    }
    let mut touched = BTreeSet::new();
    for (index, (path, bytes)) in ordered.iter().enumerate() {
        if bytes.is_none() {
            fault_point(index)?;
            let (parent_dir, leaf) = parent(dir, path, false)?;
            parent_dir.remove_file(leaf).map_err(err)?;
            touched.insert(parent_path(path));
        }
    }
    for created in &journal.created_dirs {
        let (parent_dir, leaf) = parent(dir, created, false)?;
        parent_dir.create_dir(leaf).map_err(err)?;
        touched.insert(parent_path(created));
    }
    for (index, (path, bytes)) in ordered.iter().enumerate() {
        if bytes.is_some() {
            fault_point(index)?;
            let (parent_dir, leaf) = parent(dir, path, false)?;
            // A directory this batch emptied gives way to a file of the same name.
            if parent_dir
                .symlink_metadata(leaf)
                .is_ok_and(|metadata| metadata.is_dir())
            {
                parent_dir.remove_dir(leaf).map_err(err)?;
                touched.remove(*path);
            }
            staging
                .rename(index.to_string(), &parent_dir, leaf)
                .map_err(err)?;
            touched.insert(parent_path(path));
        }
    }
    for path in touched {
        sync_dir(&open_relative(dir, path)?)?;
    }
    Ok(())
}

/// Test builds fail the commit step chosen with `fault::set`.
fn fault_point(step: usize) -> AppResult<()> {
    #[cfg(test)]
    fault::check(step)?;
    #[cfg(not(test))]
    let _ = step;
    Ok(())
}

fn finish(local: &Dir, journal: &Journal) -> AppResult<()> {
    local.remove_dir(&journal.staging).map_err(err)?;
    local.remove_file(JOURNAL).map_err(err)?;
    sync_dir(local)
}

/// Roll back an edit batch that a crash interrupted. Runs before the draft is read.
pub(super) fn recover_interrupted_edit(dir: &Dir) -> AppResult<()> {
    if !dir.try_exists(".local").map_err(err)? {
        return Ok(());
    }
    let local = child(dir, ".local", false)?;
    match local.symlink_metadata(JOURNAL) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(err(e)),
        Ok(_) => {}
    }
    let journal: Journal = serde_json::from_slice(&read_optional_limit(&local, JOURNAL, None)?)
        .map_err(|e| format!("interrupted draft edit journal unreadable: {e}"))?;
    journal.check()?;
    restore(dir, &journal)
        .map_err(|e| format!("interrupted draft edit could not be rolled back: {e}"))
}

/// Return every journaled path to its prior bytes, then drop the staging area and journal.
/// The journal stays when any step fails, so a later read retries the rollback.
fn restore(dir: &Dir, journal: &Journal) -> AppResult<()> {
    let mut errors = Vec::new();
    // Undo writes before directories this batch created are removed, then bring back
    // deleted files, which may need a directory of their name to be gone.
    for entry in journal.entries.iter().filter(|entry| !entry.delete) {
        let mut ancestor = parent_path(&entry.path);
        let mut original_file = false;
        while !ancestor.is_empty() {
            if journal
                .entries
                .iter()
                .any(|prior| prior.delete && prior.path == ancestor)
                && matches!(entry_kind(dir, ancestor)?, EntryKind::File)
            {
                original_file = true;
                break;
            }
            ancestor = parent_path(ancestor);
        }
        if !original_file {
            errors.extend(restore_entry(dir, entry).err());
        }
    }
    for created in journal.created_dirs.iter().rev() {
        errors.extend(remove_empty_dir(dir, created).err());
    }
    for entry in journal.entries.iter().filter(|entry| entry.delete) {
        errors.extend(restore_entry(dir, entry).err());
    }
    errors.extend(remove_staging(dir, &journal.staging).err());
    if let Some(error) = errors.into_iter().next() {
        return Err(error);
    }
    let local = child(dir, ".local", false)?;
    match local.remove_file(JOURNAL) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(err(e)),
    }
    sync_dir(&local)
}

fn restore_entry(dir: &Dir, entry: &JournalEntry) -> AppResult<()> {
    let Some(encoded) = &entry.previous else {
        return remove_if_present(dir, &entry.path);
    };
    let previous = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "draft edit journal holds invalid content")?;
    if read_optional_limit(dir, &entry.path, None).ok().as_deref() == Some(previous.as_slice()) {
        return Ok(());
    }
    atomic(dir, &entry.path, &previous)
}

fn remove_if_present(dir: &Dir, path: &str) -> AppResult<()> {
    let Some((parent_dir, leaf)) = existing_parent(dir, path)? else {
        return Ok(());
    };
    match parent_dir.symlink_metadata(leaf) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(err(e)),
        // A directory-to-file edit may not have reached the rename yet.
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => {
            parent_dir.remove_file(leaf).map_err(err)?;
            sync_dir(&parent_dir)
        }
    }
}

fn remove_empty_dir(dir: &Dir, path: &str) -> AppResult<()> {
    let Some((parent_dir, leaf)) = existing_parent(dir, path)? else {
        return Ok(());
    };
    match parent_dir.symlink_metadata(leaf) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(err(e)),
        Ok(metadata) if metadata.is_dir() => {
            let empty = parent_dir
                .open_dir_nofollow(leaf)
                .map_err(err)?
                .entries()
                .map_err(err)?
                .next()
                .is_none();
            if empty {
                parent_dir.remove_dir(leaf).map_err(err)?;
                sync_dir(&parent_dir)?;
            }
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

fn remove_staging(dir: &Dir, staging: &str) -> AppResult<()> {
    if !dir.try_exists(".local").map_err(err)? {
        return Ok(());
    }
    let local = child(dir, ".local", false)?;
    match local.symlink_metadata(staging) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(err(e)),
        Ok(metadata) if metadata.is_dir() => local.remove_dir_all(staging).map_err(err),
        Ok(_) => local.remove_file(staging).map_err(err),
    }
}

/// Directories a batch must create for its writes, parents first. A file the batch deletes
/// may give way to a directory of the same name.
fn missing_dirs(dir: &Dir, changes: &Changes) -> AppResult<Vec<String>> {
    let mut ancestors = BTreeSet::new();
    for (path, bytes) in changes {
        if bytes.is_some() {
            for (index, byte) in path.bytes().enumerate() {
                if byte == b'/' {
                    ancestors.insert(path[..index].to_owned());
                }
            }
        }
    }
    let mut missing: Vec<String> = Vec::new();
    for ancestor in ancestors {
        let below_missing = missing.iter().any(|created| {
            ancestor.len() > created.len()
                && ancestor.starts_with(created.as_str())
                && ancestor.as_bytes()[created.len()] == b'/'
        });
        if below_missing {
            missing.push(ancestor);
            continue;
        }
        let deleted = changes.get(&ancestor).is_some_and(Option::is_none);
        match entry_kind(dir, &ancestor)? {
            EntryKind::Dir => {}
            EntryKind::Missing => missing.push(ancestor),
            EntryKind::File if deleted => missing.push(ancestor),
            _ => {
                return Err(format!(
                    "resource directory is not a directory: {ancestor:?}"
                ))
            }
        }
    }
    Ok(missing)
}

enum EntryKind {
    Missing,
    File,
    Dir,
    Other,
}

fn entry_kind(dir: &Dir, path: &str) -> AppResult<EntryKind> {
    let Some((parent_dir, leaf)) = existing_parent(dir, path)? else {
        return Ok(EntryKind::Missing);
    };
    match parent_dir.symlink_metadata(leaf) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(EntryKind::Missing),
        Err(e) => Err(err(e)),
        Ok(metadata) if metadata.is_dir() => Ok(EntryKind::Dir),
        Ok(metadata) if metadata.is_file() => Ok(EntryKind::File),
        Ok(_) => Ok(EntryKind::Other),
    }
}

/// The parent directory of `path` when every ancestor exists. Symlinked or non-directory
/// ancestors are refused, as everywhere else in the store.
fn existing_parent<'a>(dir: &Dir, path: &'a str) -> AppResult<Option<(Dir, &'a str)>> {
    let (ancestors, leaf) = path.rsplit_once('/').unwrap_or(("", path));
    let mut current = dir.try_clone().map_err(err)?;
    for part in ancestors.split('/').filter(|part| !part.is_empty()) {
        match current.symlink_metadata(part) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(err(e)),
            Ok(metadata) if metadata.is_dir() => {
                current = current.open_dir_nofollow(part).map_err(err)?;
            }
            Ok(_) => return Err(format!("resource directory is not a directory: {path:?}")),
        }
    }
    Ok(Some((current, leaf)))
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn open_relative(dir: &Dir, path: &str) -> AppResult<Dir> {
    let mut current = dir.try_clone().map_err(err)?;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        current = child(&current, part, false)?;
    }
    Ok(current)
}

fn sync_dir(dir: &Dir) -> AppResult<()> {
    #[cfg(unix)]
    dir.open(".").map_err(err)?.sync_all().map_err(err)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn problem(problems: &mut Vec<DraftProblem>, path: Option<String>, message: String) {
    problems.push(DraftProblem {
        path,
        message,
    });
}

fn validation(root: &Dir, slug: &str) -> AppResult<DraftValidation> {
    slug_ok(slug)?;
    let others = other_slugs(root, slug)?;
    let dir = child(root, slug, false)?;
    let mut problems = Vec::new();
    if let Err(message) = recover_interrupted_edit(&dir) {
        problem(&mut problems, None, message);
    }
    let active_revision = active(&dir).unwrap_or_else(|message| {
        problem(&mut problems, None, message);
        None
    });
    let known = identity(root, slug).ok();
    let mut app_id = known;
    let files = draft_files(&dir)
        .map_err(|message| problem(&mut problems, None, message))
        .ok();
    if let Some(files) = &files {
        match checked_manifest(files) {
            Ok(manifest) => {
                if known.is_some_and(|id| id != manifest.app_id) {
                    problem(
                        &mut problems,
                        Some(MANIFEST.into()),
                        "draft app_id differs from published identity".into(),
                    );
                }
                app_id.get_or_insert(manifest.app_id);
            }
            Err((path, message)) => problem(&mut problems, path, message),
        }
    }
    match app_id {
        Some(id)
            if others
                .iter()
                .any(|name| identity(root, name).ok() == Some(id)) =>
        {
            problem(&mut problems, None, "duplicate app_id".into())
        }
        None if problems.is_empty() => problem(&mut problems, None, "no valid app identity".into()),
        _ => {}
    }
    Ok(DraftValidation {
        slug: slug.to_owned(),
        app_id,
        revision: files.as_ref().map(digest),
        active_revision,
        valid: problems.is_empty(),
        problems,
    })
}

fn diff(root: &Dir, slug: &str) -> AppResult<DraftDiff> {
    let (record, draft) = unique_with_bundle(root, slug)?;
    let published = match &record.active_revision {
        Some(revision) => {
            let b = load_revision(&child(root, slug, false)?, revision)?;
            if b.manifest.app_id != record.manifest.app_id {
                return Err("published identity mismatch".into());
            }
            Some(b)
        }
        None => None,
    };
    let empty = BTreeMap::new();
    let files = file_changes(
        published.as_ref().map_or(&empty, |b| &b.files),
        &draft.files,
    );
    let (manifest_fields, declarations, permissions) =
        manifest_changes(published.as_ref().map(|b| &b.manifest), &draft.manifest)?;
    let requires_review = !permissions.added.is_empty()
        || declarations
            .iter()
            .any(|d| d.kind == "sources" && d.status != DraftChangeStatus::Removed);
    Ok(DraftDiff {
        slug: slug.to_owned(),
        app_id: record.manifest.app_id,
        draft_revision: draft.revision,
        published_revision: record.active_revision,
        files,
        manifest_fields,
        declarations,
        permissions,
        requires_review,
    })
}

fn status<T: PartialEq>(before: Option<T>, after: Option<T>) -> Option<DraftChangeStatus> {
    match (before, after) {
        (None, Some(_)) => Some(DraftChangeStatus::Added),
        (Some(_), None) => Some(DraftChangeStatus::Removed),
        (Some(before), Some(after)) if before != after => Some(DraftChangeStatus::Modified),
        _ => None,
    }
}

fn file_changes(
    old: &BTreeMap<String, Vec<u8>>,
    new: &BTreeMap<String, Vec<u8>>,
) -> Vec<DraftFileChange> {
    old.keys()
        .chain(new.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|path| {
            let (before, after) = (old.get(path), new.get(path));
            Some(DraftFileChange {
                path: path.clone(),
                status: status(before, after)?,
                old_size: before.map(|b| b.len() as u64),
                new_size: after.map(|b| b.len() as u64),
            })
        })
        .collect()
}

type ManifestChanges = (
    Vec<String>,
    Vec<DraftDeclarationChange>,
    DraftPermissionChanges,
);

/// Compare manifests as JSON, so every list keyed by `<kind>_id` and every `permissions`
/// list is covered, including fields added to the manifest later.
fn manifest_changes(old: Option<&AppManifest>, new: &AppManifest) -> AppResult<ManifestChanges> {
    let old = match old {
        Some(manifest) => serde_json::to_value(manifest).map_err(err)?,
        None => Value::Object(Default::default()),
    };
    let new = serde_json::to_value(new).map_err(err)?;
    let (Some(old), Some(new)) = (old.as_object(), new.as_object()) else {
        return Err("manifest is not a JSON object".into());
    };
    let mut fields = Vec::new();
    let mut declarations = Vec::new();
    for key in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        let (before, after) = (old.get(key), new.get(key));
        if before == after {
            continue;
        }
        fields.push(key.clone());
        if key == "permissions" || !before.or(after).is_some_and(Value::is_array) {
            continue;
        }
        let (before, after) = (declared(key, before), declared(key, after));
        for id in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            if let Some(status) = status(before.get(id), after.get(id)) {
                declarations.push(DraftDeclarationChange {
                    kind: key.clone(),
                    id: id.clone(),
                    status,
                });
            }
        }
    }
    let (before, after) = (scoped_permissions(old), scoped_permissions(new));
    let permissions = DraftPermissionChanges {
        added: after
            .iter()
            .filter(|p| !before.contains(p))
            .cloned()
            .collect(),
        removed: before
            .iter()
            .filter(|p| !after.contains(p))
            .cloned()
            .collect(),
    };
    Ok((fields, declarations, permissions))
}

/// Entries of a manifest list by their `<kind>_id` (`sources` → `source_id`), or by
/// position for entries without one.
fn declared<'a>(kind: &str, list: Option<&'a Value>) -> BTreeMap<String, &'a Value> {
    let id_key = format!("{}_id", kind.strip_suffix('s').unwrap_or(kind));
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, item)| {
            let id = item
                .get(&id_key)
                .and_then(Value::as_str)
                .map_or_else(|| format!("#{index}"), str::to_owned);
            (id, item)
        })
        .collect()
}

fn scoped_permissions(manifest: &serde_json::Map<String, Value>) -> Vec<DraftScopedPermission> {
    let mut out = Vec::new();
    let mut push = |scope: String, list: Option<&Value>| {
        for permission in list.and_then(Value::as_array).into_iter().flatten() {
            out.push(DraftScopedPermission {
                scope: scope.clone(),
                permission: permission.clone(),
            });
        }
    };
    push("app".into(), manifest.get("permissions"));
    for (kind, list) in manifest {
        if kind == "permissions" || !list.is_array() {
            continue;
        }
        for (id, item) in declared(kind, Some(list)) {
            push(format!("{kind}/{id}"), item.get("permissions"));
        }
    }
    out
}

#[cfg(test)]
mod fault {
    use std::cell::Cell;

    thread_local! {
        /// Fail the commit step with this index; `true` also skips the rollback, as a crash would.
        static FAULT: Cell<Option<(usize, bool)>> = const { Cell::new(None) };
    }
    pub(super) fn set(fault: Option<(usize, bool)>) {
        FAULT.with(|cell| cell.set(fault));
    }
    pub(super) fn check(step: usize) -> super::AppResult<()> {
        match FAULT.with(Cell::get) {
            Some((at, _)) if at == step => Err("injected commit fault".into()),
            _ => Ok(()),
        }
    }
    pub(super) fn crashed() -> bool {
        FAULT.with(Cell::get).is_some_and(|(_, crash)| crash)
    }
}

#[cfg(test)]
mod tests {
    use super::DraftChangeStatus::{Added, Modified, Removed};
    use super::*;
    use crate::Permission;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    fn write(path: &str, text: &str) -> DraftEdit {
        DraftEdit::Write {
            path: path.into(),
            content: ResourceContent::Text(text.into()),
        }
    }
    fn delete(path: &str) -> DraftEdit {
        DraftEdit::Delete {
            path: path.into(),
        }
    }
    async fn fixture(slug: &str) -> (tempfile::TempDir, AppStore, AppRecord, PathBuf) {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        let record = store.create(slug, "Fixture").await.unwrap();
        let dir = project.path().join(".refact/apps").join(slug);
        (project, store, record, dir)
    }
    /// Every file and directory of an app outside `.local`, with file contents.
    fn tree(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn visit(base: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if rel == ".local" {
                    continue;
                }
                if path.is_dir() {
                    out.insert(rel, None);
                    visit(base, &path, out);
                } else {
                    out.insert(rel, Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(dir, dir, &mut out);
        out
    }
    /// Journal, staging and temporary entries an edit left under `.local`.
    fn leftovers(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir.join(".local")) else {
            return vec![];
        };
        entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name == JOURNAL || name.starts_with(STAGING_PREFIX) || name.starts_with(".tmp-")
            })
            .collect()
    }
    /// Deletes `ui/style.css`, then writes `README.md`, `ui/app.js` and `ui/new/deep/a.js`.
    fn four_step_batch() -> AppResult<Changes> {
        edit_changes(vec![
            write("ui/new/deep/a.js", "a();"),
            delete("ui/style.css"),
            write("ui/app.js", "changed();"),
            write("README.md", "# new"),
        ])
    }

    #[test]
    fn edit_wire_format_is_strict() {
        let edits: Vec<DraftEdit> = serde_json::from_value(json!([
            {"op": "write", "path": "ui/a.js", "content": {"text": "x"}},
            {"op": "write", "path": "assets/a.bin", "content": {"base64": "AAE="}},
            {"op": "delete", "path": "ui/b.js"},
        ]))
        .unwrap();
        let changes = edit_changes(edits).unwrap();
        assert_eq!(changes["ui/a.js"].as_deref(), Some(&b"x"[..]));
        assert_eq!(changes["assets/a.bin"].as_deref(), Some(&[0u8, 1][..]));
        assert_eq!(changes["ui/b.js"], None);
        for invalid in [
            r#"{"op":"write","path":"ui/a.js","content":{"text":"x","base64":"AA=="}}"#,
            r#"{"op":"write","path":"ui/a.js","content":"x"}"#,
            r#"{"op":"delete","path":"ui/a.js","content":{"text":"x"}}"#,
            r#"{"op":"rename","path":"ui/a.js"}"#,
            r#"{"op":"write","path":"ui/a.js"}"#,
        ] {
            assert!(
                serde_json::from_str::<DraftEdit>(invalid).is_err(),
                "accepted {invalid}"
            );
        }
        assert_eq!(
            ResourceContent::from_bytes(vec![0xff, 0]),
            ResourceContent::Base64("/wA=".into())
        );
        assert_eq!(
            ResourceContent::from_bytes(b"plain".to_vec()),
            ResourceContent::Text("plain".into())
        );
    }

    #[tokio::test]
    async fn batch_applies_every_change_against_the_expected_revision() {
        let (_project, store, created, dir) = fixture("batch").await;
        let logo = vec![0x89, b'P', b'N', b'G', 0xff, 0];
        let edited = store
            .edit_draft(
                "batch",
                vec![
                    write("ui/app.js", "console.log(1);"),
                    DraftEdit::Write {
                        path: "assets/logo.png".into(),
                        content: ResourceContent::from_bytes(logo.clone()),
                    },
                    write("ui/views/deep/panel.js", "export {};"),
                    delete("ui/style.css"),
                ],
                &created.revision,
            )
            .await
            .unwrap();
        assert_eq!(
            edited.files,
            [
                "app.json",
                "assets/logo.png",
                "ui/app.js",
                "ui/index.html",
                "ui/views/deep/panel.js"
            ]
        );
        assert_eq!(
            store.read_file("batch", "assets/logo.png").await.unwrap(),
            logo
        );
        assert_eq!(
            store.read_file("batch", "ui/app.js").await.unwrap(),
            b"console.log(1);"
        );
        assert!(!dir.join("ui/style.css").exists());
        assert!(leftovers(&dir).is_empty());

        let before = tree(&dir);
        let stale = store
            .edit_draft(
                "batch",
                vec![write("ui/app.js", "stale();")],
                &created.revision,
            )
            .await
            .unwrap_err();
        assert_eq!(stale, "revision conflict");
        assert_eq!(tree(&dir), before, "stale batch changed the draft");

        let unchanged = store
            .edit_draft(
                "batch",
                vec![write("ui/app.js", "console.log(1);")],
                &edited.revision,
            )
            .await
            .unwrap();
        assert_eq!(unchanged.revision, edited.revision);
        assert!(!dir.join(".local").join(JOURNAL).exists());
    }

    #[tokio::test]
    async fn invalid_batches_change_nothing() {
        let (_project, store, created, dir) = fixture("strict").await;
        let before = tree(&dir);
        let mut foreign = created.manifest.clone();
        foreign.app_id = Uuid::new_v4();
        let foreign = serde_json::to_string(&foreign).unwrap();
        let with_good = |edit: DraftEdit| vec![write("ui/good.js", "good();"), edit];
        let cases = [
            (
                with_good(write("../escape.js", "x")),
                "unsafe resource path",
            ),
            (
                with_good(write("ui/../app.json", "x")),
                "unsafe resource path",
            ),
            (with_good(write("/ui/abs.js", "x")), "unsafe resource path"),
            (with_good(write("ui\\win.js", "x")), "unsafe resource path"),
            (
                with_good(write("ui/.hidden.js", "x")),
                "unsafe resource path",
            ),
            (
                with_good(write("ui//double.js", "x")),
                "unsafe resource path",
            ),
            (with_good(write("C:/drive.js", "x")), "unsafe resource path"),
            (
                with_good(write("ui/ctl\u{1}.js", "x")),
                "unsafe resource path",
            ),
            (with_good(write("other/x.js", "x")), "resource must be"),
            (
                with_good(write("ui/good.js", "again")),
                "duplicate path in edit batch",
            ),
            (
                with_good(delete("ui/missing.js")),
                "cannot delete missing resource",
            ),
            (with_good(delete("app.json")), "missing app.json"),
            (
                with_good(delete("ui/index.html")),
                "missing entrypoint or icon",
            ),
            (
                with_good(write("app.json", &foreign)),
                "app_id is immutable",
            ),
            (
                with_good(write("app.json", "{\"schema_version\": 2")),
                "EOF",
            ),
            (
                with_good(write("ui/index.html/inner.js", "x")),
                "both a file and a directory",
            ),
            (
                with_good(DraftEdit::Write {
                    path: "assets/bad.bin".into(),
                    content: ResourceContent::Base64("@@".into()),
                }),
                "invalid base64",
            ),
            (vec![], "edit batch is empty"),
            (
                (0..=MAX_DRAFT_EDITS)
                    .map(|i| write(&format!("ui/{i}.js"), "x"))
                    .collect(),
                "edit batch exceeds",
            ),
        ];
        for (edits, expected) in cases {
            let error = store
                .edit_draft("strict", edits, &created.revision)
                .await
                .unwrap_err();
            assert!(error.contains(expected), "{error:?} lacks {expected:?}");
            assert_eq!(
                tree(&dir),
                before,
                "refused batch {expected:?} changed the draft"
            );
        }
        assert_eq!(
            store.get("strict").await.unwrap().revision,
            created.revision
        );
        assert!(leftovers(&dir).is_empty());
    }

    #[tokio::test]
    async fn failure_at_any_commit_step_restores_the_draft() {
        let (_project, store, created, dir) = fixture("atomic").await;
        let before = tree(&dir);
        for step in 0..4 {
            fault::set(Some((step, false)));
            let result = edit_draft_in(&store.root, "atomic", &created.revision, |_| {
                four_step_batch()
            });
            fault::set(None);
            assert_eq!(result.unwrap_err(), "injected commit fault", "step {step}");
            assert_eq!(tree(&dir), before, "failure at step {step} left changes");
            assert!(
                leftovers(&dir).is_empty(),
                "failure at step {step} left state"
            );
        }
        let applied = edit_draft_in(&store.root, "atomic", &created.revision, |_| {
            four_step_batch()
        })
        .unwrap();
        assert_eq!(
            applied.files,
            [
                "README.md",
                "app.json",
                "ui/app.js",
                "ui/index.html",
                "ui/new/deep/a.js"
            ]
        );
    }

    #[tokio::test]
    async fn interrupted_batch_is_rolled_back_before_the_draft_is_read() {
        let (_project, store, created, dir) = fixture("crash").await;
        let before = tree(&dir);
        fault::set(Some((3, true)));
        let result = edit_draft_in(&store.root, "crash", &created.revision, |_| {
            four_step_batch()
        });
        fault::set(None);
        assert_eq!(result.unwrap_err(), "injected commit fault");
        assert_ne!(tree(&dir), before, "the simulated crash applied nothing");
        assert!(!dir.join("ui/style.css").exists());
        assert!(dir.join(".local").join(JOURNAL).exists());

        let recovered = store.get("crash").await.unwrap();
        assert_eq!(recovered.revision, created.revision);
        assert_eq!(tree(&dir), before);
        assert!(leftovers(&dir).is_empty());

        // A journal that cannot be read blocks the app instead of serving a partial draft.
        std::fs::write(dir.join(".local").join(JOURNAL), b"{").unwrap();
        let error = store.get("crash").await.unwrap_err();
        assert!(error.contains("journal unreadable"), "{error}");
        let listing = store.list().await.unwrap();
        assert!(listing.apps.is_empty());
        assert_eq!(listing.diagnostics[0].slug, "crash");
    }

    #[tokio::test]
    async fn a_file_and_a_directory_trade_places_in_one_batch() {
        let (_project, store, created, dir) = fixture("swap").await;
        let before = tree(&dir);
        for step in 0..2 {
            fault::set(Some((step, false)));
            let result = edit_draft_in(&store.root, "swap", &created.revision, |_| {
                edit_changes(vec![
                    delete("ui/app.js"),
                    write("ui/app.js/main.js", "main();"),
                ])
            });
            fault::set(None);
            assert_eq!(result.unwrap_err(), "injected commit fault");
            assert_eq!(tree(&dir), before);
            assert!(leftovers(&dir).is_empty());
        }
        let nested = store
            .edit_draft(
                "swap",
                vec![delete("ui/app.js"), write("ui/app.js/main.js", "main();")],
                &created.revision,
            )
            .await
            .unwrap();
        assert!(dir.join("ui/app.js").is_dir());
        assert!(nested.files.iter().any(|path| path == "ui/app.js/main.js"));
        let before = tree(&dir);
        for step in 0..2 {
            fault::set(Some((step, false)));
            let result = edit_draft_in(&store.root, "swap", &nested.revision, |_| {
                edit_changes(vec![
                    delete("ui/app.js/main.js"),
                    write("ui/app.js", "flat"),
                ])
            });
            fault::set(None);
            assert_eq!(result.unwrap_err(), "injected commit fault");
            assert_eq!(tree(&dir), before);
            assert!(leftovers(&dir).is_empty());
        }
        let flat = store
            .edit_draft(
                "swap",
                vec![
                    delete("ui/app.js/main.js"),
                    write("ui/app.js", "'use strict';\n"),
                ],
                &nested.revision,
            )
            .await
            .unwrap();
        assert_eq!(flat.revision, created.revision);
        assert!(dir.join("ui/app.js").is_file());

        let before = tree(&dir);
        fault::set(Some((1, false)));
        let result = edit_draft_in(&store.root, "swap", &flat.revision, |_| {
            edit_changes(vec![
                delete("ui/app.js"),
                write("ui/app.js/main.js", "main();"),
            ])
        });
        fault::set(None);
        assert_eq!(result.unwrap_err(), "injected commit fault");
        assert_eq!(tree(&dir), before);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinked_resource_directories_are_never_written_through() {
        let (project, store, created, dir) = fixture("links").await;
        let outside = project.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("assets")).unwrap();
        let error = store
            .edit_draft(
                "links",
                vec![write("assets/planted.txt", "x")],
                &created.revision,
            )
            .await
            .unwrap_err();
        assert_eq!(error, "symlink resource refused");
        // The commit step refuses the link on its own as well.
        let app = child(&store.root, "links", false).unwrap();
        let changes = Changes::from([("assets/planted.txt".to_owned(), Some(b"x".to_vec()))]);
        let error = commit(&app, &BTreeMap::new(), &changes).unwrap_err();
        assert!(error.contains("not a directory"), "{error}");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        assert!(leftovers(&dir).is_empty());
    }

    #[tokio::test]
    async fn validation_reports_a_broken_draft_that_a_batch_repairs() {
        let (_project, store, created, dir) = fixture("repair").await;
        let published = store.publish("repair", &created.revision).await.unwrap();
        let valid = store.validate_draft("repair").await.unwrap();
        assert!(valid.valid, "{:?}", valid.problems);
        assert_eq!(valid.revision.as_deref(), Some(created.revision.as_str()));
        assert_eq!(
            valid.active_revision.as_deref(),
            Some(published.revision.as_str())
        );
        assert_eq!(valid.app_id, Some(created.manifest.app_id));

        std::fs::write(dir.join("app.json"), b"{\"schema_version\": 1").unwrap();
        let broken = store.validate_draft("repair").await.unwrap();
        assert!(!broken.valid);
        assert_eq!(broken.problems.len(), 1, "{:?}", broken.problems);
        assert_eq!(broken.problems[0].path.as_deref(), Some("app.json"));
        assert_eq!(broken.app_id, Some(created.manifest.app_id));
        assert!(store.get("repair").await.is_err());

        let mut manifest = created.manifest.clone();
        manifest.entrypoint = "ui/missing.html".into();
        let repaired = store
            .edit_draft(
                "repair",
                vec![write(
                    "app.json",
                    &serde_json::to_string(&manifest).unwrap(),
                )],
                broken.revision.as_deref().unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(repaired, "missing entrypoint or icon");
        std::fs::write(dir.join("app.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        let missing = store.validate_draft("repair").await.unwrap();
        assert_eq!(missing.problems[0].path.as_deref(), Some("ui/missing.html"));

        let repaired = store
            .edit_draft(
                "repair",
                vec![write(
                    "app.json",
                    &serde_json::to_string(&created.manifest).unwrap(),
                )],
                missing.revision.as_deref().unwrap(),
            )
            .await
            .unwrap();
        let fixed = store.validate_draft("repair").await.unwrap();
        assert!(fixed.valid, "{:?}", fixed.problems);
        assert_eq!(fixed.revision, Some(repaired.revision));
        assert_eq!(
            store.published("repair").await.unwrap().revision,
            published.revision,
            "validation or repair changed the published revision"
        );
    }

    #[tokio::test]
    async fn draft_snapshot_previews_without_publishing() {
        let (_project, store, created, dir) = fixture("preview").await;
        let published = store.publish("preview", &created.revision).await.unwrap();
        let draft = store
            .edit_draft(
                "preview",
                vec![write("ui/app.js", "preview();")],
                &created.revision,
            )
            .await
            .unwrap();
        let snapshot = store
            .draft_snapshot("preview", Some(&draft.revision))
            .await
            .unwrap();
        assert_eq!(snapshot.revision, draft.revision);
        assert_eq!(snapshot.files["ui/app.js"], b"preview();");
        assert_eq!(
            store
                .get("preview")
                .await
                .unwrap()
                .active_revision
                .as_deref(),
            Some(published.revision.as_str())
        );
        assert_eq!(
            store.published("preview").await.unwrap().files["ui/app.js"],
            b"'use strict';\n"
        );
        assert!(!dir
            .join(".local/revisions")
            .join(format!("{}.json", draft.revision))
            .exists());
        assert_eq!(
            store
                .draft_snapshot("preview", Some(&created.revision))
                .await
                .unwrap_err(),
            "revision conflict"
        );
        assert_eq!(
            store
                .draft_snapshot("preview", None)
                .await
                .unwrap()
                .revision,
            draft.revision
        );
    }

    #[tokio::test]
    async fn diff_reports_files_declarations_and_scoped_permissions() {
        let (_project, store, created, _dir) = fixture("diff").await;
        let unpublished = store.draft_diff("diff").await.unwrap();
        assert_eq!(unpublished.published_revision, None);
        assert_eq!(unpublished.files.len(), created.files.len());
        assert!(unpublished.files.iter().all(|f| f.status == Added));
        assert!(!unpublished.requires_review);

        let mut v1 = created.manifest.clone();
        v1.permissions = vec![Permission::Network {
            origin: "https://old.example".into(),
        }];
        v1.sources = vec![serde_json::from_value(json!({
            "source_id": "feed", "channel": "feed", "driver": {"type": "manual"},
            "permissions": [{"type": "chat_read"}],
        }))
        .unwrap()];
        let base = store
            .edit_draft(
                "diff",
                vec![write("app.json", &serde_json::to_string(&v1).unwrap())],
                &created.revision,
            )
            .await
            .unwrap();
        store.publish("diff", &base.revision).await.unwrap();

        let mut v2 = v1.clone();
        v2.permissions = vec![Permission::Network {
            origin: "https://new.example".into(),
        }];
        v2.sources.push(
            serde_json::from_value(json!({
                "source_id": "ticks", "channel": "ticks",
                "driver": {"type": "interval", "every_ms": 5000},
                "permissions": [{"type": "process"}],
            }))
            .unwrap(),
        );
        v2.actions = vec![serde_json::from_value(json!({
            "action_id": "refresh", "channel": "ui",
            "operation": {"type": "source_refresh", "source_id": "ticks"},
        }))
        .unwrap()];
        let next = store
            .edit_draft(
                "diff",
                vec![
                    write("app.json", &serde_json::to_string(&v2).unwrap()),
                    write("README.md", "# Diff"),
                    delete("ui/style.css"),
                    write("ui/app.js", "changed();"),
                ],
                &base.revision,
            )
            .await
            .unwrap();
        let diff = store.draft_diff("diff").await.unwrap();
        assert_eq!(diff.draft_revision, next.revision);
        assert_eq!(
            diff.published_revision.as_deref(),
            Some(base.revision.as_str())
        );
        let files = diff
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status, f.old_size, f.new_size))
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [
                ("README.md", Added, None, Some(6)),
                ("app.json", Modified, files[1].2, files[1].3),
                ("ui/app.js", Modified, Some(14), Some(10)),
                ("ui/style.css", Removed, Some(46), None),
            ]
        );
        assert_eq!(diff.manifest_fields, ["actions", "permissions", "sources"]);
        let declarations = diff
            .declarations
            .iter()
            .map(|d| (d.kind.as_str(), d.id.as_str(), d.status))
            .collect::<Vec<_>>();
        assert_eq!(
            declarations,
            [("actions", "refresh", Added), ("sources", "ticks", Added)]
        );
        let scoped = |scope: &str, permission: Value| DraftScopedPermission {
            scope: scope.into(),
            permission,
        };
        assert_eq!(
            diff.permissions.added,
            [
                scoped(
                    "app",
                    json!({"type": "network", "origin": "https://new.example"})
                ),
                scoped("sources/ticks", json!({"type": "process"})),
            ]
        );
        assert_eq!(
            diff.permissions.removed,
            [scoped(
                "app",
                json!({"type": "network", "origin": "https://old.example"})
            )]
        );
        assert!(diff.requires_review);

        store.publish("diff", &next.revision).await.unwrap();
        let settled = store.draft_diff("diff").await.unwrap();
        assert!(settled.files.is_empty());
        assert!(settled.manifest_fields.is_empty());
        assert!(settled.declarations.is_empty());
        assert!(settled.permissions.added.is_empty() && settled.permissions.removed.is_empty());
        assert!(!settled.requires_review);
    }
}
