use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use serde::Deserialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use refact_privacy::builtin::user_files_changed;

use super::chooser::PendingChooser;
use super::downloads::random_id;
use super::events::ChooserMode;

pub const CHUNK_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_FILES: usize = 1000;
/// A commit that has not finished after this long is failed and its quota freed.
pub const COMMIT_WATCHDOG_MS: u64 = 2 * 60 * 1000;
const NAME_BYTES: usize = 255;
const MAX_DEPTH: usize = 32;
const NAVIGATED_RETENTION_MS: u64 = 10 * 60 * 1000;
const MAX_RETENTION_MS: u64 = 60 * 60 * 1000;
const TOMBSTONE_MS: u64 = 10 * 60 * 1000;
const RETIRED_IDS: usize = 4096;

static RETIRED: LazyLock<Mutex<VecDeque<String>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

/// Poison-tolerant lock for the shell's file state.
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Whether the upload belonged to a runtime that has stopped or was replaced.
pub fn retired(upload_id: &str) -> bool {
    lock(&RETIRED).iter().any(|id| id == upload_id)
}

fn retire(ids: impl IntoIterator<Item = String>) {
    let mut retired = lock(&RETIRED);
    for id in ids {
        if retired.len() == RETIRED_IDS {
            retired.pop_front();
        }
        retired.push_back(id);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileSpec {
    pub name: String,
    pub size: u64,
    #[serde(default, rename = "type")]
    pub mime: Option<String>,
    #[serde(default)]
    pub relative_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadError {
    NotFound,
    StalePrompt,
    TargetGone,
    StaleRuntime,
    Committing,
    Quota,
    Invalid(String),
    BadOffset(u64),
    Incomplete,
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub upload_id: String,
    pub chunk_bytes: u64,
    pub max_total_bytes: u64,
}

/// What `uploads/commit` sets on the chooser's input; the upload stays `Committing` until
/// `finish_commit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPlan {
    pub upload_id: String,
    pub tab_id: String,
    pub chooser_id: String,
    pub frame_id: String,
    pub epoch: u64,
    pub paths: Vec<String>,
    pub files: usize,
}

/// How a commit ended. Every waiter of the commit receives the same outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Commit {
    Done,
    Gone,
    StaleRuntime,
    Retry(Retry),
}

/// A commit that did not set the files and may be tried again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retry {
    TabBusy { agent: bool },
    RuntimeBusy,
    Browser(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Open,
    Committing { since_ms: u64 },
    Committed,
    Gone,
}

struct Staged {
    path: PathBuf,
    size: u64,
    received: u64,
}

struct Upload {
    tab_id: String,
    chooser_id: String,
    frame_id: String,
    epoch: u64,
    dir: PathBuf,
    commit: Vec<PathBuf>,
    files: Vec<Staged>,
    reserved: u64,
    phase: Phase,
    gone_as: UploadError,
    created_ms: u64,
    expires_ms: u64,
    gone_ms: Option<u64>,
    on_disk: bool,
    writer: Arc<Mutex<()>>,
    outcome: watch::Sender<Option<Commit>>,
    task: Option<JoinHandle<()>>,
}

impl Upload {
    fn refusal(&self) -> Option<UploadError> {
        match self.phase {
            Phase::Open => None,
            Phase::Committing {
                ..
            }
            | Phase::Committed => Some(UploadError::StalePrompt),
            Phase::Gone => Some(self.gone_as.clone()),
        }
    }
}

#[derive(Default)]
struct State {
    uploads: HashMap<String, Upload>,
    reserved: u64,
}

type Release = (PathBuf, Arc<Mutex<()>>);

impl State {
    fn release(&mut self, upload_id: &str) -> Option<Release> {
        let upload = self.uploads.get_mut(upload_id)?;
        self.reserved -= std::mem::take(&mut upload.reserved);
        std::mem::take(&mut upload.on_disk).then(|| (upload.dir.clone(), upload.writer.clone()))
    }

    /// Ends an upload for good: a retry repeats `error`, a commit still running reports
    /// `outcome` to everyone waiting for it, and the next sweep deletes its files.
    fn fail(&mut self, upload_id: &str, error: UploadError, outcome: Commit, now_ms: u64) {
        let Some(upload) = self.uploads.get_mut(upload_id) else {
            return;
        };
        if matches!(upload.phase, Phase::Committing { .. }) {
            upload.outcome.send_replace(Some(outcome));
        }
        upload.phase = Phase::Gone;
        upload.gone_as = error;
        upload.gone_ms.get_or_insert(now_ms);
    }
}

/// Upload sessions of one runtime: staged files under a 0700 directory, a per-runtime quota,
/// and retention while the page may still read the files lazily.
#[derive(Default)]
pub struct Uploads {
    state: Mutex<State>,
}

fn delete(staged: Vec<Release>) {
    if staged.is_empty() {
        return;
    }
    for (dir, writer) in staged {
        let _writing = lock(&writer);
        let _ = std::fs::remove_dir_all(dir);
    }
    user_files_changed();
}

impl Uploads {
    pub fn begin(
        &self,
        root: &Path,
        chooser: &PendingChooser,
        specs: &[FileSpec],
        now_ms: u64,
    ) -> Result<Begun, UploadError> {
        if specs.is_empty() || specs.len() > MAX_FILES {
            return Err(UploadError::Invalid(format!(
                "an upload has 1 to {MAX_FILES} files"
            )));
        }
        if chooser.chooser.mode == ChooserMode::Single && specs.len() > 1 {
            return Err(UploadError::Invalid(
                "this file field accepts a single file".into(),
            ));
        }
        let layout = layout(specs, chooser.chooser.directory).map_err(UploadError::Invalid)?;
        let total = specs
            .iter()
            .try_fold(0u64, |total, spec| total.checked_add(spec.size))
            .ok_or(UploadError::Quota)?;
        let upload_id = random_id();
        let dir = root.join(&upload_id);
        {
            let mut state = lock(&self.state);
            if state.reserved.saturating_add(total) > MAX_TOTAL_BYTES {
                return Err(UploadError::Quota);
            }
            state.reserved += total;
            state.uploads.insert(
                upload_id.clone(),
                Upload {
                    tab_id: chooser.tab_id.clone(),
                    chooser_id: chooser.chooser.chooser_id.clone(),
                    frame_id: chooser.frame_id.clone(),
                    epoch: chooser.epoch,
                    dir: dir.clone(),
                    commit: layout.commit.iter().map(|path| dir.join(path)).collect(),
                    files: layout
                        .files
                        .iter()
                        .map(|(path, size)| Staged {
                            path: dir.join(path),
                            size: *size,
                            received: 0,
                        })
                        .collect(),
                    reserved: total,
                    phase: Phase::Open,
                    gone_as: UploadError::TargetGone,
                    created_ms: now_ms,
                    expires_ms: now_ms.saturating_add(MAX_RETENTION_MS),
                    gone_ms: None,
                    on_disk: true,
                    writer: Arc::new(Mutex::new(())),
                    outcome: watch::Sender::new(None),
                    task: None,
                },
            );
        }
        user_files_changed();
        let staged = stage(root, &dir, &layout);
        user_files_changed();
        if let Err(error) = staged {
            let staged = {
                let mut state = lock(&self.state);
                let staged = state.release(&upload_id);
                state.uploads.remove(&upload_id);
                staged
            };
            delete(staged.into_iter().collect());
            return Err(UploadError::Io(error.to_string()));
        }
        Ok(Begun {
            upload_id,
            chunk_bytes: CHUNK_BYTES,
            max_total_bytes: MAX_TOTAL_BYTES,
        })
    }

    pub fn knows(&self, upload_id: &str) -> bool {
        lock(&self.state).uploads.contains_key(upload_id)
    }

    pub fn file_count(&self, upload_id: &str) -> Option<usize> {
        lock(&self.state)
            .uploads
            .get(upload_id)
            .map(|upload| upload.files.len())
    }

    fn open_file(&self, upload_id: &str, index: usize) -> Result<(PathBuf, u64, u64), UploadError> {
        let state = lock(&self.state);
        let upload = state.uploads.get(upload_id).ok_or(UploadError::NotFound)?;
        if let Some(refusal) = upload.refusal() {
            return Err(refusal);
        }
        let file = upload
            .files
            .get(index)
            .ok_or_else(|| UploadError::Invalid(format!("no file at index {index}")))?;
        Ok((file.path.clone(), file.size, file.received))
    }

    /// Writes the bytes of file `index` at `offset`, which must be where the file's received
    /// bytes end; answers the bytes received so far.
    pub fn chunk(
        &self,
        upload_id: &str,
        index: usize,
        offset: u64,
        data: &[u8],
    ) -> Result<u64, UploadError> {
        if data.len() as u64 > CHUNK_BYTES {
            return Err(UploadError::Invalid("a chunk is at most 4 MiB".into()));
        }
        let writer = {
            let state = lock(&self.state);
            let upload = state.uploads.get(upload_id).ok_or(UploadError::NotFound)?;
            upload.writer.clone()
        };
        let _writing = lock(&writer);
        let (path, size, received) = self.open_file(upload_id, index)?;
        if offset != received {
            return Err(UploadError::BadOffset(received));
        }
        let end = offset + data.len() as u64;
        if end > size {
            return Err(UploadError::Invalid(
                "the chunk ends past the file's declared size".into(),
            ));
        }
        if !data.is_empty() {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|error| UploadError::Io(error.to_string()))?;
            file.seek(SeekFrom::Start(offset))
                .and_then(|_| file.write_all(data))
                .map_err(|error| UploadError::Io(error.to_string()))?;
        }
        let mut state = lock(&self.state);
        let upload = state
            .uploads
            .get_mut(upload_id)
            .ok_or(UploadError::NotFound)?;
        if let Some(refusal) = upload.refusal() {
            return Err(refusal);
        }
        upload.files[index].received = end;
        Ok(end)
    }

    /// Starts the commit of a complete upload. While one runs, `Committing` tells the caller
    /// to wait for that commit's outcome instead.
    pub fn prepare_commit(&self, upload_id: &str, now_ms: u64) -> Result<CommitPlan, UploadError> {
        let mut state = lock(&self.state);
        let upload = state
            .uploads
            .get_mut(upload_id)
            .ok_or(UploadError::NotFound)?;
        match upload.phase {
            Phase::Open => {}
            Phase::Committing {
                ..
            } => return Err(UploadError::Committing),
            Phase::Committed => return Err(UploadError::StalePrompt),
            Phase::Gone => return Err(upload.gone_as.clone()),
        }
        if upload.files.iter().any(|file| file.received != file.size) {
            return Err(UploadError::Incomplete);
        }
        let paths = upload
            .commit
            .iter()
            .map(|path| {
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| UploadError::Io("the staging path is not valid UTF-8".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        upload.phase = Phase::Committing {
            since_ms: now_ms,
        };
        upload.outcome.send_replace(None);
        Ok(CommitPlan {
            upload_id: upload_id.to_owned(),
            tab_id: upload.tab_id.clone(),
            chooser_id: upload.chooser_id.clone(),
            frame_id: upload.frame_id.clone(),
            epoch: upload.epoch,
            paths,
            files: upload.files.len(),
        })
    }

    /// The outcome of the upload's current or last commit; `None` until one ends.
    pub fn commit_outcome(&self, upload_id: &str) -> Option<watch::Receiver<Option<Commit>>> {
        lock(&self.state)
            .uploads
            .get(upload_id)
            .map(|upload| upload.outcome.subscribe())
    }

    /// The task running the upload's commit belongs to the upload.
    pub fn adopt_commit(&self, upload_id: &str, task: JoinHandle<()>) {
        if let Some(upload) = lock(&self.state).uploads.get_mut(upload_id) {
            upload.task = Some(task);
        }
    }

    /// Records how the commit ended; an answer for a commit that was already resolved
    /// (chooser or tab closed, watchdog) is ignored.
    pub fn finish_commit(&self, upload_id: &str, outcome: Commit, now_ms: u64) {
        let mut state = lock(&self.state);
        let Some(upload) = state.uploads.get_mut(upload_id) else {
            return;
        };
        if !matches!(upload.phase, Phase::Committing { .. }) {
            return;
        }
        match &outcome {
            Commit::Done => {
                upload.phase = Phase::Committed;
                upload.outcome.send_replace(Some(outcome));
            }
            Commit::Retry(_) => {
                upload.phase = Phase::Open;
                upload.outcome.send_replace(Some(outcome));
            }
            Commit::Gone => state.fail(upload_id, UploadError::TargetGone, outcome, now_ms),
            Commit::StaleRuntime => {
                state.fail(upload_id, UploadError::StaleRuntime, outcome, now_ms)
            }
        }
    }

    /// Frees an upload that was not committed; committed files stay until retention ends
    /// because the page may still read them.
    pub fn abort(&self, upload_id: &str) -> Result<(), UploadError> {
        let staged = {
            let mut state = lock(&self.state);
            let upload = state.uploads.get(upload_id).ok_or(UploadError::NotFound)?;
            if matches!(upload.phase, Phase::Committing { .. } | Phase::Committed) {
                return Ok(());
            }
            let staged = state.release(upload_id);
            state.uploads.remove(upload_id);
            staged
        };
        delete(staged.into_iter().collect());
        Ok(())
    }

    fn fail_where(&self, now_ms: u64, failed: impl Fn(&Upload) -> bool) {
        let mut state = lock(&self.state);
        let ids: Vec<String> = state
            .uploads
            .iter()
            .filter(|(_, upload)| {
                matches!(upload.phase, Phase::Open | Phase::Committing { .. }) && failed(upload)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            state.fail(&id, UploadError::TargetGone, Commit::Gone, now_ms);
        }
    }

    /// The chooser closed before its uploads were committed: their files go, and a later
    /// chunk or commit, or a commit still running, answers "target gone".
    pub(super) fn chooser_gone(&self, chooser_id: &str, now_ms: u64) {
        self.fail_where(now_ms, |upload| upload.chooser_id == chooser_id);
    }

    /// The page navigated away: the files it was given stay readable for ten more minutes.
    pub(super) fn tab_navigated(&self, tab_id: &str, now_ms: u64) {
        for upload in lock(&self.state).uploads.values_mut() {
            if upload.tab_id == tab_id && upload.phase == Phase::Committed {
                upload.expires_ms = upload
                    .expires_ms
                    .min(now_ms.saturating_add(NAVIGATED_RETENTION_MS));
            }
        }
    }

    pub(super) fn tabs_closed(&self, closed: impl Fn(&str) -> bool, now_ms: u64) {
        for upload in lock(&self.state).uploads.values_mut() {
            if closed(&upload.tab_id) && upload.phase == Phase::Committed {
                upload.expires_ms = upload
                    .expires_ms
                    .min(now_ms.saturating_add(NAVIGATED_RETENTION_MS));
            }
        }
        self.fail_where(now_ms, |upload| closed(&upload.tab_id));
    }

    /// Deletes what retention no longer needs and fails commits stuck past the watchdog;
    /// returns how many uploads had their files deleted.
    pub(super) fn sweep(&self, now_ms: u64) -> usize {
        let (staged, finished) = {
            let mut state = lock(&self.state);
            let ids: Vec<String> = state.uploads.keys().cloned().collect();
            let mut staged = Vec::new();
            let mut finished = Vec::new();
            for id in ids {
                if let Phase::Committing {
                    since_ms,
                } = state.uploads[&id].phase
                {
                    if now_ms < since_ms.saturating_add(COMMIT_WATCHDOG_MS) {
                        continue;
                    }
                    state.fail(&id, UploadError::TargetGone, Commit::Gone, now_ms);
                }
                let upload = &state.uploads[&id];
                let expired = match upload.phase {
                    Phase::Committed => now_ms >= upload.expires_ms,
                    Phase::Open => now_ms >= upload.created_ms.saturating_add(MAX_RETENTION_MS),
                    Phase::Gone => true,
                    Phase::Committing {
                        ..
                    } => false,
                };
                let forget = match upload.phase {
                    Phase::Gone => upload
                        .gone_ms
                        .is_some_and(|gone| now_ms >= gone.saturating_add(TOMBSTONE_MS)),
                    _ => expired,
                };
                if expired {
                    staged.extend(state.release(&id));
                }
                if forget {
                    finished.extend(state.uploads.remove(&id).and_then(|upload| upload.task));
                }
            }
            (staged, finished)
        };
        drop(finished);
        let count = staged.len();
        delete(staged);
        count
    }

    /// Runtime teardown: every staged file goes, and the ids are remembered as retired.
    pub(super) fn clear(&self) {
        let (staged, ids, tasks) = {
            let mut state = lock(&self.state);
            let ids: Vec<String> = state.uploads.keys().cloned().collect();
            let staged: Vec<_> = ids.iter().filter_map(|id| state.release(id)).collect();
            let tasks: Vec<JoinHandle<()>> = state
                .uploads
                .drain()
                .filter_map(|(_, upload)| upload.task)
                .collect();
            (staged, ids, tasks)
        };
        retire(ids);
        for task in tasks {
            task.abort();
        }
        delete(staged);
    }

    pub fn reserved_bytes(&self) -> u64 {
        lock(&self.state).reserved
    }
}

struct Layout {
    files: Vec<(PathBuf, u64)>,
    commit: Vec<PathBuf>,
}

/// Staged names are basenames only; a folder upload rebuilds the picked tree under one root
/// whose path is what Chrome enumerates.
fn layout(specs: &[FileSpec], directory: bool) -> Result<Layout, String> {
    let mut files = Vec::with_capacity(specs.len());
    if !directory {
        for (index, spec) in specs.iter().enumerate() {
            let name = sanitize_name(&spec.name)
                .ok_or_else(|| format!("file {index} has no usable name"))?;
            files.push((PathBuf::from(index.to_string()).join(name), spec.size));
        }
        let commit = files.iter().map(|(path, _)| path.clone()).collect();
        return Ok(Layout {
            files,
            commit,
        });
    }
    let mut root: Option<String> = None;
    let mut seen = HashSet::new();
    let mut folders = HashSet::new();
    for (index, spec) in specs.iter().enumerate() {
        let relative = spec
            .relative_path
            .as_deref()
            .ok_or_else(|| format!("file {index} of a folder upload has no relative_path"))?;
        let parts: Vec<&str> = relative.split(['/', '\\']).collect();
        if parts.len() < 2 || parts.len() > MAX_DEPTH {
            return Err(format!("file {index} has an invalid relative_path"));
        }
        let mut path = PathBuf::from("tree");
        let mut first = None;
        for part in &parts {
            let clean = sanitize_name(part)
                .ok_or_else(|| format!("file {index} has an invalid relative_path"))?;
            first.get_or_insert_with(|| clean.clone());
            path.push(clean);
        }
        let first = first.expect("a relative path has components");
        match &root {
            None => root = Some(first),
            Some(root) if *root == first => {}
            Some(_) => return Err("all files of a folder upload share one folder".into()),
        }
        let mut folder = path.parent();
        while let Some(parent) = folder.filter(|parent| parent != &Path::new("tree")) {
            folders.insert(parent.to_path_buf());
            folder = parent.parent();
        }
        if !seen.insert(path.clone()) {
            return Err(format!("file {index} repeats a path of the folder"));
        }
        files.push((path, spec.size));
    }
    if files.iter().any(|(path, _)| folders.contains(path)) {
        return Err("a file and a folder share one path".into());
    }
    let root = root.expect("at least one file");
    Ok(Layout {
        files,
        commit: vec![PathBuf::from("tree").join(root)],
    })
}

fn stage(root: &Path, dir: &Path, layout: &Layout) -> std::io::Result<()> {
    private_dir(root)?;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    for (relative, _) in &layout.files {
        let path = dir.join(relative);
        if !path.starts_with(dir) {
            return Err(std::io::Error::other("staging path escapes the upload"));
        }
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(&path)?;
    }
    Ok(())
}

/// Creates `path` (and missing parents) readable by the engine's user only.
pub(crate) fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// A page- or user-provided file name reduced to one safe path component.
pub(crate) fn sanitize_name(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return None;
    }
    let mut name = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if name.len() + ch.len_utf8() > NAME_BYTES {
            break;
        }
        name.push(ch);
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        name.insert(0, '_');
        if name.len() > NAME_BYTES {
            name.pop();
        }
    }
    Some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::events::Chooser;

    fn chooser(tab_id: &str, mode: ChooserMode, directory: bool) -> PendingChooser {
        PendingChooser {
            chooser: Chooser {
                chooser_id: format!("{tab_id}-chooser"),
                mode,
                accept: Vec::new(),
                directory,
                frame_origin: "https://example.test".into(),
                opened_ms: 1,
            },
            tab_id: tab_id.into(),
            frame_id: "frame".into(),
            backend_node_id: 7,
            object_id: Some("input-7".into()),
            route: Default::default(),
            epoch: 3,
        }
    }

    const NOW: u64 = 1_000_000_000;

    fn file(name: &str, size: u64) -> FileSpec {
        FileSpec {
            name: name.into(),
            size,
            mime: None,
            relative_path: None,
        }
    }

    fn folder(path: &str, size: u64) -> FileSpec {
        FileSpec {
            name: path.rsplit('/').next().unwrap().into(),
            size,
            mime: None,
            relative_path: Some(path.into()),
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn names_are_reduced_to_one_safe_component() {
        assert_eq!(sanitize_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(
            sanitize_name("C:\\Users\\me\\report.pdf").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(
            sanitize_name("a\u{0}b\nc.txt").as_deref(),
            Some("a_b_c.txt")
        );
        assert_eq!(
            sanitize_name("what?<now>.txt").as_deref(),
            Some("what__now_.txt")
        );
        assert_eq!(sanitize_name("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(sanitize_name("com1").as_deref(), Some("_com1"));
        assert_eq!(sanitize_name(".bashrc").as_deref(), Some(".bashrc"));
        assert_eq!(sanitize_name("trailing. . ").as_deref(), Some("trailing"));
        for unusable in ["", ".", "..", "...", "dir/", "  "] {
            assert_eq!(sanitize_name(unusable), None, "{unusable:?}");
        }
        let long = sanitize_name(&"é".repeat(300)).unwrap();
        assert_eq!(long.len(), 254);
        assert!(long.chars().all(|ch| ch == 'é'));
    }

    #[test]
    fn plain_uploads_stage_each_basename_in_its_own_private_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let begun = uploads
            .begin(
                &root,
                &chooser("tab", ChooserMode::Multiple, false),
                &[file("../secret/report.pdf", 2), file("report.pdf", 0)],
                NOW,
            )
            .unwrap();
        assert_eq!(
            (begun.chunk_bytes, begun.max_total_bytes),
            (4 * 1024 * 1024, 2 * 1024 * 1024 * 1024)
        );
        assert!(valid_upload_id(&begun.upload_id));
        let staged = root.join(&begun.upload_id);
        let first = staged.join("0").join("report.pdf");
        let second = staged.join("1").join("report.pdf");
        assert_eq!(std::fs::read(&first).unwrap(), b"");
        assert_eq!(std::fs::read(&second).unwrap(), b"");
        #[cfg(unix)]
        {
            assert_eq!(mode(&root), 0o700);
            assert_eq!(mode(&staged), 0o700);
            assert_eq!(mode(&staged.join("0")), 0o700);
            assert_eq!(mode(&first), 0o600);
        }
        assert_eq!(uploads.chunk(&begun.upload_id, 0, 0, b"hi"), Ok(2));
        assert_eq!(uploads.chunk(&begun.upload_id, 1, 0, b""), Ok(0));
        let plan = uploads.prepare_commit(&begun.upload_id, NOW).unwrap();
        assert_eq!(
            plan,
            CommitPlan {
                upload_id: begun.upload_id.clone(),
                tab_id: "tab".into(),
                chooser_id: "tab-chooser".into(),
                frame_id: "frame".into(),
                epoch: 3,
                paths: vec![
                    first.to_str().unwrap().to_owned(),
                    second.to_str().unwrap().to_owned()
                ],
                files: 2,
            }
        );
        assert_eq!(std::fs::read(&first).unwrap(), b"hi");
    }

    fn valid_upload_id(id: &str) -> bool {
        id.len() >= 32 && crate::shell::downloads::valid_id(id)
    }

    #[test]
    fn folder_uploads_rebuild_the_tree_and_commit_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let begun = uploads
            .begin(
                &root,
                &chooser("tab", ChooserMode::Multiple, true),
                &[folder("photos/2024/a.jpg", 3), folder("photos/b.txt", 0)],
                NOW,
            )
            .unwrap();
        let tree = root.join(&begun.upload_id).join("tree").join("photos");
        assert!(tree.join("2024").join("a.jpg").is_file());
        assert!(tree.join("b.txt").is_file());
        #[cfg(unix)]
        assert_eq!(mode(&tree.join("2024")), 0o700);
        uploads.chunk(&begun.upload_id, 0, 0, b"jpg").unwrap();
        let plan = uploads.prepare_commit(&begun.upload_id, NOW).unwrap();
        assert_eq!(plan.paths, vec![tree.to_str().unwrap().to_owned()]);
        assert_eq!(plan.files, 2);
    }

    #[test]
    fn invalid_layouts_are_refused_before_anything_is_staged() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let folder_chooser = chooser("tab", ChooserMode::Multiple, true);
        let cases: Vec<(PendingChooser, Vec<FileSpec>)> = vec![
            (folder_chooser.clone(), vec![folder("../x.txt", 1)]),
            (folder_chooser.clone(), vec![folder("a/../../x.txt", 1)]),
            (folder_chooser.clone(), vec![folder("a//x.txt", 1)]),
            (folder_chooser.clone(), vec![folder("solo.txt", 1)]),
            (
                folder_chooser.clone(),
                vec![folder("a/x", 1), folder("b/y", 1)],
            ),
            (
                folder_chooser.clone(),
                vec![folder("a/x", 1), folder("a/x", 2)],
            ),
            (
                folder_chooser.clone(),
                vec![folder("a/x", 1), folder("a/x/y", 1)],
            ),
            (folder_chooser.clone(), vec![file("loose.txt", 1)]),
            (
                chooser("tab", ChooserMode::Single, false),
                vec![file("a", 1), file("b", 1)],
            ),
            (chooser("tab", ChooserMode::Multiple, false), vec![]),
            (
                chooser("tab", ChooserMode::Multiple, false),
                vec![file("..", 1)],
            ),
            (
                chooser("tab", ChooserMode::Multiple, false),
                (0..=MAX_FILES)
                    .map(|index| file(&format!("{index}"), 0))
                    .collect(),
            ),
        ];
        for (chooser, specs) in cases {
            let refused = uploads.begin(&root, &chooser, &specs, NOW);
            assert!(
                matches!(refused, Err(UploadError::Invalid(_))),
                "{specs:?} -> {refused:?}"
            );
        }
        assert!(!root.exists());
        assert_eq!(uploads.reserved_bytes(), 0);
    }

    #[test]
    fn the_quota_is_shared_by_the_runtime_and_freed_by_abort() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let multiple = chooser("tab", ChooserMode::Multiple, false);
        let half = MAX_TOTAL_BYTES / 2 + 1;
        let first = uploads
            .begin(&root, &multiple, &[file("a", half)], NOW)
            .unwrap();
        assert_eq!(
            uploads.begin(&root, &multiple, &[file("b", half)], NOW),
            Err(UploadError::Quota)
        );
        assert_eq!(
            uploads.begin(&root, &multiple, &[file("c", u64::MAX), file("d", 1)], NOW),
            Err(UploadError::Quota)
        );
        uploads.abort(&first.upload_id).unwrap();
        assert!(!root.join(&first.upload_id).exists());
        assert_eq!(uploads.abort(&first.upload_id), Err(UploadError::NotFound));
        uploads
            .begin(&root, &multiple, &[file("b", half)], NOW)
            .unwrap();
        assert_eq!(uploads.reserved_bytes(), half);
    }

    #[test]
    fn chunks_continue_only_where_the_received_bytes_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let id = uploads
            .begin(
                &root,
                &chooser("tab", ChooserMode::Single, false),
                &[file("a.bin", 10)],
                NOW,
            )
            .unwrap()
            .upload_id;
        assert_eq!(uploads.chunk(&id, 0, 0, b"hello"), Ok(5));
        assert_eq!(
            uploads.chunk(&id, 0, 0, b"hello"),
            Err(UploadError::BadOffset(5))
        );
        assert_eq!(
            uploads.chunk(&id, 0, 7, b"xyz"),
            Err(UploadError::BadOffset(5))
        );
        assert!(matches!(
            uploads.chunk(&id, 0, 5, b"world!"),
            Err(UploadError::Invalid(_))
        ));
        assert!(matches!(
            uploads.chunk(&id, 1, 0, b"x"),
            Err(UploadError::Invalid(_))
        ));
        assert_eq!(uploads.chunk(&id, 0, 5, b""), Ok(5));
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::Incomplete)
        );
        assert_eq!(uploads.chunk(&id, 0, 5, b"world"), Ok(10));
        assert_eq!(
            std::fs::read(root.join(&id).join("0").join("a.bin")).unwrap(),
            b"helloworld"
        );
        assert_eq!(
            uploads.chunk("missing", 0, 0, b"x"),
            Err(UploadError::NotFound)
        );
        uploads.prepare_commit(&id, NOW).unwrap();
        assert_eq!(
            uploads.chunk(&id, 0, 10, b""),
            Err(UploadError::StalePrompt)
        );
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::Committing)
        );
        uploads.finish_commit(&id, Commit::Retry(Retry::RuntimeBusy), NOW);
        uploads.prepare_commit(&id, NOW).unwrap();
        uploads.finish_commit(&id, Commit::Done, NOW);
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::StalePrompt)
        );
        assert_eq!(uploads.abort(&id), Ok(()));
        assert!(root.join(&id).join("0").join("a.bin").is_file());
    }

    #[test]
    fn a_closed_chooser_turns_open_uploads_into_target_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let pending = chooser("tab", ChooserMode::Single, false);
        let id = uploads
            .begin(&root, &pending, &[file("a.bin", 4)], NOW)
            .unwrap()
            .upload_id;
        uploads.chunk(&id, 0, 0, b"ab").unwrap();
        uploads.chooser_gone("other-chooser", NOW);
        assert_eq!(uploads.chunk(&id, 0, 2, b"c"), Ok(3));
        uploads.chooser_gone(&pending.chooser.chooser_id, NOW);
        assert_eq!(uploads.chunk(&id, 0, 3, b"d"), Err(UploadError::TargetGone));
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::TargetGone)
        );
        let now = NOW;
        assert_eq!(uploads.sweep(now), 1);
        assert!(!root.join(&id).exists());
        assert_eq!(uploads.reserved_bytes(), 0);
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::TargetGone)
        );
        assert_eq!(uploads.sweep(now + TOMBSTONE_MS), 0);
        assert_eq!(uploads.prepare_commit(&id, NOW), Err(UploadError::NotFound));
    }

    #[test]
    fn committed_files_stay_ten_minutes_after_navigation_or_tab_close_and_at_most_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let start = NOW;
        let begin = |tab: &str, size: u64| {
            uploads
                .begin(
                    &root,
                    &chooser(tab, ChooserMode::Single, false),
                    &[file("a", size)],
                    start,
                )
                .unwrap()
                .upload_id
        };
        let commit = |tab: &str| {
            let id = begin(tab, 0);
            uploads.prepare_commit(&id, NOW).unwrap();
            uploads.finish_commit(&id, Commit::Done, start);
            root.join(id)
        };
        let navigated = commit("navigated");
        let closed = commit("closed");
        let staying = commit("staying");
        let late = commit("late");
        let gone = begin("closed", 1);
        let open = root.join(begin("open", 1));
        let minute: u64 = 60 * 1000;
        uploads.tab_navigated("navigated", start + 5 * minute);
        assert_eq!(uploads.sweep(start + 15 * minute - 1), 0);
        assert!(navigated.exists());
        assert_eq!(uploads.sweep(start + 15 * minute), 1);
        assert!(!navigated.exists() && closed.exists());
        uploads.tabs_closed(|tab| tab == "closed", start + 20 * minute);
        assert_eq!(
            uploads.chunk(&gone, 0, 0, b"x"),
            Err(UploadError::TargetGone)
        );
        assert_eq!(uploads.sweep(start + 20 * minute), 1);
        assert!(!root.join(&gone).exists() && closed.exists());
        assert_eq!(uploads.sweep(start + 30 * minute - 1), 0);
        assert_eq!(uploads.sweep(start + 30 * minute), 1);
        assert!(!closed.exists() && staying.exists());
        uploads.tab_navigated("late", start + 55 * minute);
        assert_eq!(uploads.sweep(start + 60 * minute - 1), 0);
        assert!(staying.exists() && late.exists() && open.exists());
        assert_eq!(uploads.sweep(start + 60 * minute), 3);
        assert!(!staying.exists() && !late.exists() && !open.exists());
        assert_eq!(uploads.reserved_bytes(), 0);
    }

    #[test]
    fn the_privacy_probe_sees_staged_files_as_soon_as_they_are_made_and_deleted() {
        use refact_privacy::builtin::user_files_present;
        let cache = tempfile::tempdir().unwrap();
        let root = cache
            .path()
            .join("project_browser_profiles")
            .join("project")
            .join("artifacts")
            .join("rt")
            .join("uploads");
        let uploads = Uploads::default();
        assert!(!user_files_present(cache.path()));
        let id = uploads
            .begin(
                &root,
                &chooser("tab", ChooserMode::Single, false),
                &[file("a", 1)],
                NOW,
            )
            .unwrap()
            .upload_id;
        assert!(
            user_files_present(cache.path()),
            "the probe learns about a staged upload at once"
        );
        uploads.abort(&id).unwrap();
        assert!(
            !user_files_present(cache.path()),
            "the probe learns about a deleted upload at once"
        );
    }
    #[test]
    fn clear_deletes_every_staged_upload() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let id = uploads
            .begin(
                &root,
                &chooser("tab", ChooserMode::Single, false),
                &[file("a", 1)],
                NOW,
            )
            .unwrap()
            .upload_id;
        uploads.clear();
        assert!(!root.join(&id).exists());
        assert_eq!(uploads.reserved_bytes(), 0);
        assert_eq!(uploads.abort(&id), Err(UploadError::NotFound));
    }

    fn committing(uploads: &Uploads, root: &Path, tab: &str, start: u64) -> String {
        let id = uploads
            .begin(
                root,
                &chooser(tab, ChooserMode::Single, false),
                &[file("a.bin", 2)],
                start,
            )
            .unwrap()
            .upload_id;
        uploads.chunk(&id, 0, 0, b"ab").unwrap();
        uploads.prepare_commit(&id, NOW).unwrap();
        id
    }

    #[test]
    fn a_commit_stuck_past_the_watchdog_fails_and_frees_its_quota() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let start = NOW;
        let id = committing(&uploads, &root, "tab", start);
        let waiting = uploads.commit_outcome(&id).unwrap();
        assert_eq!(uploads.reserved_bytes(), 2);
        assert_eq!(uploads.sweep(start + COMMIT_WATCHDOG_MS - 1), 0);
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::Committing)
        );
        assert_eq!(uploads.sweep(start + COMMIT_WATCHDOG_MS), 1);
        assert_eq!(*waiting.borrow(), Some(Commit::Gone));
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::TargetGone)
        );
        assert_eq!(uploads.reserved_bytes(), 0);
        assert!(!root.join(&id).exists());
    }

    #[test]
    fn closing_the_chooser_or_the_tab_resolves_a_commit_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let start = NOW;
        let by_chooser = committing(&uploads, &root, "tab-a", start);
        let waiting = uploads.commit_outcome(&by_chooser).unwrap();
        uploads.chooser_gone("tab-a-chooser", start);
        assert_eq!(*waiting.borrow(), Some(Commit::Gone));
        assert_eq!(
            uploads.prepare_commit(&by_chooser, NOW),
            Err(UploadError::TargetGone)
        );
        uploads.finish_commit(&by_chooser, Commit::Done, start);
        assert_eq!(
            uploads.prepare_commit(&by_chooser, NOW),
            Err(UploadError::TargetGone),
            "a late answer from the commit must not revive it"
        );
        let by_tab = committing(&uploads, &root, "tab-b", start);
        uploads.tabs_closed(|tab| tab == "tab-b", start);
        assert_eq!(
            uploads.prepare_commit(&by_tab, NOW),
            Err(UploadError::TargetGone)
        );
        assert_eq!(uploads.sweep(start), 2);
        assert_eq!(uploads.reserved_bytes(), 0);
    }

    #[test]
    fn a_second_commit_joins_the_one_in_flight_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let start = NOW;
        let id = committing(&uploads, &root, "tab", start);
        let mut first = uploads.commit_outcome(&id).unwrap();
        assert_eq!(*first.borrow_and_update(), None);
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::Committing),
            "stale_prompt must mean only that the upload was committed"
        );
        uploads.finish_commit(&id, Commit::Done, start);
        assert!(first.has_changed().unwrap());
        assert_eq!(*first.borrow(), Some(Commit::Done));
        let late = uploads.commit_outcome(&id).unwrap();
        assert_eq!(
            *late.borrow(),
            Some(Commit::Done),
            "a late joiner still sees the outcome"
        );
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::StalePrompt)
        );
    }

    #[test]
    fn a_transient_failure_reopens_the_upload_and_a_final_one_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let id = committing(&uploads, &root, "tab", NOW);
        let busy = Commit::Retry(Retry::TabBusy {
            agent: true,
        });
        uploads.finish_commit(&id, busy.clone(), NOW);
        assert_eq!(*uploads.commit_outcome(&id).unwrap().borrow(), Some(busy));
        let plan = uploads.prepare_commit(&id, NOW).unwrap();
        assert_eq!(
            (plan.tab_id.as_str(), plan.frame_id.as_str()),
            ("tab", "frame")
        );
        assert_eq!(*uploads.commit_outcome(&id).unwrap().borrow(), None);
        uploads.finish_commit(&id, Commit::StaleRuntime, NOW);
        assert_eq!(
            uploads.prepare_commit(&id, NOW),
            Err(UploadError::StaleRuntime)
        );
        assert_eq!(
            uploads.chunk(&id, 0, 2, b""),
            Err(UploadError::StaleRuntime)
        );
        assert_eq!(uploads.sweep(NOW), 1);
        assert_eq!(uploads.reserved_bytes(), 0);
    }

    #[test]
    fn clearing_a_runtime_retires_its_upload_ids_and_closes_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("uploads");
        let uploads = Uploads::default();
        let id = committing(&uploads, &root, "tab", NOW);
        let waiting = uploads.commit_outcome(&id).unwrap();
        assert!(!retired(&id));
        uploads.clear();
        assert!(retired(&id));
        assert!(!retired("never-seen"));
        assert!(
            waiting.has_changed().is_err(),
            "the commit's waiters see it end"
        );
        assert!(!uploads.knows(&id));
    }
}
