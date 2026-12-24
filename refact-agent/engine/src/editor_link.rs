//! Files through the editor that serves a chat.
//!
//! An editor lends a chat its open buffers by keeping one event stream open. While the stream lives,
//! the chat's file tools read what the user sees and write through the editor ([`OpenFile`]).
//! Requests go out on the stream, answers come back over HTTP ([`http`]). When the stream ends, the
//! chat works on disk again.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::file_activity::EditorView;

mod basis;
pub mod http;
mod open_file;
#[cfg(test)]
pub(crate) mod tests;

pub use open_file::{EditorNote, OpenFile};
use basis::{Bases, Standing};
use open_file::{holds, same_text, showable};

/// The largest text that is exchanged with an editor.
pub const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROOTS: usize = 64;
const MAX_CLIENT_CHARS: usize = 64;

// A write is two reads, the write and a read back. Together they stay below the time others wait
// for the file's lock (`lock_timeout_secs`, 30 s by default).
const READ_DEADLINE: Duration = Duration::from_secs(4);
const WRITE_DEADLINE: Duration = Duration::from_secs(15);
/// For an editor that has just let a request time out, so that many files do not add up.
const SILENT_DEADLINE: Duration = Duration::from_millis(500);
/// How long an editor may still carry out a write that it does not answer: after the write was
/// sent, or after the link has ended.
const LATE_WRITE: Duration = Duration::from_secs(60);
/// The waits before a link looks at a file that has changed on disk, until editor and disk agree.
/// A user may type on right after a save, and an editor takes a moment to load what others wrote.
const LOOKS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(200),
    Duration::from_millis(800),
];
/// How many files a link looks at at the same time.
const MAX_LOOKS: usize = 8;

const METHOD_NOT_FOUND: i64 = -32601;
const RESOURCE_NOT_FOUND: i64 = -32002;

/// Why a text is not exchanged with an editor, and what can be done with its file all the same.
fn too_large() -> String {
    format!(
        "it is larger than {} MiB. 💡 To change, move or delete the file, ask the user to save it, \
         and then use a shell command",
        MAX_TEXT_BYTES / (1024 * 1024)
    )
}

tokio::task_local! {
    static CHAT: String;
}

/// Runs a tool of `chat_id`. Only in here does file access reach the chat's editor.
pub async fn in_chat<F: std::future::Future>(chat_id: String, tool: F) -> F::Output {
    CHAT.scope(chat_id, tool).await
}

/// Every open link of this process. Like the locks and views of `file_activity`, which consult it,
/// it spans all chats: no managed write may destroy what one of the editors has not saved.
static OPEN_LINKS: LazyLock<Mutex<Vec<Weak<EditorLink>>>> = LazyLock::new(Default::default);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// The request never left the engine, so the editor did nothing.
    NotSent(String),
    /// The editor answered with an error.
    Refused { code: i64, message: String },
    /// The request left the engine and nothing tells whether the editor acted on it.
    Unknown(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSent(reason) | Self::Unknown(reason) => f.write_str(reason),
            Self::Refused {
                message, ..
            } => f.write_str(message),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LinkRequest {
    #[serde(default)]
    pub client: String,
    pub roots: Vec<PathBuf>,
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub write: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Another editor serves the chat.
    Exists,
    InvalidRoots(String),
}

#[derive(Default)]
pub struct EditorLinks {
    by_chat: Mutex<HashMap<String, Arc<EditorLink>>>,
    /// Ended links whose editor may still carry out a write, with their chat.
    ended: Mutex<Vec<(String, Arc<EditorLink>)>>,
}

impl EditorLinks {
    pub fn open(
        self: &Arc<Self>,
        chat_id: &str,
        request: LinkRequest,
    ) -> Result<LinkStream, OpenError> {
        let roots = roots(&request.roots).map_err(OpenError::InvalidRoots)?;
        let client: String = request
            .client
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_CLIENT_CHARS)
            .collect();
        let (outgoing, frames) = mpsc::unbounded_channel();
        let link = Arc::new(EditorLink {
            id: Uuid::new_v4(),
            generation: Uuid::new_v4(),
            token: format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
            client: if client.trim().is_empty() {
                "the editor".into()
            } else {
                client
            },
            roots,
            outgoing,
            ended: CancellationToken::new(),
            looks: Semaphore::new(MAX_LOOKS),
            state: Mutex::new(State {
                can_read: request.read,
                can_write: request.write,
                ..Default::default()
            }),
        });
        let mut by_chat = self.by_chat.lock();
        if by_chat.contains_key(chat_id) {
            return Err(OpenError::Exists);
        }
        by_chat.insert(chat_id.to_owned(), link.clone());
        drop(by_chat);
        let mut open = OPEN_LINKS.lock();
        open.retain(|link| link.strong_count() > 0);
        open.push(Arc::downgrade(&link));
        Ok(LinkStream {
            links: self.clone(),
            chat_id: chat_id.to_owned(),
            link,
            frames,
        })
    }

    /// The link of the chat whose tool is running. An editor that does not show its texts is of no
    /// use, because a write must not replace what nobody has read.
    pub fn current(&self) -> Option<Arc<EditorLink>> {
        let link = CHAT.try_with(|chat_id| self.get(chat_id)).ok().flatten();
        link.filter(|link| link.state.lock().can_read)
    }

    /// To be told about every change on disk, whoever made it.
    pub fn files_changed(&self, paths: &[PathBuf]) {
        let links: Vec<_> = self.by_chat.lock().values().cloned().collect();
        for link in links {
            link.files_changed(paths);
        }
    }

    fn get(&self, chat_id: &str) -> Option<Arc<EditorLink>> {
        self.by_chat.lock().get(chat_id).cloned()
    }

    /// The link that an answer is for. It may have ended while a write was on its way.
    fn addressed(&self, chat_id: &str, link_id: &str) -> Option<Arc<EditorLink>> {
        let open = self.get(chat_id);
        let ended = self.ended.lock();
        let ended = ended.iter().filter(|(chat, _)| chat == chat_id);
        open.into_iter()
            .chain(ended.map(|(_, link)| link.clone()))
            .find(|link| link.id.to_string() == link_id)
    }

    pub fn end_chat(&self, chat_id: &str) {
        let link = self.by_chat.lock().remove(chat_id);
        if let Some(link) = link {
            self.end(chat_id, link);
        }
    }

    fn end(&self, chat_id: &str, link: Arc<EditorLink>) {
        link.end();
        let mut ended = self.ended.lock();
        ended.retain(|(_, other)| other.id != link.id && other.has_writes_in_doubt());
        if link.has_writes_in_doubt() {
            ended.push((chat_id.to_owned(), link));
        }
    }
}

fn roots(requested: &[PathBuf]) -> Result<Vec<LinkedPath>, String> {
    if requested.len() > MAX_ROOTS {
        return Err(format!("a link has at most {MAX_ROOTS} roots"));
    }
    let mut roots = Vec::new();
    for root in requested {
        let named = root.to_str().filter(|_| root.is_absolute());
        let named = named.ok_or_else(|| format!("root {root:?} is not an absolute path"))?;
        // A directory that does not exist has no files to serve.
        if let Ok(real) = dunce::canonicalize(root) {
            roots.push(LinkedPath {
                real,
                named: named.to_owned(),
            });
        }
    }
    if roots.is_empty() {
        return Err("none of the roots exists".into());
    }
    Ok(roots)
}

/// Where a file or directory really is, and what the editor calls it.
#[derive(Debug, Clone)]
struct LinkedPath {
    real: PathBuf,
    named: String,
}

/// The engine's end of the event stream. Dropping it ends the link.
pub struct LinkStream {
    links: Arc<EditorLinks>,
    chat_id: String,
    link: Arc<EditorLink>,
    frames: mpsc::UnboundedReceiver<Frame>,
}

pub enum Frame {
    Request(String),
    Cancel(String),
}

impl LinkStream {
    pub fn ready(&self) -> String {
        json!({
            "type": "ready",
            "link_id": self.link.id,
            "generation": self.link.generation,
            "token": self.link.token,
        })
        .to_string()
    }

    /// The next frame to send, or `None` when the link ended. Cancel safe.
    pub async fn next(&mut self) -> Option<Frame> {
        tokio::select! {
            biased;
            _ = self.link.ended.cancelled() => None,
            frame = self.frames.recv() => frame,
        }
    }

    /// The event of a frame that is sent right now, or `None` when nobody waits for it any more.
    /// From here on a request counts as received by the editor.
    pub fn send(&self, frame: Frame) -> Option<String> {
        match frame {
            Frame::Request(id) => {
                let mut state = self.link.state.lock();
                let request = state.waiting.get_mut(&id)?;
                if let Some(write) = &mut request.write {
                    write.sent_at = Instant::now();
                }
                request.event.take()
            }
            Frame::Cancel(id) => Some(json!({"type": "cancel", "id": id}).to_string()),
        }
    }
}

impl Drop for LinkStream {
    fn drop(&mut self) {
        let mut by_chat = self.links.by_chat.lock();
        if by_chat
            .get(&self.chat_id)
            .is_some_and(|link| link.id == self.link.id)
        {
            by_chat.remove(&self.chat_id);
        }
        drop(by_chat);
        self.links.end(&self.chat_id, self.link.clone());
    }
}

pub struct EditorLink {
    id: Uuid,
    generation: Uuid,
    token: String,
    client: String,
    roots: Vec<LinkedPath>,
    outgoing: mpsc::UnboundedSender<Frame>,
    ended: CancellationToken,
    looks: Semaphore,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last_id: u64,
    waiting: HashMap<String, Waiting>,
    /// Writes that nobody waits for any more and the editor may still carry out.
    in_doubt: HashMap<String, SentWrite>,
    /// Files that may hold text in the editor which is not on disk, by their file activity key.
    unsaved: HashMap<String, LinkedPath>,
    bases: Bases,
    /// Files that a task looks at because they changed on disk, by their file activity key, and
    /// whether they have changed again since it began.
    changed: HashMap<String, bool>,
    ended_at: Option<Instant>,
    can_read: bool,
    can_write: bool,
    /// The last request timed out and the editor has not answered anything since.
    silent: bool,
}

struct Waiting {
    /// The event, until it is sent.
    event: Option<String>,
    write: Option<SentWrite>,
    reply: oneshot::Sender<Result<Option<String>, LinkError>>,
}

struct SentWrite {
    key: String,
    file: LinkedPath,
    text: String,
    sent_at: Instant,
}

impl State {
    fn writes_in_doubt(&self) -> impl Iterator<Item = &SentWrite> {
        let expired = self.ended_at.is_some_and(|at| at.elapsed() >= LATE_WRITE);
        self.in_doubt.values().filter(move |_| !expired)
    }

    /// Editor and disk agree on a file. A write in doubt has arrived, or had the time to.
    fn settle(&mut self, key: &str, shown: &str) {
        self.in_doubt.retain(|_, write| {
            let is_over = write.sent_at.elapsed() >= LATE_WRITE;
            write.key != key || !(is_over || holds(shown, &write.text))
        });
        self.unsaved.remove(key);
    }
}

fn key_of(path: &Path) -> String {
    crate::file_activity::resolve_key(path).0
}

impl EditorLink {
    pub fn is_open(&self) -> bool {
        !self.ended.is_cancelled()
    }

    fn end(&self) {
        let mut state = self.state.lock();
        if !self.is_open() {
            return;
        }
        self.ended.cancel();
        state.ended_at = Some(Instant::now());
        state.unsaved.clear();
        state.bases.clear();
        for (id, request) in std::mem::take(&mut state.waiting) {
            let reason = format!("{} disconnected before it answered", self.client);
            let sent = request.event.is_none();
            if let Some(write) = request.write.filter(|_| sent) {
                state.in_doubt.insert(id, write);
            }
            let _ = request.reply.send(Err(if sent {
                LinkError::Unknown(reason)
            } else {
                LinkError::NotSent(reason)
            }));
        }
    }

    /// An existing file whose real path is inside the roots.
    fn locate(&self, path: &Path) -> Option<LinkedPath> {
        let real = dunce::canonicalize(path).ok()?;
        real.is_file().then(|| self.name(real)).flatten()
    }

    fn name(&self, real: PathBuf) -> Option<LinkedPath> {
        let root = self
            .roots
            .iter()
            .filter(|root| real.starts_with(&root.real))
            .max_by_key(|root| root.real.components().count())?;
        let named = Path::new(&root.named).join(real.strip_prefix(&root.real).ok()?);
        Some(LinkedPath {
            named: named.to_str()?.to_owned(),
            real,
        })
    }

    /// Whether `path` is one of the files this editor shows and changes.
    pub fn covers(&self, path: &Path) -> bool {
        self.locate(path).is_some()
    }

    fn takes_new_file(&self, path: &Path, text: &str) -> bool {
        let writable = {
            let state = self.state.lock();
            state.can_read && state.can_write
        };
        let place = path
            .parent()
            .zip(path.file_name())
            .and_then(|(parent, name)| Some(dunce::canonicalize(parent).ok()?.join(name)))
            .and_then(|real| self.name(real));
        writable
            && place.is_some()
            && !path.is_symlink()
            && (1..=MAX_TEXT_BYTES).contains(&text.len())
            && !text.starts_with(open_file::BOM)
            && !text.contains("\r\n")
    }

    async fn read_text(&self, file: &LinkedPath) -> Result<String, LinkError> {
        let deadline = if self.state.lock().silent {
            SILENT_DEADLINE
        } else {
            READ_DEADLINE
        };
        self.ask(
            json!({"op": "read_text", "path": file.named}),
            None,
            deadline,
        )
        .await?
        .ok_or_else(|| LinkError::Refused {
            code: 0,
            message: format!("{} answered without a text", self.client),
        })
    }

    /// Judges what the editor shows by the file on disk, which has to be read after it: a text
    /// that the editor has just loaded is not a change by the user.
    fn compare(&self, file: &LinkedPath, shown: &str, disk: &str) -> Standing {
        let key = key_of(&file.real);
        let mut state = self.state.lock();
        let standing = state.bases.compare(&key, shown, disk);
        match standing {
            Standing::Same => state.settle(&key, shown),
            Standing::Outdated => {
                state.unsaved.remove(&key);
            }
            _ if self.is_open() => {
                state.unsaved.insert(key, file.clone());
            }
            _ => {}
        }
        standing
    }

    /// Looks at those of the files that the link has shown before. A user who saves often types on
    /// or undoes right after it, and only a look in between tells that from a change on disk that
    /// the editor has missed.
    fn files_changed(self: &Arc<Self>, paths: &[PathBuf]) {
        let mut state = self.state.lock();
        for path in paths {
            // The watcher reports real paths. A checkout can change thousands of files, so nothing
            // here may touch the disk.
            let key = path.to_string_lossy();
            let is_known = state.can_read && state.bases.knows(&key);
            let Some(file) = is_known.then(|| self.name(path.clone())).flatten() else {
                continue;
            };
            // Changes that arrive during a look share the next one.
            if state.changed.insert(key.to_string(), true).is_none() {
                tokio::spawn(self.clone().look_after_changes(key.to_string(), file));
            }
        }
    }

    async fn look_after_changes(self: Arc<Self>, key: String, file: LinkedPath) {
        loop {
            {
                let mut state = self.state.lock();
                if !state.changed.get_mut(&key).is_some_and(std::mem::take) {
                    state.changed.remove(&key);
                    return;
                }
            }
            for wait in LOOKS {
                tokio::time::sleep(wait).await;
                let _permit = self.looks.acquire().await;
                if self.look_at(&key, &file).await {
                    break;
                }
            }
        }
    }

    /// Compares the editor's text with the file on disk. Tells whether that is all there is to
    /// learn; whoever reads the file next finds out what went wrong.
    async fn look_at(&self, key: &str, file: &LinkedPath) -> bool {
        // The editor is spared a question after its own saves. Zed also takes the text that it gave
        // out last for the one that the next write is based on.
        let is_news = |disk: String| !self.state.lock().bases.is_based_on(key, &disk);
        if !showable(&file.real).await.is_some_and(is_news) {
            return true;
        }
        let Ok(shown) = self.read_text(file).await else {
            return true;
        };
        let Some(disk) = showable(&file.real).await else {
            return true;
        };
        self.compare(file, &shown, &disk) == Standing::Same
    }

    async fn write_text(&self, file: &LinkedPath, text: &str) -> Result<(), LinkError> {
        let write = SentWrite {
            key: key_of(&file.real),
            file: file.clone(),
            text: text.to_owned(),
            sent_at: Instant::now(),
        };
        let request = json!({"op": "write_text", "path": file.named, "text": text});
        self.ask(request, Some(write), WRITE_DEADLINE)
            .await
            .map(|_| ())
    }

    async fn ask(
        &self,
        mut request: serde_json::Value,
        write: Option<SentWrite>,
        deadline: Duration,
    ) -> Result<Option<String>, LinkError> {
        let (reply, mut answer) = oneshot::channel();
        let id = {
            let mut state = self.state.lock();
            if !self.is_open() {
                let reason = format!("{} is not connected any more", self.client);
                return Err(LinkError::NotSent(reason));
            }
            state.last_id += 1;
            let id = state.last_id.to_string();
            request["type"] = "request".into();
            request["id"] = id.clone().into();
            let waiting = Waiting {
                event: Some(request.to_string()),
                write,
                reply,
            };
            state.waiting.insert(id.clone(), waiting);
            // The receiver lives in the stream, whose end is noticed above.
            let _ = self.outgoing.send(Frame::Request(id.clone()));
            id
        };
        let request = OpenRequest {
            link: self,
            id,
        };
        if let Ok(answer) = tokio::time::timeout(deadline, &mut answer).await {
            return answer.unwrap_or_else(|_| Err(LinkError::Unknown("no answer came".into())));
        }
        let reason = format!(
            "{} did not answer within {} s",
            self.client,
            deadline.as_secs_f32()
        );
        let abandoned = self.abandon(&request.id);
        self.state.lock().silent |= abandoned.is_some();
        match abandoned {
            Some(true) => Err(LinkError::Unknown(reason)),
            Some(false) => Err(LinkError::NotSent(reason)),
            // The answer came after the deadline and before this look.
            None => answer
                .await
                .unwrap_or_else(|_| Err(LinkError::Unknown(reason))),
        }
    }

    /// Stops waiting for a request. Tells whether it was sent, or `None` if it is settled.
    fn abandon(&self, id: &str) -> Option<bool> {
        let mut state = self.state.lock();
        let request = state.waiting.remove(id)?;
        let sent = request.event.is_none();
        if sent {
            match request.write {
                // It cannot be taken back, so the editor is not asked to: its late answer still
                // tells when the file has come to rest.
                Some(write) => {
                    state.in_doubt.insert(id.to_owned(), write);
                }
                None => {
                    let _ = self.outgoing.send(Frame::Cancel(id.to_owned()));
                }
            }
        }
        Some(sent)
    }

    /// Hands an answer to its request, or settles a write in doubt. `false` when neither exists.
    fn answer(&self, id: &str, result: Result<Option<String>, LinkError>) -> bool {
        let mut state = self.state.lock();
        state.silent = false;
        if state.waiting.get(id).is_none_or(|w| w.event.is_some()) {
            return match result {
                Err(LinkError::Unknown(_)) => state.in_doubt.contains_key(id),
                _ => state.in_doubt.remove(id).is_some(),
            };
        }
        let Some(request) = state.waiting.remove(id) else {
            return false;
        };
        if let (Err(LinkError::Unknown(_)), Some(write)) = (&result, request.write) {
            state.in_doubt.insert(id.to_owned(), write);
        }
        drop(state);
        request.reply.send(result).is_ok()
    }

    fn has_writes_in_doubt(&self) -> bool {
        self.state.lock().writes_in_doubt().next().is_some()
    }

    fn refuse_write_in_doubt(&self, file: &LinkedPath) -> Result<(), String> {
        let key = key_of(&file.real);
        let state = self.state.lock();
        if state.writes_in_doubt().all(|write| write.key != key) {
            return Ok(());
        }
        Err(format!(
            "⚠️ {client} has not finished an earlier write to {:?}, so nothing was changed. \
             💡 Try again in a minute. If that does not help, ask the user to save or reload the \
             file in {client}",
            file.real,
            client = self.client
        ))
    }

    fn note_unsaved(&self, file: &LinkedPath) {
        let key = key_of(&file.real);
        let mut state = self.state.lock();
        if self.is_open() {
            state.unsaved.insert(key, file.clone());
        }
    }

    fn forget_unsaved(&self, file: &LinkedPath) {
        let key = key_of(&file.real);
        self.state.lock().unsaved.remove(&key);
    }

    /// The files at `path` that hold unsaved text or get it from a write in doubt.
    fn unsaved_at(&self, path: &Path, tree: bool) -> Vec<LinkedPath> {
        let mut files: HashMap<String, LinkedPath> = {
            let state = self.state.lock();
            let written = state.writes_in_doubt();
            let written = written.map(|write| (write.key.clone(), write.file.clone()));
            state.unsaved.clone().into_iter().chain(written).collect()
        };
        if files.is_empty() {
            return Vec::new();
        }
        if tree {
            let directory = dunce::canonicalize(path).unwrap_or_else(|_| path.to_owned());
            files.retain(|_, file| file.real.starts_with(&directory));
        } else {
            let key = key_of(path);
            files.retain(|file, _| *file == key);
        }
        files.into_values().collect()
    }
}

/// Settles a request whose caller goes away.
struct OpenRequest<'a> {
    link: &'a EditorLink,
    id: String,
}

impl Drop for OpenRequest<'_> {
    fn drop(&mut self) {
        self.link.abandon(&self.id);
    }
}

/// Refuses a write to a file, or to a directory with a file, that holds unsaved text in a linked
/// editor. `own` is the view of an edit that goes through its chat's own editor: the text it shows
/// is what the edit is based on, so it is not lost.
pub(crate) async fn refuse_known_unsaved(
    path: &Path,
    tree: bool,
    own: Option<&EditorView<'_>>,
) -> Result<(), String> {
    let links: Vec<_> = OPEN_LINKS.lock().iter().filter_map(Weak::upgrade).collect();
    for link in links {
        if own.is_some_and(|view| view.link.id == link.id) {
            continue;
        }
        for file in link.unsaved_at(path, tree) {
            // The look may settle a write in doubt.
            let is_safe = unsaved_text_is_safe(&link, &file, own).await?;
            link.refuse_write_in_doubt(&file)?;
            if !is_safe {
                return Err(format!(
                    "⚠️ {:?} has changes in {} that are not saved to disk, so it cannot be \
                     changed safely. 💡 Ask the user to save or revert it there, then cat() the \
                     file again",
                    file.real, link.client
                ));
            }
        }
    }
    Ok(())
}

/// Asks the editor, because the user may have saved the file since it was noted.
async fn unsaved_text_is_safe(
    link: &EditorLink,
    file: &LinkedPath,
    own: Option<&EditorView<'_>>,
) -> Result<bool, String> {
    let shown = match link.read_text(file).await {
        Ok(shown) => shown,
        Err(LinkError::Refused {
            code: RESOURCE_NOT_FOUND,
            ..
        }) => {
            link.state.lock().settle(&key_of(&file.real), "");
            return Ok(true);
        }
        Err(_) => return Ok(!link.is_open()),
    };
    let safe = match tokio::fs::read(&file.real).await.map(String::from_utf8) {
        Ok(Ok(disk)) => matches!(
            link.compare(file, &shown, &disk),
            Standing::Same | Standing::Outdated
        ),
        Ok(Err(_)) => false,
        // For a file that does not exist an editor may answer with an empty text.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = key_of(&file.real);
            let mut state = link.state.lock();
            let nothing_to_lose = shown.is_empty() || state.bases.was_on_disk(&key, &shown);
            if nothing_to_lose {
                state.settle(&key, &shown);
            }
            nothing_to_lose
        }
        Err(error) => return Err(format!("Failed to inspect {:?}: {error}", file.real)),
    };
    Ok(safe || own.is_some_and(|view| same_text(&shown, view.text)))
}
