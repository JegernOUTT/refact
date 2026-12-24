//! What a client is told first, after the response that opened its session.

use std::time::Duration;

use tokio::sync::mpsc;

use super::session::{Command, Ending, History, Session, Source};
use crate::update::{Severity, Update};

/// How long a client may need after the response until it listens. Nothing says when it does.
/// JetBrains Air loses what comes sooner, for up to a tenth of a second after a cold start.
const LISTENING_TIME: Duration = Duration::from_secs(1);

pub(super) struct Briefing {
    pub(super) history: History,
    /// Some of what the client missed could not be read.
    pub(super) incomplete: bool,
    pub(super) notices: Vec<String>,
}

impl Command {
    /// Whoever asks for anything else is listening.
    fn can_wait(&self) -> bool {
        matches!(self, Self::Row(_) | Self::Options(_) | Self::SetOption(_))
    }

    /// The client leaves, or wants to hear everything from the start.
    fn replaces_briefing(&self) -> bool {
        matches!(
            self,
            Self::Close(_)
                | Self::Open {
                    history: History::Whole,
                    ..
                }
        )
    }
}

impl Session {
    /// Until the client listens nothing happens in the session. A client that leaves before that has
    /// still missed what it missed. One that waits for a turn is listening.
    pub(super) async fn brief(
        &mut self,
        briefing: Briefing,
        commands: &mut mpsc::UnboundedReceiver<Command>,
    ) {
        let listens = tokio::time::sleep(LISTENING_TIME);
        tokio::pin!(listens);
        while self.prompts.is_empty() && self.deferred.iter().all(Command::can_wait) {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    None => return self.close(Ending::Disconnected),
                    Some(command) if command.replaces_briefing() => {
                        // The client goes on with it if it does not get everything.
                        self.briefing = Some(briefing);
                        return self.on_command(command);
                    }
                    Some(command) => self.deferred.push(command),
                },
                () = &mut listens => break,
            }
        }
        self.tell_briefing(briefing);
        for command in std::mem::take(&mut self.deferred) {
            self.on_command(command);
        }
    }

    pub(super) fn tell_briefing(&mut self, briefing: Briefing) {
        let replayed = matches!(briefing.history, History::Whole);
        if let History::Since(mut seen) = briefing.history {
            self.recalled.extend(std::mem::take(&mut seen.children));
            let (updates, whole) = self.chat.catch_up(&seen);
            if !whole || briefing.incomplete {
                self.tell_incomplete();
            }
            for update in updates {
                self.tell(update);
            }
        }
        for process in self.chat.open_processes() {
            self.follow_process(Source::Process(process));
        }
        let state = if replayed {
            // What was replayed about child agents was history.
            let working = self.chat.view().agents.iter();
            working
                .filter(|agent| !agent.status.is_final())
                .cloned()
                .map(Update::Child)
                .collect()
        } else {
            self.chat.current_state()
        };
        for update in state {
            self.tell(update);
        }
        self.settle_open_tasks(&self.id.clone());
        self.tell_commands();
        self.sync_context_window();
        for notice in briefing.notices {
            self.notice(Severity::Warning, notice);
        }
        self.link_editor();
        // A prompt that waited may answer what the chat asks.
        self.expect_answers();
    }
}
