//! Remembering what the client has seen of the chat, for when it comes back.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;

use super::session::{after, Event, Session};
use super::CLOSE_TIMEOUT;
use crate::chat::Seen;
use crate::components::seen::SeenStore;

/// Between something new and the note of it. An agent that is killed repeats this much.
const DELAY: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Memory {
    store: Option<Arc<SeenStore>>,
    /// The client heard something since the last note.
    pub(super) stale: bool,
    due: bool,
    writing: Option<JoinHandle<()>>,
    noted: Option<Seen>,
    /// What the client had seen when it left, if that is worth a note.
    left_with: Option<Option<Seen>>,
}

impl Memory {
    pub(super) fn new(store: Option<Arc<SeenStore>>) -> Self {
        Self {
            store,
            ..Self::default()
        }
    }
}

impl Session {
    /// Whether the client was told everything that the chat counts as told.
    fn knows_all(&self) -> bool {
        !self.failing.is_held() && self.untold.is_empty()
    }

    /// `None` for a chat that nobody used, which is deleted in the end, and for a client that has not
    /// heard everything yet.
    fn seen(&self) -> Option<Seen> {
        if (self.unused && !self.chat.is_used()) || !self.knows_all() {
            return None;
        }
        let mut seen = self.chat.seen()?;
        let at_work = self.children.iter().filter(|(_, child)| child.works());
        seen.children = at_work
            .filter_map(|(id, child)| Some((id.to_string(), child.seen()?)))
            .collect();
        Some(seen)
    }

    pub(super) fn settle_memory(&mut self) {
        if self.memory.store.is_some() && self.memory.stale && !self.memory.due {
            self.memory.due = true;
            self.jobs.push(after(DELAY, Event::NoteDue));
        }
    }

    pub(super) fn on_note_due(&mut self) {
        self.memory.due = false;
        self.note();
    }

    /// What is told from here on does not reach the client any more.
    pub(super) fn client_left(&mut self) {
        if self.memory.left_with.is_none() {
            self.memory.left_with = Some(self.seen());
        }
    }

    pub(super) fn note(&mut self) {
        let writing = self.memory.writing.as_ref();
        if self.memory.left_with.is_some()
            || writing.is_some_and(|note| !note.is_finished())
            || !self.knows_all()
        {
            return;
        }
        self.memory.stale = false;
        if let (Some(store), Some(seen)) = (&self.memory.store, self.seen()) {
            if self.memory.noted.as_ref() != Some(&seen) {
                self.memory.noted = Some(seen.clone());
                self.memory.writing = Some(store.save(&self.id, seen));
            }
        }
    }

    pub(super) async fn last_note(&mut self) {
        let Some(store) = self.memory.store.clone() else {
            return;
        };
        let last = self.memory.left_with.take().unwrap_or_else(|| self.seen());
        let last = last.filter(|seen| self.memory.noted.as_ref() != Some(seen));
        let earlier = self.memory.writing.take();
        let id = self.id.clone();
        let written = tokio::time::timeout(CLOSE_TIMEOUT, async move {
            if let Some(earlier) = earlier {
                let _ = earlier.await;
            }
            if let Some(seen) = last {
                let _ = store.save(&id, seen).await;
            }
        });
        if written.await.is_err() {
            tracing::warn!("what the editor has seen was not noted in time");
        }
    }
}
