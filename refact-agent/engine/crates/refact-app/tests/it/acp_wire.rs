//! `refact_acp::chat` reads what the engine's own types serialize to.

use std::path::PathBuf;
use std::sync::Arc;

use refact_acp::backend::{Frame, Project, Workspace};
use refact_acp::chat::{Applied, Change, Chat, OutcomeKind, RunState, SubmissionState};
use refact_acp::features::Features;
use refact_acp::ids::SessionId;
use refact_acp::update::{GoalStatus, ToolStatus, Update};
use refact_chat_api::send::{PreparationStage, SendEvent};
use refact_chat_api::{
    BackgroundAgentSummary, ChatEvent, DeltaOp, EventEnvelope, GoalSnapshot, PauseReason,
    RuntimeState, SessionState, ThreadParams,
};
use refact_core::chat_types::{ChatContent, ChatMessage};
use serde_json::{json, Value};

const CHAT: &str = "chat-1";
const PROJECT: &str = "0123456789abcdef0123456789abcdef";

/// The engine's side of one chat.
struct Engine {
    chat: Chat,
    seq: u64,
}

impl Engine {
    fn new() -> Self {
        let root = PathBuf::from("/work");
        let workspace = Workspace {
            project: Project {
                id: PROJECT.into(),
                root: root.clone(),
                name: "work".into(),
                stopped: false,
                awake: true,
            },
            cwd: root,
            worktree: None,
        };
        let session = SessionId::new(CHAT, PROJECT).unwrap();
        Self {
            chat: Chat::new(session, &workspace, Arc::new(Features::default())),
            seq: 0,
        }
    }

    fn send(&mut self, event: ChatEvent) -> Applied {
        let is_snapshot = matches!(event, ChatEvent::Snapshot { .. });
        let sent = serde_json::to_value(EventEnvelope {
            chat_id: CHAT.into(),
            seq: self.seq,
            event,
        })
        .unwrap();
        self.seq += 1;
        self.chat
            .apply(if is_snapshot {
                Frame::Snapshot(sent)
            } else {
                Frame::Delta(sent)
            })
            .unwrap()
    }

    /// An event as the contract spells it. It passes through the engine's type, which drops what
    /// the engine does not say.
    fn say(&mut self, event: Value) -> Applied {
        self.send(serde_json::from_value(event).unwrap())
    }

    fn submission(&mut self, event: SendEvent) -> Applied {
        self.send(ChatEvent::SendEvent {
            topic: event.topic(),
            incarnation: "i1".into(),
            send_seq: self.seq,
            event,
        })
    }
}

fn message(id: &str, role: &str, text: &str) -> ChatMessage {
    ChatMessage {
        message_id: id.into(),
        role: role.into(),
        content: ChatContent::SimpleText(text.into()),
        ..ChatMessage::default()
    }
}

struct Snapshot {
    runtime: RuntimeState,
    messages: Vec<ChatMessage>,
    submissions: Value,
    pending_questions: Value,
    goal: Option<GoalSnapshot>,
    background_agents: Vec<BackgroundAgentSummary>,
}

impl Snapshot {
    fn of(messages: &[ChatMessage]) -> Self {
        Self {
            runtime: RuntimeState::default(),
            messages: messages.to_vec(),
            submissions: json!([]),
            pending_questions: json!([]),
            goal: None,
            background_agents: Vec::new(),
        }
    }
}

impl From<Snapshot> for ChatEvent {
    fn from(state: Snapshot) -> Self {
        Self::Snapshot {
            thread: ThreadParams {
                id: CHAT.into(),
                title: "Wire".into(),
                model: "local/model".into(),
                ..ThreadParams::default()
            },
            settings_revision: Some(
                "123456789abc4def8abc123456789abc.0000000000000001"
                    .parse()
                    .unwrap(),
            ),
            runtime: state.runtime,
            messages: state.messages,
            background_agents: state.background_agents,
            browser: None,
            goal: state.goal,
            pending_questions: serde_json::from_value(state.pending_questions).unwrap(),
            turn_progress: None,
            submissions: serde_json::from_value(state.submissions).unwrap(),
        }
    }
}

fn texts(updates: &[Update]) -> Vec<(&str, &str)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Text(delta) => Some((delta.message_id.as_str(), delta.text.as_str())),
            _ => None,
        })
        .collect()
}

fn tool_states(updates: &[Update]) -> Vec<(&str, ToolStatus)> {
    updates
        .iter()
        .filter_map(|update| match update {
            Update::Tool(tool) => Some((tool.id.as_str(), tool.status?)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_turn_arrives_as_the_engine_serializes_it() {
    let mut engine = Engine::new();
    engine.send(
        Snapshot::of(&[
            message("u0", "user", "Hello"),
            message("a0", "assistant", "Hi"),
        ])
        .into(),
    );
    let view = engine.chat.view();
    assert!(view.current);
    assert_eq!((view.model(), view.mode()), ("local/model", "agent"));
    assert_eq!(
        view.settings_revision.as_deref(),
        Some("123456789abc4def8abc123456789abc.0000000000000001")
    );
    assert_eq!(texts(&engine.chat.replay()), [("a0", "Hi")]);

    let applied = engine.submission(SendEvent::SubmissionAccepted {
        request_id: "r1".into(),
        client_message_id: Some("u1".into()),
        settings_revision: "123456789abc4def8abc123456789abc.0000000000000001"
            .parse()
            .unwrap(),
        priority: false,
    });
    assert_eq!(applied.changes, [Change::Submission("r1".into())]);
    engine.submission(SendEvent::SubmissionPreparing {
        request_id: "r1".into(),
        stage: PreparationStage::ContactingProvider,
    });
    engine.send(ChatEvent::MessageAdded {
        message: message("u1", "user", "List the files"),
        index: 2,
    });
    engine.submission(SendEvent::SubmissionSaved {
        request_id: "r1".into(),
        message_id: "u1".into(),
        journal_id: None,
        store_sequence: Some(1),
    });
    let submission = &engine.chat.view().submissions["r1"];
    assert_eq!(submission.state, SubmissionState::Saved);
    assert_eq!(submission.message_id.as_deref(), Some("u1"));

    engine.say(json!({"type": "runtime_updated", "state": SessionState::Generating}));
    assert_eq!(engine.chat.view().run, RunState::Generating);
    engine.send(ChatEvent::StreamStarted {
        message_id: "a1".into(),
    });
    let call = json!({"id": "t1", "index": 0, "type": "function",
        "function": {"name": "tree", "arguments": "{}"}});
    let applied = engine.send(ChatEvent::StreamDelta {
        message_id: "a1".into(),
        ops: vec![
            DeltaOp::AppendReasoning {
                text: "Look first".into(),
            },
            DeltaOp::AppendContent {
                text: "Looking".into(),
            },
            DeltaOp::SetToolCalls {
                tool_calls: vec![call.clone()],
            },
        ],
    });
    assert_eq!(texts(&applied.updates), [("a1", "Looking")]);
    assert!(applied
        .updates
        .iter()
        .any(|update| matches!(update, Update::Thought(delta) if delta.text == "Look first")));

    let answer = ChatMessage {
        tool_calls: Some(vec![serde_json::from_value(call).unwrap()]),
        reasoning_content: Some("Look first".into()),
        finish_reason: Some("tool_calls".into()),
        ..message("a1", "assistant", "Looking")
    };
    engine.send(ChatEvent::StreamFinished {
        message_id: "a1".into(),
        finish_reason: Some("tool_calls".into()),
    });
    let applied = engine.send(ChatEvent::MessageAdded {
        message: answer,
        index: 3,
    });
    assert_eq!(texts(&applied.updates), []);
    engine.say(json!({"type": "runtime_updated", "state": SessionState::ExecutingTools}));
    let applied = engine.send(ChatEvent::MessageAdded {
        message: ChatMessage {
            tool_call_id: "t1".into(),
            tool_failed: Some(false),
            ..message("r1", "tool", "README.md")
        },
        index: 4,
    });
    assert_eq!(
        tool_states(&applied.updates),
        [("t1", ToolStatus::Completed)]
    );

    let applied = engine.send(ChatEvent::Ack {
        client_request_id: "g1".into(),
        accepted: false,
        result: Some(json!({"error": "no"})),
    });
    assert_eq!(
        applied.changes,
        [Change::Ack {
            request_id: "g1".into(),
            accepted: false,
            result: json!({"error": "no"}),
        }]
    );
}

#[test]
fn what_a_chat_waits_for_arrives_in_a_snapshot() {
    let mut engine = Engine::new();
    let runtime = RuntimeState {
        state: SessionState::Paused,
        paused: true,
        pause_reasons: vec![PauseReason {
            reason_type: "confirmation".into(),
            tool_name: "shell".into(),
            command: "rm x".into(),
            rule: "*".into(),
            tool_call_id: "t1".into(),
            integr_config_path: None,
        }],
        python_approvals: vec![serde_json::from_value(json!({
            "request_id": "p1", "tool_call_id": "t2", "run_id": "run", "call_id": "t2.1",
            "tool_name": "apply_patch", "args_preview": "{}", "command": null, "rule": "edit",
            "editing_tool": true, "created_at_ms": 1,
        }))
        .unwrap()],
        ..RuntimeState::default()
    };
    let asking = json!([{"id": "t3", "index": 0, "type": "function",
        "function": {"name": "ask_questions", "arguments": "{}"}}]);
    let asking = ChatMessage {
        tool_calls: serde_json::from_value(asking).unwrap(),
        ..message("a1", "assistant", "")
    };
    engine.send(
        Snapshot {
            runtime,
            submissions: json!([
                {"request_id": "r1", "state": "dispatched", "message_id": "u1"},
            ]),
            pending_questions: json!([{
                "tool_call_id": "t3", "asked_at_ms": 7, "status": "pending",
                "questions": [{"id": "q1", "type": "single_select", "text": "Which?",
                    "options": ["a", "b"]}],
            }]),
            goal: Some(GoalSnapshot {
                content: "Ship it".into(),
                active: true,
                ..GoalSnapshot::default()
            }),
            background_agents: vec![BackgroundAgentSummary {
                agent_id: "agent-1".into(),
                parent_chat_id: CHAT.into(),
                child_chat_id: Some("chat-2".into()),
                status: "running".into(),
                title: "Research".into(),
                ..BackgroundAgentSummary::default()
            }],
            ..Snapshot::of(&[message("u1", "user", "Go"), asking])
        }
        .into(),
    );

    let view = engine.chat.view();
    assert_eq!(view.run, RunState::Paused);
    let pause = view.pause.as_ref().unwrap();
    assert_eq!(pause.reasons[0].kind, "confirmation");
    assert_eq!(pause.reasons[0].tool_call_id, "t1");
    let approval = &view.script_approvals[0];
    assert_eq!((&*approval.request_id, &*approval.call_id), ("p1", "t2.1"));
    assert!(approval.editing_tool);
    assert_eq!(view.submissions["r1"].state, SubmissionState::Dispatched);
    let questions = &view.questions[0];
    assert_eq!((&*questions.tool_call_id, questions.asked_at_ms), ("t3", 7));
    assert_eq!(questions.questions[0].text, "Which?");
    let goal = view.goal.as_ref().unwrap();
    assert_eq!(
        (&*goal.objective, goal.status),
        ("Ship it", GoalStatus::Active)
    );
    assert_eq!(view.agents[0].agent_id, "agent-1");
}

#[test]
fn both_sides_spell_the_acp_contract_alike() {
    let mut engine = Engine::new();
    engine.send(Snapshot::of(&[]).into());
    engine.chat.replay();
    let send_event = |event: Value| {
        json!({"type": "send_event", "topic": "chat.submission", "incarnation": "i1",
            "send_seq": 1, "event": event})
    };
    engine.say(send_event(
        json!({"kind": "submission_saved", "request_id": "r1", "message_id": "u1"}),
    ));
    engine.say(send_event(
        json!({"kind": "submission_waiting", "request_id": "r1",
        "waiting": "tool_approval"}),
    ));
    let waiting = |engine: &Engine| engine.chat.view().submissions["r1"].waiting.clone();
    assert_eq!(waiting(&engine).as_deref(), Some("tool_approval"));

    let reasons = json!([{"type": "confirmation", "tool_name": "shell", "command": "rm x",
        "rule": "*", "tool_call_id": "t1", "integr_config_path": null}]);
    engine.say(json!({"type": "pause_required", "reasons": reasons, "pause_id": "pause-1"}));
    let pause = engine.chat.view().pause.clone().unwrap();
    assert_eq!(pause.id.as_deref(), Some("pause-1"));

    engine.say(send_event(
        json!({"kind": "submission_waiting", "request_id": "r1", "waiting": null}),
    ));
    assert_eq!(waiting(&engine), None);
    engine.say(send_event(
        json!({"kind": "submission_finished", "request_id": "r1",
        "outcome": {"kind": "completed", "finish_reason": "stop", "last_message_id": "a1",
            "continuation": "goal"}}),
    ));
    let outcome = engine.chat.view().submissions["r1"]
        .outcome
        .clone()
        .unwrap();
    assert_eq!(outcome.kind, OutcomeKind::Completed);
    assert_eq!(outcome.last_message_id.as_deref(), Some("a1"));
    assert_eq!(outcome.continuation.as_deref(), Some("goal"));

    let applied = engine.say(json!({"type": "exec_process_spawned", "process": {
        "processId": "exec-1", "commandPreview": "ls", "mode": "foreground", "tty": false,
        "status": "running", "startedAt": 1, "toolCallId": "t1"}}));
    assert_eq!(
        applied.changes,
        [Change::Process {
            process_id: "exec-1".into(),
            tool_call_id: Some("t1".into()),
        }]
    );

    // The rows a reconnecting client gets.
    let mut late = Engine::new();
    late.say(json!({
        "type": "snapshot", "thread": ThreadParams::default(), "messages": [],
        "background_agents": [],
        "runtime": {"state": "paused", "paused": true, "error": null, "queue_size": 0,
            "pause_id": "pause-1", "pause_reasons": reasons},
        "submissions": [
            {"request_id": "r1", "state": "dispatched", "message_id": "u1", "joined_to": "r2",
                "outcome": {"kind": "cancelled"}},
            {"request_id": "r2", "state": "saved", "message_id": "u2", "waiting": "question"},
        ],
    }));
    let view = late.chat.view();
    assert_eq!(view.pause.as_ref().unwrap().id.as_deref(), Some("pause-1"));
    let (first, second) = (&view.submissions["r1"], &view.submissions["r2"]);
    assert_eq!(first.joined_to.as_deref(), Some("r2"));
    assert_eq!(first.outcome.as_ref().unwrap().kind, OutcomeKind::Cancelled);
    assert_eq!(second.waiting.as_deref(), Some("question"));
}
