//! Notes on disk about what each client has seen of its chats.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::{spawn_blocking, JoinHandle};
use uuid::Uuid;

use crate::chat::Seen;
use crate::ids::SessionId;

const FOLDER: &str = "acp-seen";
const VERSION: u32 = 1;
/// A client that did not come back for this long starts over.
const MAX_AGE: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// The notes of one client, one file for each session.
#[derive(Debug)]
pub struct SeenStore {
    root: PathBuf,
    client: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Note {
    version: u32,
    session: String,
    seen: Seen,
}

impl SeenStore {
    pub fn new(state_dir: &Path, client: &str) -> Arc<Self> {
        let root = state_dir.join(FOLDER);
        let plain = |letter: char| letter.is_ascii_alphanumeric();
        let mut name: String = client
            .chars()
            .map(|letter| if plain(letter) { letter } else { '-' })
            .take(40)
            .collect();
        // Different names can look the same without their other letters.
        for byte in &Sha256::digest(client)[..4] {
            name.push_str(&format!("{byte:02x}"));
        }
        Arc::new(Self {
            client: root.join(name.to_ascii_lowercase()),
            root,
        })
    }

    fn file(&self, session: &SessionId) -> PathBuf {
        self.client.join(format!("{session}.json"))
    }

    pub async fn load(self: &Arc<Self>, session: &SessionId) -> Option<Seen> {
        let (file, session) = (self.file(session), session.to_string());
        let read = move || match fs::read(&file) {
            Ok(note) => match serde_json::from_slice::<Note>(&note) {
                Ok(note) if note.version == VERSION && note.session == session => Some(note.seen),
                _ => {
                    tracing::warn!("a note of what the editor has seen cannot be read");
                    None
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(%error, "a note of what the editor has seen cannot be read");
                None
            }
        };
        spawn_blocking(read).await.ok().flatten()
    }

    /// Writes the whole note or nothing. Await one note before the next about the same session.
    pub fn save(self: &Arc<Self>, session: &SessionId, seen: Seen) -> JoinHandle<()> {
        let file = self.file(session);
        let note = Note {
            version: VERSION,
            session: session.to_string(),
            seen,
        };
        spawn_blocking(move || {
            if let Err(error) = replace(&file, &note) {
                tracing::warn!(%error, "what the editor has seen could not be noted");
            }
        })
    }

    pub async fn forget(self: &Arc<Self>, session: &SessionId) {
        let file = self.file(session);
        let _ = spawn_blocking(move || fs::remove_file(file)).await;
    }

    /// Removes the notes of clients that did not come back, whichever they are.
    pub async fn clean_up(self: Arc<Self>) {
        let _ = spawn_blocking(move || remove_old(&self.root, SystemTime::now())).await;
    }
}

fn replace(file: &Path, note: &Note) -> io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let new = folder.join(format!("{}.tmp", Uuid::new_v4()));
    let written = fs::write(&new, serde_json::to_vec(note)?).and_then(|()| fs::rename(&new, file));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

fn remove_old(root: &Path, now: SystemTime) {
    let entries = |folder: &Path| fs::read_dir(folder).into_iter().flatten().flatten();
    for client in entries(root).filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir())) {
        for note in entries(&client.path()) {
            let is_note = note
                .path()
                .extension()
                .is_some_and(|extension| extension == "json" || extension == "tmp");
            let age = note
                .metadata()
                .ok()
                .filter(|data| is_note && data.is_file())
                .and_then(|data| now.duration_since(data.modified().ok()?).ok());
            if age.is_some_and(|age| age > MAX_AGE) {
                let _ = fs::remove_file(note.path());
            }
        }
        // Works for an empty folder only.
        let _ = fs::remove_dir(client.path());
    }
}

#[cfg(test)]
mod tests;
