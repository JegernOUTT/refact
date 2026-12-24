//! Child sessions in the form Air knows: announced once, together with their task.

use std::collections::hash_map::Entry;
use std::collections::HashMap;

use serde_json::{json, Value};

use super::new_tag;
use crate::ids::SessionId;
use crate::update::{Block, ChildAgent, ChildStatus, Update, UserMessage};

const NAME: usize = 80;

#[derive(Default)]
pub(in crate::v1) struct Children(HashMap<SessionId, Child>);

struct Child {
    parent: SessionId,
    title: String,
    /// What Air calls its session.
    session: String,
    announced: bool,
    over: bool,
}

/// For one piece of work: `<chat>~<tag>.<project>`.
fn new_session(child: &SessionId) -> String {
    let tag = format!("~{}.", new_tag());
    child.to_string().replacen('.', &tag, 1)
}

/// The child that has or had this session.
pub(in crate::v1) fn child_of(session: &str) -> Option<SessionId> {
    let (chat, rest) = session.split_once('~')?;
    let (_, project) = rest.split_once('.')?;
    format!("{chat}.{project}").parse().ok()
}

/// What Air has to hear because of an update.
#[derive(Default)]
pub(in crate::v1) struct Told {
    /// Updates of Air's own, with their sessions.
    pub own: Vec<(SessionId, Value)>,
    /// They say it all, so the update itself is not sent.
    pub enough: bool,
}

impl Children {
    /// What Air calls this session.
    pub fn name(&self, session: &SessionId) -> String {
        match self.0.get(session) {
            Some(child) => child.session.clone(),
            None => session.to_string(),
        }
    }

    /// Whether Air has a session for what this child works on.
    pub fn has(&self, session: &SessionId) -> bool {
        let child = self.0.get(session);
        child.is_some_and(|child| child.announced && !child.over)
    }

    pub fn tell(&mut self, session: &SessionId, update: &Update) -> Told {
        match update {
            Update::Child(agent) => Told {
                own: self.agent(session, agent),
                enough: true,
            },
            Update::ChildDirectory {
                ..
            } => Told {
                enough: true,
                ..Told::default()
            },
            // Air starts over with the session, and learns of its children again.
            Update::ReplayComplete => {
                for child in self.0.values_mut() {
                    child.announced &= child.parent != *session;
                }
                Told::default()
            }
            update => match self.0.get_mut(session) {
                Some(child) if !child.announced => {
                    let task = match update {
                        Update::UserMessage(message) => task(message),
                        _ => None,
                    };
                    Told {
                        enough: task.is_some(),
                        own: vec![child.announce(task)],
                    }
                }
                _ => Told::default(),
            },
        }
    }

    fn agent(&mut self, parent: &SessionId, agent: &ChildAgent) -> Vec<(SessionId, Value)> {
        let Some(id) = &agent.session else {
            return Vec::new();
        };
        let over = agent.status.is_final();
        let child = match self.0.entry(id.clone()) {
            Entry::Occupied(child) => child.into_mut(),
            // It was over before Air could see any of it. The call that started it has the report.
            Entry::Vacant(_) if over => return Vec::new(),
            Entry::Vacant(place) => place.insert(Child {
                parent: parent.clone(),
                title: agent.title.clone(),
                session: new_session(id),
                announced: false,
                over: false,
            }),
        };
        if child.over == over {
            return Vec::new();
        }
        child.over = over;
        if !over {
            // It works again, on another task.
            child.session = new_session(id);
            child.announced = false;
            return Vec::new();
        }
        let mut told = Vec::new();
        if !child.announced {
            told.push(child.announce(None));
        }
        let state = match agent.status {
            ChildStatus::Failed => "failed",
            ChildStatus::Cancelled => "cancelled",
            _ => "completed",
        };
        told.push((
            child.parent.clone(),
            json!({
                "sessionUpdate": "subagent_state_update",
                "subagentSessionId": child.session,
                "state": state,
            }),
        ));
        told
    }
}

impl Child {
    fn announce(&mut self, task: Option<String>) -> (SessionId, Value) {
        self.announced = true;
        let title = match self.title.trim() {
            "" => "Agent",
            title => title,
        };
        let mut spawned = json!({
            "sessionUpdate": "subagent_spawned",
            "subagentSessionId": self.session,
            "name": shortened(title),
            "task": title,
            "capabilities": {"cancel": true},
        });
        if let Some(task) = task {
            spawned["prompt"] = task.into();
        }
        (self.parent.clone(), spawned)
    }
}

fn task(message: &UserMessage) -> Option<String> {
    let texts: Vec<_> = message
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Text(text) => Some(text.trim()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

fn shortened(title: &str) -> String {
    let line = title.lines().next().unwrap_or_default();
    match line.char_indices().nth(NAME) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}
