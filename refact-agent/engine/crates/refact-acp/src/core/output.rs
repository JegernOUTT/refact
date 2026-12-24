//! What commands print, as it comes.
//!
//! A client without terminals sees it as the content of the call, and every update repeats the end of
//! the output. So between two of them there is a pause.

use std::collections::HashMap;
use std::time::Duration;

use super::session::{after, has_ended, Event, Session, Source};
use crate::backend::Frame;
use crate::chat::{limit_output, Chat};
use crate::features::TerminalOutput;
use crate::update::Update;

const PAUSE: Duration = Duration::from_millis(500);
/// What a session keeps of the output, with that of its child agents. Only a client that loads the
/// session while it is open gets it once more.
const KEPT: usize = 8 * 1024 * 1024;

/// The commands whose output was just shown, each with whether there is more by now.
#[derive(Default)]
pub(super) struct Pauses(HashMap<Source, bool>);

impl Session {
    pub(super) fn on_output(&mut self, source: Source, frame: Frame) {
        let ended = has_ended(&frame);
        let waits = !ended && self.pauses.0.contains_key(&source);
        let Some((chat, process)) = self.chat_with(&source) else {
            return;
        };
        let updates = if waits {
            chat.hold_output(process, frame)
        } else {
            chat.apply_process(process, frame)
        };
        if ended {
            self.sources.drop_source(&source);
        } else if waits {
            self.pauses.0.insert(source.clone(), true);
        } else {
            self.pause(&source, &updates);
        }
        self.tell_output(&source, updates);
    }

    fn chat_with<'a>(&'a mut self, source: &'a Source) -> Option<(&'a mut Chat, &'a str)> {
        match source {
            Source::Process(process) => Some((&mut self.chat, process)),
            Source::ChildProcess(child, process) => {
                let child = self.children.get_mut(child)?;
                Some((&mut child.chat, process))
            }
            Source::Chat | Source::Child(_) => None,
        }
    }

    fn tell_output(&mut self, source: &Source, updates: Vec<Update>) {
        if let Source::ChildProcess(child, _) = source {
            self.tell_child(child, updates);
            return;
        }
        for update in updates {
            self.tell(update);
        }
    }

    fn pause(&mut self, source: &Source, updates: &[Update]) {
        let in_the_call = self.client.features().terminal_output == TerminalOutput::None;
        if in_the_call && !updates.is_empty() {
            self.pauses.0.insert(source.clone(), false);
            self.jobs
                .push(after(PAUSE, Event::PauseOver(source.clone())));
        }
    }

    pub(super) fn on_pause_over(&mut self, source: &Source) {
        if self.pauses.0.remove(source) == Some(true) {
            let updates = self.held_output(source);
            self.pause(source, &updates);
            self.tell_output(source, updates);
        }
    }

    /// Before something ends that the output belongs to.
    pub(super) fn tell_held_output(&mut self) {
        let mut held = Vec::new();
        for (source, more) in &mut self.pauses.0 {
            if std::mem::take(more) {
                held.push(source.clone());
            }
        }
        for source in held {
            let updates = self.held_output(&source);
            self.tell_output(&source, updates);
        }
    }

    fn held_output(&mut self, source: &Source) -> Vec<Update> {
        let found = self.chat_with(source);
        found.map_or_else(Vec::new, |(chat, process)| chat.show_output(process))
    }

    /// A session can be open for weeks.
    pub(super) fn limit_output(&mut self) {
        let children = self.children.values_mut().map(|child| &mut child.chat);
        let mut chats: Vec<_> = children.chain([&mut self.chat]).collect();
        limit_output(&mut chats, KEPT);
    }
}
