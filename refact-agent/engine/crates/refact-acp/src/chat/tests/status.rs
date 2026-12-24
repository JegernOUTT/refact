use super::*;

fn idle(end: TurnEnd) -> Activity {
    Activity::Idle {
        end: Some(end),
    }
}

const IDLE: Activity = Activity::Idle {
    end: None,
};

fn finished(request: &str, outcome: Value) -> Value {
    json!({"kind": "submission_finished", "request_id": request, "outcome": outcome})
}

#[test]
fn a_turn_ends_when_the_engine_says_so_and_not_when_it_is_idle() {
    let mut fixture = Fixture::open(&[]);
    let accepted = json!({"kind": "submission_accepted", "request_id": "q1",
        "settings_revision": "x", "priority": false});
    fixture.send_event(accepted);
    assert_eq!(fixture.chat.activity(), Activity::Running);
    fixture.send_event(json!({"kind": "submission_saved", "request_id": "q1",
        "message_id": "u1"}));
    fixture.calls("a1", &[("t1", "web", json!({"url": "https://a.example"}))]);
    fixture.added(tool_row("r1", "t1", "page"));
    // Between a tool and the next answer.
    let applied = fixture.state("idle");
    assert_eq!(applied.updates, []);
    assert_eq!(fixture.chat.view().submissions["q1"].outcome, None);
    fixture.state("generating");
    fixture.added(assistant("a2", "Done"));
    assert_eq!(fixture.state("idle").updates, []);

    let applied = fixture.send_event(finished(
        "q1",
        json!({"kind": "completed", "finish_reason": "stop", "last_message_id": "a2",
            "continuation": "goal"}),
    ));
    assert_eq!(fixture.chat.activity(), idle(TurnEnd::EndTurn));
    assert_eq!(applied.changes, [Change::Submission("q1".into())]);
    let submission = &fixture.chat.view().submissions["q1"];
    assert_eq!(submission.message_id.as_deref(), Some("u1"));
    let outcome = submission.outcome.as_ref().unwrap();
    assert_eq!(outcome.kind, OutcomeKind::Completed);
    assert_eq!(outcome.continuation.as_deref(), Some("goal"));

    // The outcome is set once.
    let applied = fixture.send_event(finished("q1", json!({"kind": "failed"})));
    assert_eq!(applied.updates, []);
    let submission = &fixture.chat.view().submissions["q1"];
    assert_eq!(
        submission.outcome.as_ref().unwrap().kind,
        OutcomeKind::Completed
    );

    // The next turn does not inherit how this one ended.
    fixture.state("generating");
    fixture.state("idle");
    assert_eq!(fixture.chat.activity(), IDLE);
}

#[test]
fn outcomes_become_turn_ends() {
    let failed = |message: &str, code: Option<&str>| TurnEnd::Failed {
        code: code.map(str::to_owned),
        message: message.into(),
    };
    for (outcome, end) in [
        (json!({"kind": "declined"}), TurnEnd::EndTurn),
        (json!({"kind": "max_tokens"}), TurnEnd::MaxTokens),
        (json!({"kind": "refused"}), TurnEnd::Refusal),
        (json!({"kind": "cancelled"}), TurnEnd::Cancelled),
        (
            json!({"kind": "failed", "code": "rate_limit", "message": "Slow down"}),
            failed("Slow down", Some("rate_limit")),
        ),
        (
            json!({"kind": "not_started"}),
            failed("Nothing was sent to the model", None),
        ),
        (
            json!({"kind": "teleported"}),
            failed("Refact could not tell how the turn ended", None),
        ),
    ] {
        let mut fixture = Fixture::open(&[]);
        fixture
            .send_event(json!({"kind": "submission_saved", "request_id": "q", "message_id": "u"}));
        fixture.send_event(finished("q", outcome.clone()));
        assert_eq!(fixture.chat.activity(), idle(end), "{outcome}");
    }
}

#[test]
fn a_reconnecting_client_learns_what_it_missed() {
    let mut fixture = Fixture::open(&[]);
    for request in ["done", "open", "lost"] {
        fixture.send_event(json!({"kind": "submission_saved", "request_id": request,
            "message_id": format!("m-{request}")}));
    }
    fixture.send_event(
        json!({"kind": "submission_waiting", "request_id": "open", "waiting": "tool_approval"}),
    );
    let view = fixture.chat.view();
    assert_eq!(
        view.submissions["open"].waiting.as_deref(),
        Some("tool_approval")
    );
    fixture.state["submissions"] = json!([
        {"request_id": "done", "state": "dispatched", "message_id": "m-done",
            "joined_to": "open", "outcome": {"kind": "completed"}},
        {"request_id": "open", "state": "a_new_state", "message_id": "m-open",
            "waiting": "tool_approval"},
    ]);
    let applied = fixture.snapshot();
    assert!(applied.changes.contains(&Change::Submission("done".into())));
    assert!(applied.changes.contains(&Change::Submission("lost".into())));
    let view = fixture.chat.view();
    assert_eq!(view.submissions["done"].joined_to.as_deref(), Some("open"));
    assert!(view.submissions["done"].outcome.is_some());
    assert_eq!(view.submissions["open"].state, SubmissionState::Saved);
    assert_eq!(view.submissions.get("lost"), None);
    assert_eq!(fixture.snapshot(), Applied::default());
}

#[test]
fn an_unknown_state_is_busy() {
    let mut fixture = Fixture::open(&[]);
    fixture.state("dreaming");
    assert_eq!(fixture.chat.view().run, RunState::Generating);
    assert_eq!(fixture.chat.activity(), Activity::Running);
    let unknown = fixture.event(json!({"type": "unheard_of", "state": "idle"}));
    assert_eq!(unknown, Applied::default());
}

#[test]
fn a_failed_turn_without_a_prompt_says_why() {
    let mut fixture = Fixture::open(&[]);
    fixture.state("generating");
    fixture.event(json!({"type": "runtime_updated", "state": "error", "error": "No model"}));
    assert_eq!(
        fixture.chat.activity(),
        idle(TurnEnd::Failed {
            code: None,
            message: "No model".into(),
        })
    );
}

fn failure_row(state: &str, retries: u32, title: &str) -> Value {
    let error = json!({"category": "ProviderRateLimit", "title": title, "explanation": "Slow.",
        "suggested_action": "retry", "is_retryable": true, "raw_error": "key sk-secret"});
    json!({"message_id": "e1", "role": "error", "content": "429 [REDACTED]", "_ui_only": true,
        "error_info": error, "recovery_operation_id": "op", "recovery_run_id": "run",
        "recovery_record": {"operation_id": "op", "run_id": "run", "revision": retries,
            "state": state, "policy": {"mode": "transient", "max_retries": 2, "delay_ms": 1,
                "total_timeout_ms": 1000}, "policy_source": "global", "manual": false,
            "retries_used": retries, "latest_error": error, "next_retry_at_ms": 5,
            "deadline_at_ms": 9, "terminal_reason": null, "attempts": []}})
}

#[test]
fn a_failure_keeps_its_identity_while_refact_retries() {
    let mut fixture = Fixture::open(&[]);
    let failure = |updates: Vec<Update>| match &updates[..] {
        [Update::Failure(failure)] => failure.clone(),
        other => panic!("{other:#?}"),
    };
    let first = failure(
        fixture
            .added(failure_row("waiting", 0, "Rate limit reached"))
            .updates,
    );
    assert_eq!(
        first,
        Failure {
            id: "op".into(),
            revision: 1,
            category: FailureCategory::Limit,
            state: FailureState::Retrying,
            title: "Rate limit reached. Retrying (1 of 2)".into(),
            details: Some("Slow.\n\n429 [REDACTED]".into()),
        }
    );
    let again = failure_row("waiting", 0, "Rate limit reached");
    assert_eq!(fixture.updated(again).updates, []);
    let second = failure(
        fixture
            .updated(failure_row("waiting", 1, "Rate limit reached"))
            .updates,
    );
    assert_eq!((second.revision, second.state), (2, FailureState::Retrying));
    let last = failure(
        fixture
            .updated(failure_row("exhausted", 2, "Rate limit reached"))
            .updates,
    );
    assert_eq!(
        (&*last.id, last.revision, last.state),
        ("op", 3, FailureState::Final)
    );
    assert_eq!(last.title, "Rate limit reached");
    assert!(!format!("{last:?}").contains("sk-secret"));
}

#[test]
fn waiting_for_a_retry_is_work() {
    let mut fixture = Fixture::open(&[]);
    let recovery = |state: &str| json!({"type": "recovery_updated", "recovery": {"state": state}});
    fixture.event(recovery("waiting"));
    assert_eq!(fixture.chat.activity(), Activity::Running);
    fixture.event(recovery("exhausted"));
    assert_eq!(fixture.chat.activity(), IDLE);
}

fn compactions(updates: &[Update]) -> Vec<&Compaction> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Compaction(compaction) => Some(compaction),
            _ => None,
        })
        .collect()
}

fn phase(fixture: &mut Fixture, phase: Option<&str>, reason: Option<&str>) -> Vec<Update> {
    fixture
        .event(json!({"type": "runtime_updated", "state": "idle",
            "is_compressing": phase == Some("running"), "compression_phase": phase,
            "compression_reason": reason}))
        .updates
}

#[test]
fn a_compaction_ends_with_its_report() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    assert_eq!(
        compactions(&phase(&mut fixture, Some("checking"), None)).len(),
        0
    );
    let updates = phase(&mut fixture, Some("running"), None);
    let id = match &compactions(&updates)[..] {
        [running] if running.status == CompactionStatus::Running => running.id.clone(),
        other => panic!("{other:#?}"),
    };
    // The engine commits the report with a snapshot, while the phase still is `running`.
    fixture.revision = 2;
    fixture
        .messages
        .push(json!({"message_id": "c", "role": "compression_report",
        "content": "Conversation context reconstructed.",
        "compression_report": {"kind": "reconstructed_history", "schema_version": 1,
            "trigger": "manual", "metrics": {"tokens_before": 900, "tokens_after": 100},
            "payload": {"messages": []}}}));
    fixture.state["runtime"]["compression_phase"] = json!("running");
    fixture.state["runtime"]["is_compressing"] = json!(true);
    let updates = fixture.snapshot().updates;
    let expected = Compaction {
        id,
        status: CompactionStatus::Completed,
        manual: true,
        tokens_before: Some(900),
        tokens_after: Some(100),
        summary: Some("Conversation context reconstructed.".into()),
        error: None,
    };
    assert_eq!(compactions(&updates), [&expected]);
    let updates = phase(&mut fixture, Some("applied"), None);
    assert_eq!(compactions(&updates).len(), 0);
    let updates = fixture.chat.replay();
    assert_eq!(compactions(&updates), [&expected]);
}

#[test]
fn an_attempt_to_compact_ends_once_and_its_report_proves_that_it_worked() {
    let mut fixture = Fixture::open(&[user("u1", "Hi")]);
    let mut after = |now: Option<&str>| {
        phase(&mut fixture, now, None);
        let seen = fixture.chat.view().compactions;
        (seen.running, seen.ended, seen.worked)
    };
    assert_eq!(after(Some("checking")), (false, 0, false));
    assert_eq!(after(Some("running")), (true, 0, false));
    assert_eq!(after(Some("applied")), (false, 1, true));
    assert_eq!(after(Some("checking")), (false, 1, true));
    // A stop takes the phase away.
    assert_eq!(after(Some("running")), (true, 1, true));
    assert_eq!(after(None), (false, 2, false));
    // The events before it were lost.
    assert_eq!(after(Some("failed")), (false, 3, false));
    assert_eq!(after(None), (false, 3, false));

    // The engine saved the report and restarted.
    after(Some("running"));
    fixture.revision += 1;
    let report = json!({"message_id": "c", "role": "compression_report", "content": "Shorter"});
    fixture.messages.push(report);
    fixture.snapshot();
    let seen = fixture.chat.view().compactions;
    assert_eq!((seen.running, seen.ended, seen.worked), (false, 4, true));
}

#[test]
fn a_compaction_that_did_not_happen_is_not_completed() {
    for (end, reason, error) in [
        (
            Some("skipped"),
            Some("insufficient_savings"),
            "Compacting would not have saved enough",
        ),
        (
            Some("failed"),
            Some("transient_failure"),
            "The conversation was not compacted",
        ),
        (None, None, "The conversation was not compacted"),
    ] {
        let mut fixture = Fixture::open(&[]);
        phase(&mut fixture, Some("running"), None);
        let updates = phase(&mut fixture, end, reason);
        let ended = compactions(&updates);
        assert_eq!(ended[0].status, CompactionStatus::Failed);
        assert_eq!(ended[0].error.as_deref(), Some(error));
        assert_eq!(fixture.chat.activity(), IDLE);
    }
}

pub(super) fn goal(status: &str, tasks: Value) -> Value {
    json!({"content": "Ship it", "version": 1, "active": true, "status": status,
        "budget": {}, "progress": {"turns_used": 1, "tokens_used": 5, "started_at_ms": 7,
            "no_progress_turns": 0, "last_nudge_at_ms": 0},
        "tasks": tasks, "attempts": [], "events": [], "stop_reason": null,
        "transferred_from": null, "transferred_to": null})
}

#[test]
fn the_goal_and_its_tasks_are_followed() {
    let mut fixture = Fixture::open(&[]);
    let tasks = json!([
        {"id": "1", "content": "Build", "status": "completed"},
        {"id": "2", "content": "Test", "status": "failed"},
        {"id": "3", "content": "Land", "status": "someday"},
    ]);
    let applied = set_goal(&mut fixture, &goal("verifying", tasks.clone()));
    let item = |id: &str, text: &str, status| PlanItem {
        id: id.into(),
        text: text.into(),
        status,
    };
    let info = |goal: Option<Goal>| {
        Update::Info(SessionInfo {
            goal: Some(goal),
            ..SessionInfo::default()
        })
    };
    let active = Goal {
        objective: "Ship it".into(),
        status: GoalStatus::Active,
        iterations: 1,
        last_reason: None,
        created_at_ms: Some(7),
        tokens_used: Some(5),
        token_budget: None,
        seconds_used: None,
    };
    assert_eq!(
        applied.updates,
        [
            Update::Plan(vec![
                item("1", "Build", PlanStatus::Completed),
                item("2", "Test", PlanStatus::Failed),
                item("3", "Land", PlanStatus::Pending),
            ]),
            info(Some(active.clone())),
        ]
    );
    assert!(applied.changes.contains(&Change::Goal));
    let applied = set_goal(&mut fixture, &goal("budget_exhausted", tasks));
    let limited = Goal {
        status: GoalStatus::Limited,
        seconds_used: fixture.chat.view().goal.as_ref().unwrap().seconds_used,
        ..active
    };
    assert_eq!(applied.updates, [info(Some(limited))]);
    assert_eq!(
        set_goal(&mut fixture, &Value::Null).updates,
        [Update::Plan(Vec::new()), info(None)]
    );
}

fn set_goal(fixture: &mut Fixture, goal: &Value) -> Applied {
    fixture.event(json!({"type": "runtime_updated", "state": "idle",
        "goal_projection": {"goal": goal}}))
}

#[test]
fn the_plan_of_a_goal_is_told_whole_and_goes_with_its_goal() {
    let mut fixture = Fixture::open(&[]);
    let told = |id: &str, text: Option<&str>| Update::GoalPlan {
        id: id.into(),
        text: text.map(str::to_owned),
    };
    let plans = |updates: Vec<Update>| {
        let mut plans = updates;
        plans.retain(|update| matches!(update, Update::GoalPlan { .. }));
        plans
    };
    let with_plan = |version: u64, text: &str| {
        let mut goal = goal("active", json!([]));
        goal["version"] = json!(version);
        goal["plan"] = json!({"content": text, "mode": "agent", "version": 1,
            "created_at_ms": 1, "delta_count": 0, "checkpoint": null});
        goal
    };
    let longer = "1. Test\n\n---\n\n## Plan updates\n\nTwice";
    for (now, expected) in [
        (goal("active", json!([])), vec![]),
        (
            with_plan(1, "1. Test"),
            vec![told("goal-1", Some("1. Test"))],
        ),
        (with_plan(1, "1. Test"), vec![]),
        (with_plan(1, longer), vec![told("goal-1", Some(longer))]),
        (
            with_plan(2, "1. Ship"),
            vec![told("goal-1", None), told("goal-2", Some("1. Ship"))],
        ),
    ] {
        assert_eq!(plans(set_goal(&mut fixture, &now).updates), expected);
    }
    // A client that returns gets it again, and loses the one that went meanwhile.
    assert_eq!(
        plans(fixture.chat.current_state()),
        [told("goal-2", Some("1. Ship"))]
    );
    let seen = fixture.chat.seen().unwrap();
    for (now, expected) in [
        (with_plan(2, "1. Ship it"), vec![]),
        (with_plan(3, "1. Rest"), vec![told("goal-2", None)]),
        (goal("active", json!([])), vec![told("goal-2", None)]),
        (Value::Null, vec![told("goal-2", None)]),
    ] {
        let mut fixture = Fixture::closed(&[], TerminalOutput::None);
        fixture.snapshot();
        set_goal(&mut fixture, &now);
        assert_eq!(plans(fixture.chat.catch_up(&seen).0), expected);
    }
    assert_eq!(
        plans(set_goal(&mut fixture, &Value::Null).updates),
        [told("goal-2", None)]
    );
}

#[test]
fn a_goal_was_pursued_for_a_known_time_only_if_its_end_was_seen() {
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    let started = now.as_millis() as u64 - 90_000;
    let goal = |status: &str| {
        let mut goal = goal(status, json!([]));
        goal["progress"]["started_at_ms"] = json!(started);
        goal
    };
    let used = |fixture: &Fixture| fixture.chat.view().goal.as_ref().unwrap().seconds_used;
    let mut fixture = Fixture::open(&[]);
    for (status, known) in [
        ("active", false),
        ("paused", true),
        // Known from then on.
        ("paused", true),
        ("active", false),
        ("completed", true),
        ("active", false),
    ] {
        set_goal(&mut fixture, &goal(status));
        let used = used(&fixture);
        assert_eq!(used.is_some(), known, "{status}");
        assert!(used.is_none_or(|seconds| (90..100).contains(&seconds)));
    }
    // It stopped at some time before this snapshot.
    fixture.state["goal"] = goal("paused");
    fixture.snapshot();
    assert_eq!(used(&fixture), None);
    // Another goal, which is paused from the start.
    let mut other = goal("paused");
    other["progress"]["started_at_ms"] = json!(0);
    set_goal(&mut fixture, &goal("active"));
    set_goal(&mut fixture, &other);
    assert_eq!(used(&fixture), None);
}

#[test]
fn a_goal_at_rest_says_why_and_what_it_may_spend() {
    let approval = Some("Waits for your approval. Resume it to start the work.");
    for (thread, status, reason, turns, expected) in [
        (json!({"mode": "plan"}), "paused", None, 0, approval),
        (
            json!({"mode": "task_planner", "task_meta": {"role": "planner"}}),
            "paused",
            None,
            0,
            approval,
        ),
        (json!({"mode": "agent"}), "paused", None, 0, None),
        (json!({"mode": "plan"}), "paused", None, 1, None),
        (json!({"mode": "plan"}), "active", None, 0, None),
        (
            json!({"mode": "plan"}),
            "stopped",
            Some("manual_abort"),
            0,
            Some("Stopped. The next message resumes it."),
        ),
        (
            json!({"mode": "agent"}),
            "stopped",
            Some("goal_control"),
            1,
            Some("Stopped by the user"),
        ),
        (
            json!({"mode": "agent"}),
            "stopped",
            Some("session_hold"),
            1,
            Some("session hold"),
        ),
    ] {
        let mut fixture = Fixture::open(&[]);
        fixture.state["thread"] = thread;
        let mut goal = goal(status, json!([]));
        goal["stop_reason"] = json!(reason);
        goal["progress"] = json!({"turns_used": turns, "started_at_ms": turns});
        fixture.state["goal"] = goal;
        fixture.snapshot();
        let goal = fixture.chat.view().goal.as_ref().unwrap();
        assert_eq!(goal.last_reason.as_deref(), expected);
    }

    let mut fixture = Fixture::open(&[]);
    for (supervised, limit) in [(true, Some(100)), (false, None)] {
        let mut goal = goal("active", json!([]));
        goal["budget"] = json!({"supervised": supervised, "max_tokens": 100});
        set_goal(&mut fixture, &goal);
        let goal = fixture.chat.view().goal.as_ref().unwrap();
        assert_eq!((goal.tokens_used, goal.token_budget), (Some(5), limit));
    }
    fixture.event(
        json!({"type": "runtime_updated", "state": "idle", "goal_active": true,
        "goal_status": "active", "goal_turns_used": 2, "goal_tokens_used": 9}),
    );
    let goal = fixture.chat.view().goal.as_ref().unwrap();
    assert_eq!((goal.iterations, goal.tokens_used), (2, Some(9)));
}

fn usage(updates: &[Update]) -> Vec<Usage> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Usage(usage) => Some(usage.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn usage_counts_the_context_and_the_cost_of_the_whole_chat() {
    let spent = |input: u64, output: u64, cost: Option<f64>| {
        let mut usage = json!({"prompt_tokens": input, "completion_tokens": output,
            "total_tokens": input + output + 100, "cache_read_input_tokens": 100});
        if let Some(cost) = cost {
            usage["metering_usd"] = json!({"total_usd": cost});
        }
        usage
    };
    let mut first = assistant("a1", "One");
    first["usage"] = spent(10, 5, Some(0.5));
    let mut fixture = Fixture::open(&[first]);
    let known = |used, size, cost| Usage {
        used,
        size,
        cost_usd: Some(cost),
    };
    assert_eq!(
        usage(&fixture.chat.set_context_window(Some(1000))),
        [known(115, Some(1000), 0.5)]
    );
    assert_eq!(fixture.chat.set_context_window(Some(1000)), []);
    let applied = fixture.event(json!({"type": "thread_updated", "context_tokens_cap": 400}));
    assert_eq!(usage(&applied.updates), [known(115, Some(400), 0.5)]);

    fixture.event(json!({"type": "stream_started", "message_id": "a2"}));
    let updates = fixture.ops(
        "a2",
        json!([{"op": "set_usage", "usage": spent(20, 0, None)}]),
    );
    assert_eq!(usage(&updates), [known(120, Some(400), 0.5)]);
    let mut second = assistant("a2", "Two");
    second["usage"] = spent(20, 10, Some(0.25));
    let applied = fixture.added(second);
    assert_eq!(usage(&applied.updates), [known(130, Some(400), 0.75)]);
}

fn agent(seq: u64, status: &str) -> Value {
    json!({"agentId": "g1", "parentChatId": CHAT, "childChatId": "child-1", "kind": "subagent",
        "status": status, "title": "Look around", "progress": null, "stepCount": 1,
        "lastActivity": null, "targetFiles": [], "editedFiles": [], "diffSummary": null,
        "conflictSummary": null, "resultSummary": null, "error": null, "startedAt": null,
        "finishedAt": null, "changeSeq": seq, "model": "m"})
}

#[test]
fn child_agents_are_followed_and_tied_to_their_call() {
    let mut fixture = Fixture::open(&[]);
    let updates = fixture.calls("a1", &[("t1", "subagent", json!({"task": "Look around"}))]);
    assert!(tool(&updates, "t1").facts.as_ref().unwrap().child_agent);
    let mut update =
        |agent: Value| fixture.event(json!({"type": "background_agent_updated", "agent": agent}));
    let child = |status, tool: Option<&str>| {
        Update::Child(ChildAgent {
            agent_id: "g1".into(),
            parent: session(CHAT),
            session: Some(session("child-1")),
            tool_id: tool.map(str::to_owned),
            title: "Look around".into(),
            status,
            progress: None,
            result: None,
            error: None,
            model: Some("m".into()),
        })
    };
    let applied = update(agent(1, "running"));
    assert_eq!(applied.updates, [child(ChildStatus::Running, None)]);
    // An older engine tells the call only in its result.
    let mut row = tool_row("r1", "t1", "Started");
    row["background_agent_id"] = json!("g1");
    row["background_agent_status"] = json!("queued");
    let applied = fixture.added(row);
    assert!(applied
        .updates
        .contains(&child(ChildStatus::Running, Some("t1"))));
    assert!(
        tool(&applied.updates, "t1")
            .facts
            .as_ref()
            .unwrap()
            .backgrounded
    );

    let mut update =
        |agent: Value| fixture.event(json!({"type": "background_agent_updated", "agent": agent}));
    let applied = update(agent(3, "completed"));
    assert_eq!(
        applied.updates[0],
        child(ChildStatus::Completed, Some("t1"))
    );
    assert_eq!(update(agent(2, "running")).updates, [], "an older report");
    assert_eq!(
        update(agent(4, "closed")).updates,
        [],
        "closing does not undo the success"
    );
}

#[test]
fn a_question_stays_open_until_it_is_answered() {
    let mut fixture = Fixture::open(&[]);
    let questions = json!([
        {"id": "a", "type": "single_select", "text": "Which?", "options": ["x", "y"]},
        {"id": "b", "type": "yes_no", "text": "Sure?"},
        {"id": "c", "type": "mind_reading", "text": "Why?"},
    ]);
    fixture.calls(
        "a1",
        &[("t1", "ask_questions", json!({"questions": questions}))],
    );
    fixture.added(tool_row("r1", "t1", "{\"type\":\"ask_questions\"}"));
    fixture.state["runtime"]["state"] = json!("waiting_user_input");
    fixture.state["pending_questions"] = json!([
        {"tool_call_id": "t0", "questions": questions, "asked_at_ms": 1, "status": "answered"},
        {"tool_call_id": "t1", "questions": questions, "asked_at_ms": 2, "status": "pending"},
    ]);
    let applied = fixture.snapshot();
    assert_eq!(fixture.chat.activity(), Activity::RequiresAction);
    assert!(applied.changes.contains(&Change::Questions));
    let sets = &fixture.chat.view().questions;
    assert_eq!((sets.len(), sets[0].asked_at_ms), (1, 2));
    use crate::client::QuestionKind;
    let kinds: Vec<_> = sets[0].questions.iter().map(|q| q.kind.clone()).collect();
    assert_eq!(
        kinds,
        [
            QuestionKind::Single(vec!["x".into(), "y".into()]),
            QuestionKind::YesNo,
            QuestionKind::Text
        ]
    );

    let answer = json!({"type": "ask_questions_answer", "tool_call_id": "t1",
    "response_protocol_version": 2, "overall_comments": "Go on", "answers": [
        {"id": "a", "disposition": "answered", "answer": "y", "explanation": "newer"},
        {"id": "b", "disposition": "answered", "answer": false},
        {"id": "c", "disposition": "skipped"},
    ]});
    let applied = fixture.added(user("u2", &answer.to_string()));
    assert!(applied.changes.contains(&Change::Questions));
    assert_eq!(fixture.chat.view().questions, []);
    assert!(
        !applied
            .updates
            .iter()
            .any(|update| matches!(update, Update::UserMessage(_))),
        "the raw answer is not a message"
    );
    assert_eq!(
        tool(&applied.updates, "t1").content,
        Some(vec![block(
            "**Which?**\ny (newer)\n\n**Sure?**\nNo\n\n**Why?**\nSkipped\n\nGo on"
        )])
    );
}

/// As in the engine (`question_open`).
#[test]
fn a_later_message_of_the_user_passes_a_question_over() {
    let mut fixture = Fixture::open(&[user("u1", "Ship it")]);
    fixture.calls("a1", &[("q", "ask_questions", json!({}))]);
    fixture.added(tool_row("r1", "q", "{\"type\":\"ask_questions\"}"));
    let question = json!([{"id": "a", "type": "yes_no", "text": "Sure?"}]);
    let asked = |call: &str| json!({"tool_call_id": call, "questions": question, "asked_at_ms": 1});
    fixture.state["pending_questions"] = json!([asked("q"), asked("agent-approval:child")]);
    fixture.snapshot();
    let open = |fixture: &Fixture| {
        let view = fixture.chat.view();
        let names = |sets: &[QuestionSet]| {
            let names = sets.iter().map(|set| set.tool_call_id.clone());
            names.collect::<Vec<_>>().join(" ")
        };
        (names(&view.questions), names(&view.passed_over))
    };
    let is_open = ("q agent-approval:child".to_owned(), String::new());
    let is_passed_over = ("agent-approval:child".to_owned(), "q".to_owned());
    assert_eq!(open(&fixture), is_open);
    let notice = json!({"message_id": "e1", "role": "event", "content": "A child is done",
        "event": {"subkind": "system_notice", "source": "agents.done"}});
    fixture.added(notice);
    fixture.added(assistant("a2", "Good to know"));
    assert_eq!(open(&fixture), is_open, "nobody answered or wrote");

    let applied = fixture.added(user("u2", "Tidy up first"));
    assert!(applied.changes.contains(&Change::Questions));
    assert_eq!(open(&fixture), is_passed_over);
    fixture.snapshot();
    assert_eq!(open(&fixture), is_passed_over);
    fixture.event(json!({"type": "message_removed", "message_id": "u2", "index": 5}));
    assert_eq!(open(&fixture), is_open, "the message was taken back");
}

#[test]
fn settings_and_the_place_of_the_work_are_followed() {
    let mut fixture = Fixture::open(&[]);
    assert_eq!(fixture.chat.view().model(), "m");
    assert_eq!(
        fixture.chat.view().root.as_deref(),
        Some(Path::new("/work"))
    );
    let applied = fixture.event(json!({"type": "thread_updated", "model": "n",
        "settings_revision": "2", "worktree": {"id": "w", "root": "/trees/w"}}));
    assert_eq!(applied.changes, [Change::Settings]);
    let view = fixture.chat.view();
    assert_eq!((view.model(), view.mode()), ("n", "agent"));
    assert_eq!(view.settings_revision.as_deref(), Some("2"));
    assert_eq!(view.root.as_deref(), Some(Path::new("/trees/w")));
    assert!(!view.thread.contains_key("type"));
    let updates = fixture.calls("a1", &[("t1", "rm", json!({"path": "a.rs"}))]);
    assert_eq!(
        tool(&updates, "t1").locations.as_ref().unwrap()[0].path,
        Path::new("/trees/w/a.rs")
    );
}

#[test]
fn acknowledgements_reach_the_core() {
    let mut fixture = Fixture::open(&[]);
    let applied = fixture.event(json!({"type": "ack", "client_request_id": "q",
        "accepted": false, "result": {"error": "no"}}));
    assert_eq!(
        applied.changes,
        [Change::Ack {
            request_id: "q".into(),
            accepted: false,
            result: json!({"error": "no"}),
        }]
    );
}

#[test]
fn an_unsaved_chat_is_announced_once() {
    let mut fixture = Fixture::open(&[]);
    let mut persistence = |state: &str| {
        fixture
            .send_event(
                json!({"kind": "persistence", "state": state, "live_version": 2,
                "durable_version": 1, "detail": "/home/me/secret: disk full"}),
            )
            .updates
    };
    let updates = persistence("error");
    let [Update::Notice(notice)] = &updates[..] else {
        panic!("{updates:#?}");
    };
    assert_eq!(notice.severity, Severity::Warning);
    assert!(!notice.text.contains("secret"));
    assert_eq!(persistence("error"), []);
    assert_eq!(persistence("ok"), []);
    assert_eq!(persistence("error").len(), 1);
}
