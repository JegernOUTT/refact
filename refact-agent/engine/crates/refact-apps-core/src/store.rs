use crate::{AppManifest, AppState, StateScope, validate_identifier};
use cap_std::fs::{Dir, OpenOptions};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    path::{Path},
    sync::Arc,
};
use base64::Engine as _;
use uuid::Uuid;

mod authoring;
mod portable;
pub use authoring::*;
pub use portable::*;

pub type AppResult<T> = Result<T, String>;
const MAX_PROVENANCE_BYTES: usize = 4 * 1024 * 1024;
const MANIFEST: &str = "app.json";
#[cfg(unix)]
const MAX_VERIFIED_REVISIONS: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppRecord {
    pub slug: String,
    pub manifest: AppManifest,
    pub revision: String,
    pub active_revision: Option<String>,
    pub files: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppDiagnostic {
    pub slug: String,
    pub message: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppListing {
    pub apps: Vec<AppRecord>,
    pub diagnostics: Vec<AppDiagnostic>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedBundle {
    pub manifest: AppManifest,
    pub revision: String,
    pub files: BTreeMap<String, Vec<u8>>,
}
#[derive(Clone)]
pub struct AppStore {
    root: Arc<Dir>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Published revisions store each file as a base64 string. Revisions written earlier hold a
/// JSON byte array per file and remain readable.
struct EncodedBytes<'a>(&'a [u8]);
impl Serialize for EncodedBytes<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(self.0))
    }
}
#[derive(Serialize)]
struct RevisionOut<'a> {
    manifest: &'a AppManifest,
    revision: &'a str,
    files: BTreeMap<&'a str, EncodedBytes<'a>>,
}
struct StoredBytes(Vec<u8>);
impl<'de> Deserialize<'de> for StoredBytes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Bytes;
        impl<'de> serde::de::Visitor<'de> for Bytes {
            type Value = StoredBytes;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a base64 string or a byte array")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<StoredBytes, E> {
                base64::engine::general_purpose::STANDARD
                    .decode(value)
                    .map(StoredBytes)
                    .map_err(E::custom)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<StoredBytes, A::Error> {
                let mut bytes = Vec::new();
                while let Some(byte) = seq.next_element::<u8>()? {
                    bytes.push(byte);
                }
                Ok(StoredBytes(bytes))
            }
        }
        deserializer.deserialize_any(Bytes)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionIn {
    manifest: AppManifest,
    revision: String,
    files: BTreeMap<String, StoredBytes>,
}
fn encode_revision(b: &PublishedBundle) -> AppResult<Vec<u8>> {
    serde_json::to_vec(&RevisionOut {
        manifest: &b.manifest,
        revision: &b.revision,
        files: b
            .files
            .iter()
            .map(|(path, bytes)| (path.as_str(), EncodedBytes(bytes)))
            .collect(),
    })
    .map_err(err)
}
fn decode_revision(bytes: &[u8]) -> AppResult<PublishedBundle> {
    let stored: RevisionIn = serde_json::from_slice(bytes).map_err(err)?;
    Ok(PublishedBundle {
        manifest: stored.manifest,
        revision: stored.revision,
        files: stored
            .files
            .into_iter()
            .map(|(path, bytes)| (path, bytes.0))
            .collect(),
    })
}

/// A revision file as last seen on disk. Rewriting, replacing or relinking a file moves its
/// change time, which cannot be set back. Only a rewrite or replacement within the timestamp
/// tick of its verification can go unnoticed here; serving a revision always verifies the
/// whole bundle.
#[cfg(unix)]
#[derive(PartialEq, Eq, Hash)]
struct RevisionFile {
    revision: String,
    device: u64,
    inode: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
/// App identities of revision files whose whole bundle passed `load_revision`.
#[cfg(unix)]
static VERIFIED_REVISIONS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<RevisionFile, Uuid>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    /// Full draft bundle reads and full revision loads made on this thread.
    static FULL_LOADS: std::cell::Cell<[usize; 2]> = const { std::cell::Cell::new([0; 2]) };
}
#[cfg(test)]
fn count_full_load(kind: usize) {
    FULL_LOADS.with(|loads| {
        let mut value = loads.get();
        value[kind] += 1;
        loads.set(value);
    });
}

pub fn validate_resource_path(path: &str) -> AppResult<()> {
    if path.is_empty()
        || path.len() > 512
        || path.contains('\\')
        || path.contains(':')
        || path
            .split('/')
            .any(|p| p.is_empty() || p.starts_with('.') || p.bytes().any(|b| b < 32))
    {
        return Err("unsafe resource path".into());
    }
    if path != MANIFEST
        && path != "README.md"
        && !["ui/", "assets/", "sources/", "scripts/"]
            .iter()
            .any(|p| path.starts_with(p))
    {
        return Err(
            "resource must be app.json, README.md, ui/*, assets/*, sources/* or scripts/*".into(),
        );
    }
    Ok(())
}
fn slug_ok(slug: &str) -> AppResult<()> {
    validate_identifier(slug)?;
    if slug.starts_with('-') || slug.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err("slug must be lowercase and not start with '-'".into());
    }
    Ok(())
}
fn child(dir: &Dir, name: &str, create: bool) -> AppResult<Dir> {
    if create {
        match dir.create_dir(name) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(err(e)),
        }
    }
    dir.open_dir_nofollow(name).map_err(err)
}
fn read(dir: &Dir, path: &str, limit: usize) -> AppResult<Vec<u8>> {
    read_optional_limit(dir, path, Some(limit))
}
fn read_optional_limit(dir: &Dir, path: &str, limit: Option<usize>) -> AppResult<Vec<u8>> {
    let (parent, leaf) = parent(dir, path, false)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let before = parent.symlink_metadata(leaf).map_err(err)?;
    if !before.is_file() {
        return Err("not a regular file".into());
    }
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = parent.open_with(leaf, &options).map_err(err)?;
    let metadata = file.metadata().map_err(err)?;
    if !metadata.is_file() || limit.is_some_and(|limit| metadata.len() > limit as u64) {
        return Err("not a bounded regular file".into());
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err("hard-linked resources refused".into());
        }
    }
    let mut bytes = Vec::new();
    if let Some(limit) = limit {
        Read::by_ref(&mut file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(err)?;
    } else {
        file.read_to_end(&mut bytes).map_err(err)?;
    }
    if limit.is_some_and(|limit| bytes.len() > limit) {
        return Err("file exceeds limit".into());
    }
    Ok(bytes)
}
fn parent<'a>(dir: &Dir, path: &'a str, create: bool) -> AppResult<(Dir, &'a str)> {
    let mut parts = path.split('/').collect::<Vec<_>>();
    let leaf = parts.pop().ok_or("empty path")?;
    let mut current = dir.try_clone().map_err(err)?;
    for part in parts {
        current = child(&current, part, create)?;
    }
    Ok((current, leaf))
}
fn atomic(dir: &Dir, path: &str, bytes: &[u8]) -> AppResult<()> {
    let (parent, leaf) = parent(dir, path, true)?;
    let tmp = format!(".tmp-{}", Uuid::new_v4());
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let result = (|| {
        let mut file = parent.open_with(&tmp, &options).map_err(err)?;
        file.write_all(bytes).map_err(err)?;
        file.sync_all().map_err(err)?;
        drop(file);
        parent.rename(&tmp, &parent, leaf).map_err(err)?;
        // Persist the rename before reporting success on Unix.
        #[cfg(unix)]
        parent.open(".").map_err(err)?.sync_all().map_err(err)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = parent.remove_file(&tmp);
    }
    result
}
fn walk(dir: &Dir, prefix: &str, files: &mut BTreeMap<String, Vec<u8>>) -> AppResult<()> {
    if prefix.len() > 512 {
        return Err("resource nesting limit exceeded".into());
    }
    for entry in dir.entries().map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF8 resource")?;
        if prefix.is_empty() && name == ".local" {
            continue;
        }
        let path = format!("{prefix}{name}");
        let ty = entry.file_type().map_err(err)?;
        if ty.is_symlink() {
            return Err("symlink resource refused".into());
        }
        if ty.is_dir() {
            if path != "ui" && path != "assets" && path != "sources" && path != "scripts" {
                validate_resource_path(&format!("{path}/placeholder"))?;
            }
            walk(&child(dir, &name, false)?, &format!("{path}/"), files)?;
        } else {
            validate_resource_path(&path)?;
            let bytes = read_optional_limit(dir, &name, None)?;
            files.insert(path, bytes);
        }
    }
    Ok(())
}
fn digest(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hash = Sha256::new();
    for (path, bytes) in files {
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    hex::encode(hash.finalize())
}
/// Every draft resource file, refusing symlinks, hard links and unsafe paths.
fn draft_files(dir: &Dir) -> AppResult<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    walk(dir, "", &mut files)?;
    Ok(files)
}
/// The manifest of a complete draft file set, with the resource path of a failed check.
fn checked_manifest(
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<AppManifest, (Option<String>, String)> {
    let at_manifest = |message: String| (Some(MANIFEST.to_owned()), message);
    let manifest: AppManifest = serde_json::from_slice(
        files
            .get(MANIFEST)
            .ok_or_else(|| at_manifest("missing app.json".into()))?,
    )
    .map_err(|e| at_manifest(err(e)))?;
    manifest.validate().map_err(at_manifest)?;
    let missing_icon = manifest
        .icon
        .as_ref()
        .filter(|p| !p.starts_with("lucide:") && !files.contains_key(*p));
    if !files.contains_key(&manifest.entrypoint) {
        return Err((
            Some(manifest.entrypoint.clone()),
            "missing entrypoint or icon".into(),
        ));
    }
    if let Some(icon) = missing_icon {
        return Err((Some(icon.clone()), "missing entrypoint or icon".into()));
    }
    Ok(manifest)
}
fn manifest_of(files: &BTreeMap<String, Vec<u8>>) -> AppResult<AppManifest> {
    checked_manifest(files).map_err(|(_, message)| message)
}
fn bundle(dir: &Dir) -> AppResult<PublishedBundle> {
    #[cfg(test)]
    count_full_load(0);
    let files = draft_files(dir)?;
    let manifest = manifest_of(&files)?;
    Ok(PublishedBundle {
        revision: digest(&files),
        manifest,
        files,
    })
}
fn active(dir: &Dir) -> AppResult<Option<String>> {
    if !dir.try_exists(".local").map_err(err)? {
        return Ok(None);
    }
    let local = child(dir, ".local", false)?;
    if !local.try_exists("active.json").map_err(err)? {
        return Ok(None);
    }
    let value: String = serde_json::from_slice(&read(&local, "active.json", 1024)?).map_err(err)?;
    revision_ok(&value)?;
    Ok(Some(value))
}
fn revision_ok(revision: &str) -> AppResult<()> {
    if revision.len() != 64
        || !revision
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("invalid revision".into());
    }
    Ok(())
}
fn record(root: &Dir, slug: &str) -> AppResult<AppRecord> {
    record_projected(root, slug, &|_| ()).map(|(record, ())| record)
}
fn record_projected<T>(
    root: &Dir,
    slug: &str,
    project: &impl Fn(&PublishedBundle) -> T,
) -> AppResult<(AppRecord, T)> {
    record_and_bundle(root, slug).map(|(record, b)| (record, project(&b)))
}
fn record_and_bundle(root: &Dir, slug: &str) -> AppResult<(AppRecord, PublishedBundle)> {
    slug_ok(slug)?;
    let dir = child(root, slug, false)?;
    authoring::recover_interrupted_edit(&dir)?;
    let b = bundle(&dir)?;
    if b.manifest.app_id != identity(root, slug)? {
        return Err("draft app_id differs from published identity".into());
    }
    let record = AppRecord {
        slug: slug.into(),
        manifest: b.manifest.clone(),
        revision: b.revision.clone(),
        active_revision: active(&dir)?,
        files: b.files.keys().cloned().collect(),
    };
    Ok((record, b))
}
fn listing(root: &Dir) -> AppResult<AppListing> {
    listing_projected(root, &|_| ()).map(|(listing, _)| listing)
}
fn listing_projected<T>(
    root: &Dir,
    project: &impl Fn(&PublishedBundle) -> T,
) -> AppResult<(AppListing, BTreeMap<String, T>)> {
    let mut projections = BTreeMap::new();
    let mut output = AppListing::default();
    for entry in root.entries().map_err(err)? {
        let entry = entry.map_err(err)?;
        let slug = entry.file_name().to_string_lossy().into_owned();
        if slug.starts_with('.') {
            continue;
        }
        match record_projected(root, &slug, project) {
            Ok((app, projection)) => {
                projections.insert(slug.clone(), projection);
                output.apps.push(app);
            }
            Err(message) => output.diagnostics.push(AppDiagnostic {
                slug,
                message,
            }),
        }
    }
    let mut counts = BTreeMap::new();
    for entry in root.entries().map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if let Ok(id) = identity(root, &name) {
            *counts.entry(id).or_insert(0) += 1;
        }
    }
    output.apps.retain(|app| {
        if counts[&app.manifest.app_id] > 1 {
            output.diagnostics.push(AppDiagnostic {
                slug: app.slug.clone(),
                message: "duplicate app_id".into(),
            });
            false
        } else {
            true
        }
    });
    output.apps.sort_by(|a, b| a.slug.cmp(&b.slug));
    output.diagnostics.sort_by(|a, b| a.slug.cmp(&b.slug));
    projections.retain(|slug, _| output.apps.iter().any(|app| &app.slug == slug));
    Ok((output, projections))
}
fn identity(root: &Dir, slug: &str) -> AppResult<Uuid> {
    identity_and_active(root, slug).map(|(id, _)| id)
}
fn identity_and_active(root: &Dir, slug: &str) -> AppResult<(Uuid, Option<String>)> {
    slug_ok(slug)?;
    let dir = child(root, slug, false)?;
    if let Some(revision) = active(&dir)? {
        return Ok((verified_revision_identity(&dir, &revision)?, Some(revision)));
    }
    if let Ok(bytes) = read_optional_limit(&dir, MANIFEST, None) {
        if let Ok(manifest) = serde_json::from_slice::<AppManifest>(&bytes) {
            manifest.validate()?;
            return Ok((manifest.app_id, None));
        }
    }
    Err("no valid app identity".into())
}
#[cfg(unix)]
fn revision_file(dir: &Dir, revision: &str) -> AppResult<Option<RevisionFile>> {
    use cap_std::fs::MetadataExt;
    let revisions = child(&child(dir, ".local", false)?, "revisions", false)?;
    let metadata = revisions
        .symlink_metadata(format!("{revision}.json"))
        .map_err(err)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Ok(None);
    }
    Ok(Some(RevisionFile {
        revision: revision.to_owned(),
        device: metadata.dev(),
        inode: metadata.ino(),
        len: metadata.len(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }))
}
/// The app_id of an active revision. On unix the whole revision is loaded and verified only
/// when its file is new or has changed since it last passed verification. Elsewhere file
/// metadata can be set back, so every call verifies the whole revision.
fn verified_revision_identity(dir: &Dir, revision: &str) -> AppResult<Uuid> {
    revision_ok(revision)?;
    #[cfg(unix)]
    {
        let file = revision_file(dir, revision)?;
        if let Some(file) = &file {
            let verified = VERIFIED_REVISIONS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = verified.get(file) {
                return Ok(*id);
            }
        }
        let id = load_revision(dir, revision)?.manifest.app_id;
        // Remember the identity only if the file read is still the file that was stat'ed.
        if let Some(file) =
            file.filter(|file| revision_file(dir, revision).ok().flatten().as_ref() == Some(file))
        {
            let mut verified = VERIFIED_REVISIONS.lock().unwrap_or_else(|e| e.into_inner());
            if verified.len() >= MAX_VERIFIED_REVISIONS {
                verified.clear();
            }
            verified.insert(file, id);
        }
        Ok(id)
    }
    #[cfg(not(unix))]
    {
        Ok(load_revision(dir, revision)?.manifest.app_id)
    }
}
fn active_apps(
    root: &Dir,
    include: impl Fn(&Uuid) -> bool,
) -> AppResult<BTreeMap<Uuid, (String, String)>> {
    let mut seen = BTreeSet::new();
    let mut published = BTreeMap::new();
    for entry in root.entries().map_err(err)? {
        let slug = entry
            .map_err(err)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if slug.starts_with('.') {
            continue;
        }
        let Ok((id, active)) = identity_and_active(root, &slug) else {
            continue;
        };
        if include(&id) {
            if !seen.insert(id) {
                published.remove(&id);
            } else if let Some(revision) = active {
                published.insert(id, (slug, revision));
            }
        }
    }
    Ok(published)
}
fn published_identity(root: &Dir, slug: &str) -> AppResult<Uuid> {
    let id = identity(root, slug)?;
    for entry in root.entries().map_err(err)? {
        let entry = entry.map_err(err)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != slug && !name.starts_with('.') && identity(root, &name).ok() == Some(id) {
            return Err("duplicate app_id".into());
        }
    }
    Ok(id)
}
fn unique(root: &Dir, slug: &str) -> AppResult<AppRecord> {
    unique_with_bundle(root, slug).map(|(record, _)| record)
}
/// The catalog record of one app, read without loading any other app's bundle. Other apps
/// are checked only by identity, which still quarantines a duplicated app_id.
fn unique_with_bundle(root: &Dir, slug: &str) -> AppResult<(AppRecord, PublishedBundle)> {
    let others = other_slugs(root, slug)?;
    let (record, b) = record_and_bundle(root, slug)?;
    if others
        .iter()
        .any(|name| identity(root, name).ok() == Some(record.manifest.app_id))
    {
        return Err("duplicate app_id".into());
    }
    Ok((record, b))
}
/// Every catalog entry except `slug`, failing when `slug` itself is absent.
fn other_slugs(root: &Dir, slug: &str) -> AppResult<Vec<String>> {
    let mut found = false;
    let mut others = Vec::new();
    for entry in root.entries().map_err(err)? {
        let name = entry
            .map_err(err)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        if name.starts_with('.') {
            continue;
        }
        if name == slug {
            found = true;
        } else {
            others.push(name);
        }
    }
    if !found {
        return Err("app not found".into());
    }
    Ok(others)
}
/// The active published revision of one app, checked against its catalog identity.
fn published_bundle(root: &Dir, slug: &str) -> AppResult<PublishedBundle> {
    let id = published_identity(root, slug)?;
    let dir = child(root, slug, false)?;
    let b = load_revision(&dir, &active(&dir)?.ok_or("app not published")?)?;
    if b.manifest.app_id != id {
        return Err("published identity mismatch".into());
    }
    Ok(b)
}
fn guard_dataset(
    root: &Dir,
    slug: &str,
    app_id: Uuid,
    revision: &str,
    dataset_id: &str,
) -> AppResult<()> {
    let bundle = published_bundle(root, slug)?;
    if bundle.manifest.app_id != app_id {
        return Err("dataset app identity conflict".into());
    }
    expect(&bundle.revision, revision)?;
    bundle
        .manifest
        .dataset(dataset_id)
        .ok_or("undeclared dataset")?;
    Ok(())
}
fn expect(actual: &str, expected: &str) -> AppResult<()> {
    if actual != expected {
        Err("revision conflict".into())
    } else {
        Ok(())
    }
}

impl AppStore {
    pub async fn open(project_root: impl AsRef<Path>) -> AppResult<Self> {
        let path = project_root.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || {
            let project = Dir::open_ambient_dir(
                std::fs::canonicalize(path).map_err(err)?,
                cap_std::ambient_authority(),
            )
            .map_err(err)?;
            let config = child(&project, ".refact", true)?;
            let root = child(&config, "apps", true)?;
            Ok(Self {
                root: Arc::new(root),
            })
        })
        .await
        .map_err(err)?
    }
    async fn transaction<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Dir) -> AppResult<T> + Send + 'static,
    ) -> AppResult<T> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let mut options = OpenOptions::new();
            options
                .read(true)
                .write(true)
                .create(true)
                .follow(FollowSymlinks::No);
            let file = root
                .open_with(".store.lock", &options)
                .map_err(err)?
                .into_std();
            let mut lock = fd_lock::RwLock::new(file);
            let _guard = lock.write().map_err(err)?;
            op(&root)
        })
        .await
        .map_err(err)?
    }
    pub async fn list(&self) -> AppResult<AppListing> {
        self.transaction(listing).await
    }
    /// Project the exact draft bundle already read for each catalog record, under the
    /// same store transaction. Callers must return only bounded inert metadata.
    pub async fn list_projected<T: Send + 'static>(
        &self,
        project: impl Fn(&PublishedBundle) -> T + Send + 'static,
    ) -> AppResult<(AppListing, BTreeMap<String, T>)> {
        self.transaction(move |root| listing_projected(root, &project))
            .await
    }
    pub async fn published_by_id(&self, id: Uuid, expected: &str) -> AppResult<PublishedBundle> {
        let expected = expected.to_owned();
        self.transaction(move |root| {
            let (slug, revision) = active_apps(root, |candidate| *candidate == id)?
                .remove(&id)
                .ok_or("app not published")?;
            expect(&revision, &expected)?;
            let bundle = load_revision(&child(root, &slug, false)?, &revision)?;
            if bundle.manifest.app_id != id {
                return Err("published identity mismatch".into());
            }
            Ok(bundle)
        })
        .await
    }
    pub async fn list_published_projected<T: Send + 'static>(
        &self,
        project: impl Fn(&PublishedBundle) -> Option<T> + Send + 'static,
    ) -> AppResult<Vec<T>> {
        self.transaction(move |root| {
            let mut rows = Vec::new();
            for (id, (slug, revision)) in active_apps(root, |_| true)? {
                let bundle = load_revision(&child(root, &slug, false)?, &revision)?;
                if bundle.manifest.app_id != id {
                    return Err("published identity mismatch".into());
                }
                rows.extend(project(&bundle));
            }
            Ok(rows)
        })
        .await
    }
    pub async fn get(&self, slug: &str) -> AppResult<AppRecord> {
        let slug = slug.to_owned();
        self.transaction(move |r| unique(r, &slug)).await
    }
    pub async fn get_by_id(&self, app_id: Uuid) -> AppResult<AppRecord> {
        self.transaction(move |root| {
            let mut found = None;
            for entry in root.entries().map_err(err)? {
                let name = entry
                    .map_err(err)?
                    .file_name()
                    .to_string_lossy()
                    .into_owned();
                if name.starts_with('.') || identity(root, &name).ok() != Some(app_id) {
                    continue;
                }
                if found.is_some() {
                    return Err("duplicate app_id".into());
                }
                let app = match record(root, &name) {
                    Ok(app) => app,
                    Err(_) => {
                        let dir = child(root, &name, false)?;
                        let revision = active(&dir)?.ok_or("invalid unpublished draft")?;
                        let b = load_revision(&dir, &revision)?;
                        AppRecord {
                            slug: name,
                            manifest: b.manifest,
                            revision: revision.clone(),
                            active_revision: Some(revision),
                            files: b.files.into_keys().collect(),
                        }
                    }
                };
                found = Some(app);
            }
            found.ok_or("app not found".into())
        })
        .await
    }
    /// Run a nonblocking view cut under the existing store transaction.
    pub async fn with_active_app_revisions<T: Send + 'static>(
        &self,
        ids: BTreeSet<Uuid>,
        cut: impl FnOnce(&BTreeMap<Uuid, String>) -> T + Send + 'static,
    ) -> AppResult<T> {
        if ids.is_empty() {
            return Ok(cut(&BTreeMap::new()));
        }
        self.transaction(move |root| {
            let revisions = active_apps(root, |id| ids.contains(id))?
                .into_iter()
                .map(|(id, (_, revision))| (id, revision))
                .collect();
            Ok(cut(&revisions))
        })
        .await
    }
    pub async fn create(&self, slug: &str, name: &str) -> AppResult<AppRecord> {
        let slug = slug.to_owned();
        let name = name.to_owned();
        self.transaction(move |root| {
            slug_ok(&slug)?;
            // Built from JSON so every optional manifest field takes its declared default.
            let manifest: AppManifest = serde_json::from_value(serde_json::json!({
                "schema_version": 1,
                "app_id": Uuid::new_v4(),
                "name": name,
                "entrypoint": "ui/index.html",
            }))
            .map_err(err)?;
            manifest.validate()?;
            let files = BTreeMap::from([
                (MANIFEST.into(), serde_json::to_vec_pretty(&manifest).map_err(err)?),
                ("ui/index.html".into(), b"<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><link rel=\"stylesheet\" href=\"style.css\"></head><body><main id=\"app\">New app</main><script src=\"app.js\"></script></body></html>".to_vec()),
                ("ui/style.css".into(), b"body { font-family: system-ui; margin: 1rem; }".to_vec()),
                ("ui/app.js".into(), b"'use strict';\n".to_vec()),
            ]);
            install(root, &slug, &files)?; record(root, &slug)
        }).await
    }
    pub async fn read_file(&self, slug: &str, path: &str) -> AppResult<Vec<u8>> {
        let slug = slug.to_owned();
        let path = path.to_owned();
        self.transaction(move |root| {
            unique(root, &slug)?;
            validate_resource_path(&path)?;
            read_optional_limit(&child(root, &slug, false)?, &path, None)
        })
        .await
    }
    pub async fn write_file(
        &self,
        slug: &str,
        path: &str,
        bytes: Vec<u8>,
        expected_revision: &str,
    ) -> AppResult<AppRecord> {
        let slug = slug.to_owned();
        let path = path.to_owned();
        let expected_revision = expected_revision.to_owned();
        self.transaction(move |root| {
            let (app, mut b) = unique_with_bundle(root, &slug)?;
            expect(&app.revision, &expected_revision)?;
            validate_resource_path(&path)?;
            let dir = child(root, &slug, false)?;
            b.files.insert(path.clone(), bytes);
            let manifest: AppManifest = serde_json::from_slice(&b.files[MANIFEST]).map_err(err)?;
            manifest.validate()?;
            if manifest.app_id != app.manifest.app_id {
                return Err("app_id is immutable".into());
            }
            if !b.files.contains_key(&manifest.entrypoint)
                || manifest
                    .icon
                    .as_ref()
                    .is_some_and(|p| !p.starts_with("lucide:") && !b.files.contains_key(p))
            {
                return Err("missing entrypoint or icon".into());
            }
            atomic(&dir, &path, &b.files[&path])?;
            record(root, &slug)
        })
        .await
    }
    pub async fn delete_file(
        &self,
        slug: &str,
        path: &str,
        expected_revision: &str,
    ) -> AppResult<AppRecord> {
        let (slug, path, expected_revision) = (
            slug.to_owned(),
            path.to_owned(),
            expected_revision.to_owned(),
        );
        self.transaction(move |root| {
            let app = unique(root, &slug)?;
            expect(&app.revision, &expected_revision)?;
            validate_resource_path(&path)?;
            if path == MANIFEST
                || path == app.manifest.entrypoint
                || app.manifest.icon.as_deref() == Some(&path)
            {
                return Err("cannot remove manifest, entrypoint or icon".into());
            }
            let dir = child(root, &slug, false)?;
            let (parent, leaf) = parent(&dir, &path, false)?;
            parent.remove_file(leaf).map_err(err)?;
            #[cfg(unix)]
            parent.open(".").map_err(err)?.sync_all().map_err(err)?;
            record(root, &slug)
        })
        .await
    }
    pub async fn rename(
        &self,
        slug: &str,
        new_slug: &str,
        expected_revision: &str,
    ) -> AppResult<AppRecord> {
        let (slug, new_slug, expected_revision) = (
            slug.to_owned(),
            new_slug.to_owned(),
            expected_revision.to_owned(),
        );
        self.transaction(move |root| {
            let app = unique(root, &slug)?;
            expect(&app.revision, &expected_revision)?;
            slug_ok(&new_slug)?;
            if root.try_exists(&new_slug).map_err(err)? {
                return Err("destination exists".into());
            }
            root.rename(&slug, root, &new_slug).map_err(err)?;
            record(root, &new_slug)
        })
        .await
    }
    pub async fn clone_app(&self, slug: &str, new_slug: &str) -> AppResult<AppRecord> {
        let (slug, new_slug) = (slug.to_owned(), new_slug.to_owned());
        self.transaction(move |root| {
            unique(root, &slug)?;
            slug_ok(&new_slug)?;
            let mut b = bundle(&child(root, &slug, false)?)?;
            b.manifest.app_id = Uuid::new_v4();
            b.files.insert(
                MANIFEST.into(),
                serde_json::to_vec_pretty(&b.manifest).map_err(err)?,
            );
            install(root, &new_slug, &b.files)?;
            record(root, &new_slug)
        })
        .await
    }
    pub async fn archive(&self, slug: &str, expected_revision: &str) -> AppResult<String> {
        let (slug, expected_revision) = (slug.to_owned(), expected_revision.to_owned());
        self.transaction(move |root| {
            let app = unique(root, &slug)?;
            expect(&app.revision, &expected_revision)?;
            let archives = child(root, ".archives", true)?;
            let id = Uuid::new_v4().to_string();
            root.rename(&slug, &archives, &id).map_err(err)?;
            Ok(id)
        })
        .await
    }
    pub async fn remove(&self, slug: &str, expected_revision: &str) -> AppResult<()> {
        // Detach atomically before recursive deletion so interrupted removal cannot leave a half-valid app.
        let id = self.archive(slug, expected_revision).await?;
        self.transaction(move |root| {
            child(root, ".archives", false)?
                .remove_dir_all(id)
                .map_err(err)
        })
        .await
    }
    pub async fn publish(&self, slug: &str, expected_revision: &str) -> AppResult<PublishedBundle> {
        let (slug, expected_revision) = (slug.to_owned(), expected_revision.to_owned());
        self.transaction(move |root| {
            let (app, b) = unique_with_bundle(root, &slug)?;
            expect(&app.revision, &expected_revision)?;
            let dir = child(root, &slug, false)?;
            let local = child(&dir, ".local", true)?;
            let revisions = child(&local, "revisions", true)?;
            let name = format!("{}.json", b.revision);
            if revisions.try_exists(&name).map_err(err)? {
                let old = load_revision(&dir, &b.revision)?;
                if old.files != b.files {
                    return Err("immutable revision collision".into());
                }
            } else {
                atomic(&revisions, &name, &encode_revision(&b)?)?;
            }
            atomic(
                &local,
                "active.json",
                &serde_json::to_vec(&b.revision).map_err(err)?,
            )?;
            Ok(b)
        })
        .await
    }
    pub async fn published(&self, slug: &str) -> AppResult<PublishedBundle> {
        let slug = slug.to_owned();
        self.transaction(move |root| published_bundle(root, &slug))
            .await
    }
    pub async fn rollback(
        &self,
        slug: &str,
        revision: &str,
        expected_active: Option<&str>,
    ) -> AppResult<PublishedBundle> {
        let (slug, revision, expected_active) = (
            slug.to_owned(),
            revision.to_owned(),
            expected_active.map(str::to_owned),
        );
        self.transaction(move |root| {
            let id = published_identity(root, &slug)?;
            let dir = child(root, &slug, false)?;
            if active(&dir)? != expected_active {
                return Err("active revision conflict".into());
            }
            let b = load_revision(&dir, &revision)?;
            if b.manifest.app_id != id {
                return Err("revision identity mismatch".into());
            }
            atomic(
                &child(&dir, ".local", false)?,
                "active.json",
                &serde_json::to_vec(&revision).map_err(err)?,
            )?;
            Ok(b)
        })
        .await
    }
    pub async fn write_provenance(
        &self,
        slug: &str,
        expected_revision: u64,
        value: serde_json::Value,
    ) -> AppResult<AppState> {
        let slug = slug.to_owned();
        self.transaction(move |root| {
            published_identity(root, &slug)?;
            let dir = child(root, &slug, false)?;
            let local = child(&dir, ".local", true)?;
            let old: AppState = if local.try_exists("provenance.json").map_err(err)? {
                serde_json::from_slice(&read(&local, "provenance.json", MAX_PROVENANCE_BYTES)?)
                    .map_err(err)?
            } else {
                AppState::default()
            };
            if old.revision != expected_revision {
                return Err("provenance revision conflict".into());
            }
            let next = AppState {
                revision: old
                    .revision
                    .checked_add(1)
                    .ok_or("provenance revision overflow")?,
                value,
            };
            let bytes = serde_json::to_vec(&next).map_err(err)?;
            if bytes.len() > MAX_PROVENANCE_BYTES {
                return Err("provenance exceeds limit".into());
            }
            atomic(&local, "provenance.json", &bytes)?;
            Ok(next)
        })
        .await
    }

    /// One dataset document; a dataset never written reads as the empty revision 0.
    pub async fn read_dataset(
        &self,
        slug: &str,
        app_id: Uuid,
        published_revision: &str,
        scope: crate::DatasetScope,
        dataset_id: &str,
    ) -> AppResult<crate::DatasetDocument> {
        let (slug, dataset_id) = (slug.to_owned(), dataset_id.to_owned());
        let revision = published_revision.to_owned();
        self.transaction(move |root| {
            guard_dataset(root, &slug, app_id, &revision, &dataset_id)?;
            let path = crate::dataset_document_path(&scope, &dataset_id)?;
            dataset_document(&child(root, &slug, false)?, &path)
        })
        .await
    }
    /// Read one dataset document and, when `op` returns a successor, write it under the same
    /// transaction. The successor must advance the document revision by exactly one.
    pub async fn update_dataset<T: Send + 'static>(
        &self,
        slug: &str,
        app_id: Uuid,
        published_revision: &str,
        scope: crate::DatasetScope,
        dataset_id: &str,
        op: impl FnOnce(&crate::DatasetDocument) -> AppResult<(Option<crate::DatasetDocument>, T)>
            + Send
            + 'static,
    ) -> AppResult<T> {
        let (slug, dataset_id) = (slug.to_owned(), dataset_id.to_owned());
        let revision = published_revision.to_owned();
        self.transaction(move |root| {
            guard_dataset(root, &slug, app_id, &revision, &dataset_id)?;
            let path = crate::dataset_document_path(&scope, &dataset_id)?;
            let dir = child(root, &slug, false)?;
            let old = dataset_document(&dir, &path)?;
            let (next, output) = op(&old)?;
            if let Some(next) = next {
                let bytes = next.encode_successor(&old)?;
                atomic(&child(&dir, ".local", true)?, &path, &bytes)?;
            }
            Ok(output)
        })
        .await
    }

    pub async fn read_state(&self, slug: &str, scope: StateScope) -> AppResult<AppState> {
        let slug = slug.to_owned();
        self.transaction(move |root| {
            published_identity(root, &slug)?;
            state(&child(root, &slug, false)?, &scope)
        })
        .await
    }
    pub async fn write_state(
        &self,
        slug: &str,
        scope: StateScope,
        expected_revision: u64,
        value: serde_json::Value,
    ) -> AppResult<AppState> {
        let slug = slug.to_owned();
        self.transaction(move |root| {
            published_identity(root, &slug)?;
            let dir = child(root, &slug, false)?;
            let old = state(&dir, &scope)?;
            if old.revision != expected_revision {
                return Err("state revision conflict".into());
            }
            let result = AppState {
                revision: old
                    .revision
                    .checked_add(1)
                    .ok_or("state revision overflow")?,
                value,
            };
            let bytes = serde_json::to_vec(&result).map_err(err)?;
            atomic(&child(&dir, ".local", true)?, &state_path(&scope), &bytes)?;
            Ok(result)
        })
        .await
    }
}
fn install(root: &Dir, slug: &str, files: &BTreeMap<String, Vec<u8>>) -> AppResult<()> {
    if root.try_exists(slug).map_err(err)? {
        return Err("destination exists".into());
    }
    let staging = format!(".staging-{}", Uuid::new_v4());
    root.create_dir(&staging).map_err(err)?;
    let result = (|| {
        let dir = child(root, &staging, false)?;
        for (path, bytes) in files {
            atomic(&dir, path, bytes)?;
        }
        drop(dir);
        root.rename(&staging, root, slug).map_err(err)
    })();
    if result.is_err() {
        let _ = root.remove_dir_all(staging);
    }
    result
}
fn load_revision(dir: &Dir, revision: &str) -> AppResult<PublishedBundle> {
    #[cfg(test)]
    count_full_load(1);
    revision_ok(revision)?;
    let revisions = child(&child(dir, ".local", false)?, "revisions", false)?;
    let b = decode_revision(&read_optional_limit(
        &revisions,
        &format!("{revision}.json"),
        None,
    )?)?;
    if b.revision != revision || digest(&b.files) != revision {
        return Err("revision integrity failure".into());
    }
    b.manifest.validate()?;
    let stored: AppManifest =
        serde_json::from_slice(b.files.get(MANIFEST).ok_or("revision manifest absent")?)
            .map_err(err)?;
    if serde_json::to_value(&stored).map_err(err)?
        != serde_json::to_value(&b.manifest).map_err(err)?
    {
        return Err("revision manifest mismatch".into());
    }
    for path in b.files.keys() {
        validate_resource_path(path)?;
    }
    if !b.files.contains_key(&b.manifest.entrypoint) {
        return Err("invalid revision bundle".into());
    }
    Ok(b)
}
fn dataset_document(dir: &Dir, path: &str) -> AppResult<crate::DatasetDocument> {
    if !dir.try_exists(".local").map_err(err)? {
        return Ok(Default::default());
    }
    let local = child(dir, ".local", false)?;
    if !local.try_exists(path).map_err(err)? {
        return Ok(Default::default());
    }
    crate::DatasetDocument::decode(&read(&local, path, crate::MAX_DATASET_DOCUMENT_BYTES)?)
}
fn state_path(scope: &StateScope) -> String {
    match scope {
        StateScope::Shared => "state/shared.json".into(),
        StateScope::Standalone => "state/standalone.json".into(),
        StateScope::Binding {
            binding_id,
        } => format!("state/binding-{binding_id}.json"),
    }
}
fn state(dir: &Dir, scope: &StateScope) -> AppResult<AppState> {
    if !dir.try_exists(".local").map_err(err)? {
        return Ok(AppState::default());
    }
    let local = child(dir, ".local", false)?;
    let path = state_path(scope);
    if !local.try_exists(&path).map_err(err)? {
        return Ok(AppState::default());
    }
    serde_json::from_slice(&read_optional_limit(&local, &path, None)?).map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take_full_loads() -> [usize; 2] {
        FULL_LOADS.with(|loads| loads.replace([0; 2]))
    }

    #[test]
    fn revision_files_decode_from_base64_strings_or_legacy_byte_arrays() {
        let decode = |files: serde_json::Value| {
            decode_revision(
                &serde_json::to_vec(&serde_json::json!({
                    "manifest": {"schema_version": 1, "app_id": Uuid::new_v4(), "name": "x"},
                    "revision": "r",
                    "files": files,
                }))
                .unwrap(),
            )
        };
        let decoded = decode(serde_json::json!({"a": "aGk=", "b": [104, 105]})).unwrap();
        assert_eq!(decoded.files["a"], b"hi");
        assert_eq!(decoded.files["b"], b"hi");
        for invalid in [
            serde_json::json!({"a": "not base64!"}),
            serde_json::json!({"a": [256]}),
            serde_json::json!({"a": 5}),
        ] {
            assert!(decode(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn one_app_operation_does_not_load_other_apps() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        for slug in ["alpha", "beta", "target"] {
            let app = store.create(slug, slug).await.unwrap();
            store.publish(slug, &app.revision).await.unwrap();
        }
        let root = store.root.clone();
        listing(&root).unwrap();
        take_full_loads();

        unique(&root, "target").unwrap();
        let [drafts, revisions] = take_full_loads();
        assert_eq!(drafts, 1, "unique read another app's draft");
        published_identity(&root, "target").unwrap();
        identity_and_active(&root, "alpha").unwrap();
        let [later_drafts, later_revisions] = take_full_loads();
        assert_eq!(later_drafts, 0);
        // Only unix remembers verified revisions; elsewhere identity verifies every time.
        #[cfg(unix)]
        assert_eq!(
            [revisions, later_revisions],
            [0, 0],
            "revisions loaded again"
        );
        #[cfg(not(unix))]
        let _ = (revisions, later_revisions);
    }

    #[tokio::test]
    async fn large_bundle_roundtrips_after_reopen() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        let app = store.create("large", "Large").await.unwrap();
        let path = "assets/data.bin";
        let data = vec![0xff; 20 * 1024 * 1024 + 1];
        let draft = store
            .write_file("large", path, data.clone(), &app.revision)
            .await
            .unwrap();
        assert!(
            store.read_file("large", path).await.unwrap() == data,
            "draft bytes changed"
        );

        let published = store.publish("large", &draft.revision).await.unwrap();
        assert_eq!(published.revision, draft.revision);
        drop(published);
        drop(store);

        let reopened = AppStore::open(project.path()).await.unwrap();
        let restored = reopened.published("large").await.unwrap();
        assert_eq!(restored.revision, draft.revision);
        assert!(restored.files[path] == data, "published bytes changed");
    }

    #[tokio::test]
    async fn bundle_with_many_files_can_be_saved_and_published() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        let app = store.create("many", "Many").await.unwrap();
        let assets = project.path().join(".refact/apps/many/assets");
        std::fs::create_dir(&assets).unwrap();
        for i in 0..512 - app.files.len() {
            std::fs::write(assets.join(format!("{i}.txt")), b"hello").unwrap();
        }
        let draft = store.get("many").await.unwrap();
        assert_eq!(draft.files.len(), 512);

        let path = "assets/last.txt";
        let draft = store
            .write_file("many", path, b"last".to_vec(), &draft.revision)
            .await
            .unwrap();
        assert_eq!(draft.files.len(), 513);
        store.publish("many", &draft.revision).await.unwrap();
        let published = store.published("many").await.unwrap();
        assert_eq!(published.revision, draft.revision);
        assert_eq!(published.files.len(), 513);
        assert_eq!(published.files[path], b"last");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn state_symlink_is_refused_for_read_and_write() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        store.create("links", "Links").await.unwrap();
        store
            .write_state(
                "links",
                StateScope::Standalone,
                0,
                serde_json::json!("safe"),
            )
            .await
            .unwrap();
        let path = project
            .path()
            .join(".refact/apps/links/.local/state/standalone.json");
        let outside = project.path().join("outside.json");
        std::fs::write(&outside, br#"{"revision":1,"value":"outside"}"#).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(store
            .read_state("links", StateScope::Standalone)
            .await
            .is_err());
        assert!(store
            .write_state("links", StateScope::Standalone, 1, serde_json::Value::Null)
            .await
            .is_err());
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            br#"{"revision":1,"value":"outside"}"#
        );
    }

    #[tokio::test]
    async fn large_state_roundtrips_after_reopen_and_obeys_cas() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        store.create("large", "Large").await.unwrap();
        let value = serde_json::json!({"data": "x".repeat(4 * 1024 * 1024 + 1)});
        let written = store
            .write_state("large", StateScope::Standalone, 0, value.clone())
            .await
            .unwrap();
        assert_eq!(written.revision, 1);
        drop(store);
        let store = AppStore::open(project.path()).await.unwrap();
        let loaded = store
            .read_state("large", StateScope::Standalone)
            .await
            .unwrap();
        assert_eq!(loaded.value, value);
        assert_eq!(loaded.revision, 1);
        assert!(store
            .write_state("large", StateScope::Standalone, 0, serde_json::Value::Null)
            .await
            .is_err());
        assert_eq!(
            store
                .read_state("large", StateScope::Standalone)
                .await
                .unwrap()
                .value,
            value
        );
    }

    #[tokio::test]
    async fn named_icons_publish_without_files_but_resource_icons_must_exist() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        let created = store.create("icons", "Icons").await.unwrap();
        let mut manifest = created.manifest.clone();
        manifest.icon = Some("lucide:timer".into());
        let record = store
            .write_file(
                "icons",
                "app.json",
                serde_json::to_vec(&manifest).unwrap(),
                &created.revision,
            )
            .await
            .unwrap();
        let published = store.publish("icons", &record.revision).await.unwrap();
        assert_eq!(published.manifest.icon.as_deref(), Some("lucide:timer"));
        assert!(!published.files.contains_key("lucide:timer"));
        manifest.icon = Some("assets/missing.svg".into());
        let failure = store
            .write_file(
                "icons",
                "app.json",
                serde_json::to_vec(&manifest).unwrap(),
                &record.revision,
            )
            .await
            .unwrap_err();
        assert_eq!(failure, "missing entrypoint or icon");
        assert_eq!(
            store.published("icons").await.unwrap().revision,
            published.revision
        );
    }

    #[tokio::test]
    async fn dataset_documents_persist_only_direct_successors() {
        use crate::{DatasetDocument, DatasetScope, StoredRow};
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        let draft = store.create("data", "Data").await.unwrap();
        let id = draft.manifest.app_id;
        let manifest = crate::test_explorer_manifest(id, "Data").unwrap();
        let draft = store
            .write_file(
                "data",
                "app.json",
                serde_json::to_vec(&manifest).unwrap(),
                &draft.revision,
            )
            .await
            .unwrap();
        let published = store.publish("data", &draft.revision).await.unwrap();
        let rev = published.revision.as_str();
        let scope = DatasetScope::Standalone;
        assert!(store
            .read_dataset("data", Uuid::new_v4(), rev, scope, "tests")
            .await
            .unwrap_err()
            .contains("identity conflict"));
        assert!(store
            .read_dataset("data", id, rev, scope, "other")
            .await
            .unwrap_err()
            .contains("undeclared"));
        let stale = store
            .update_dataset(
                "data",
                id,
                "outdated",
                scope,
                "tests",
                |_| -> AppResult<(Option<DatasetDocument>, ())> { panic!("stale writer admitted") },
            )
            .await;
        assert_eq!(stale.unwrap_err(), "revision conflict");
        let empty = store
            .read_dataset("data", id, rev, scope, "tests")
            .await
            .unwrap();
        assert_eq!(empty, DatasetDocument::default());
        let successor = |previous: &DatasetDocument, revision: u64| {
            let mut next = previous.clone();
            next.revision = revision;
            let row = serde_json::json!({"title": format!("row {revision}")});
            next.rows.insert(
                format!("r{revision}"),
                StoredRow {
                    revision,
                    value: row.as_object().unwrap().clone(),
                },
            );
            next
        };
        let written = store
            .update_dataset("data", id, rev, scope, "tests", move |old| {
                Ok((Some(successor(old, old.revision + 1)), old.revision))
            })
            .await
            .unwrap();
        assert_eq!(written, 0);
        let stored = store
            .read_dataset("data", id, rev, scope, "tests")
            .await
            .unwrap();
        assert_eq!(stored.revision, 1);
        assert_eq!(stored.rows["r1"].value["title"], "row 1");
        let path = project
            .path()
            .join(".refact/apps/data/.local/datasets/standalone/tests.json");
        let bytes = std::fs::read(&path).unwrap();

        let skipped = store
            .update_dataset("data", id, rev, scope, "tests", |old| {
                Ok((None, old.revision + 41))
            })
            .await
            .unwrap();
        assert_eq!(skipped, 42);
        let stale = store
            .update_dataset("data", id, rev, scope, "tests", move |old| {
                Ok((Some(successor(old, old.revision + 2)), ()))
            })
            .await
            .unwrap_err();
        assert_eq!(stale, "dataset revision conflict");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert!(store
            .read_dataset("data", id, rev, scope, "../escape")
            .await
            .is_err());
        let other = store
            .read_dataset(
                "data",
                id,
                rev,
                DatasetScope::Binding {
                    binding_id: Uuid::new_v4(),
                },
                "tests",
            )
            .await
            .unwrap();
        assert_eq!(
            other.revision, 0,
            "binding scope read the standalone document"
        );
        let export = store
            .export_app("data", AppExportSource::Draft)
            .await
            .unwrap();
        assert!(export.files.keys().all(|path| !path.contains("datasets")));
    }

    #[tokio::test]
    async fn transaction_holds_cross_handle_exclusive_lock() {
        let project = tempfile::tempdir().unwrap();
        let store = AppStore::open(project.path()).await.unwrap();
        store
            .transaction(|root| {
                let mut options = OpenOptions::new();
                options.read(true).write(true).follow(FollowSymlinks::No);
                let file = root
                    .open_with(".store.lock", &options)
                    .map_err(err)?
                    .into_std();
                let mut contender = fd_lock::RwLock::new(file);
                assert!(
                    contender.try_write().is_err(),
                    "independent writer acquired lock during transaction"
                );
                Ok(())
            })
            .await
            .unwrap();
    }
}
