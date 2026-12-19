//! Durable, access-checked artifacts of published thread answers.
//!
//! A thread run answers through stateless fork turns (`collab-<run>-p<i>-t<turn>`). A fork has
//! no trajectory, no grants and only scratch Python storage, so neither its ACL nor its lifetime
//! can serve the readers of a published answer. Just before the runner publishes a final answer
//! that links the fork's *own* artifacts (`refact://artifact/<fork>/<path>`), [`capture`] copies
//! exactly those linked files into an immutable, content-addressed projection beside the
//! collaboration store (`<.refact>/collaboration/published/<fork>/`) and records which answer
//! body they belong to. Nothing else of the fork (state, runs, other files) is kept or exposed.
//!
//! Reads authorize nothing by themselves. [`origin_chat`] and [`resolve`] confirm, from the
//! engine-written manifest *and* the committed collaboration store, that the requested path is
//! linked in the exact, unmodified body of a committed answer by that participant of that run,
//! and name the chat the answer was published in. They never take an origin from the reader and
//! never fall back to the fork's scratch workspace. The HTTP guard then requires the caller's
//! current access to that chat on every request: future members see the artifacts, revoked ones
//! lose them, and a cancelled or failed turn (no committed answer) exposes nothing.
//!
//! Storage is plain files: `manifest.json` plus `blobs/<sha256>/<file name>`. Every component
//! under the project's `.refact` folder must be a real directory or a single-link regular file;
//! links, traversal and oversized inputs are refused, and errors never name host paths.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::chat::collaboration::runner::{self, protocol};
use crate::chat::collaboration::types::{Reply, Thread};
use crate::python_tool::run_output::is_reparse_point;

#[cfg(any(test, feature = "test-support"))]
pub mod fixture;
#[cfg(test)]
mod tests;

/// Largest single file one answer may preserve.
pub const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
/// Largest total one answer may preserve.
pub const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;
/// Most files one answer may preserve.
pub const MAX_FILES: usize = 32;
/// Most distinct answer bodies one fork turn may record (retries of the same turn).
const MAX_CAPTURES: usize = 8;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_REL_PATH_BYTES: usize = 1024;
const MAX_RUN_ID_CHARS: usize = 256;
const MANIFEST_VERSION: u32 = 1;
const STORE_DIR: &str = "collaboration";
const PUBLISHED_DIR: &str = "published";
const MANIFEST_FILE: &str = "manifest.json";
const BLOBS_DIR: &str = "blobs";
/// Scheme prefix of artifact links (`refact://artifact/<chat>/<path>`).
pub const LINK_PREFIX: &str = "refact://artifact/";

const DAMAGED: &str = "a published artifact copy is damaged";
const STORAGE: &str = "the published artifact storage is unavailable";

// ---------------------------------------------------------------------------
// Links

/// Characters that end an artifact link written outside angle brackets.
const LINK_END: &[char] = &[
    '(', ')', '<', '>', '[', ']', '"', '\'', '`', '{', '}', '|', '^',
];
/// Prose punctuation that may follow a link and is tried without.
const TRAILING: &[char] = &['.', ',', ';', ':', '!', '?'];

/// The relative paths `body` links as artifacts of `chat_id` itself, decoded exactly as the
/// GUI decodes `refact://artifact/<chat>/<path>` hrefs. Links to any other chat are ignored.
pub fn linked_paths(body: &str, chat_id: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    if chat_id.is_empty() || chat_id.contains('/') {
        return found;
    }
    let prefix = format!("{LINK_PREFIX}{chat_id}/");
    let mut offset = 0;
    while let Some(at) = body[offset..].find(&prefix) {
        let start = offset + at;
        let tail = &body[start + prefix.len()..];
        let bracketed = body[..start].ends_with('<');
        let end = tail
            .find(|c: char| {
                if bracketed {
                    matches!(c, '>' | '\n' | '\r')
                } else {
                    c.is_whitespace() || LINK_END.contains(&c)
                }
            })
            .unwrap_or(tail.len());
        let raw = &tail[..end];
        for candidate in [raw, raw.trim_end_matches(TRAILING)] {
            if let Some(path) = decode_link_path(candidate) {
                found.insert(path);
            }
        }
        offset = start + prefix.len();
    }
    found
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (hi, lo) = (*bytes.get(i + 1)?, *bytes.get(i + 2)?);
            let digit = |b: u8| (b as char).to_digit(16);
            out.push((digit(hi)? * 16 + digit(lo)?) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn decode_link_path(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.contains(['?', '#']) {
        return None;
    }
    let mut segments = Vec::new();
    for segment in raw.split('/') {
        let decoded = percent_decode(segment)?;
        let forbidden = |c: char| c < '\u{20}' || c == '\u{7f}' || c == '/' || c == '\\';
        if decoded.is_empty() || decoded == "." || decoded == ".." || decoded.chars().any(forbidden)
        {
            return None;
        }
        segments.push(decoded);
    }
    let path = segments.join("/");
    valid_rel_path(&path).then_some(path)
}

/// The artifact path rule of `/v1/artifacts/resolve`: relative, at most 1024 bytes, non-empty
/// non-traversing segments, no drive prefix, backslashes or control characters.
pub fn valid_rel_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_prefix = bytes.get(1) == Some(&b':') && bytes[0].is_ascii_alphabetic();
    let bad_segment = path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..");
    let bad_char = path.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}');
    !path.is_empty()
        && path.len() <= MAX_REL_PATH_BYTES
        && !path.contains('\\')
        && !drive_prefix
        && !bad_char
        && !bad_segment
}

fn file_name(rel_path: &str) -> &str {
    rel_path.rsplit('/').next().unwrap_or(rel_path)
}

// ---------------------------------------------------------------------------
// Fork identity

/// Participant index of a fork chat id `collab-<run>-p<i>-t<n>`.
fn fork_participant(fork_chat_id: &str) -> Option<usize> {
    if !runner::is_fork(fork_chat_id)
        || crate::chat::trajectories::validate_trajectory_id(fork_chat_id).is_err()
    {
        return None;
    }
    let (head, _) = fork_chat_id.rsplit_once("-t")?;
    let (_, participant) = head.rsplit_once("-p")?;
    participant.parse().ok()
}

/// Whether `fork_chat_id` names a turn of `run_id` (`collab-<run slug>-p<i>-t<n>`, the slug
/// mapping every character but ASCII alphanumerics and `_` to `-`, at most 64 characters).
fn fork_of_run(fork_chat_id: &str, run_id: &str) -> bool {
    let slug: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let expected = format!("{}{slug}", protocol::FORK_CHAT_PREFIX);
    fork_chat_id
        .rsplit_once("-t")
        .and_then(|(head, _)| head.rsplit_once("-p"))
        .is_some_and(|(prefix, _)| prefix == expected)
}

fn participant_id(run_id: &str, participant: usize) -> String {
    format!("{}{run_id}:p{participant}", protocol::PARTICIPANT_PREFIX)
}

// ---------------------------------------------------------------------------
// Safe file access

/// Why a file could not be read safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadRefusal {
    /// Nothing is at the path.
    Missing,
    /// Larger than the caller's limit.
    TooLarge,
    /// A symlink, hard link, reparse point, special file or directory.
    Refused,
    /// The file changed while it was being read.
    Changed,
    /// Any other I/O failure.
    Io,
}

impl ReadRefusal {
    pub fn describe(self) -> &'static str {
        match self {
            ReadRefusal::Missing => "not found",
            ReadRefusal::TooLarge => "too large",
            ReadRefusal::Refused => "not a plain single-link file",
            ReadRefusal::Changed => "changed while it was read",
            ReadRefusal::Io => "could not be read",
        }
    }
}

#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(not(unix))]
type Identity = (u64, Option<std::time::SystemTime>);

fn identity(meta: &std::fs::Metadata) -> Identity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        (meta.len(), meta.modified().ok())
    }
}

fn link_count(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        1
    }
}

fn plain_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && !meta.file_type().is_symlink() && !is_reparse_point(meta)
}

fn plain_dir(meta: &std::fs::Metadata) -> bool {
    meta.is_dir() && !meta.file_type().is_symlink() && !is_reparse_point(meta)
}

/// The whole content of one regular file, read without following links.
#[derive(Debug)]
pub struct SecureFile {
    pub bytes: Vec<u8>,
    pub modified_at_ms: Option<u64>,
    identity: Identity,
}

impl SecureFile {
    /// Whether `path` still names the very file that was read (call after re-validating the
    /// path's directories, so a swap between check and open is detected).
    pub async fn still_at(&self, path: &Path) -> bool {
        tokio::fs::symlink_metadata(path)
            .await
            .is_ok_and(|meta| plain_file(&meta) && identity(&meta) == self.identity)
    }
}

fn io_refusal(error: &std::io::Error) -> ReadRefusal {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return ReadRefusal::Refused;
    }
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => ReadRefusal::Missing,
        _ => ReadRefusal::Io,
    }
}

fn read_blocking(path: &Path, max_bytes: u64) -> Result<SecureFile, ReadRefusal> {
    use std::io::Read;
    let named = std::fs::symlink_metadata(path).map_err(|e| io_refusal(&e))?;
    if !plain_file(&named) {
        return Err(ReadRefusal::Refused);
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| io_refusal(&e))?;
    let meta = file.metadata().map_err(|e| io_refusal(&e))?;
    if !meta.is_file() || link_count(&meta) != 1 {
        return Err(ReadRefusal::Refused);
    }
    if identity(&meta) != identity(&named) {
        return Err(ReadRefusal::Changed);
    }
    if meta.len() > max_bytes {
        return Err(ReadRefusal::TooLarge);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| io_refusal(&e))?;
    if bytes.len() as u64 > max_bytes {
        return Err(ReadRefusal::TooLarge);
    }
    if bytes.len() as u64 != meta.len() {
        return Err(ReadRefusal::Changed);
    }
    let modified_at_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64);
    Ok(SecureFile {
        bytes,
        modified_at_ms,
        identity: identity(&meta),
    })
}

/// Read a whole regular file of at most `max_bytes`, refusing symlinks (including the last
/// component, opened with `O_NOFOLLOW`), hard links, reparse points and special files. The
/// caller validates the directories first and confirms [`SecureFile::still_at`] after.
pub async fn read_regular_file(path: &Path, max_bytes: u64) -> Result<SecureFile, ReadRefusal> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_blocking(&path, max_bytes))
        .await
        .map_err(|_| ReadRefusal::Io)?
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The folder holding the collaboration store: the first workspace's `.refact`, or the config
/// dir when no workspace is open (the store's own rule).
async fn storage_base(app: &AppState) -> PathBuf {
    match crate::chat::trajectories::get_trajectories_dir(app.gcx.clone()).await {
        Ok(trajectories) => trajectories
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(trajectories),
        Err(_) => app.paths.config_dir.clone(),
    }
}

/// Each of `names` below `base` must be a real directory; with `create`, missing ones are made
/// (and `base` with them). `Ok(None)` when one is missing and `create` is false.
async fn real_dirs(base: &Path, names: &[&str], create: bool) -> Result<Option<PathBuf>, String> {
    if create {
        crate::chat::trajectories::ensure_real_dir_tree(base)
            .await
            .map_err(|_| STORAGE.to_string())?;
    } else if !crate::chat::trajectories::real_dir_tree_exists(base)
        .await
        .map_err(|_| STORAGE.to_string())?
    {
        return Ok(None);
    }
    let mut current = base.to_path_buf();
    for name in names {
        current.push(name);
        match tokio::fs::symlink_metadata(&current).await {
            Ok(meta) if plain_dir(&meta) => continue,
            Ok(_) => return Err(STORAGE.into()),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(STORAGE.into())
            }
            Err(_) if !create => return Ok(None),
            Err(_) => {}
        }
        if let Err(error) = tokio::fs::create_dir(&current).await {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(STORAGE.into());
            }
        }
        let made = tokio::fs::symlink_metadata(&current).await;
        if !made.is_ok_and(|meta| plain_dir(&meta)) {
            return Err(STORAGE.into());
        }
    }
    Ok(Some(current))
}

// ---------------------------------------------------------------------------
// Manifest

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    fork_chat_id: String,
    origin_chat_id: String,
    run_id: String,
    participant_id: String,
    captures: Vec<Capture>,
}

/// The files preserved for one exact answer body.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Capture {
    body_sha256: String,
    captured_at_ms: u64,
    files: Vec<CapturedFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CapturedFile {
    rel_path: String,
    sha256: String,
    bytes: u64,
}

impl Capture {
    fn valid(&self) -> bool {
        let mut seen = BTreeSet::new();
        let total: u64 = self.files.iter().map(|file| file.bytes).sum();
        is_sha256(&self.body_sha256)
            && self.files.len() <= MAX_FILES
            && total <= MAX_CAPTURE_BYTES
            && self.files.iter().all(|file| {
                valid_rel_path(&file.rel_path)
                    && is_sha256(&file.sha256)
                    && file.bytes <= MAX_FILE_BYTES
                    && seen.insert(file.rel_path.as_str())
            })
    }
}

impl Manifest {
    fn valid(&self, fork_chat_id: &str) -> bool {
        let Some(participant) = fork_participant(fork_chat_id) else {
            return false;
        };
        let run_ok = !self.run_id.trim().is_empty()
            && self.run_id.chars().count() <= MAX_RUN_ID_CHARS
            && !self.run_id.chars().any(char::is_control);
        let origin_ok = crate::chat::trajectories::validate_trajectory_id(&self.origin_chat_id)
            .is_ok()
            && !runner::is_fork(&self.origin_chat_id);
        self.version == MANIFEST_VERSION
            && self.fork_chat_id == fork_chat_id
            && origin_ok
            && run_ok
            && fork_of_run(fork_chat_id, &self.run_id)
            && self.participant_id == participant_id(&self.run_id, participant)
            && self.captures.len() <= MAX_CAPTURES
            && self.captures.iter().all(Capture::valid)
    }
}

/// The fork's manifest, `Ok(None)` when absent; `Err` when present but unreadable or invalid.
async fn read_manifest(dir: &Path, fork_chat_id: &str) -> Result<Option<Manifest>, String> {
    let path = dir.join(MANIFEST_FILE);
    let file = match read_regular_file(&path, MAX_MANIFEST_BYTES).await {
        Ok(file) => file,
        Err(ReadRefusal::Missing) => return Ok(None),
        Err(_) => return Err(DAMAGED.into()),
    };
    let manifest: Manifest =
        serde_json::from_slice(&file.bytes).map_err(|_| DAMAGED.to_string())?;
    if !manifest.valid(fork_chat_id) {
        return Err(DAMAGED.into());
    }
    Ok(Some(manifest))
}

/// Publish `bytes` as `dir/name` with one rename and nothing left beside it: a uniquely named
/// staging file in the same folder is written, synced and renamed over the target, then the
/// folder is synced.
async fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let staging = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        tokio::fs::rename(&staging, dir.join(name)).await?;
        crate::python_tool::workspace::sync_dir(dir).await
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&staging).await;
    }
    result.map_err(|_| STORAGE.to_string())
}

fn manifest_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(Default::default)
}

// ---------------------------------------------------------------------------
// Capture

/// The verified identity of one fork turn about to publish.
struct Source {
    origin_chat_id: String,
    run_id: String,
    participant_id: String,
    fork_chat_id: String,
}

/// Preserve the artifacts of `fork_chat_id` that `body` links, for the answer the runner is
/// about to publish in `origin_chat_id`. Called after the fork's tool-free final message and
/// before the answer is committed; a no-op when `body` links none of the fork's own artifacts.
/// Linked files that cannot be preserved (missing, linked, too large) are reported in `Err`;
/// the others are kept.
pub async fn capture(
    app: &AppState,
    origin_chat_id: &str,
    fork_chat_id: &str,
    body: &str,
) -> Result<(), String> {
    let linked = linked_paths(body, fork_chat_id);
    if linked.is_empty() {
        return Ok(());
    }
    let participant = fork_participant(fork_chat_id)
        .ok_or("artifacts can only be preserved for a thread fork")?;
    let (origin, run_id, actor) = runner::participant(app, fork_chat_id)
        .await
        .ok_or_else(|| format!("{fork_chat_id} is not a live thread participant"))?;
    if origin != origin_chat_id {
        return Err("the fork answers in another chat".into());
    }
    let expected = participant_id(&run_id, participant);
    if actor.id != expected || !fork_of_run(fork_chat_id, &run_id) {
        return Err("the fork is not this participant's turn".into());
    }
    let artifacts = runner::fork_workspace(app, fork_chat_id)
        .await?
        .artifacts_dir();
    let source = Source {
        origin_chat_id: origin,
        run_id,
        participant_id: expected,
        fork_chat_id: fork_chat_id.to_string(),
    };
    let base = storage_base(app).await;
    capture_into(&base, &artifacts, &source, body, &linked).await
}

async fn capture_into(
    base: &Path,
    artifacts: &Path,
    source: &Source,
    body: &str,
    linked: &BTreeSet<String>,
) -> Result<(), String> {
    let fork = source.fork_chat_id.as_str();
    let dir = real_dirs(base, &[STORE_DIR, PUBLISHED_DIR, fork], true)
        .await?
        .ok_or(STORAGE)?;
    let _guard = manifest_lock().lock().await;
    let mut manifest = match read_manifest(&dir, fork).await? {
        Some(manifest) => manifest,
        None => Manifest {
            version: MANIFEST_VERSION,
            fork_chat_id: fork.to_string(),
            origin_chat_id: source.origin_chat_id.clone(),
            run_id: source.run_id.clone(),
            participant_id: source.participant_id.clone(),
            captures: Vec::new(),
        },
    };
    if manifest.origin_chat_id != source.origin_chat_id
        || manifest.run_id != source.run_id
        || manifest.participant_id != source.participant_id
    {
        return Err("the fork's preserved artifacts belong to another run".into());
    }
    let body_sha256 = sha256_hex(body.as_bytes());
    let known = manifest
        .captures
        .iter()
        .any(|c| c.body_sha256 == body_sha256);
    if manifest.captures.len() >= MAX_CAPTURES && !known {
        return Err("this fork turn already preserved artifacts for too many answers".into());
    }

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut missed = 0usize;
    let mut total = 0u64;
    for (index, rel_path) in linked.iter().enumerate() {
        if index >= MAX_FILES {
            missed += linked.len() - MAX_FILES;
            skipped.push(format!(
                "{} more linked file(s): at most {MAX_FILES} are kept per answer",
                linked.len() - MAX_FILES
            ));
            break;
        }
        match copy_linked(artifacts, &dir, rel_path, MAX_CAPTURE_BYTES - total).await {
            Ok(file) => {
                total += file.bytes;
                files.push(file);
            }
            Err(reason) => {
                missed += 1;
                skipped.push(format!("{rel_path}: {reason}"));
            }
        }
    }
    manifest.captures.retain(|c| c.body_sha256 != body_sha256);
    manifest.captures.push(Capture {
        body_sha256,
        captured_at_ms: runner::now_ms(),
        files,
    });
    let json = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    write_atomic(&dir, MANIFEST_FILE, &json).await?;
    if skipped.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{missed} linked artifact(s) were not preserved: {}",
        skipped.join("; ")
    ))
}

/// Copy one linked artifact into the content-addressed store; an existing identical copy is
/// reused, never rewritten.
async fn copy_linked(
    artifacts: &Path,
    dir: &Path,
    rel_path: &str,
    budget: u64,
) -> Result<CapturedFile, String> {
    use crate::python_tool::workspace::artifact_path_checked;
    let source = artifacts.join(rel_path);
    let refused = || "refused: the path is linked or leaves the fork's artifacts".to_string();
    artifact_path_checked(artifacts, &source)
        .await
        .map_err(|_| refused())?;
    let limit = MAX_FILE_BYTES.min(budget);
    let file = read_regular_file(&source, limit)
        .await
        .map_err(|refusal| match refusal {
            ReadRefusal::TooLarge if limit < MAX_FILE_BYTES => format!(
                "the answer's preserved files would exceed {} MiB",
                MAX_CAPTURE_BYTES / (1024 * 1024)
            ),
            ReadRefusal::TooLarge => {
                format!("larger than {} MiB", MAX_FILE_BYTES / (1024 * 1024))
            }
            other => other.describe().to_string(),
        })?;
    artifact_path_checked(artifacts, &source)
        .await
        .map_err(|_| refused())?;
    if !file.still_at(&source).await {
        return Err(ReadRefusal::Changed.describe().into());
    }
    let sha256 = sha256_hex(&file.bytes);
    let blob_dir = real_dirs(dir, &[BLOBS_DIR, &sha256], true)
        .await?
        .ok_or(STORAGE)?;
    let blob = blob_dir.join(file_name(rel_path));
    match read_regular_file(&blob, MAX_FILE_BYTES).await {
        Ok(existing) if sha256_hex(&existing.bytes) == sha256 => {}
        Err(ReadRefusal::Missing) => {
            write_atomic(&blob_dir, file_name(rel_path), &file.bytes).await?
        }
        _ => return Err(DAMAGED.into()),
    }
    Ok(CapturedFile {
        rel_path: rel_path.to_string(),
        sha256,
        bytes: file.bytes.len() as u64,
    })
}

// ---------------------------------------------------------------------------
// Reads

/// One preserved copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedFile {
    /// The immutable copy (`…/blobs/<sha256>/<file name>`).
    pub path: PathBuf,
    pub bytes: u64,
    /// Full lowercase hex SHA-256 the content must match when read.
    pub sha256: String,
    pub captured_at_ms: u64,
}

/// A fork artifact linked from a committed answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedArtifact {
    /// The chat the answer was published in: its readers may read this artifact.
    pub origin_chat_id: String,
    pub run_id: String,
    pub reply_id: String,
    pub rel_path: String,
    /// The fork's published folder.
    pub dir: PathBuf,
    /// `None` when the answer links the path but nothing could be preserved for it.
    pub file: Option<PublishedFile>,
}

/// The committed answer of `manifest`'s participant whose exact body links `rel_path` and was
/// captured; questions, other authors and other runs never qualify.
fn authorized_reply<'a>(
    manifest: &'a Manifest,
    thread: &'a Thread,
    fork_chat_id: &str,
    rel_path: &str,
) -> Option<(&'a Reply, &'a Capture)> {
    thread.replies.iter().find_map(|reply| {
        if reply.run_id.as_deref() != Some(manifest.run_id.as_str())
            || reply.ask == Some(true)
            || !reply.author.is_agent()
            || reply.author.id != manifest.participant_id
        {
            return None;
        }
        let digest = sha256_hex(reply.body.as_bytes());
        let capture = manifest.captures.iter().find(|c| c.body_sha256 == digest)?;
        linked_paths(&reply.body, fork_chat_id)
            .contains(rel_path)
            .then_some((reply, capture))
    })
}

struct Authorized {
    dir: PathBuf,
    manifest: Manifest,
    reply_id: String,
    capture: Capture,
}

async fn authorize(
    app: &AppState,
    fork_chat_id: &str,
    rel_path: &str,
) -> Result<Option<Authorized>, String> {
    if fork_participant(fork_chat_id).is_none() || !valid_rel_path(rel_path) {
        return Ok(None);
    }
    let base = storage_base(app).await;
    let found = match real_dirs(&base, &[STORE_DIR, PUBLISHED_DIR, fork_chat_id], false).await {
        Ok(Some(dir)) => read_manifest(&dir, fork_chat_id)
            .await
            .map(|manifest| manifest.map(|manifest| (dir, manifest))),
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    let (dir, manifest) = match found {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(None),
        Err(error) => {
            tracing::warn!("published artifacts of {fork_chat_id} refused: {error}");
            return Ok(None);
        }
    };
    let stored =
        crate::chat::collaboration::run(app, &manifest.origin_chat_id, &manifest.run_id).await?;
    let Some((_, thread)) = stored else {
        return Ok(None);
    };
    let Some((reply, capture)) = authorized_reply(&manifest, &thread, fork_chat_id, rel_path)
    else {
        return Ok(None);
    };
    let (reply_id, capture) = (reply.id.clone(), capture.clone());
    Ok(Some(Authorized {
        dir,
        manifest,
        reply_id,
        capture,
    }))
}

/// The chat whose readers may read `rel_path` of fork `fork_chat_id`, only when a committed
/// answer of that fork's participant links it. `Ok(None)` for anything else, including scratch
/// files of live or finished forks, cancelled or failed turns and damaged storage; `Err` only
/// when the collaboration store cannot be read.
pub async fn origin_chat(
    app: &AppState,
    fork_chat_id: &str,
    rel_path: &str,
) -> Result<Option<String>, String> {
    Ok(authorize(app, fork_chat_id, rel_path)
        .await?
        .map(|authorized| authorized.manifest.origin_chat_id))
}

/// [`origin_chat`] plus the preserved copy, whose directories and file are re-checked (real
/// directories, single-link regular file of the recorded size). Whoever reads the content must
/// still compare it with [`PublishedFile::sha256`].
pub async fn resolve(
    app: &AppState,
    fork_chat_id: &str,
    rel_path: &str,
) -> Result<Option<PublishedArtifact>, String> {
    let Some(authorized) = authorize(app, fork_chat_id, rel_path).await? else {
        return Ok(None);
    };
    let captured_at_ms = authorized.capture.captured_at_ms;
    let recorded = authorized
        .capture
        .files
        .iter()
        .find(|file| file.rel_path == rel_path);
    let file = match recorded {
        Some(file) => Some(blob(&authorized.dir, file, captured_at_ms).await?),
        None => None,
    };
    Ok(Some(PublishedArtifact {
        origin_chat_id: authorized.manifest.origin_chat_id,
        run_id: authorized.manifest.run_id,
        reply_id: authorized.reply_id,
        rel_path: rel_path.to_string(),
        dir: authorized.dir,
        file,
    }))
}

async fn blob(
    dir: &Path,
    file: &CapturedFile,
    captured_at_ms: u64,
) -> Result<PublishedFile, String> {
    let blob_dir = real_dirs(dir, &[BLOBS_DIR, &file.sha256], false)
        .await
        .map_err(|_| DAMAGED.to_string())?
        .ok_or(DAMAGED)?;
    let path = blob_dir.join(file_name(&file.rel_path));
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| DAMAGED.to_string())?;
    if !plain_file(&meta) || link_count(&meta) != 1 || meta.len() != file.bytes {
        return Err(DAMAGED.into());
    }
    Ok(PublishedFile {
        path,
        bytes: file.bytes,
        sha256: file.sha256.clone(),
        captured_at_ms,
    })
}
