//! The commands that the user can type: the project's, and the skills that the client lends.
//!
//! The engine announces the former. It has to be asked for the latter, each time the client lent
//! others.

use futures::FutureExt;

use super::session::{Event, Session};
use crate::backend::BackendError;
use crate::update::{Command, Update};

#[derive(Default)]
pub(super) struct LentSkills {
    known: Vec<Command>,
    /// The latest question. What an earlier one finds is out of date.
    asked: u64,
}

impl Session {
    pub(super) fn ask_for_lent_skills(&mut self) {
        let serial = self.next_serial();
        self.lent_skills.asked = serial;
        let (catalog, chat) = (self.catalog.clone(), self.id.chat_id().to_owned());
        let asking = async move {
            Event::SkillsFound {
                serial,
                result: catalog.lent_skills(&chat).await,
            }
        };
        self.jobs.push(asking.boxed());
    }

    pub(super) fn on_skills_found(
        &mut self,
        serial: u64,
        result: Result<Vec<Command>, BackendError>,
    ) {
        if self.lent_skills.asked != serial {
            return;
        }
        match result {
            Ok(found) if found != self.lent_skills.known => {
                self.lent_skills.known = found;
                self.tell_commands();
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("the editor's skills are not listed: {error}"),
        }
    }

    pub(super) fn tell_commands(&mut self) {
        let mut commands = self.catalog.commands();
        for skill in &self.lent_skills.known {
            if commands.iter().all(|known| known.name != skill.name) {
                commands.push(skill.clone());
            }
        }
        self.tell(Update::Commands(commands));
    }
}
