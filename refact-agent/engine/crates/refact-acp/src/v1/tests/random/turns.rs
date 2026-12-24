//! Turns in the games that no prompt of the client waits for. Air shows them, and keeps back what the user
//! writes meanwhile.

use super::*;

impl Game {
    fn shows_a_turn(&self) -> bool {
        let heard = self.heard.lock().unwrap();
        let mut open = Vec::new();
        for (_, line) in heard.iter() {
            let update = &line["params"]["update"];
            let task = &update["asyncTaskId"];
            match update["sessionUpdate"].as_str() {
                Some("async_task_spawned") if update["taskType"] == "turn" => open.push(task),
                Some("async_task_state_update") => open.retain(|known| *known != task),
                _ => {}
            }
        }
        !open.is_empty()
    }

    fn has_a_dialog(&self) -> bool {
        let heard = self.heard.lock().unwrap();
        let mut dialogs: Vec<_> = Vec::new();
        for (_, line) in heard.iter() {
            match line["method"].as_str() {
                Some(PERMISSION | FORM) => dialogs.push(&line["id"]),
                Some("$/cancel_request") => {
                    dialogs.retain(|dialog| **dialog != line["params"]["requestId"]);
                }
                _ => {}
            }
        }
        dialogs.iter().any(|dialog| !self.dialogs.contains(dialog))
    }

    /// Whether the engine does something, or its child agents do. `None` as long as the user can go on in
    /// a dialog, which may count as either.
    fn works(&self) -> Option<bool> {
        let chat = &self.chat;
        if chat.is_paused() || chat.has_answers() {
            return None;
        }
        if !chat.stands_still() {
            return Some(true);
        }
        let asks = |own: bool| {
            let open = self.open_questions();
            open.iter().any(|question| is_own(question) == own)
        };
        let is_open = chat.open_request().is_some();
        if (asks(true) || (is_open && asks(false))) && self.has_a_dialog() {
            return None;
        }
        Some(is_open && !asks(true) && !asks(false))
    }

    /// When the agent had the time to say what goes on.
    pub(super) fn look_at_turns(&mut self) {
        let is_shown = self.shows_a_turn();
        let mut prompts = self.prompts.iter().filter(|sent| !sent.is_goal);
        let somebody_waits = prompts.any(|sent| self.is_open(&sent.request));
        match self.works() {
            Some(false) => self.shown_too_long |= is_shown,
            Some(true) if !somebody_waits => self.hidden |= self.has_tasks && !is_shown,
            _ => {}
        }
    }

    /// When nothing goes on any more.
    pub(super) fn mistakes_with_turns(&self) -> Vec<&'static str> {
        let mut found = Vec::new();
        if self.shown_too_long || (self.shows_a_turn() && !self.is_closed()) {
            found.push("showed a turn after its end");
        }
        if self.hidden {
            found.push("worked unseen");
        }
        found
    }
}
