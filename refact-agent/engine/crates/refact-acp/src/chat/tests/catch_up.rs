//! A client that comes back to a chat it knows.

use super::commands::{ended, exited, output, shell, shell_row, spawned, written};
use super::history::{conversation, outline, serve};
use super::status::goal;
use super::tool_calls::{record, script};
use super::*;

/// What the client knows, as the next run of the agent finds it on the disk.
pub(super) fn noted(chat: &Chat) -> Seen {
    let note = serde_json::to_vec(&chat.seen().unwrap()).unwrap();
    serde_json::from_slice(&note).unwrap()
}

/// The next run finds the chat like this.
fn back(now: &[Value], seen: &Seen) -> (Fixture, Vec<Update>, bool) {
    let mut fixture = Fixture::closed(now, TerminalOutput::Zed);
    fixture.snapshot();
    assert_eq!(fixture.chat.seen(), None, "it was told nothing yet");
    assert_eq!(fixture.chat.missing_history(Some(seen)), None);
    let (updates, whole) = fixture.chat.catch_up(seen);
    fixture.chat.current_state();
    (fixture, updates, whole)
}

#[test]
fn only_what_is_new_is_told() {
    let mut rows = conversation();
    let seen = noted(&Fixture::open(&rows).chat);
    assert_eq!(seen.open_calls.len() + seen.ended_calls.len(), 0);
    let (fixture, updates, whole) = back(&rows, &seen);
    assert_eq!((updates, whole), (vec![], true));
    assert_eq!(noted(&fixture.chat), seen, "it still knows the same");

    let failure = json!({"message_id": "e1", "role": "error", "content": "No credit"});
    rows.extend([user("u2", "More"), assistant("a3", "Sure"), failure]);
    let (mut fixture, updates, whole) = back(&rows, &seen);
    assert_eq!(
        outline(&updates),
        ["user u2", "text a3: Sure", "failure e1"]
    );
    assert!(whole);
    // From here on it is a chat like any other.
    let applied = fixture.added(user("u3", "And now?"));
    assert_eq!(outline(&applied.updates), ["user u3"]);
    let (_, updates, _) = back(&fixture.messages, &noted(&fixture.chat));
    assert_eq!(updates, []);
}

#[test]
fn who_saw_an_empty_chat_misses_all_of_it() {
    let seen = noted(&Fixture::open(&[]).chat);
    assert_eq!(seen, Seen::default());
    let (_, updates, whole) = back(&conversation(), &seen);
    assert_eq!(
        outline(&updates),
        [
            "user u1",
            "thought a1: Hm",
            "text a1: Reading",
            "tool t1 Some(Completed)",
            "text a2: Done",
        ]
    );
    assert!(whole);
    let (_, updates, whole) = back(&[], &seen);
    assert_eq!((updates, whole), (vec![], true));
}

#[test]
fn an_answer_goes_on_where_the_client_stopped() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a1"}));
    fixture.ops(
        "a1",
        json!([{"op": "append_reasoning", "text": "Hm"},
        {"op": "append_content", "text": "Grüß"}]),
    );
    let seen = noted(&fixture.chat);
    assert!(seen.answer.as_ref().unwrap().unfinished);

    let image = json!({"type": "image_url", "image_url": {"url": "data:image/png;base64,QQ=="}});
    let mut now = assistant("a1", "");
    now["reasoning_content"] = json!("Hm, yes");
    now["content"] = json!([{"type": "text", "text": "Grüß dich"}, image]);
    now["citations"] = json!([{"url": "https://a.example", "title": "A"}]);
    let rows = [user("u1", "Hi"), now, user("u2", "Bye")];
    let (_, updates, whole) = back(&rows, &seen);
    assert!(whole);
    assert_eq!(updates[..2], [thought("a1", ", yes"), text("a1", " dich")]);
    assert!(matches!(&updates[2], Update::Media { message_id, .. } if message_id == "a1"));
    assert_eq!(
        outline(&updates[3..4]),
        ["text a1: \n\n**Sources**\n- [A](https://a.example)\n"]
    );
    assert_eq!(outline(&updates[4..]), ["user u2"]);

    // The picture and the sources are known now, too.
    let seen = noted(&Fixture::open(&rows[..2]).chat);
    assert_eq!(back(&rows[..2], &seen).1, []);
}

#[test]
fn an_answer_that_is_still_written_goes_on() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a1"}));
    fixture.ops("a1", json!([{"op": "append_content", "text": "One"}]));
    let seen = noted(&fixture.chat);

    let draft = json!({"message_id": "a1", "role": "assistant", "content": "One two"});
    let mut now = Fixture::closed(&[user("u1", "Hi"), draft], TerminalOutput::None);
    now.state["runtime"]["state"] = json!("generating");
    now.snapshot();
    assert_eq!(now.chat.catch_up(&seen), (vec![text("a1", " two")], true));
    let ops = json!([{"op": "append_content", "text": " three"}]);
    assert_eq!(now.ops("a1", ops), [text("a1", " three")]);
    let applied = now.updated(assistant("a1", "One two three"));
    assert_eq!(applied.updates, []);
}

#[test]
fn what_left_the_chat_cannot_be_told() {
    let rows = [
        user("u1", "Hi"),
        assistant("a1", "One"),
        user("u2", "More"),
        assistant("a2", "Two"),
    ];
    let seen = noted(&Fixture::open(&rows).chat);
    let next = [user("u3", "Again"), assistant("a3", "Three")];
    let now = |known: &[Value]| [known, &next].concat();

    // The last messages were removed, or the answer was replaced.
    for known in [&rows[..3], &rows[..2], &rows[..1]] {
        let (_, updates, whole) = back(&now(known), &seen);
        assert_eq!(outline(&updates), ["user u3", "text a3: Three"]);
        assert!(!whole);
    }
    let changed = [&rows[..3], &[assistant("a2", "Zwei")]].concat();
    let (mut fixture, updates, whole) = back(&now(&changed), &seen);
    assert_eq!(outline(&updates), ["user u3", "text a3: Three"]);
    assert!(!whole);
    assert_eq!(fixture.snapshot().updates, []);

    // Nothing the client knows is left, so nobody can say what is new to it.
    let (mut fixture, updates, whole) = back(&next, &seen);
    assert_eq!((updates, whole), (vec![], false));
    let applied = fixture.added(user("u4", "Hello?"));
    assert_eq!(outline(&applied.updates), ["user u4"]);
    let (_, updates, whole) = back(&[], &seen);
    assert_eq!((updates, whole), (vec![], false));

    // An answer that was dropped while it was written is no loss.
    let mut fixture = Fixture::open(&rows[..3]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a2"}));
    fixture.ops("a2", json!([{"op": "append_content", "text": "Tw"}]));
    let (_, updates, whole) = back(&now(&rows[..3]), &noted(&fixture.chat));
    assert_eq!(outline(&updates), ["user u3", "text a3: Three"]);
    assert!(whole);
}

/// Reads what is missing, and says what was asked for.
pub(super) fn read(
    fixture: &mut Fixture,
    seen: &Seen,
    rows: &[Value],
    sent: &[Value],
) -> Vec<String> {
    let mut asked = Vec::new();
    while let Some(call) = fixture.chat.missing_history(Some(seen)) {
        let row = call.path.ends_with("/message");
        let answer = serve(if row { rows } else { sent }, &call);
        let what = if row { "row" } else { "before" };
        asked.push(format!("{what} {}", call.query[0].1));
        fixture.chat.add_history(Some(seen), &call, answer).unwrap();
    }
    asked
}

#[test]
fn only_missing_history_is_read() {
    let mut rows = conversation();
    let seen = noted(&Fixture::open(&rows).chat);
    rows.extend([
        user("u2", "More"),
        assistant("a3", "Sure"),
        user("u3", "Bye"),
    ]);
    let mut sent = rows.clone();
    // The engine sends summaries of large rows: one that the client has, and one that it misses.
    for index in [2, 6] {
        let id = rows[index]["message_id"].clone();
        sent[index] = json!({"message_id": id, "role": "plain_text", "content": "",
            "deferred_history_row": true});
    }
    for (start, expected) in [
        (7, vec!["before 7", "before 6", "before 5", "row 6"]),
        (0, vec!["row 6"]),
    ] {
        let mut fixture = Fixture::closed(&sent, TerminalOutput::None);
        fixture.chat.apply(fixture.frame(start)).unwrap();
        assert_eq!(read(&mut fixture, &seen, &rows, &sent), expected);
        let (updates, whole) = fixture.chat.catch_up(&seen);
        assert_eq!(outline(&updates), ["user u2", "text a3: Sure", "user u3"]);
        assert!(whole);
    }

    let empty = Seen::default();
    let stranger = Seen {
        messages: vec!["x".into()],
        ..Seen::default()
    };
    // All of it is new, or nothing can be told but only the whole history shows that.
    for (seen, start, expected) in [
        (&empty, 0, vec!["row 6", "row 2"]),
        (&stranger, 0, vec![]),
        (&stranger, 2, vec!["before 2", "before 1"]),
    ] {
        let mut fixture = Fixture::closed(&sent, TerminalOutput::None);
        fixture.chat.apply(fixture.frame(start)).unwrap();
        assert_eq!(read(&mut fixture, seen, &rows, &sent), expected);
    }
}

#[test]
fn calls_that_ran_are_told_to_the_end() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls(
        "a1",
        &[
            ("t1", "shell", shell("make", "Build")),
            ("t2", "cat", json!({"paths": "a.rs"})),
            ("t3", "shell", shell("sleep 9", "Wait")),
        ],
    );
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\n"));
    fixture.added(tool_row("r2", "t2", "1 | fn main"));
    let seen = noted(&fixture.chat);
    assert_eq!(seen.open_calls.iter().collect::<Vec<_>>(), ["t1", "t3"]);
    let shown: Vec<_> = seen
        .commands
        .iter()
        .map(|(id, command)| (id.as_str(), command.process.as_str(), command.shown.bytes))
        .collect();
    assert_eq!(shown, [("t1", "p1", 4)]);

    // The first has ended, and the last still runs.
    let row = shell_row("r1", "t1", "p1", "one\ntwo\n", 0);
    let rows = [&fixture.messages[..], &[row]].concat();
    let (mut fixture, updates, whole) = back(&rows, &seen);
    assert!(whole);
    let ended_call = tool(&updates, "t1");
    assert!(!ended_call.first, "the client has the call");
    assert_eq!(ended_call.status, Some(ToolStatus::Completed));
    assert_eq!(ended_call.title.as_deref(), Some("make"));
    assert_eq!(
        terminal(&updates, "t1"),
        [written("two\n"), exited(Some(0))]
    );
    assert!(!tool(&updates, "t3").first);
    assert_eq!(terminal(&updates, "t3"), []);
    assert_eq!(
        tools(&updates).len(),
        2,
        "nothing about the one that had ended"
    );
    spawned(&mut fixture, "p3", Some("t3"), "Wait");
    let updates = fixture.chat.apply_process("p3", ended(0));
    assert_eq!(terminal(&updates, "t3"), [exited(Some(0))]);
}

#[test]
fn a_command_whose_output_is_lost_still_ends() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\n"));
    let seen = noted(&fixture.chat);
    // Stopped with the engine: its result names no process.
    let row = tool_row("r1", "t1", "Interrupted by a restart");
    let rows = [&fixture.messages[..], &[row]].concat();
    let (mut fixture, updates, whole) = back(&rows, &seen);
    assert_ne!(tool(&updates, "t1").status, Some(ToolStatus::InProgress));
    assert!(whole);
    assert_eq!(fixture.chat.open_processes(), ["p1"]);
    let gone = Frame::Closed(Closed::NotFound);
    let updates = fixture.chat.apply_process("p1", gone);
    assert_eq!(terminal(&updates, "t1"), [exited(None)]);
    assert_eq!(fixture.chat.open_processes(), [""; 0]);
}

#[test]
fn a_script_goes_on_with_the_calls_the_client_missed() {
    let mut fixture = Fixture::open(&[]);
    let code = json!({"description": "Tidy up", "code": "await rm(path='a')"});
    fixture.calls("a1", &[("t1", "python", code)]);
    script(
        &mut fixture,
        json!({"kind": "started", "background": false}),
    );
    let web = |seq: u32, status: &str| {
        record(
            seq,
            "web",
            json!({"url": format!("https://{seq}.example")}),
            status,
        )
    };
    for call in [web(1, "running"), web(2, "running")] {
        script(
            &mut fixture,
            json!({"kind": "call_started", "record": call}),
        );
    }
    script(
        &mut fixture,
        json!({"kind": "call_finished", "record": web(1, "ok")}),
    );
    let seen = noted(&fixture.chat);
    assert_eq!(
        seen.open_calls.iter().collect::<Vec<_>>(),
        ["t1", "t1/py_r_2"]
    );
    assert_eq!(seen.ended_calls, ["t1/py_r_1"]);

    let mut now = Fixture::closed(&fixture.messages, TerminalOutput::None);
    now.state["runtime"] = json!({"state": "executing_tools", "python_runs": [
        {"tool_call_id": "t1", "run_id": "r", "status": "running", "started_at_ms": 1,
            "calls": [web(1, "ok"), web(2, "ok"), web(3, "running")], "stdout_tail": "hi\n"}]});
    now.snapshot();
    let (updates, whole) = now.chat.catch_up(&seen);
    assert!(whole);
    let told: Vec<_> = tools(&updates)
        .into_iter()
        .map(|tool| (tool.id.as_str(), tool.first, tool.status))
        .collect();
    assert_eq!(
        told,
        [
            ("t1", false, Some(ToolStatus::InProgress)),
            ("t1/py_r_3", true, Some(ToolStatus::InProgress)),
            ("t1/py_r_2", false, Some(ToolStatus::Completed)),
        ]
    );
}

#[test]
fn a_prompt_of_the_client_is_its_own_after_a_restart_too() {
    let mut fixture = Fixture::open(&conversation());
    fixture.chat.expect_prompt("mine", "r1");
    fixture.chat.expect_prompt("queued", "r2");
    let prompt = |id: &str, sent: &str| {
        let mut row = user(id, "More");
        row["client_message_id"] = json!(sent);
        row
    };
    fixture.added(prompt("u2", "mine"));
    let seen = noted(&fixture.chat);
    assert_eq!(seen.prompts, ["queued"]);

    let own = |update: &Update| match update {
        Update::UserMessage(message) => message.own_prompt.is_some(),
        _ => false,
    };
    let rows = [
        &fixture.messages[..],
        &[prompt("u3", "queued"), prompt("u4", "else")],
    ]
    .concat();
    let (_, updates, _) = back(&rows, &seen);
    assert_eq!(outline(&updates), ["user u3", "user u4"]);
    assert_eq!(updates.iter().map(own).collect::<Vec<_>>(), [true, false]);
    // One that arrives later still.
    let (mut fixture, _, _) = back(&fixture.messages, &seen);
    assert_eq!(noted(&fixture.chat).prompts, ["queued"]);
    assert!(own(&fixture.added(prompt("u3", "queued")).updates[0]));
    assert_eq!(noted(&fixture.chat).prompts, [""; 0]);

    for n in 0..40 {
        fixture.chat.expect_prompt(&format!("lost{n}"), "r");
    }
    let latest: Vec<_> = (24..40).map(|n| format!("lost{n}")).collect();
    assert_eq!(noted(&fixture.chat).prompts, latest);
}

#[test]
fn a_note_stays_small() {
    let rows: Vec<_> = (0..300)
        .map(|n| assistant(&format!("a{n}"), "text"))
        .collect();
    let seen = noted(&Fixture::open(&rows).chat);
    let latest: Vec<_> = (284..300).map(|n| format!("a{n}")).collect();
    assert_eq!(seen.messages, latest);
    let note = serde_json::to_string(&seen).unwrap();
    assert!(!note.contains("text\":\"text"), "no content: {note}");
}

/// The engine shortens a result for the model and sorts it by stream. The client saw neither.
#[test]
fn a_result_continues_the_terminal_only_if_it_can() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\ntwo\n"));
    let seen = noted(&fixture.chat);
    let missing = "\n[… some output is missing here …]\n";
    let sorted = "STDOUT\n```\none\nout\n```\n\nSTDERR\n```\ntwo\nerr\n```";
    for (result, wrote, expected) in [
        ("one\ntwo\nthree\n", Some(14), Some("three\n".to_owned())),
        ("one\ntwo\nthree\n", None, Some("three\n".to_owned())),
        ("two\n", Some(8), None),
        ("two\n", None, None),
        ("the end\n", Some(5000), Some(format!("{missing}the end\n"))),
        (
            "a long end\n",
            Some(5000),
            Some(format!("{missing}a long end\n")),
        ),
        (
            sorted,
            Some(16),
            Some(format!("{missing}one\nout\ntwo\nerr\n")),
        ),
    ] {
        let mut row = shell_row("r1", "t1", "p1", result, 0);
        if let Some(bytes) = wrote {
            row["exec"]["transcript"] = json!({"total_bytes_appended": bytes});
        }
        let rows = [&fixture.messages[..], &[row]].concat();
        let (now, updates, _) = back(&rows, &seen);
        let output = expected.iter().map(|text| written(text));
        let expected: Vec<_> = output.chain([exited(Some(0))]).collect();
        assert_eq!(terminal(&updates, "t1"), expected, "{result} {wrote:?}");
        assert_eq!(back(&rows, &noted(&now.chat)).1, [], "it is told once");
    }
}

/// Its process can outlive the call for a moment.
#[test]
fn a_stopped_command_does_not_go_on_in_the_background() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    let seen = noted(&fixture.chat);
    let mut row = tool_row("r1", "t1", "Tool call cancelled by interruption.");
    row["tool_failed"] = json!(true);
    fixture.messages.push(row);

    let (mut now, updates, _) = back(&fixture.messages, &seen);
    assert_eq!(tool(&updates, "t1").status, Some(ToolStatus::Cancelled));
    let mut updates = now
        .chat
        .apply_process("p1", stream("running", 0, &["one\n"]));
    let facts = tools(&updates).into_iter().find_map(|t| t.facts.clone());
    assert!(!facts.is_some_and(|facts| facts.backgrounded));
    let killed = json!({"type": "status", "process": {"status": "killed"}});
    updates.extend(now.chat.apply_process("p1", Frame::Delta(killed)));
    let is_task = |update: &Update| matches!(update, Update::Task(_));
    assert!(!updates.iter().any(is_task), "{updates:#?}");
    assert_eq!(terminal(&updates, "t1").last(), Some(&exited(None)));
}

/// The user took back the message that made the script run. It goes on all the same.
#[test]
fn what_ended_with_its_message_is_not_shown_twice() {
    let mut fixture = Fixture::with(&[user("u1", "Hi")], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    let begun = record(1, "shell", shell("make", "Build"), "running");
    for update in [
        json!({"kind": "started", "background": true}),
        json!({"kind": "call_started", "record": begun}),
    ] {
        script(&mut fixture, update);
    }
    let runs = json!([{"tool_call_id": "t1", "run_id": "r", "status": "background",
        "calls": [begun]}]);
    fixture.messages.truncate(1);
    let applied = fixture.event(json!({"type": "messages_truncated", "from_index": 1,
        "history_revision": "2"}));
    let id = "t1/py_r_1";
    assert_eq!(terminal(&applied.updates, id).last(), Some(&exited(None)));

    let mut now = Fixture::closed(&fixture.messages, TerminalOutput::Zed);
    now.state["runtime"]["python_runs"] = runs;
    now.snapshot();
    let (mut updates, _) = now.chat.catch_up(&noted(&fixture.chat));
    let seen = noted(&now.chat);
    assert!(!seen.open_calls.contains(id), "it ended for the client");
    let over = record(1, "shell", shell("make", "Build"), "cancelled");
    let applied = script(&mut now, json!({"kind": "call_finished", "record": over}));
    updates.extend(applied.updates);
    assert!(tools(&updates).iter().all(|tool| !tool.first));
    assert_eq!(terminal(&updates, id), []);

    let applied = script(&mut now, json!({"kind": "finished", "status": "completed"}));
    let ends = |update: &Update| matches!(update, Update::Task(task) if task.id == "t1");
    assert!(
        applied.updates.iter().any(ends),
        "the client shows its task"
    );
}

/// A server that a call left running, as the history shows it.
fn server() -> [Value; 2] {
    let mut row = tool_row("r1", "t1", "Process started in background\n");
    row["exec"] = json!({"process_id": "p1", "status": "running", "command": "npm run dev",
        "cwd": "/work", "mode": "background"});
    let call = ("t1", "shell", shell("npm run dev", "Serve"));
    [assistant_calls("a1", &[call], true), row]
}

/// What a new subscriber gets of a process: the pieces of its output from this number on.
pub(super) fn stream(status: &str, start: usize, pieces: &[&str]) -> Frame {
    let numbered = (start..).zip(pieces);
    let chunks: Vec<_> = numbered
        .map(|(seq, text)| json!({"seq": seq, "stream": "stdout", "text": text}))
        .collect();
    let code = (status == "exited").then_some(1);
    Frame::Snapshot(json!({
        "process": {"process_id": "p1", "status": status, "exit_code": code},
        "output": {"start": start, "next": start + pieces.len(), "chunks": chunks,
            "truncated": start > 0},
    }))
}

/// The stream can begin before the client is told what it missed, or after.
#[test]
fn a_background_command_goes_on_where_the_client_stopped() {
    let history = server();
    let mut fixture = Fixture::with(&history, TerminalOutput::Zed);
    let begun = stream("running", 0, &["listening\n", "GET /\n"]);
    let updates = fixture.chat.apply_process("p1", begun);
    assert_eq!(terminal(&updates, "t1"), [written("listening\nGET /\n")]);
    let seen = noted(&fixture.chat);

    let missing = "\n[… some output is missing here …]\n";
    let gap = format!("{missing}GET /b\n");
    for (now, expected) in [
        (
            stream("exited", 0, &["listening\n", "GET /\n", "crashed\n"]),
            vec![written("crashed\n"), exited(Some(1))],
        ),
        (stream("running", 0, &["listening\n", "GET /\n"]), vec![]),
        // The engine keeps the end only: with a part of what the client has, or not even that.
        (
            stream("running", 1, &["GET /\n", "GET /a\n"]),
            vec![written("GET /a\n")],
        ),
        (stream("running", 7, &["GET /b\n"]), vec![written(&gap)]),
        (Frame::Closed(Closed::NotFound), vec![exited(None)]),
    ] {
        for stream_first in [true, false] {
            let mut fixture = Fixture::closed(&history, TerminalOutput::Zed);
            fixture.snapshot();
            if stream_first {
                fixture.chat.apply_process("p1", now.clone());
            }
            let (mut updates, whole) = fixture.chat.catch_up(&seen);
            assert!(whole);
            if !stream_first {
                assert_eq!(fixture.chat.open_processes(), ["p1"]);
                updates.extend(fixture.chat.apply_process("p1", now.clone()));
            }
            assert_eq!(terminal(&updates, "t1"), expected, "{now:?} {stream_first}");

            // The next time there is nothing to tell.
            let seen = noted(&fixture.chat);
            let mut fixture = Fixture::closed(&history, TerminalOutput::Zed);
            fixture.snapshot();
            let (mut updates, _) = fixture.chat.catch_up(&seen);
            updates.extend(fixture.chat.apply_process("p1", now.clone()));
            assert_eq!(terminal(&updates, "t1"), [], "{now:?} {stream_first}");
        }
    }
}

#[test]
fn a_command_goes_on_whatever_the_history_says_of_it() {
    // It still runs, so no row names its process.
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\n"));
    let (mut now, updates, _) = back(&fixture.messages, &noted(&fixture.chat));
    assert_eq!(terminal(&updates, "t1"), []);
    assert_eq!(now.chat.open_processes(), ["p1"]);
    let two = stream("running", 0, &["one\n", "two\n"]);
    let updates = now.chat.apply_process("p1", two);
    assert_eq!(terminal(&updates, "t1"), [written("two\n")]);
    let applied = now.added(shell_row("r1", "t1", "p1", "one\ntwo\nthree\n", 0));
    assert_eq!(
        terminal(&applied.updates, "t1"),
        [written("three\n"), exited(Some(0))]
    );

    // A script left it running, and the script's record does not name it.
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    let call = |status| record(1, "shell", shell("npm run dev", "Serve"), status);
    for update in [
        json!({"kind": "started", "background": false}),
        json!({"kind": "call_started", "record": call("running")}),
    ] {
        script(&mut fixture, update);
    }
    spawned(&mut fixture, "p1", Some("py_r_1"), "Serve");
    fixture
        .chat
        .apply_process("p1", stream("running", 0, &["listening\n"]));
    script(
        &mut fixture,
        json!({"kind": "call_finished", "record": call("ok")}),
    );
    let mut row = tool_row("r1", "t1", "done");
    row["python"] = json!({"calls": [call("ok")], "calls_total": 1});
    fixture.added(row);
    let (mut now, updates, _) = back(&fixture.messages, &noted(&fixture.chat));
    assert_eq!(terminal(&updates, "t1/py_r_1"), []);
    assert_eq!(now.chat.open_processes(), ["p1"]);
    let end = stream("exited", 0, &["listening\n"]);
    let updates = now.chat.apply_process("p1", end);
    assert_eq!(terminal(&updates, "t1/py_r_1"), [exited(Some(1))]);
}

/// The engine sends the latest rows, and the call can lie far behind them.
#[test]
fn the_history_is_read_back_to_a_command_that_goes_on() {
    let mut rows = [user("u1", "Serve")].to_vec();
    rows.extend(server());
    rows.extend([
        user("u2", "More"),
        assistant("a2", "Yes"),
        user("u3", "Bye"),
    ]);
    let mut fixture = Fixture::with(&rows, TerminalOutput::Zed);
    let seen = noted(&fixture.chat);
    assert_eq!(seen.commands.len(), 1);
    fixture.chat.apply_process("p1", stream("exited", 0, &[]));
    let ended = noted(&fixture.chat);
    assert_eq!(ended.commands.len(), 0);
    rows.push(assistant("a3", "Sure"));

    for (seen, expected) in [
        (&seen, vec!["before 5", "before 4", "before 3", "before 2"]),
        (&ended, vec![]),
    ] {
        let mut now = Fixture::closed(&rows, TerminalOutput::Zed);
        let applied = now.chat.apply(now.frame(5)).unwrap();
        let mut changes = applied.changes.iter();
        assert!(!changes.any(|change| matches!(change, Change::Process { .. })));
        assert_eq!(read(&mut now, seen, &rows, &rows), expected);
        let (updates, whole) = now.chat.catch_up(seen);
        assert!(whole);
        assert_eq!(outline(&updates), ["text a3: Sure"]);
        let open = now.chat.open_processes();
        assert_eq!(open.is_empty(), expected.is_empty());
        let end = stream("exited", 0, &[]);
        let updates = now.chat.apply_process("p1", end);
        assert_eq!(terminal(&updates, "t1").len(), open.len());
    }
}

/// The result of a script names its commands, too, and it can be all that was read.
#[test]
fn a_command_is_known_to_the_client_without_its_script() {
    let mut fixture = Fixture::with(&[user("u1", "Serve")], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    let call = |status| record(1, "shell", shell("npm run dev", "Serve"), status);
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": call("running")}),
    );
    fixture.event(
        json!({"type": "exec_process_spawned", "process": {"processId": "p1",
        "toolCallId": "py_r_1", "commandPreview": "Serve", "mode": "background",
        "status": "running"}}),
    );
    let mut row = tool_row("r1", "t1", "done");
    row["python"] = json!({"calls": [call("ok")], "calls_total": 1});
    fixture.added(row);
    let seen = noted(&fixture.chat);
    assert!(seen.open_calls.is_empty());
    assert_eq!(seen.commands.len(), 1);

    let rows = &fixture.messages;
    for readable in [true, false] {
        let mut now = Fixture::closed(rows, TerminalOutput::Zed);
        now.chat.apply(now.frame(rows.len() - 1)).unwrap();
        if readable {
            read(&mut now, &seen, rows, rows);
        }
        let (mut updates, whole) = now.chat.catch_up(&seen);
        assert!(whole);
        let end = stream("exited", 0, &["listening\n"]);
        updates.extend(now.chat.apply_process("p1", end));
        assert!(
            !tools(&updates).iter().any(|tool| tool.first),
            "{updates:?}"
        );
        assert_eq!(
            terminal(&updates, "t1/py_r_1"),
            [written("listening\n"), exited(Some(1))]
        );
    }
}

/// The client keeps on its screen what it was told.
#[test]
fn a_goal_and_a_plan_that_are_gone_are_told_once() {
    let rows = [user("u1", "Hi")];
    let set = |fixture: &mut Fixture, goal: &Value| {
        fixture.event(json!({"type": "runtime_updated", "state": "idle",
            "goal_projection": {"goal": goal}}))
    };
    let tasks = json!([{"id": "1", "content": "Build", "status": "completed"}]);
    let (planned, bare) = (goal("active", tasks), goal("active", json!([])));
    let mut fixture = Fixture::open(&rows);
    set(&mut fixture, &planned);
    let seen = noted(&fixture.chat);

    let gone = Update::Info(SessionInfo {
        goal: Some(None),
        ..SessionInfo::default()
    });
    let no_plan = Update::Plan(Vec::new());
    for (now, expected) in [
        (Value::Null, vec![no_plan.clone(), gone]),
        (bare, vec![no_plan]),
        (planned, vec![]),
    ] {
        let mut fixture = Fixture::closed(&rows, TerminalOutput::Zed);
        fixture.snapshot();
        set(&mut fixture, &now);
        assert_eq!(fixture.chat.catch_up(&seen), (expected, true));
        fixture.chat.current_state();
        let seen = noted(&fixture.chat);
        let mut fixture = Fixture::closed(&rows, TerminalOutput::Zed);
        fixture.snapshot();
        set(&mut fixture, &now);
        assert_eq!(fixture.chat.catch_up(&seen), (vec![], true));
    }
}

/// Without a word, the client shows forever that Refact tries again.
#[test]
fn how_a_retry_ended_is_told() {
    let failure = |state: &str| {
        json!({"message_id": "e1", "role": "error", "content": "429",
            "error_info": {"category": "ProviderRateLimit", "title": "Rate limit reached"},
            "recovery_operation_id": "op", "recovery_record": {"state": state}})
    };
    let rows = |state: &str| [user("u1", "Hi"), failure(state)];
    let seen = noted(&Fixture::open(&rows("waiting")).chat);
    for (now, expected) in [
        ("exhausted", vec![(2, FailureState::Final)]),
        ("succeeded", vec![(2, FailureState::Recovered)]),
        ("attempting", vec![]),
    ] {
        let (fixture, updates, whole) = back(&rows(now), &seen);
        let told = updates.iter().map(|update| match update {
            Update::Failure(failure) => (failure.revision, failure.state),
            other => panic!("{other:?}"),
        });
        assert_eq!(told.collect::<Vec<_>>(), expected);
        assert!(whole);
        let (_, updates, _) = back(&rows(now), &noted(&fixture.chat));
        assert_eq!(updates, [], "it is told once");
    }
}

/// The engine announces an answer before it asks the model, so its first word can take a minute.
#[test]
fn an_answer_that_had_only_begun_is_told_whole() {
    let mut fixture = Fixture::open(&[user("u1", "Read")]);
    fixture.state("generating");
    fixture.event(json!({"type": "stream_started", "message_id": "a1"}));
    let seen = noted(&fixture.chat);
    let mut answer = assistant_calls("a1", &[("t1", "cat", json!({"paths": "a.rs"}))], true);
    answer["content"] = json!("Reading");
    let rows = [
        user("u1", "Read"),
        answer,
        tool_row("r1", "t1", "1 | fn main"),
    ];
    let (_, updates, whole) = back(&rows, &seen);
    assert_eq!(
        outline(&updates),
        ["text a1: Reading", "tool t1 Some(Completed)"]
    );
    assert!(whole);

    // It was stopped before the first word, or the model was asked again.
    let (_, updates, whole) = back(&rows[..1], &seen);
    assert_eq!(outline(&updates), [""; 0]);
    assert!(whole, "the client had nothing of it");
}

/// Many answers consist of calls only.
#[test]
fn calls_that_an_answer_without_text_added_are_told() {
    let cat = json!({"paths": "a.rs"});
    let mut fixture = Fixture::open(&[user("u1", "Read")]);
    fixture.state("generating");
    let written = json!({"id": "t1", "type": "function",
        "function": {"name": "cat", "arguments": cat.to_string()}});
    fixture.ops(
        "a1",
        json!([{"op": "set_tool_calls", "tool_calls": [written]}]),
    );
    let seen = noted(&fixture.chat);
    let rows = [
        user("u1", "Read"),
        assistant_calls(
            "a1",
            &[("t1", "cat", cat.clone()), ("t2", "cat", cat)],
            true,
        ),
        tool_row("r1", "t1", "1 | fn main"),
        tool_row("r2", "t2", "1 | fn main"),
    ];
    let (_, updates, _) = back(&rows, &seen);
    let told: Vec<_> = tools(&updates)
        .into_iter()
        .map(|tool| (tool.id.as_str(), tool.first, tool.status))
        .collect();
    let done = Some(ToolStatus::Completed);
    assert_eq!(told, [("t1", false, done), ("t2", true, done)]);
}

/// Refact moves a script to the background after a minute, and then its call has a result.
#[test]
fn a_script_in_the_background_goes_on_with_the_calls_the_client_missed() {
    let mut fixture = Fixture::open(&[]);
    let code = json!({"description": "Build", "code": "await web()"});
    fixture.calls("a1", &[("t1", "python", code)]);
    for update in [
        json!({"kind": "started", "background": false}),
        json!({"kind": "detached"}),
    ] {
        script(&mut fixture, update);
    }
    let mut row = tool_row("r1", "t1", "The run continues in the background");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "running", "background": true,
        "calls": [], "stdout_preview": "", "result_preview": "", "error": null});
    fixture.added(row);
    let seen = noted(&fixture.chat);

    let call = |status| record(1, "web", json!({"url": "https://a.example"}), status);
    let mut now = Fixture::closed(&fixture.messages, TerminalOutput::None);
    now.state["runtime"] = json!({"state": "idle", "python_runs": [{"tool_call_id": "t1",
        "run_id": "r", "status": "background", "started_at_ms": 1, "calls": [call("running")],
        "stdout_tail": ""}]});
    now.snapshot();
    let (updates, _) = now.chat.catch_up(&seen);
    let announced: Vec<_> = tools(&updates)
        .into_iter()
        .filter(|tool| tool.first)
        .map(|tool| tool.id.as_str())
        .collect();
    assert_eq!(announced, ["t1/py_r_1"], "the client has the script's call");
    let applied = script(
        &mut now,
        json!({"kind": "call_finished", "record": call("ok")}),
    );
    assert_eq!(
        tool(&applied.updates, "t1/py_r_1").status,
        Some(ToolStatus::Completed)
    );
}

/// Stopped somewhere else, or tried again after an error of the provider.
#[test]
fn a_call_that_left_the_chat_with_its_answer_does_not_stay_open() {
    let mut fixture = Fixture::open(&[user("u1", "Write")]);
    fixture.state("generating");
    let written = json!({"id": "t1", "type": "function",
        "function": {"name": "create_textdoc", "arguments": "{\"path\":\"a.rs\",\"content\":\"fn"}});
    fixture.ops(
        "a1",
        json!([{"op": "append_content", "text": "Writing"},
            {"op": "set_tool_calls", "tool_calls": [written]}]),
    );
    let seen = noted(&fixture.chat);
    assert_eq!(seen.open_calls.iter().collect::<Vec<_>>(), ["t1"]);
    let (_, updates, _) = back(&[user("u1", "Write")], &seen);
    let open = tools(&updates);
    assert_eq!(
        open.first().and_then(|tool| tool.status),
        Some(ToolStatus::Cancelled)
    );
}

/// Somebody edited the history while it ran.
#[test]
fn a_command_that_left_the_chat_does_not_run_forever() {
    let asked = [user("u1", "Build")];
    let mut fixture = Fixture::with(&asked, TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\n"));
    let seen = noted(&fixture.chat);
    let (now, updates, _) = back(&asked, &seen);
    assert_eq!(
        outline(&updates),
        ["terminal t1", "tool t1 Some(Cancelled)"]
    );
    assert_eq!(terminal(&updates, "t1"), [exited(None)]);
    assert_eq!(now.chat.open_processes(), [""; 0]);
    assert_eq!(back(&asked, &noted(&now.chat)).1, [], "it is told once");

    // The client was still there when the chat was emptied.
    fixture.event(json!({"type": "messages_truncated", "from_index": 0}));
    let seen = noted(&fixture.chat);
    assert!(seen.messages.is_empty());
    let (_, updates, _) = back(&[], &seen);
    assert_eq!(terminal(&updates, "t1"), [exited(None)]);
}

/// The client has lost the thread, or asked for no history.
#[test]
fn what_goes_on_in_the_background_is_announced_to_who_skipped_the_history() {
    let stranger = Seen {
        messages: vec!["x".into()],
        ..Seen::default()
    };
    let call = |seq, status| record(seq, "web", json!({"url": "https://a.example"}), status);
    let mut row = tool_row("r1", "t1", "The run continues in the background");
    row["python"] = json!({"schema": 1, "run_id": "r", "status": "running", "background": true,
        "calls": [call(1, "ok")]});
    let code = json!({"description": "Build", "code": "await web()"});
    let detached = [assistant_calls("a1", &[("t1", "python", code)], true), row];
    for seen in [Some(&stranger), None] {
        let skipped = |rows: &[Value], runs: Value| {
            let mut now = Fixture::closed(rows, TerminalOutput::Zed);
            now.state["runtime"] = json!({"state": "idle", "python_runs": runs});
            now.snapshot();
            match seen {
                Some(seen) => assert_eq!(now.chat.catch_up(seen), (vec![], false)),
                None => now.chat.skip_history(),
            }
            now
        };
        let mut now = skipped(&server(), json!([]));
        let output = stream("running", 0, &["listening\n"]);
        let updates = now.chat.apply_process("p1", output);
        assert!(tool(&updates, "t1").first);
        assert_eq!(
            terminal(&updates, "t1").len(),
            2,
            "its start and its output"
        );

        let run = json!({"tool_call_id": "t1", "run_id": "r", "status": "background",
            "started_at_ms": 1, "calls": [call(1, "ok")], "stdout_tail": ""});
        let mut now = skipped(&detached, json!([run]));
        let next = json!({"kind": "call_started", "record": call(2, "running")});
        let applied = script(&mut now, next);
        let told: Vec<_> = tools(&applied.updates)
            .into_iter()
            .map(|tool| (tool.id.as_str(), tool.first))
            .collect();
        // With all that it did, or the next word about an earlier call would be about an unknown one.
        let whole = [("t1", true), ("t1/py_r_1", true), ("t1/py_r_2", true)];
        assert_eq!(told, whole);
    }
}

/// The user took back the only message, but the script that it had started goes on.
#[test]
fn what_outlives_its_chat_is_not_announced_anew() {
    let call = |status| record(1, "web", json!({"url": "https://a.example"}), status);
    let mut first = Fixture::open(&[user("u1", "Go")]);
    first.calls("a1", &[("t1", "python", json!({"code": "await web()"}))]);
    script(&mut first, json!({"kind": "started", "background": true}));
    let started = json!({"kind": "call_started", "record": call("running")});
    script(&mut first, started);
    first.event(json!({"type": "messages_truncated", "from_index": 0, "history_revision": "2"}));
    let seen = noted(&first.chat);
    assert!(seen.messages.is_empty());

    let mut second = Fixture::closed(&[], TerminalOutput::Zed);
    let run = json!({"tool_call_id": "t1", "run_id": "r", "status": "background",
        "started_at_ms": 1, "calls": [call("running")], "stdout_tail": ""});
    second.state["runtime"]["python_runs"] = json!([run]);
    second.snapshot();
    let (mut updates, whole) = second.chat.catch_up(&seen);
    let ended = json!({"kind": "call_finished", "record": call("ok")});
    updates.extend(script(&mut second, ended).updates);
    let told = tools(&updates).into_iter();
    let told: Vec<_> = told.map(|call| (call.id.as_str(), call.first)).collect();
    assert!(whole && told.contains(&("t1/py_r_1", false)), "{told:?}");
    assert!(!told.iter().any(|(_, first)| *first), "{told:?}");
}

/// One of two calls still runs. Nothing happened to it between two visits, so the client does not know
/// it when it comes back.
#[test]
fn a_call_is_announced_to_who_skipped_the_history_and_left_again() {
    let file = |name: &str| json!({"paths": name});
    let calls = [("t1", "cat", file("a.rs")), ("t2", "cat", file("b.rs"))];
    let rows = [
        user("u1", "Go"),
        assistant_calls("a1", &calls, true),
        tool_row("r2", "t2", "fn main"),
    ];
    let mut first = Fixture::closed(&rows, TerminalOutput::Zed);
    first.snapshot();
    first.chat.skip_history();
    let seen = noted(&first.chat);
    let ended = first.added(tool_row("r1", "t1", "fn main")).updates;
    assert!(tool(&ended, "t1").first, "who stays gets the whole call");

    let (mut second, mut updates, _) = back(&rows, &seen);
    updates.extend(second.added(tool_row("r1", "t1", "fn main")).updates);
    let told = tools(&updates).into_iter().find(|call| call.id == "t1");
    let told = told.unwrap();
    assert!(told.first, "the client does not know this call: {told:#?}");
}

/// The latest messages are gone, but not those from before them.
#[test]
fn what_the_client_knows_goes_on_though_it_lost_the_thread() {
    let mut fixture = Fixture::with(&server(), TerminalOutput::Zed);
    fixture
        .chat
        .apply_process("p1", stream("running", 0, &["listening\n"]));
    let mut seen = noted(&fixture.chat);
    seen.messages = vec!["x".into()];
    let (mut now, updates, whole) = back(&server(), &seen);
    assert_eq!((updates, whole), (vec![], false));
    assert_eq!(now.chat.open_processes(), ["p1"]);
    let end = stream("exited", 0, &["listening\n", "crashed\n"]);
    let updates = now.chat.apply_process("p1", end);
    assert!(!tools(&updates).iter().any(|tool| tool.first));
    assert_eq!(
        terminal(&updates, "t1"),
        [written("crashed\n"), exited(Some(1))]
    );

    // It ended while the client was away.
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    let mut seen = noted(&fixture.chat);
    seen.messages = vec!["x".into()];
    fixture.added(shell_row("r1", "t1", "p1", "built\n", 0));
    let (_, updates, _) = back(&fixture.messages, &seen);
    assert_eq!(tool(&updates, "t1").status, Some(ToolStatus::Completed));
    assert_eq!(
        terminal(&updates, "t1"),
        [written("built\n"), exited(Some(0))]
    );
}

/// A note without messages would say that the chat was empty, and all of it would be told again.
#[test]
fn a_chat_that_was_cut_further_back_than_it_was_read_is_not_noted() {
    let rows = conversation();
    let seen = noted(&Fixture::open(&rows).chat);
    let mut now = Fixture::closed(&rows, TerminalOutput::None);
    now.chat.apply(now.frame(rows.len() - 1)).unwrap();
    assert_eq!(now.chat.catch_up(&seen), (vec![], true));
    assert!(now.chat.seen().is_some());
    now.event(json!({"type": "messages_truncated", "from_index": 1}));
    assert_eq!(now.chat.seen(), None);
    now.added(user("u2", "Again"));
    assert_eq!(noted(&now.chat).messages, ["u2"]);
}

/// The older part of the history could not be read.
#[test]
fn a_call_that_is_only_out_of_sight_goes_on() {
    let mut fixture = Fixture::with(&[user("u1", "Build")], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "one\n"));
    let seen = noted(&fixture.chat);
    let rows = [
        &fixture.messages[..],
        &[user("u2", "Faster"), assistant("a2", "Yes")],
    ]
    .concat();
    let mut now = Fixture::closed(&rows, TerminalOutput::Zed);
    now.chat.apply(now.frame(2)).unwrap();
    assert!(now.chat.missing_history(Some(&seen)).is_some());
    assert_eq!(now.chat.catch_up(&seen), (vec![], false));
}

/// The record of a command can overtake its output. Until that is there, the call goes on for the
/// client.
#[test]
fn a_call_that_waited_for_its_output_ends() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    let call = |status| record(1, "shell", shell("make", "Build"), status);
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": call("running")}),
    );
    spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": call("ok")}),
    );
    assert_eq!(tools(&applied.updates).len(), 0, "it still runs");
    let seen = noted(&fixture.chat);

    let mut row = tool_row("r1", "t1", "done");
    row["python"] = json!({"calls": [call("ok")], "calls_total": 1});
    fixture.added(row);
    let script_ended = noted(&fixture.chat);
    assert!(!script_ended.open_calls.contains("t1"));
    let rows = &fixture.messages;
    // In the second case the script lies further back than was read.
    for (seen, start) in [(&seen, 0), (&script_ended, rows.len() - 1)] {
        let mut now = Fixture::closed(rows, TerminalOutput::Zed);
        now.chat.apply(now.frame(start)).unwrap();
        let (mut updates, _) = now.chat.catch_up(seen);
        let end = stream("exited", 0, &["one\n"]);
        updates.extend(now.chat.apply_process("p1", end));
        let told = tools(&updates)
            .into_iter()
            .filter(|tool| tool.id == "t1/py_r_1");
        let last = told.filter_map(|tool| tool.status).last();
        assert_eq!(last, Some(ToolStatus::Completed), "read from {start}");
    }
}

/// The engine records the latest calls of a script only. Of the others nobody says how they ended.
#[test]
fn a_call_that_its_script_did_not_record_ended_like_the_script() {
    let make = |status| record(1, "shell", shell("make", "Build"), status);
    let begun = |background: bool| {
        let mut fixture = Fixture::with(&[user("u1", "Go")], TerminalOutput::Zed);
        fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
        script(
            &mut fixture,
            json!({"kind": "started", "background": background}),
        );
        script(
            &mut fixture,
            json!({"kind": "call_started", "record": make("running")}),
        );
        spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
        if background {
            fixture.added(tool_row("r0", "t1", "Accepted background tool job"));
        }
        fixture
    };
    let row = |status: &str, background: bool| {
        let mut row = match background {
            false => tool_row("r1", "t1", "The script is over"),
            true => json!({"message_id": "r1", "role": "event", "content": "The script is over",
                "tool_job_result": {"tool_call_id": "t1"}}),
        };
        row["tool_failed"] = json!(status != "completed");
        row["python"] = json!({"schema": 1, "run_id": "r", "status": status,
            "background": background, "calls": [record(2, "cat", json!({}), "ok")],
            "calls_total": 2, "calls_truncated": true});
        row
    };
    let stopped = tool_row("r1", "t1", "Tool call cancelled by interruption.");
    let (completed, cancelled) = (ToolStatus::Completed, ToolStatus::Cancelled);
    for (background, row, expected) in [
        (false, row("completed", false), completed),
        (false, row("failed", false), cancelled),
        (false, stopped, cancelled),
        (true, row("completed", true), completed),
        (true, row("cancelled", true), cancelled),
    ] {
        let mut there = begun(background);
        let seen = noted(&there.chat);
        assert_eq!(seen.commands.keys().collect::<Vec<_>>(), ["t1/py_r_1"]);
        there.messages.push(row.clone());
        let end_in = |updates: &[Update]| {
            let own = tools(updates)
                .into_iter()
                .filter(|tool| tool.id == "t1/py_r_1");
            own.filter_map(|tool| tool.status).last()
        };
        // In the second case the engine sends only what is new, and the answer before it.
        for start in [0, 1] {
            let mut now = Fixture::closed(&there.messages, TerminalOutput::Zed);
            now.chat.apply(now.frame(start)).unwrap();
            assert_eq!(now.chat.missing_history(Some(&seen)), None);
            let (updates, whole) = now.chat.catch_up(&seen);
            assert_eq!((end_in(&updates), whole), (Some(expected), true), "{row}");
            assert_eq!(terminal(&updates, "t1/py_r_1"), [exited(None)], "{row}");
            let (_, updates, _) = back(&there.messages, &noted(&now.chat));
            assert_eq!(updates, [], "it is told once");
        }
        // The client was there, but the stream had a gap.
        let updates = there.snapshot().updates;
        assert_eq!(end_in(&updates), Some(expected), "{row}");
    }
}

/// It takes longer than all that the script did since.
#[test]
fn a_call_that_the_script_no_longer_lists_can_still_say_how_it_ended() {
    let mut fixture = Fixture::with(&[user("u1", "Go")], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await gather()"}))]);
    let web = |status| record(1, "web", json!({"url": "https://a.example"}), status);
    let make = |status| record(2, "shell", shell("make", "Build"), status);
    for call in [web("running"), make("running")] {
        script(
            &mut fixture,
            json!({"kind": "call_started", "record": call}),
        );
    }
    spawned(&mut fixture, "p2", Some("py_r_2"), "Build");
    let seen = noted(&fixture.chat);
    let mut now = Fixture::closed(&fixture.messages, TerminalOutput::Zed);
    now.state["runtime"] = json!({"state": "executing_tools", "python_runs": [
        {"tool_call_id": "t1", "run_id": "r", "status": "running", "started_at_ms": 1,
            "calls": [record(3, "cat", json!({}), "ok")], "stdout_tail": ""}]});
    now.snapshot();
    let (updates, _) = now.chat.catch_up(&seen);
    for id in ["t1/py_r_1", "t1/py_r_2"] {
        assert_eq!(tool(&updates, id).status, Some(ToolStatus::Completed));
    }
    for (id, call) in [("t1/py_r_1", web("failed")), ("t1/py_r_2", make("failed"))] {
        let ended = json!({"kind": "call_finished", "record": call});
        let updates = script(&mut now, ended).updates;
        let told = tool(&updates, id);
        assert_eq!((told.first, told.status), (false, Some(ToolStatus::Failed)));
        assert_eq!(terminal(&updates, id), []);
    }
}

/// A page can begin between a call and its result, so that the result is read first.
#[test]
fn a_command_of_two_pages_is_followed() {
    let asked = user("u1", "Serve");
    let seen = noted(&Fixture::open(&[asked.clone()]).chat);
    let rows = [&[asked][..], &server(), &[user("u2", "Thanks")]].concat();
    let mut now = Fixture::closed(&rows, TerminalOutput::Zed);
    now.chat.apply(now.frame(3)).unwrap();
    let expected = ["before 3", "before 2", "before 1"];
    assert_eq!(read(&mut now, &seen, &rows, &rows), expected);
    let (updates, _) = now.chat.catch_up(&seen);
    assert_eq!(terminal(&updates, "t1").len(), 1, "it only started");
    assert_eq!(now.chat.open_processes(), ["p1"]);
    let output = stream("running", 0, &["listening\n"]);
    let updates = now.chat.apply_process("p1", output);
    assert_eq!(terminal(&updates, "t1"), [written("listening\n")]);
}
