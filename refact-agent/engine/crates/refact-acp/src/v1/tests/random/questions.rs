//! Questions in the games, of the agent and of its child agents, and what the answers have to keep to.

use super::*;

/// Of the questions about the commands of child agents.
const CHILD: &str = "agent-approval:";
/// Every other prompt of a game names one of the offered answers, and there are more than that.
const OFFERED: usize = 40;
/// How often the same question is put when the answers to it get lost.
const ROUNDS: usize = 3;

/// Whether the agent itself asks this.
pub(super) fn is_own(question: &str) -> bool {
    !question.starts_with(CHILD)
}

/// What the user wrote, in the command that brought it to the engine.
pub(super) fn words(body: &Value) -> &str {
    let response = &body["response"];
    let places = [
        &body["content"],
        &body["content"][0]["text"],
        &response["answers"][0]["answer"],
        &response["overall_comments"],
    ];
    let mut texts = places.into_iter().filter_map(Value::as_str);
    texts.next().unwrap_or_default()
}

/// What these words decide about the command of a child agent.
fn decision(words: &str) -> Option<&'static str> {
    match words.trim() {
        "approve" | "yes" => Some("approve"),
        "reject" | "no" => Some("reject"),
        _ => None,
    }
}

/// What somebody says in the conversation, without what the agent only notes.
fn spoken(line: &Value) -> Option<&str> {
    let update = &line["params"]["update"];
    let is_said = !is_of_a_child(line)
        && matches!(
            update["sessionUpdate"].as_str(),
            Some("agent_message_chunk" | "user_message_chunk")
        );
    let text = update["content"]["text"].as_str().filter(|_| is_said)?;
    (!text.trim_start().starts_with('_')).then_some(text)
}

/// Whether the user wrote a message after this call.
fn is_passed_over(rows: &[Value], call: &str) -> bool {
    let is_asked = |row: &Value| row["tool_calls"][0]["id"] == call;
    let is_message = |row: &Value| {
        let answers = row["content"].as_str();
        let answers = answers.is_some_and(|text| text.contains("ask_questions_answer"));
        row["role"] == "user" && !answers
    };
    rows.iter().rposition(is_asked) < rows.iter().rposition(is_message)
}

pub(super) struct Question {
    /// Its call.
    id: String,
    text: String,
    /// When somebody else decided or it was given up, and the chat said so.
    withdrawn: Option<usize>,
    /// Since when the agent must know that nobody waits for an answer.
    over: Option<usize>,
}

impl Question {
    fn is_own(&self) -> bool {
        is_own(&self.id)
    }

    fn is_over_at(&self, at: usize) -> bool {
        self.over.is_some_and(|over| over < at)
    }
}

/// The turn waits for the user or for child agents after this row.
pub(super) struct Stand {
    row: usize,
    at: usize,
    for_agents: bool,
}

/// What the user said in a form.
pub(super) struct Said {
    question: String,
    answer: Value,
    at: usize,
}

impl Arrival {
    pub(super) fn decides(&self) -> bool {
        let question = self.body["tool_call_id"].as_str();
        question.is_some_and(|id| !is_own(id))
    }

    fn is_answer(&self) -> bool {
        self.body["type"] == ANSWER
    }
}

impl Game {
    /// What decides about the command of a child agent can also be an answer to this.
    pub(super) fn ask(&mut self, name: &str, index: usize) {
        let offered = (0..OFFERED).step_by(2).map(|index| format!("m{index}"));
        let decisions = ["approve", "reject"].map(str::to_owned);
        let offered = offered.chain(decisions).collect::<Vec<_>>();
        self.stand(name, "ask_questions", "question");
        self.put(
            name.into(),
            index,
            format!("Sure about {name}?"),
            json!(offered),
        );
    }

    pub(super) fn ask_for_a_child(&mut self, name: &str, index: usize) {
        let options = json!(["approve", "reject"]);
        let id = format!("{CHILD}{name}");
        self.put(id, index, format!("Run {name}?"), options);
    }

    fn put(&mut self, id: String, index: usize, text: String, options: Value) {
        let question =
            json!([{"id": "q", "type": "single_select", "text": text, "options": options}]);
        self.chat.ask(&id, index as u64, question);
        self.questions.push(Question {
            id,
            text,
            withdrawn: None,
            over: None,
        });
    }

    /// The turn waits for the result of a call.
    pub(super) fn stand(&mut self, name: &str, tool: &str, waiting: &str) {
        self.go_on();
        self.stands.push(Stand {
            row: self.chat.messages().len(),
            at: self.clock.now(),
            for_agents: waiting == "agents",
        });
        self.chat.call_tools(name, &[(name, tool, json!({}))]);
        for id in self.chat.turn() {
            self.chat.wait_on(&id, Some(waiting));
        }
    }

    /// Whether the turn goes on only with an answer or another message.
    pub(super) fn waits_for_answer(&self) -> bool {
        let rows = self.chat.messages();
        let mut own = self.questions.iter().filter(|question| question.is_own());
        own.any(|question| self.chat.asks(&question.id) && !is_passed_over(&rows, &question.id))
    }

    /// Those that an answer could still reach.
    pub(super) fn open_questions(&self) -> Vec<String> {
        let rows = self.chat.messages();
        let is_open = |question: &&Question| {
            let is_needed = !question.is_own() || !is_passed_over(&rows, &question.id);
            self.chat.asks(&question.id) && is_needed
        };
        let open = self.questions.iter().filter(is_open);
        open.map(|question| question.id.clone()).collect()
    }

    /// Somebody else answers or decides.
    pub(super) fn answer_elsewhere(&mut self, name: &str) {
        let (chat, now) = (&self.chat, self.clock.now());
        let mut questions = self.questions.iter_mut().rev();
        if let Some(question) = questions.find(|question| chat.asks(&question.id)) {
            match question.is_own() {
                true => chat.answer_as(&format!("other-{name}"), &question.id),
                false if chat.withdraw_question(&question.id) => question.withdrawn = Some(now),
                false => {}
            }
        }
    }

    /// Nobody answers any more, and the chat says so. The agent gets every answer that waits: only a
    /// stop takes its question back.
    pub(super) fn withdraw_questions(&mut self) {
        let waits = self.chat.has_answers();
        let is_over = |question: &&mut Question| !(waits && question.is_own());
        let now = self.clock.now();
        for question in self.questions.iter_mut().filter(is_over) {
            if self.chat.withdraw_question(&question.id) {
                question.withdrawn.get_or_insert(now);
            }
        }
    }

    /// Everything that waited in memory is gone: the commands of child agents, and answers in the queue.
    pub(super) fn forget_questions(&mut self) {
        let children = self.questions.iter_mut();
        let now = self.clock.now();
        for question in children.filter(|question| !question.is_own()) {
            question.withdrawn.get_or_insert(now);
        }
        self.forget_answers();
    }

    /// Of those that wait in the queue nobody knows any more. The engine does not say what is in it, so
    /// whoever comes back to a closed session is asked again.
    pub(super) fn forget_answers(&mut self) {
        let waits = |arrival: &&Arrival| {
            let question = arrival.body["tool_call_id"].as_str();
            arrival.is_answer() && question.is_some_and(|id| self.chat.asks(id))
        };
        let ran = self.ran.lock().unwrap();
        let lost = ran.1.iter().filter(waits);
        self.dropped
            .extend(lost.map(|arrival| arrival.body["client_request_id"].clone()));
    }

    /// The user fills in a form, or does not. Only a choice decides about a command.
    pub(super) fn fill_in(&mut self, request: &Value, choice: usize) {
        let message = &request["params"]["message"];
        let mut questions = self.questions.iter();
        let question = questions.find(|question| *message == *question.text);
        let question = question.expect("a question of this game");
        let is_own = question.is_own();
        let options = match is_own {
            true => [format!("m{}", OFFERED - 2), format!("m{}", OFFERED - 4)],
            false => ["approve".to_owned(), "reject".to_owned()],
        };
        let said = |disposition: &str| json!({"id": "q", "disposition": disposition});
        let skipped = is_own.then(|| said("skipped"));
        let (reply, answer) = match choice {
            0 | 1 => {
                let option = &options[choice];
                let mut answered = said("answered");
                answered["answer"] = json!(option);
                (
                    json!({"action": "accept", "content": {"question_0": option}}),
                    Some(answered),
                )
            }
            2 => {
                let mut custom = said("custom");
                custom["answer"] = json!("later");
                let content = json!({"question_0_custom": "later"});
                (
                    json!({"action": "accept", "content": content}),
                    is_own.then_some(custom),
                )
            }
            3 => (json!({"action": "accept", "content": {}}), skipped),
            4 => (json!({"action": "decline"}), skipped),
            _ => (json!({"action": "cancel"}), None),
        };
        self.editor.answer(request, reply);
        if let Some(answer) = answer {
            self.said.push(Said {
                question: question.id.clone(),
                answer,
                at: self.clock.now(),
            });
        }
    }

    /// When the agent had the time to hear of everything.
    pub(super) fn look_at_questions(&mut self) {
        let rows = self.chat.messages();
        let now = self.clock.now();
        for question in &mut self.questions {
            let is_answered = question.is_own() && !self.chat.asks(&question.id);
            let is_over = question.withdrawn.is_some()
                || is_answered
                || (question.is_own() && is_passed_over(&rows, &question.id));
            if is_over && question.over.is_none() {
                question.over = Some(now);
            }
        }
    }

    /// When the agent had the time for it, and no prompt has to end first. Of several questions in the
    /// conversation the user sees the first, and that of the agent itself before those.
    pub(super) fn look_for_children(&mut self) {
        let prompts = self.prompts.iter().filter(|sent| !sent.is_goal);
        let somebody_waits = prompts.map(|sent| sent.request).any(|id| self.is_open(&id));
        let open = self.open_questions();
        if !somebody_waits && !open.is_empty() && !open.iter().any(|id| is_own(id)) {
            let children = self.questions.iter().filter(|one| open.contains(&one.id));
            self.kept_quiet |= !children.into_iter().any(|one| self.can_be_answered(one));
        }
    }

    /// Whether there is a form for it, or it was put in words since the user pressed Stop, or directly
    /// before that. After three answers that got lost the agent gives up.
    fn can_be_answered(&self, question: &Question) -> bool {
        let heard = self.heard.lock().unwrap();
        let stop = self.cancels.last().map_or(0, |(at, _)| *at);
        let mut before = heard.iter().rev().filter(|(at, _)| *at < stop);
        let last = before.find(|(_, line)| spoken(line).is_some());
        let since = last.map_or(0, |(at, _)| *at);
        let is_over = |form: &Value| {
            let mut lines = heard.iter().map(|(_, line)| line);
            self.dialogs.contains(form)
                || lines.any(|line| {
                    line["method"] == "$/cancel_request" && line["params"]["requestId"] == *form
                })
        };
        let is_form = |line: &Value| line["params"]["message"] == *question.text;
        let is_print =
            |line: &Value| spoken(line).is_some_and(|text| text.contains(&question.text));
        let asked = heard
            .iter()
            .filter(|(_, line)| is_form(line) || is_print(line));
        asked.clone().count() >= ROUNDS
            || asked.into_iter().any(|(at, line)| match is_form(line) {
                true => !is_over(&line["id"]),
                false => *at >= since,
            })
    }

    /// The prompt or the goal that each of these came with.
    pub(super) fn senders(&self, arrivals: &[Arrival]) -> Vec<Option<&Sent>> {
        let messages = self.arrived();
        let mut unsent: Vec<_> = self.prompts.iter().collect();
        let senders = arrivals.iter().map(|arrival| {
            let form = self.form_for(arrival).filter(|_| arrival.is_answer());
            let said = words(&arrival.body);
            let is_sender = |sent: &Sent, was_late: bool| {
                if sent.text == said {
                    return true;
                }
                // An offered answer comes without the spaces that tell one prompt from another.
                let is_chosen = match arrival.decides() {
                    true => decision(&sent.text) == Some(said),
                    false => arrival.is_answer() && sent.text.trim() == said,
                };
                let is_message = messages.iter().any(|(_, text)| *text == sent.text);
                let waits = sent.at < arrival.at
                    && self.end_of(sent).is_none_or(|(end, answer)| {
                        let is_lost = answer.to_string().contains("nobody got your answer");
                        end > arrival.at && is_lost == was_late
                    });
                is_chosen && !is_message && waits
            };
            let find = |was_late| unsent.iter().position(|sent| is_sender(sent, was_late));
            // Somebody else can answer the agent first, but not decide.
            let index = find(false).or_else(|| find(true).filter(|_| !arrival.decides()))?;
            // The user can say the same in a form and in words, the second time because the first failed.
            let is_last = form.is_none_or(|said| said.at < unsent[index].at);
            is_last.then(|| unsent.remove(index))
        });
        senders.collect()
    }

    /// The form in which the user gave exactly this answer, unless a cancel took it back.
    fn form_for(&self, answer: &Arrival) -> Option<&Said> {
        let response = &answer.body["response"];
        self.said.iter().find(|said| {
            let on_its_way = said.at..answer.at;
            let mut cancels = self.cancels.iter().filter(|(_, settled)| *settled);
            answer.body["tool_call_id"] == *said.question
                && response["answers"] == json!([said.answer])
                && response["overall_comments"].is_null()
                && said.at < answer.at
                && !cancels.any(|(at, _)| on_its_way.contains(at))
        })
    }

    /// The question that the user had before their eyes when they sent this, and nothing after it.
    fn question_before(&self, sent: &Sent) -> Option<&Question> {
        let (asked, last) = {
            let heard = self.heard.lock().unwrap();
            let mut before = heard.iter().rev().filter(|(at, _)| *at < sent.at);
            before.find_map(|(at, line)| Some((*at, spoken(line)?.to_owned())))?
        };
        let since = asked..sent.at;
        let mut prompts = self.prompts.iter().filter(|other| other.is_message());
        if prompts.any(|other| since.contains(&other.at) && !self.got_nowhere(other, sent.at)) {
            return None;
        }
        // Stop takes back only what the agent itself asks.
        let is_stopped = self.cancels.iter().any(|(at, _)| since.contains(at));
        let mut questions = self.questions.iter();
        let question = questions.find(|question| last.contains(&question.text))?;
        (!is_stopped || !question.is_own()).then_some(question)
    }

    /// When the question was written into the conversation for the last time before that.
    fn last_print(&self, question: &Question, before: usize) -> Option<usize> {
        let heard = self.heard.lock().unwrap();
        let mut heard = heard.iter().rev().filter(|(at, _)| *at < before);
        let is_print = |line| spoken(line).is_some_and(|text| text.contains(&question.text));
        heard.find(|(_, line)| is_print(line)).map(|(at, _)| *at)
    }

    /// Whether the client hears this question once more after nobody needs an answer.
    fn is_asked_late(&self, question: &Question) -> bool {
        let heard = self.heard.lock().unwrap();
        heard.iter().any(|(at, line)| {
            let form = line["params"]["message"].as_str();
            let text = spoken(line).or(form).unwrap_or_default();
            question.is_over_at(*at) && text.contains(&question.text)
        })
    }

    /// Whether a prompt whose message or answer has this row could end then because its turn waits: the
    /// last words are a question. The engine takes an answer while the turn waits for child agents, and
    /// says a moment later that it goes on.
    pub(super) fn ended_with_a_question(&self, arrival: &Arrival, row: usize, end: usize) -> bool {
        let rows = self.chat.messages();
        let is_waiting = |stand: &Stand| {
            let mut since = rows.get(stand.row + 1..row).into_iter().flatten();
            arrival.is_answer() && stand.for_agents && since.all(|row| row["role"] == "user")
        };
        let mut stands = self.stands.iter();
        let heard = self.heard.lock().unwrap();
        let mut before = heard.iter().rev().filter(|(at, _)| *at < end);
        let last = before
            .find_map(|(_, line)| spoken(line))
            .unwrap_or_default();
        let mut open = self
            .questions
            .iter()
            .filter(|question| !question.is_over_at(end));
        stands.any(|stand| (stand.row > row || is_waiting(stand)) && stand.at < end)
            && open.any(|question| last.contains(&question.text))
    }

    pub(super) fn mistakes_with_questions(
        &self,
        arrivals: &[Arrival],
        senders: &[Option<&Sent>],
    ) -> Vec<&'static str> {
        let mut found = Vec::new();
        let rows = self.chat.messages();
        let messages: Vec<_> = rows.iter().map(words).collect();
        let is_in_the_chat = |sent: &Sent| sent.is_message() && messages.contains(&&*sent.text);
        let answers = arrivals.iter().zip(senders);
        for (answer, sender) in answers.filter(|(arrival, _)| arrival.is_answer()) {
            let mut questions = self.questions.iter();
            let question = questions.find(|one| answer.body["tool_call_id"] == *one.id);
            let question = question.expect("a question of this game");
            let Some(sent) = sender else {
                match self.form_for(answer) {
                    None => found.push("answered without the user"),
                    Some(said) if question.is_over_at(said.at) => {
                        found.push("answered what is over");
                    }
                    Some(_) => {}
                }
                continue;
            };
            let asked = self.last_print(question, sent.at);
            let is_passed_over = asked.filter(|_| question.is_own()).is_some_and(|asked| {
                let mut others = self.prompts.iter().filter(|other| is_in_the_chat(other));
                others.any(|other| {
                    let is_between = (asked..sent.at).contains(&other.at);
                    is_between && !self.was_given_up(other, sent.at)
                })
            });
            if is_passed_over || question.is_over_at(sent.at) {
                found.push("took a message for an answer");
            }
            let is_clear = matches!(sent.text.trim(), "approve" | "reject");
            let is_meant = || {
                let before = self.question_before(sent);
                let before = before.filter(|before| sent.open.contains(&before.id));
                before.map_or(is_clear, |before| before.id == question.id)
            };
            if answer.decides() && sent.settled && !is_meant() {
                found.push("decided about something else");
            }
        }
        for sent in self.prompts.iter().filter(|sent| is_in_the_chat(sent)) {
            let is_answer = |question: &&Question| {
                let is_clear = matches!(sent.text.trim(), "approve" | "reject");
                (question.is_own() || is_clear)
                    && sent.open.contains(&question.id)
                    && !self.is_given_up(question)
            };
            let could_answer = sent.settled && !sent.shows_a_picture;
            if could_answer && self.question_before(sent).filter(is_answer).is_some() {
                found.push("took an answer for a message");
            }
        }
        if self.questions.iter().any(|one| self.is_asked_late(one)) {
            found.push("asked what is over");
        }
        if self.kept_quiet {
            found.push("kept a question to itself");
        }
        found
    }

    /// Whether this was a decision about a command that nobody waits for any more. When the refusal gets
    /// lost, the agent finds the question gone, and takes that for the effect of the answer.
    pub(super) fn came_too_late(&self, sent: &Sent, end: usize) -> bool {
        let mut children = self.questions.iter().filter(|question| !question.is_own());
        let is_gone = |question: &Question| {
            let is_withdrawn = question.withdrawn.is_some_and(|at| at < end);
            is_withdrawn && self.last_print(question, sent.at).is_some()
        };
        decision(&sent.text).is_some() && children.any(is_gone)
    }

    /// Whether this was an answer, and the user had read by then that it failed. The next one is for the same
    /// question.
    fn got_nowhere(&self, sent: &Sent, at: usize) -> bool {
        let end = self.end_of(sent).filter(|(end, _)| *end < at);
        let has_failed = end.is_some_and(|(_, answer)| !is_success(&answer));
        decision(&sent.text).is_some() && has_failed && !self.was_given_up(sent, at)
    }

    /// Whether the user had read by then that the message may not have got anywhere. Then the question is
    /// open again, whatever becomes of the message later.
    fn was_given_up(&self, sent: &Sent, at: usize) -> bool {
        let end = self.end_of(sent).filter(|(end, _)| *end < at);
        let is_unsure = |answer: Value| answer.to_string().contains("before you send it again");
        end.is_some_and(|(_, answer)| is_unsure(answer))
    }

    fn is_given_up(&self, question: &Question) -> bool {
        let heard = self.heard.lock().unwrap();
        let texts = heard.iter().filter_map(|(_, line)| spoken(line));
        texts.filter(|text| text.contains(&question.text)).count() >= ROUNDS
    }
}
