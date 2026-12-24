//! Child agents in the games. Clients show them as sessions of their own.

use super::*;

/// The ids of their chats begin with it.
const HELPER: &str = "helper-";

pub(super) struct Child {
    chat: FakeChat,
    /// Everything it said.
    words: Vec<String>,
    /// When the chat of its parent was told.
    ended: Option<usize>,
}

/// Whether the client hears this in the session of a child agent.
pub(super) fn is_of_a_child(line: &Value) -> bool {
    let session = line["params"]["sessionId"].as_str();
    session.is_some_and(|session| session.starts_with(HELPER))
}

/// The session of which this tells, and whether the child agent works.
fn state(line: &Value) -> Option<(&str, bool)> {
    let update = &line["params"]["update"];
    let kind = update["sessionUpdate"].as_str()?;
    if kind == "subagent_update" {
        let state = update["state"]["state"].as_str()?;
        return Some((update["sessionId"].as_str()?, state != "idle"));
    }
    let works = match kind {
        "subagent_spawned" => true,
        "subagent_state_update" => false,
        _ => return None,
    };
    Some((update["subagentSessionId"].as_str()?, works))
}

impl Child {
    fn say(&mut self, what: &str) {
        let words = format!("Found {what}.");
        self.chat.answer(&format!("found-{what}"), &words);
        self.words.push(words);
    }

    /// Air has a new session for every piece of work.
    fn has(&self, session: &str) -> bool {
        session.split(['~', '.']).next() == Some(&*self.chat.id)
    }

    /// Whether it works, if this is about that.
    fn state(&self, line: &Value) -> Option<bool> {
        let (session, works) = state(line)?;
        self.has(session).then_some(works)
    }

    /// What the client reads in its session here.
    fn words<'a>(&self, line: &'a Value) -> Option<&'a str> {
        let session = line["params"]["sessionId"].as_str()?;
        let words = said(&line["params"]["update"]);
        (self.has(session) && !words.is_empty()).then_some(words)
    }
}

impl Game {
    pub(super) fn start_child(&mut self, name: &str) {
        let chat = self.chat.start_child(&format!("{HELPER}{name}"), "Look");
        chat.run("generating");
        self.children.push(Child {
            chat,
            words: Vec::new(),
            ended: None,
        });
        self.tell_of_children();
    }

    fn tell_of_children(&self) {
        let agents = self.children.iter().map(|child| {
            let id = &child.chat.id;
            let (status, seq) = match child.ended {
                Some(_) => ("completed", 2),
                None => ("running", 1),
            };
            json!({"agentId": id, "childChatId": id, "parentChatId": self.chat.id,
                "kind": "subagent", "title": "Subagent: Look", "status": status, "changeSeq": seq})
        });
        self.chat.set_agents(agents.collect());
    }

    /// The last one that still works.
    fn child_at_work(&self) -> Option<usize> {
        let mut children = self.children.iter();
        children.rposition(|child| child.ended.is_none())
    }

    pub(super) fn let_a_child_speak(&mut self, name: &str) {
        if let Some(child) = self.child_at_work() {
            self.children[child].say(name);
        }
    }

    /// The chat of its parent can hear of it before the last words, or its own never says so.
    pub(super) fn end_a_child(&mut self, choice: usize) {
        let Some(child) = self.child_at_work() else {
            return;
        };
        self.children[child].ended = Some(self.clock.now());
        if choice < 2 {
            self.children[child].chat.run("completed");
        }
        self.tell_of_children();
        if choice == 2 {
            self.children[child].say("the end");
            self.children[child].chat.run("completed");
        }
    }

    /// No child agent outlives the engine.
    pub(super) fn end_children(&mut self) {
        while self.child_at_work().is_some() {
            self.end_a_child(0);
        }
    }

    /// After an interruption, for whoever still listens.
    pub(super) fn send_snapshots(&self) {
        self.chat.snapshot();
        for child in &self.children {
            child.chat.snapshot();
        }
    }

    /// Whether the client heard then that the turn is over, but not that a child agent was before.
    pub(super) fn leaves_a_child(&self, request: &str, end: usize) -> bool {
        let heard = self.heard.lock().unwrap();
        let mut completed = self.completed.iter().filter(|(_, at)| *at < end);
        let Some((_, completed)) = completed.find(|(id, _)| id == request) else {
            return false;
        };
        let was_over = |child: &&Child| child.ended.is_some_and(|at| at < *completed);
        self.children.iter().filter(was_over).any(|child| {
            let before = heard.iter().take_while(|(at, _)| *at < end);
            before.filter_map(|(_, line)| child.state(line)).last() == Some(true)
        })
    }

    /// When the agent had the time to tell everything.
    pub(super) fn mistakes_with_children(&self) -> Vec<&'static str> {
        let mut found = Vec::new();
        let heard = self.heard.lock().unwrap();
        let ends_a_prompt = |line: &Value| {
            let mut prompts = self.prompts.iter();
            prompts.any(|sent| is_response(line, sent.request))
        };
        for child in &self.children {
            let (mut was_at_work, mut works, mut is_over) = (false, false, false);
            let mut told = Vec::new();
            for (_, line) in heard.iter() {
                if let Some(state) = child.state(line) {
                    (works, is_over) = (state, !state);
                    was_at_work |= works;
                } else if let Some(words) = child.words(line) {
                    told.push(words);
                    if is_over {
                        found.push("a child spoke after its end");
                    }
                } else if ends_a_prompt(line) {
                    // It does not wait for last words.
                    is_over = false;
                }
            }
            // The call that started it tells of any other.
            if self.deleted || !self.hears() || !was_at_work {
                continue;
            }
            if works {
                found.push("left a child at work");
            }
            // Whoever loads the session gets only the end of one that was over by then.
            let is_old = |ended| self.loads.iter().any(|load| *load > ended);
            let may_miss = told.contains(&INCOMPLETE) || child.ended.is_some_and(is_old);
            for words in &child.words {
                match told.iter().filter(|told| told.contains(words)).count() {
                    0 if may_miss => {}
                    0 => found.push("lost the words of a child"),
                    times if times > 1 + self.loads.len() => {
                        found.push("repeated the words of a child");
                    }
                    _ => {}
                }
            }
        }
        found
    }
}
