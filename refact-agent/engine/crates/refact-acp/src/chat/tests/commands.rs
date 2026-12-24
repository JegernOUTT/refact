use super::tool_calls::script;
use super::*;

pub(super) fn spawned(
    fixture: &mut Fixture,
    process: &str,
    call: Option<&str>,
    purpose: &str,
) -> Applied {
    let mut spawn = json!({"processId": process, "commandPreview": purpose, "mode": "foreground",
        "tty": false, "status": "running", "startedAt": 1});
    if let Some(call) = call {
        spawn["toolCallId"] = json!(call);
    }
    fixture.event(json!({"type": "exec_process_spawned", "process": spawn}))
}

pub(super) fn output(seq: u64, text: &str) -> Frame {
    Frame::Delta(json!({"type": "output", "next": seq + 1,
        "chunks": [{"seq": seq, "stream": "stdout", "text": text}]}))
}

pub(super) fn ended(code: i32) -> Frame {
    Frame::Delta(
        json!({"type": "status", "process": {"process_id": "p", "status": "exited",
        "exit_code": code}}),
    )
}

pub(super) fn shell_row(id: &str, call: &str, process: &str, output: &str, code: i32) -> Value {
    let mut row = tool_row(
        id,
        call,
        &format!("{output}\n\nThe command was running 0.1s, finished with exit code {code}\n"),
    );
    row["exec"] = json!({"process_id": process, "status": "exited", "exit_code": code,
        "command": "make", "cwd": "/work/sub", "mode": "foreground", "duration_ms": 100});
    if code != 0 {
        row["tool_failed"] = json!(true);
    }
    row
}

pub(super) fn shell(command: &str, purpose: &str) -> Value {
    json!({"command": command, "description": purpose})
}

fn started(command: &str) -> TerminalEvent {
    TerminalEvent::Started {
        command: command.into(),
        cwd: Some("/work".into()),
    }
}

pub(super) fn exited(code: Option<i32>) -> TerminalEvent {
    TerminalEvent::Exited {
        code,
        signal: None,
    }
}

pub(super) fn written(text: &str) -> TerminalEvent {
    TerminalEvent::Output(text.into())
}

#[test]
fn parallel_commands_write_to_their_own_terminals() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    let updates = fixture.calls(
        "a1",
        &[
            ("t1", "shell", shell("make a", "Build a")),
            ("t2", "shell", shell("make b", "Build b")),
        ],
    );
    let first = tool(&updates, "t1");
    assert_eq!(
        first.content,
        Some(vec![ToolContent::Terminal("t1".into())])
    );
    assert_eq!(first.title.as_deref(), Some("make a"));
    let facts = first.facts.as_ref().unwrap();
    assert_eq!(facts.command_description.as_deref(), Some("Build a"));

    let applied = spawned(&mut fixture, "p2", Some("t2"), "Build b");
    assert!(applied.changes.contains(&Change::Process {
        process_id: "p2".into(),
        tool_call_id: Some("t2".into()),
    }));
    assert_eq!(terminal(&applied.updates, "t2"), [started("make b")]);
    spawned(&mut fixture, "p1", Some("t1"), "Build a");
    let updates = fixture.chat.apply_process("p1", output(0, "a1\n"));
    assert_eq!(terminal(&updates, "t1"), [written("a1\n")]);
    let updates = fixture.chat.apply_process("p2", output(0, "b1\n"));
    assert_eq!(terminal(&updates, "t2"), [written("b1\n")]);
    assert_eq!(updates.len(), 1);

    // The result of `t1` overtakes the last line and the end of its stream.
    let applied = fixture.added(shell_row("r1", "t1", "p1", "a1\na2\n", 0));
    assert_eq!(
        terminal(&applied.updates, "t1"),
        [written("a2\n"), exited(Some(0))]
    );
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
    // Air would show it in place of the output.
    assert_eq!(done.raw_output, None);
    assert_eq!(fixture.chat.apply_process("p1", output(1, "a2\n")), []);
    assert_eq!(fixture.chat.apply_process("p1", ended(0)), []);

    let updates = fixture.chat.apply_process("p2", ended(2));
    assert_eq!(terminal(&updates, "t2"), [exited(Some(2))]);
}

#[test]
fn an_older_engine_does_not_say_whose_process_it_is() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls(
        "a1",
        &[
            ("t1", "shell", shell("make a", "Build")),
            ("t2", "shell", shell("make b", "Build")),
            ("t3", "shell", shell("make c", "Clean")),
        ],
    );
    let applied = spawned(&mut fixture, "p3", None, "Clean");
    assert_eq!(terminal(&applied.updates, "t3"), [started("make c")]);

    // Two calls fit, so nothing is guessed until the result tells.
    let applied = spawned(&mut fixture, "p1", None, "Build");
    assert_eq!(applied.updates, []);
    assert_eq!(fixture.chat.apply_process("p1", output(0, "b\n")), []);
    let applied = fixture.added(shell_row("r1", "t2", "p1", "b\n", 0));
    assert_eq!(
        terminal(&applied.updates, "t2"),
        [
            TerminalEvent::Started {
                command: "make".into(),
                cwd: Some("/work/sub".into()),
            },
            written("b\n"),
            exited(Some(0)),
        ]
    );
}

#[test]
fn a_client_without_terminals_sees_the_output_as_code() {
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    let updates = fixture.chat.apply_process("p1", output(0, "one\n"));
    assert_eq!(
        tool(&updates, "t1").content,
        Some(vec![block("```console\none\n```")])
    );
    let long = "0123456789\n".repeat(2_000);
    let updates = fixture.chat.apply_process("p1", output(1, &long));
    let Some([ToolContent::Block(Block::Text(shown))]) = tool(&updates, "t1").content.as_deref()
    else {
        panic!("{updates:#?}");
    };
    assert!(shown.len() < 9_000, "{}", shown.len());
    assert!(shown.starts_with("```console\n…\n0123456789\n"));

    let applied = fixture.added(shell_row("r1", "t1", "p1", "one\nfailed\n", 2));
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.status, Some(ToolStatus::Failed));
    assert_eq!(
        done.content,
        Some(vec![block("```console\none\nfailed\n[exit code 2]\n```")])
    );
    assert_eq!(
        done.raw_output,
        Some(json!({"status": "exited", "exit_code": 2, "duration_ms": 100}))
    );
}

#[test]
fn a_later_look_at_a_process_does_not_take_its_terminal() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.calls(
        "a2",
        &[(
            "t2",
            "shell_service",
            json!({"service_name": "db", "action": "logs"}),
        )],
    );
    let mut row = tool_row("r2", "t2", "all is well");
    row["exec"] = json!({"process_id": "p1", "status": "running", "command": "make"});
    let applied = fixture.added(row);
    assert!(terminal(&applied.updates, "t2").contains(&written("all is well")));
    let updates = fixture.chat.apply_process("p1", output(0, "one\n"));
    assert_eq!(terminal(&updates, "t1"), [written("one\n")]);
}

#[test]
fn a_refused_command_still_fills_its_terminal() {
    let mut fixture = Fixture::with(&[], TerminalOutput::JetBrains);
    fixture.calls("a1", &[("t1", "shell", shell("rm -rf /", "Delete all"))]);
    let mut row = tool_row("r1", "t1", "Tool call denied by user.");
    row["tool_failed"] = json!(true);
    let applied = fixture.added(row);
    assert_eq!(
        tool(&applied.updates, "t1").status,
        Some(ToolStatus::Failed)
    );
    assert_eq!(
        terminal(&applied.updates, "t1"),
        [
            started("rm -rf /"),
            written("Tool call denied by user."),
            exited(None)
        ]
    );
}

/// 64 bytes per line, so that `kib` of them are easy to count.
fn printed(kib: usize) -> String {
    (0..kib * 16).map(|line| format!("{line:063}\n")).collect()
}

fn whole(events: &[TerminalEvent]) -> String {
    let texts = events.iter().filter_map(|event| match event {
        TerminalEvent::Output(text) => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

/// A command that has ended, one that runs, and one of a script whose call is not known yet.
fn talkative(terminal_output: TerminalOutput) -> Fixture {
    let mut fixture = Fixture::with(&[], terminal_output);
    fixture.calls(
        "a1",
        &[
            ("t1", "python", json!({"code": "await shell()"})),
            ("t2", "shell", shell("npm run dev", "Serve")),
            ("t3", "shell", shell("make", "Build")),
        ],
    );
    for (process, call) in [("p1", "py_r_1"), ("p2", "t2"), ("p3", "t3")] {
        spawned(&mut fixture, process, Some(call), "Run");
        for (seq, line) in printed(100).split_inclusive('\n').enumerate() {
            fixture
                .chat
                .apply_process(process, output(seq as u64, line));
        }
    }
    fixture.chat.apply_process("p3", ended(0));
    fixture.added(shell_row("r3", "t3", "p3", &printed(100), 0));
    fixture
}

#[test]
fn what_the_client_has_of_the_output_is_forgotten_first() {
    const LIMIT: usize = 200 * 1024;
    let mut fixture = talkative(TerminalOutput::Zed);
    assert!(fixture.chat.kept_output() > LIMIT);
    limit_output(&mut [&mut fixture.chat], LIMIT);
    assert!(fixture.chat.kept_output() <= LIMIT);
    let end = |from: usize| printed(100)[from..].to_owned();
    // A command goes on as if nothing had happened.
    let updates = fixture.chat.apply_process("p2", output(1600, "more\n"));
    assert_eq!(terminal(&updates, "t2"), [written("more\n")]);
    // Nobody has seen anything of this one.
    let record = json!({"kind": "call_started", "record": nested("running", "")});
    let applied = script(&mut fixture, record);
    assert_eq!(whole(&terminal(&applied.updates, "t1/py_r_1")), end(0));

    // Who loads the chat again gets the end of what was forgotten, and hears of the rest.
    let updates = fixture.chat.replay();
    let told = terminal(&updates, "t3");
    assert_eq!(told.last(), Some(&exited(Some(0))));
    let told = whole(&told);
    let kept = told.strip_prefix("\n[… some output is missing here …]\n");
    let kept = kept.unwrap_or_else(|| panic!("{}", &told[..100]));
    assert!(kept.len() <= 8 * 1024 && end(0).ends_with(kept), "{kept}");
    assert_eq!(whole(&terminal(&updates, "t1/py_r_1")), end(0));
}

/// The chats of child agents are part of the session.
#[test]
fn chats_share_the_limit_for_output() {
    const LIMIT: usize = 300 * 1024;
    let [mut one, mut other] = [(); 2].map(|()| talkative(TerminalOutput::Zed));
    assert!(one.chat.kept_output() > LIMIT);
    limit_output(&mut [&mut one.chat, &mut other.chat], LIMIT);
    assert!(one.chat.kept_output() + other.chat.kept_output() <= LIMIT);
}

#[test]
fn a_limit_holds_whatever_the_client_has() {
    let mut fixture = talkative(TerminalOutput::Zed);
    limit_output(&mut [&mut fixture.chat], 0);
    // The end of both that still run.
    assert!(fixture.chat.kept_output() < 24 * 1024);
    let has_the_end = |updates: &[Update], id: &str, all: &str| {
        let told = whole(&terminal(updates, id));
        let kept = told.strip_prefix("\n[… some output is missing here …]\n");
        let kept = kept.unwrap_or_default();
        assert!(kept.len() > 4 * 1024 && all.ends_with(kept), "{id}: {told}");
    };
    let updates = fixture.chat.apply_process("p2", output(1600, "more\n"));
    assert_eq!(terminal(&updates, "t2"), [written("more\n")]);
    let record = json!({"kind": "call_started", "record": nested("running", "")});
    let applied = script(&mut fixture, record);
    has_the_end(&applied.updates, "t1/py_r_1", &printed(100));
    let updates = fixture.chat.replay();
    has_the_end(&updates, "t2", &(printed(100) + "more\n"));
    let told = terminal(&updates, "t3");
    assert_eq!(whole(&told), "\n[… some output is missing here …]\n");
    assert_eq!(told.last(), Some(&exited(Some(0))));
}

#[test]
fn a_client_without_terminals_does_not_notice_the_limit() {
    let mut fixture = Fixture::open(&[]);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    let started = json!({"kind": "call_started", "record": nested("running", "")});
    script(&mut fixture, started);
    spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
    fixture.chat.apply_process("p1", output(0, &printed(100)));
    let ends = fixture.chat.apply_process("p1", ended(0));
    let finished = json!({"kind": "call_finished", "record": nested("ok", "0")});
    let applied = script(&mut fixture, finished.clone());
    let shown = tools(&ends).into_iter().chain(tools(&applied.updates));
    let shown = shown.filter_map(|tool| tool.content.as_ref()).count();
    limit_output(&mut [&mut fixture.chat], 10 * 1024);
    assert!(fixture.chat.kept_output() <= 10 * 1024);
    assert_eq!(script(&mut fixture, finished.clone()).updates, []);
    assert!(shown <= 1, "the same is told once");
    // Even then the first line is left, as in a chat that is loaded.
    limit_output(&mut [&mut fixture.chat], 0);
    assert_eq!(fixture.chat.kept_output(), 0);
    let applied = script(&mut fixture, finished);
    let content = tool(&applied.updates, "t1/py_r_1").content.clone();
    let rest = "```console\n0\n[Refact keeps the full output with the files of this run.]\n```";
    assert_eq!(content, Some(vec![block(rest)]));
}

/// The script's record of the only call it makes.
fn nested(status: &str, summary: &str) -> Value {
    json!({"seq": 1, "call_id": "py_r_1", "tool": "shell", "status": status,
        "args_preview": shell("make", "Build").to_string(), "summary": summary,
        "started_at_ms": 1, "duration_ms": 1, "approval": "auto", "diffs": []})
}

#[test]
fn a_command_of_a_script_belongs_to_its_nested_call() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": nested("running", "")}),
    );
    let applied = spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
    assert_eq!(terminal(&applied.updates, "t1/py_r_1"), [started("make")]);
    let updates = fixture.chat.apply_process("p1", output(0, "one\ntwo\n"));
    assert_eq!(terminal(&updates, "t1/py_r_1"), [written("one\ntwo\n")]);
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": nested("ok", "one")}),
    );
    assert_eq!(terminal(&applied.updates, "t1/py_r_1"), []);
    let updates = fixture.chat.apply_process("p1", ended(0));
    assert_eq!(terminal(&updates, "t1/py_r_1"), [exited(Some(0))]);
}

/// Two parts of the engine report them. The one for the calls waits while the script searches files.
#[test]
fn a_command_can_be_announced_before_the_call_that_runs_it() {
    for terminal_output in [TerminalOutput::Zed, TerminalOutput::None] {
        let shows_terminal = terminal_output != TerminalOutput::None;
        let mut fixture = Fixture::with(&[], terminal_output);
        fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
        let applied = spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
        assert_eq!(applied.updates, []);
        assert_eq!(
            fixture.chat.apply_process("p1", output(0, "one\n")),
            [],
            "nobody knows yet whose it is"
        );
        let applied = script(
            &mut fixture,
            json!({"kind": "call_started", "record": nested("running", "")}),
        );
        let call = tool(&applied.updates, "t1/py_r_1");
        assert_eq!(call.status, Some(ToolStatus::InProgress));
        let updates = fixture.chat.apply_process("p1", output(1, "two\n"));
        if shows_terminal {
            assert_eq!(
                terminal(&applied.updates, "t1/py_r_1"),
                [started("make"), written("one\n")]
            );
            assert_eq!(terminal(&updates, "t1/py_r_1"), [written("two\n")]);
        } else {
            let shown = |text: &str| Some(vec![block(&format!("```console\n{text}\n```"))]);
            assert_eq!(call.content, shown("one"));
            assert_eq!(tool(&updates, "t1/py_r_1").content, shown("one\ntwo"));
        }
        let seen = fixture.chat.seen().unwrap();
        assert_eq!(seen.commands.contains_key("t1/py_r_1"), shows_terminal);
        assert!(!seen.open_calls.contains("py_r_1"));
    }
}

#[test]
fn a_command_can_end_before_its_process_is_announced() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": nested("running", "")}),
    );
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": nested("ok", "one")}),
    );
    // The first line is all that the record has.
    let told = terminal(&applied.updates, "t1/py_r_1");
    assert_eq!(told.last(), Some(&exited(None)));
    let applied = spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
    assert_eq!(terminal(&applied.updates, "t1/py_r_1"), [written("\n")]);
    let mut updates = fixture.chat.apply_process("p1", output(0, "one\ntwo\n"));
    updates.extend(fixture.chat.apply_process("p1", ended(0)));
    assert_eq!(
        terminal(&updates, "t1/py_r_1"),
        [written("one\ntwo\n"), exited(Some(0))]
    );
    let last = tools(&updates).last().unwrap().status;
    assert_eq!(last, Some(ToolStatus::Completed));
}

#[test]
fn a_client_without_terminals_learns_how_a_command_ended() {
    let stopped = json!({"type": "status", "process": {"status": "killed", "exit_code": 137}});
    for (mode, end, expected) in [
        ("foreground", ended(0), None),
        ("foreground", ended(3), Some("[exit code 3]")),
        // Its call was over long ago, so nothing else says that it has finished.
        ("background", ended(0), Some("[exit code 0]")),
        (
            "background",
            Frame::Delta(stopped),
            Some("[The command was stopped]"),
        ),
        ("background", Frame::Closed(Closed::NotFound), None),
    ] {
        let mut fixture = Fixture::open(&[]);
        fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
        script(
            &mut fixture,
            json!({"kind": "call_started", "record": nested("running", "")}),
        );
        let process = json!({"processId": "p1", "commandPreview": "Build", "mode": mode,
            "tty": false, "status": "running", "startedAt": 1, "toolCallId": "py_r_1"});
        fixture.event(json!({"type": "exec_process_spawned", "process": process}));
        fixture.chat.apply_process("p1", output(0, "one"));
        let updates = fixture.chat.apply_process("p1", end);
        let shown = tools(&updates)
            .first()
            .and_then(|tool| tool.content.clone());
        let expected = expected.map(|end| vec![block(&format!("```console\none\n{end}\n```"))]);
        assert_eq!(shown, expected, "{mode}: {updates:?}");
    }
}

/// A quick command, whose script has reported its end before the stream did.
fn reported(terminal_output: TerminalOutput) -> Fixture {
    let mut fixture = Fixture::with(&[], terminal_output);
    fixture.calls("a1", &[("t1", "python", json!({"code": "await shell()"}))]);
    script(
        &mut fixture,
        json!({"kind": "call_started", "record": nested("running", "")}),
    );
    spawned(&mut fixture, "p1", Some("py_r_1"), "Build");
    let applied = script(
        &mut fixture,
        json!({"kind": "call_finished", "record": nested("ok", "one")}),
    );
    assert!(tools(&applied.updates).is_empty(), "the output is missing");
    fixture
}

#[test]
fn a_call_ends_after_the_output_of_its_command() {
    let all = json!({"process": {"status": "exited", "exit_code": 0}, "output": {"start": 0,
        "next": 1, "chunks": [{"seq": 0, "stream": "stdout", "text": "one\ntwo\n"}]}});
    let mut fixture = reported(TerminalOutput::None);
    let updates = fixture
        .chat
        .apply_process("p1", Frame::Snapshot(all.clone()));
    let done = tool(&updates, "t1/py_r_1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
    let shown = vec![block("```console\none\ntwo\n```")];
    assert_eq!(done.content, Some(shown));

    let mut fixture = reported(TerminalOutput::Zed);
    let updates = fixture.chat.apply_process("p1", Frame::Snapshot(all));
    let (last, before) = updates.split_last().unwrap();
    assert_eq!(
        terminal(before, "t1/py_r_1"),
        [written("one\ntwo\n"), exited(Some(0))]
    );
    let done = tool(std::slice::from_ref(last), "t1/py_r_1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
}

#[test]
fn a_call_does_not_wait_forever_for_the_output_of_its_command() {
    for terminal_output in [TerminalOutput::None, TerminalOutput::Zed] {
        let gone = Frame::Closed(Closed::NotFound);
        let stream_ends = reported(terminal_output).chat.apply_process("p1", gone);
        let turn_ends = reported(terminal_output).send_event(json!({"kind": "submission_finished",
            "request_id": "r1", "outcome": {"kind": "completed"}}));
        for updates in [stream_ends, turn_ends.updates] {
            let done = tool(&updates, "t1/py_r_1");
            assert_eq!(done.status, Some(ToolStatus::Completed));
        }
    }
}

/// All that a chat keeps of the output of a script's command is the first line of the text for the
/// model.
#[test]
fn a_loaded_command_says_where_the_rest_of_its_output_is() {
    const REST: &str = "[Refact keeps the full output with the files of this run.]";
    let whole = format!("compiling a\n{REST}");
    for (summary, output) in [
        ("compiling a", whole.as_str()),
        ("STDOUT", REST),
        ("STDERR", REST),
        ("", REST),
        (
            "⚠️ Worktree scope: shell cwd/workdir is enforced as '/w'",
            REST,
        ),
        ("Nothing in STDOUT/STDERR", ""),
    ] {
        let mut row = tool_row("r1", "t1", "True");
        row["python"] = json!({"schema": 1, "run_id": "r", "status": "completed", "calls_total": 1,
            "calls": [nested("ok", summary)], "stdout_preview": "", "result_preview": "null"});
        let calls = [("t1", "python", json!({"code": "await shell()"}))];
        let rows = [assistant_calls("a1", &calls, true), row];

        let mut fixture = Fixture::closed(&rows, TerminalOutput::Zed);
        fixture.snapshot();
        let told = terminal(&fixture.chat.replay(), "t1/py_r_1");
        let shown = told.iter().filter_map(|event| match event {
            TerminalEvent::Output(text) => Some(text.as_str()),
            _ => None,
        });
        assert_eq!(shown.collect::<String>(), output, "{summary}");

        let mut fixture = Fixture::closed(&rows, TerminalOutput::None);
        fixture.snapshot();
        let shown = tool(&fixture.chat.replay(), "t1/py_r_1").content.clone();
        let block = |text: &str| vec![block(&format!("```console\n{text}\n```"))];
        let expected = Some(output).filter(|output| !output.is_empty());
        assert_eq!(shown, expected.map(block), "{summary}");
    }
}

#[test]
fn output_that_the_stream_never_finished_ends_with_the_turn() {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    fixture.send_event(json!({"kind": "submission_saved", "request_id": "q", "message_id": "u"}));
    fixture.calls("a1", &[("t1", "shell", shell("make", "Build"))]);
    spawned(&mut fixture, "p1", Some("t1"), "Build");
    fixture.chat.apply_process("p1", output(0, "err\nout\n"));
    // The result sorts the output by stream, so it cannot continue the terminal.
    let applied = fixture.added(shell_row("r1", "t1", "p1", "out\nerr\n", 1));
    assert_eq!(terminal(&applied.updates, "t1"), []);
    let applied = fixture.send_event(json!({"kind": "submission_finished", "request_id": "q",
        "outcome": {"kind": "completed"}}));
    assert_eq!(terminal(&applied.updates, "t1"), [exited(Some(1))]);
}

/// A server that runs on when its call has returned.
fn in_background() -> (Fixture, Applied) {
    let mut fixture = Fixture::with(&[], TerminalOutput::Zed);
    let mut args = shell("npm run dev", "Start the server");
    args["run_in_background"] = json!(true);
    fixture.calls("a1", &[("t1", "shell", args)]);
    let applied = fixture.event(
        json!({"type": "exec_process_spawned", "process": {"processId": "p1",
        "commandPreview": "Start the server", "mode": "background", "tty": false,
        "status": "running", "startedAt": 1, "toolCallId": "t1"}}),
    );
    assert_eq!(tasks(&applied.updates), []);
    let mut row = tool_row(
        "r1",
        "t1",
        "Process started in background\nprocess_id: p1\n",
    );
    row["exec"] = json!({"process_id": "p1", "status": "running", "exit_code": null,
        "command": "npm run dev", "cwd": "/work", "mode": "background", "duration_ms": 1});
    let applied = fixture.added(row);
    (fixture, applied)
}

fn tasks(updates: &[Update]) -> Vec<TaskState> {
    let states = updates.iter().filter_map(|update| match update {
        Update::Task(task) => Some(task.state),
        _ => None,
    });
    states.collect()
}

#[test]
fn a_background_command_is_a_task_until_it_ends() {
    let (mut fixture, applied) = in_background();
    let done = tool(&applied.updates, "t1");
    assert_eq!(done.status, Some(ToolStatus::Completed));
    assert!(done.facts.as_ref().unwrap().backgrounded);
    assert_eq!(terminal(&applied.updates, "t1"), []);
    let task = |state| {
        Update::Task(Task {
            id: "p1".into(),
            kind: TaskKind::Command,
            name: "Start the server".into(),
            details: Some("npm run dev".into()),
            tool_id: Some("t1".into()),
            state,
        })
    };
    // After the call, which it refers to.
    assert_eq!(applied.updates.last(), Some(&task(TaskState::Running)));
    assert!(fixture.chat.runs_command("p1"));
    assert_eq!(fixture.state("idle").updates, []);
    let updates = fixture.chat.apply_process("p1", ended(0));
    assert_eq!(terminal(&updates, "t1"), [exited(Some(0))]);
    assert_eq!(updates[1..], [task(TaskState::Completed)]);
    assert!(!fixture.chat.runs_command("p1"));
}

#[test]
fn a_task_ends_the_way_its_command_did() {
    let status = |status: &str, code: Value| {
        let process = json!({"status": status, "exit_code": code});
        Frame::Delta(json!({"type": "status", "process": process}))
    };
    for (end, expected) in [
        (status("exited", json!(1)), TaskState::Failed),
        (status("failed", Value::Null), TaskState::Failed),
        (status("timed_out", Value::Null), TaskState::Failed),
        (status("killed", json!(137)), TaskState::Stopped),
        // Nobody can tell how it ended, so it did not succeed.
        (Frame::Closed(Closed::NotFound), TaskState::Stopped),
    ] {
        let (mut fixture, _) = in_background();
        let updates = fixture.chat.apply_process("p1", end.clone());
        assert_eq!(tasks(&updates), [expected], "{end:?}");
    }
}

/// Whether the end is news depends on what the connection has told before.
#[test]
fn a_client_that_loads_the_chat_hears_how_its_tasks_are() {
    let (mut fixture, _) = in_background();
    assert_eq!(tasks(&fixture.chat.replay()), [TaskState::Running]);
    assert_eq!(tasks(&fixture.chat.current_state()), [TaskState::Running]);
    fixture.chat.apply_process("p1", ended(0));
    assert_eq!(tasks(&fixture.chat.replay()), [TaskState::Completed]);
}

#[test]
fn a_recorded_background_command_is_only_believed_when_its_stream_confirms_it() {
    let mut row = tool_row(
        "r1",
        "t1",
        "Process started in background\nprocess_id: p1\n",
    );
    row["exec"] = json!({"process_id": "p1", "status": "running", "command": "npm run dev",
        "cwd": "/work", "mode": "background"});
    let history = [
        assistant_calls(
            "a1",
            &[("t1", "shell", shell("npm run dev", "Serve"))],
            true,
        ),
        row,
    ];
    let mut fixture = Fixture::closed(&history, TerminalOutput::Zed);
    let applied = fixture.snapshot();
    assert_eq!(applied.updates, []);
    assert!(applied.changes.contains(&Change::Process {
        process_id: "p1".into(),
        tool_call_id: Some("t1".into()),
    }));
    assert_eq!(tasks(&fixture.chat.replay()), []);
    let updates = fixture
        .chat
        .apply_process("p1", Frame::Closed(Closed::NotFound));
    assert_eq!(terminal(&updates, "t1"), [exited(None)]);
    assert_eq!(tasks(&updates), [TaskState::Stopped]);
}
