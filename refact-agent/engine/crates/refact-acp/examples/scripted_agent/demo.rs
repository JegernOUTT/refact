//! Scenes to watch in an editor. The prompt `demo <scene>` plays one of them.

use std::fs;
use std::path::Path;
use std::time::Duration;

use refact_acp::testing::engine::FakeChat;
use serde_json::{json, Value};

const LINT: &str = r#"lint_files --files '["main.py"]'"#;

pub fn scene(text: &str) -> Option<&str> {
    text.trim().strip_prefix("demo ")
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// `project`: where files are really changed.
pub async fn play(chat: &FakeChat, id: &str, scene: &str, project: Option<&Path>) {
    let play = Play {
        chat,
        id,
    };
    match scene {
        "text" => play.text().await,
        "command" => play.command().await,
        "files" => play.files(project).await,
        "ide" => play.ide().await,
        "approval" => play.approval().await,
        "edits" => play.edits(project).await,
        "questions" => play.questions().await,
        "agent" => play.agent(false).await,
        "long agent" => play.agent(true).await,
        "agent again" => play.agent_again().await,
        "background" => play.background().await,
        "goal" => play.goal().await,
        "failure" => return play.failure().await,
        "retry" => play.retry().await,
        "compact" => play.compact().await,
        "slow" => play.slow().await,
        "phone" => return play.phone().await,
        "skill" => play.skill().await,
        // Goes on in `back`, when the agent runs again.
        "away" => return play.leave(false).await,
        "away agent" => return play.leave(true).await,
        _ => {
            let scenes = "text, command, files, ide, approval, edits, questions, agent, \
                long agent, agent again, background, goal, failure, retry, compact, slow, phone, \
                skill, away, away agent";
            play.say("scenes", &format!("There are these scenes: {scenes}"))
                .await;
        }
    }
    play.end();
}

/// A command in the background. It goes on when the agent runs again.
pub async fn serve(chat: FakeChat, process: String) {
    for n in 1..600 {
        pause(1000).await;
        chat.print(&process, &format!("GET /{n} 200\n"));
    }
    chat.end_process(&process, "exited", Some(0));
}

/// The rest of a scene, when the agent runs again.
pub async fn back(chat: &FakeChat, id: &str, scene: Option<&str>) {
    let play = Play {
        chat,
        id,
    };
    match scene {
        Some("approval") => play.deploy().await,
        Some("questions") => play.hear().await,
        _ => {
            // Whoever is back sooner sees the build at work.
            pause(20_000).await;
            return play.missed();
        }
    }
    play.end();
}

struct Play<'a> {
    chat: &'a FakeChat,
    id: &'a str,
}

impl Play<'_> {
    /// Ids differ between the turns of a chat.
    fn named(&self, name: &str) -> String {
        format!("{name}-{}", self.id)
    }

    fn end(&self) {
        if self.chat.is_open(self.id) {
            self.chat.complete(self.id);
        }
    }

    fn goes_on(&self) -> bool {
        self.chat.is_open(self.id)
    }

    /// What happened while the agent was away.
    fn missed(&self) {
        self.command_result("build", "make all", "compiling a\ncompiling b\ndone\n", 0);
        self.chat.answer(&self.named("built"), "The build is done.");
        for child in self.chat.children() {
            child.answer("c2", "All tests are fine.");
            child.run("completed");
            self.chat
                .set_agents(vec![self.agent_row(&child, "completed", 2)]);
        }
        self.chat.complete(self.id);
        self.chat
            .add(json!({"message_id": self.named("phone"), "role": "user",
            "content": "And the version? (sent from the phone)"}));
        self.chat.answer(&self.named("version"), "It is 1.2.");
    }

    /// Writes word by word.
    async fn say(&self, name: &str, text: &str) {
        let message = self.named(name);
        for word in text.split_inclusive(' ') {
            if !self.goes_on() {
                return;
            }
            self.chat.write(&message, word);
            pause(40).await;
        }
        self.chat.answer(&message, text);
    }

    fn call(&self, name: &str, tool: &str, arguments: Value) -> String {
        let call = self.named(name);
        let message = format!("{call}-message");
        self.chat.call_tools(&message, &[(&call, tool, arguments)]);
        call
    }

    /// False when the user said no, or stopped the turn.
    async fn allowed(&self, call: &str, tool: &str, asked: &str, rule: &str) -> bool {
        let pause_id = format!("{call}-pause");
        self.chat.pause(&pause_id, &[(call, tool, asked, rule)]);
        self.decision(call).await
    }

    async fn decision(&self, call: &str) -> bool {
        while self.chat.is_paused() && self.goes_on() {
            pause(50).await;
        }
        let decisions = self.chat.commands("tool_decisions").into_iter();
        let mut decisions = decisions.flat_map(|body| {
            let decisions = body["decisions"].as_array().cloned();
            decisions.unwrap_or_default()
        });
        self.goes_on()
            && decisions.any(|one| one["tool_call_id"] == call && one["accepted"] == true)
    }

    async fn text(&self) {
        let message = self.named("text");
        let ops = json!([{"op": "append_reasoning", "text": "The user wants to see text."}]);
        self.chat
            .event(json!({"type": "stream_delta", "message_id": message, "ops": ops}));
        pause(500).await;
        let text = "## Text\n\nWith *emphasis*, `code`, and a list:\n\n- one\n- two\n\n\
            ```python\nprint('Grüße')\n```\n";
        for word in text.split_inclusive(' ') {
            self.chat.write(&message, word);
            pause(40).await;
        }
        self.chat.add(
            json!({"message_id": message, "role": "assistant", "content": text,
            "reasoning_content": "The user wants to see text.", "finish_reason": "stop",
            "citations": [{"url": "https://agentclientprotocol.com", "title": "ACP"}]}),
        );
    }

    fn start_command(&self, name: &str, command: &str, purpose: &str) {
        let arguments = json!({"command": command, "description": purpose});
        let call = self.call(name, "shell", arguments);
        self.chat.run("executing_tools");
        let process = format!("{call}-process");
        self.chat
            .start_process(&process, &call, purpose, "foreground");
    }

    fn command_result(&self, name: &str, command: &str, output: &str, code: i32) {
        let call = self.named(name);
        let process = format!("{call}-process");
        self.chat.end_process(&process, "exited", Some(code));
        let text =
            format!("{output}\n\nThe command was running 1.5s, finished with exit code {code}\n");
        self.chat.add(
            json!({"message_id": format!("{call}-result"), "role": "tool",
            "tool_call_id": call, "content": text, "tool_failed": code != 0,
            "exec": {"process_id": process, "status": "exited", "exit_code": code,
                "command": command, "mode": "foreground", "duration_ms": 1500}}),
        );
        self.chat.run("generating");
    }

    async fn command(&self) {
        for (name, command, purpose, code) in [
            ("test", "make test", "Run the tests", 0),
            ("lint", "make lint", "Check the style", 2),
        ] {
            self.start_command(name, command, purpose);
            let mut output = String::new();
            for n in 1..5 {
                let line = format!("{command}: step {n} of 4\n");
                self.chat
                    .print(&format!("{}-process", self.named(name)), &line);
                output.push_str(&line);
                pause(400).await;
            }
            self.command_result(name, command, &output, code);
        }
        self.say("ran", "One command worked, the other one failed.")
            .await;
    }

    async fn files(&self, project: Option<&Path>) {
        let Some(project) = project else {
            return self
                .say("files", "Start me with a project as the second argument.")
                .await;
        };
        let main = project.join("main.py");
        let old = fs::read_to_string(&main).unwrap_or_default();
        let new = format!("{old}print('one more line')\n");
        let line = old.lines().count() + 1;
        let last = old.lines().last().unwrap_or_default();
        let arguments = json!({"path": main, "old_str": last,
            "replacement": format!("{last}\nprint('one more line')")});
        let edit = self.call("edit", "update_textdoc", arguments);
        self.chat.run("executing_tools");
        pause(500).await;
        let _ = fs::write(&main, new);
        self.file_result(&edit, &main, line, "print('one more line')\n");

        let notes = project.join("notes.md");
        let text = "# Notes\n\nWritten by a scene.\n";
        let create = self.call(
            "create",
            "create_textdoc",
            json!({"path": notes, "content": text}),
        );
        pause(500).await;
        let _ = fs::write(&notes, text);
        self.file_result(&create, &notes, 1, text);
        self.chat.run("generating");
        self.say("edited", "I changed `main.py` and wrote `notes.md`.")
            .await;
    }

    fn file_result(&self, call: &str, file: &Path, line: usize, added: &str) {
        let end = line + added.lines().count();
        let chunk = json!([{"file_name": file, "file_action": "edit", "line1": line, "line2": end,
            "lines_remove": "", "lines_add": added}]);
        self.chat.add(
            json!({"message_id": format!("{call}-result"), "role": "diff",
            "tool_call_id": call, "content": chunk.to_string()}),
        );
    }

    /// The one tool of a JetBrains IDE.
    async fn ide(&self) {
        let long = format!(
            "{LINT} --because '{}'",
            "it is a long command ".repeat(20).trim()
        );
        for (name, command) in [
            ("short", LINT),
            ("lines", "run_code\nprint(1)"),
            ("long", &long),
        ] {
            let tool = "mcp_ide_jetbrains_air_ide_execute_tool";
            let call = self.call(name, tool, json!({"command": command}));
            let asked = format!("execute_tool {command}");
            if !self.allowed(&call, tool, &asked, "*").await {
                continue;
            }
            self.chat.add(
                json!({"message_id": format!("{call}-result"), "role": "tool",
                "tool_call_id": call, "content": "No problems found.",
                "mcp": {"server": "ide_jetbrains_air_ide", "tool": "execute_tool"}}),
            );
        }
        self.say("asked", "That was the IDE.").await;
    }

    async fn approval(&self) {
        let command = "set -e\nrm -rf build\nmake deploy TARGET=production";
        let arguments = json!({"command": command, "description": "Deploy it"});
        let call = self.call("deploy", "shell", arguments);
        self.chat
            .pause("deploy", &[(&call, "shell", command, "ask: rm*")]);
        self.deploy().await;
    }

    async fn deploy(&self) {
        let call = self.named("deploy");
        if self.decision(&call).await {
            self.chat.tool_result(&call, "deployed");
            self.say("allowed", "It is deployed.").await;
        } else {
            self.say("denied", "Then I leave it.").await;
        }
    }

    /// Changes that are only asked about.
    async fn edits(&self, project: Option<&Path>) {
        let project = project.unwrap_or(Path::new("/"));
        let patch = "*** Begin Patch\n*** Update File: main.py\n@@ def add(a, b):\n-    return a + b\n\
            +    return b + a\n@@\n-print(add(1, 2))\n+print(add(2, 1))\n*** Delete File: notes.md\n\
            *** End Patch";
        for (name, tool, arguments, rule) in [
            ("patch", "apply_patch", json!({"patch": patch}), "default"),
            (
                "replace",
                "create_textdoc",
                json!({"path": project.join("README.md"), "content": "# Another title\n"}),
                "default",
            ),
            (
                "remove",
                "rm",
                json!({"path": "build", "recursive": true}),
                "*",
            ),
            (
                "report",
                "mcp_docs_create_issue",
                json!({"title": "A bug", "body": "It is a long text. ".repeat(20)}),
                "ask: docs*",
            ),
        ] {
            let call = self.call(name, tool, arguments);
            let _ = self.allowed(&call, tool, tool, rule).await;
            self.chat.tool_result(&call, "Nothing was changed.");
        }
        self.say("asked", "I only asked.").await;
    }

    async fn questions(&self) {
        let questions = json!([
            {"id": "sure", "type": "yes_no", "text": "Shall I go on?"},
            {"id": "one", "type": "single_select", "text": "Which color?",
                "options": ["Red", "Green"]},
            {"id": "many", "type": "multi_select", "text": "Which sizes?",
                "options": ["Small", "Large"]},
            {"id": "words", "type": "free_text", "text": "Anything else?"},
        ]);
        let call = self.call("ask", "ask_questions", json!({"questions": questions}));
        let now = chrono::Utc::now().timestamp_millis();
        self.chat.ask(&call, now as u64, questions);
        self.hear().await;
    }

    async fn hear(&self) {
        let call = self.named("ask");
        while self.chat.is_asking() && self.goes_on() {
            pause(50).await;
        }
        let answers = self.chat.commands("submit_question_response").pop();
        let answers = answers.map(|body| body["response"]["answers"].to_string());
        self.chat.tool_result(&call, "answered");
        let answers = answers.unwrap_or_else(|| "nothing".into());
        self.say("heard", &format!("I heard: `{answers}`")).await;
    }

    fn agent_row(&self, child: &FakeChat, status: &str, seq: u64) -> Value {
        json!({"agentId": child.id, "parentChatId": self.chat.id, "childChatId": child.id,
            "kind": "subagent", "status": status, "title": "Check the tests", "changeSeq": seq,
            "parentToolCallId": self.named("delegate")})
    }

    fn start_agent(&self) -> FakeChat {
        let task = "Check whether the tests still pass, and report.";
        let call = self.call("delegate", "subagent", json!({"task": task}));
        self.chat.run("executing_tools");
        let child = self.chat.start_child(&self.named("child"), task);
        child.run("generating");
        self.chat
            .set_agents(vec![self.agent_row(&child, "running", 1)]);
        self.chat
            .tool_result(&call, "The agent works in the background.");
        child
    }

    async fn agent(&self, long: bool) {
        let child = self.start_agent();
        let steps = if long { 600 } else { 8 };
        let mut said = String::new();
        for step in 1..=steps {
            if child.was_cancelled() || !self.goes_on() {
                break;
            }
            let line = format!("Test {step} is fine. ");
            child.write("c1", &line);
            said.push_str(&line);
            pause(500).await;
        }
        child.answer("c1", &said);
        let stopped = child.was_cancelled() || !self.goes_on();
        child.run(if stopped { "interrupted" } else { "completed" });
        let status = if stopped { "cancelled" } else { "completed" };
        self.chat
            .set_agents(vec![self.agent_row(&child, status, 2)]);
        self.say("reported", &format!("The agent has {status}."))
            .await;
    }

    /// A child that has finished gets another task.
    async fn agent_again(&self) {
        let child = self.start_agent();
        let rounds = [
            ("c1", "The tests are fine.", 2),
            ("c2", "The linter has nothing to say.", 4),
        ];
        for (message, report, seq) in rounds {
            pause(1500).await;
            child.answer(message, report);
            child.run("completed");
            self.chat
                .set_agents(vec![self.agent_row(&child, "completed", seq)]);
            self.say(&format!("after-{message}"), &format!("It says: {report}"))
                .await;
            if message == "c1" {
                pause(1500).await;
                child.run("generating");
                self.chat
                    .set_agents(vec![self.agent_row(&child, "running", 3)]);
                child.add(json!({"message_id": "u2", "role": "user",
                    "content": "And what does the linter say?"}));
            }
        }
    }

    async fn background(&self) {
        let call = self.named("serve");
        let process = format!("{call}-process");
        let command = "python3 -m http.server";
        self.chat
            .run_in_background(&process, &call, "Serve the docs", command);
        tokio::spawn(serve(self.chat.clone(), process));
        self.say("serves", "The server runs in the background.")
            .await;
    }

    async fn goal(&self) {
        let tasks = ["Read the code", "Fix the bug", "Run the tests"];
        for done in 0..=tasks.len() {
            let rows = tasks.iter().enumerate().map(|(n, task)| {
                let status = match n {
                    n if n < done => "completed",
                    n if n == done => "in_progress",
                    _ => "pending",
                };
                json!({"id": n.to_string(), "content": task, "status": status})
            });
            let is_done = done == tasks.len();
            let status = if is_done { "completed" } else { "active" };
            // The user can give it other words, pause it and delete it.
            let words = match self.chat.goal()["content"].as_str() {
                Some(words) if done > 0 => words.to_owned(),
                _ => "Fix the login".into(),
            };
            self.chat
                .set_goal(json!({"content": words, "version": 1, "revision": done,
                "active": !is_done, "status": status, "tasks": rows.collect::<Vec<_>>(),
                "progress": {"turns_used": done, "started_at_ms": 1_767_225_600_000_u64}}));
            pause(4000).await;
            while self.chat.goal()["status"] == "paused" && self.goes_on() {
                pause(100).await;
            }
            if self.chat.goal().is_null() || !self.goes_on() {
                return self.say("dropped", "Then I leave it.").await;
            }
        }
        self.say("reached", "The goal is reached.").await;
    }

    async fn failure(&self) {
        self.say("begin", "I begin.").await;
        self.chat
            .add(json!({"message_id": self.named("error"), "role": "error",
            "content": "Your account has no credit left.",
            "error_info": {"category": "BillingQuota", "title": "No credit left"}}));
        let end = json!({"kind": "failed", "message": "Your account has no credit left."});
        self.chat.finish(self.id, end);
    }

    async fn retry(&self) {
        let message = self.named("limit");
        let row = |state: &str| {
            json!({"message_id": message, "role": "error", "content": "429 Too Many Requests",
                "error_info": {"category": "ProviderRateLimit", "title": "Rate limit reached"},
                "recovery_operation_id": "op", "recovery_record": {"state": state}})
        };
        self.chat.add(row("waiting"));
        pause(4000).await;
        self.chat
            .event(json!({"type": "message_updated", "message_id": message,
            "message": row("succeeded")}));
        self.say("again", "The second attempt worked.").await;
    }

    async fn compact(&self) {
        for phase in ["running", "applied"] {
            self.chat
                .event(json!({"type": "runtime_updated", "state": "generating",
                "is_compressing": phase == "running", "compression_phase": phase,
                "compression_reason": "context_limit"}));
            pause(2500).await;
        }
        self.say("smaller", "The conversation is smaller now.")
            .await;
    }

    async fn slow(&self) {
        for n in 1..=60 {
            if !self.goes_on() {
                return;
            }
            self.chat
                .answer(&self.named(&format!("line{n}")), &format!("Line {n}.\n\n"));
            pause(1000).await;
        }
    }

    /// A turn that no prompt of the editor waits for.
    async fn phone(&self) {
        self.say("bye", "Now somebody writes from the phone.").await;
        self.end();
        pause(3000).await;
        self.chat
            .add(json!({"message_id": self.named("phone"), "role": "user",
            "content": "Count to five (sent from the phone)"}));
        self.chat.run("generating");
        for n in 1..=5 {
            self.chat
                .answer(&self.named(&format!("n{n}")), &format!("{n}\n\n"));
            pause(1500).await;
        }
        self.chat.run("idle");
    }

    async fn skill(&self) {
        let call = self.call("skill", "activate_skill", json!({"name": "pdf"}));
        self.chat.run("executing_tools");
        pause(500).await;
        self.chat.tool_result(&call, "Loaded the skill pdf.");
        self.say("skilled", "I can read PDFs now.").await;
    }

    async fn leave(&self, with_agent: bool) {
        self.say("leave", "I build it and tell you when it is done.")
            .await;
        if with_agent {
            let child = self.start_agent();
            child.answer("c1", "I look at the tests.");
        }
        self.start_command("build", "make all", "Build everything");
        pause(500).await;
        self.chat
            .print(&format!("{}-process", self.named("build")), "compiling a\n");
    }
}
