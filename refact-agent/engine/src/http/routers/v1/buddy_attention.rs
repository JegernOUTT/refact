//! Read-only attention projection. A row is never itself authorization to act.
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use super::buddy_native_approvals::native_engine_identity;

#[derive(Serialize)]
pub struct AttentionRow {
    id: String,
    kind: &'static str,
    chat_id: String,
    reason: &'static str,
    effect: &'static str,
    actionable: bool,
    parent_chat_id: Option<String>,
    #[serde(skip)]
    child_expiry: Option<u64>,
    #[serde(flatten)]
    legacy: LegacyNullFields,
}

#[derive(Default, Serialize)]
struct LegacyNullFields {
    source_version: (),
    literal_command: (),
    display_command: (),
    cwd: (),
    tool_call_id: (),
    question: (),
    run_generation: (),
    expires_at: (),
}

#[derive(Serialize)]
pub struct AttentionSnapshot {
    status: &'static str,
    truncated: bool,
    project_root: String,
    engine_identity: String,
    coverage: &'static str,
    partial: bool,
    busy_chat_ids: Vec<String>,
    rows: Vec<AttentionRow>,
}

fn identity(root: &str, chat_id: &str, created_at: &str, kind: &str, request: &str) -> String {
    let key = serde_json::json!([root, chat_id, created_at, kind, request]);
    format!("{:x}", Sha256::digest(key.to_string().as_bytes()))
}

impl AttentionSnapshot {
    pub(crate) fn expires_at(&self) -> Option<u64> {
        self.rows.iter().filter_map(|row| row.child_expiry).min()
    }
}

/// Retain 100 attention rows and 100 busy IDs, up to 192 KiB of encoded rows.
pub(crate) async fn build_attention(app: &AppState, root: &str) -> AttentionSnapshot {
    let mut snapshot = AttentionSnapshot {
        status: if root.is_empty() {
            "unavailable"
        } else {
            "ready"
        },
        truncated: false,
        project_root: root.into(),
        engine_identity: native_engine_identity().into(),
        coverage: "loaded_native_sessions_and_registered_running_agents",
        partial: true,
        busy_chat_ids: Vec::new(),
        rows: Vec::new(),
    };
    if root.is_empty() {
        return snapshot;
    }
    let now = crate::agents::approval::now_ms();
    let pending_approvals = app.agent_approvals.undecided(now);
    let mut bytes = 0;
    let mut push = |row: AttentionRow| {
        if snapshot.rows.len() < 100 && super::buddy_decisions::fits_budget(&row, &mut bytes) {
            snapshot.rows.push(row);
        } else {
            snapshot.truncated = true;
        }
    };
    let loaded = super::buddy_decisions::loaded_sessions(app).await;
    let loaded_ids: std::collections::HashSet<_> =
        loaded.iter().map(|(id, _)| id.clone()).collect();
    let mut agents = app.agents.list_all().await;
    agents.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    let mut busy_chat_ids = Vec::new();
    let filter = crate::buddy::attribution::BuddyRootFilter::new(
        app.gcx.clone(),
        std::path::Path::new(root),
    )
    .await;
    for (chat_id, session) in loaded {
        use crate::buddy::attribution::SessionClaim;
        let session = match filter
            .claim(
                &app.chat.sessions,
                &chat_id,
                &session,
                std::time::Duration::ZERO,
            )
            .await
        {
            SessionClaim::Own(session) => session,
            SessionClaim::NotOwn => continue,
            SessionClaim::Busy => {
                busy_chat_ids.push(chat_id);
                continue;
            }
        };
        if session.closed {
            continue;
        }
        let created = session.created_at.to_string();
        if session.runtime.state == refact_chat_api::SessionState::Paused {
            for reason in &session.runtime.pause_reasons {
                if session
                    .runtime
                    .accepted_tool_ids
                    .contains(&reason.tool_call_id)
                {
                    continue;
                }
                let actionable = reason.reason_type == "confirmation";
                let call = session
                    .runtime
                    .paused_message_index
                    .and_then(|index| session.messages.get(index))
                    .and_then(|message| message.tool_calls.as_ref())
                    .and_then(|calls| calls.iter().find(|call| call.id == reason.tool_call_id));
                if call.is_some_and(|call| call.function.arguments.len() > 16 * 1024) {
                    // A partial payload is never presented as a complete approval request.
                    push(AttentionRow {
                        id: identity(root, &chat_id, &created, "tool", &reason.tool_call_id),
                        kind: "non_approvable_pause",
                        chat_id: chat_id.clone(),
                        reason: "Tool request is too large; open the chat",
                        effect: "navigation_only",
                        actionable: false,
                        parent_chat_id: None,
                        child_expiry: None,
                        legacy: LegacyNullFields::default(),
                    });
                    continue;
                }
                let effect = if crate::chat::tools::is_shell_privacy_approval(reason) {
                    "share_guarded_output"
                } else if crate::chat::cache_guard::is_cache_guard_pause_reason(reason) {
                    "cache_extra_cost"
                } else {
                    "execute_pending_tool"
                };
                push(AttentionRow {
                    id: identity(root, &chat_id, &created, "tool", &reason.tool_call_id),
                    kind: if actionable {
                        "tool_permission"
                    } else {
                        "non_approvable_pause"
                    },
                    chat_id: chat_id.clone(),
                    reason: match (actionable, effect) {
                        (false, _) => "Chat paused; open the chat",
                        (true, "share_guarded_output") => "Guarded output needs approval",
                        (true, "cache_extra_cost") => "Additional cache cost needs approval",
                        (true, _) => "Tool needs approval",
                    },
                    effect,
                    actionable,
                    parent_chat_id: None,
                    child_expiry: None,
                    legacy: LegacyNullFields::default(),
                });
            }
        }
        if let Some(browser) = &session.pending_browser_message {
            push(AttentionRow {
                id: identity(
                    root,
                    &chat_id,
                    &created,
                    "browser",
                    &browser.pending_message_id,
                ),
                kind: "browser_context",
                chat_id: chat_id.clone(),
                reason: "Browser context requested",
                effect: "browser_context_release",
                actionable: true,
                parent_chat_id: None,
                child_expiry: None,
                legacy: LegacyNullFields::default(),
            });
        }
        for question in &session.pending_questions {
            if question.status != refact_chat_api::PendingQuestionStatus::Pending {
                continue;
            }
            push(AttentionRow {
                id: identity(
                    root,
                    &chat_id,
                    &created,
                    "question",
                    &format!("{}:{}", question.tool_call_id, question.asked_at_ms),
                ),
                kind: "question",
                chat_id: chat_id.clone(),
                reason: "Response requested",
                effect: "question_response",
                actionable: true,
                parent_chat_id: None,
                child_expiry: None,
                legacy: LegacyNullFields::default(),
            });
        }
        if session.runtime.state == refact_chat_api::SessionState::Error
            && session.runtime.error.is_some()
        {
            push(AttentionRow {
                id: identity(root, &chat_id, &created, "runtime_error", ""),
                kind: "runtime_failure",
                chat_id: chat_id.clone(),
                reason: "Chat encountered an error",
                effect: "navigation_only",
                actionable: false,
                parent_chat_id: None,
                child_expiry: None,
                legacy: LegacyNullFields::default(),
            });
        }
        for pending in pending_approvals
            .iter()
            .filter(|pending| pending.parent_chat_id == chat_id)
        {
            push(AttentionRow {
                id: identity(root, &chat_id, "", "child_approval", &pending.id),
                kind: "child_permission",
                chat_id: agents
                    .iter()
                    .find(|agent| agent.agent_id == pending.child_work_id)
                    .and_then(|agent| agent.child_chat_id.clone())
                    .unwrap_or_else(|| chat_id.clone()),
                reason: "Tool needs approval in the parent chat",
                effect: "navigation_only",
                actionable: false,
                parent_chat_id: Some(chat_id.clone()),
                child_expiry: Some(pending.expires_at),
                legacy: LegacyNullFields::default(),
            });
        }
    }
    // Discover pending child approvals even when their parent chat has not been opened.
    let mut parents = std::collections::BTreeSet::new();
    for agent in &agents {
        if !agent.status.is_terminal() && !loaded_ids.contains(&agent.parent_chat_id) {
            match app.agent_executions.saved_scope(&agent.agent_id) {
                Some(scope) => {
                    if filter.attributes(Some(&scope)).await {
                        parents.insert(agent.parent_chat_id.clone());
                    }
                }
                None => busy_chat_ids.push(agent.parent_chat_id.clone()),
            }
        }
    }
    for parent in parents {
        for pending in pending_approvals
            .iter()
            .filter(|pending| pending.parent_chat_id == parent)
        {
            push(AttentionRow {
                id: identity(root, &parent, "", "child_approval", &pending.id),
                kind: "child_permission",
                chat_id: agents
                    .iter()
                    .find(|agent| agent.agent_id == pending.child_work_id)
                    .and_then(|agent| agent.child_chat_id.clone())
                    .unwrap_or_else(|| parent.clone()),
                reason: "Tool needs approval in the parent chat",
                effect: "navigation_only",
                actionable: false,
                parent_chat_id: Some(parent.clone()),
                child_expiry: Some(pending.expires_at),
                legacy: LegacyNullFields::default(),
            });
        }
    }
    busy_chat_ids.sort();
    busy_chat_ids.dedup();
    if busy_chat_ids.len() > 100 {
        busy_chat_ids.truncate(100);
        snapshot.truncated = true;
    }
    snapshot.busy_chat_ids = busy_chat_ids;
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call_validation::{ChatMessage, ChatToolCall, ChatToolFunction};
    use crate::chat::types::ChatSession;
    use crate::event_bus::hub::{Connection, Partition, Principal};
    use crate::global_context::GlobalContext;
    use refact_chat_api::{PendingQuestion, PendingQuestionSet, PendingQuestionStatus, SessionState};
    use refact_runtime_api::event_bus::{
        ControlEnvelope, ControlRecord, ControlRequest, Cursor, DataEnvelope, DataType, Interest,
        Topic, WireRecord,
    };
    use refact_work_core::{ExecutionApproval, PendingApproval};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex;

    async fn subscribe(gcx: &Arc<GlobalContext>, cursor: Option<Cursor>) -> Connection {
        let principal = Principal::new("attention-test".into());
        let mut connection = gcx
            .event_bus
            .open(principal.clone(), crate::event_bus::identity(gcx))
            .unwrap();
        let Some(WireRecord::Control(ControlEnvelope {
            record: ControlRecord::Hello(hello),
            ..
        })) = connection.next().await
        else {
            panic!("expected the event bus hello");
        };
        gcx.event_bus
            .commit(
                &principal,
                ControlRequest {
                    connection_id: hello.connection_id,
                    request_id: 1,
                    replace: Some(vec![Interest {
                        topic: Topic::BuddyAttention,
                        scope: crate::event_bus::project_key(gcx, Topic::BuddyAttention).scope,
                        cursor,
                        credits: None,
                    }]),
                    reset: None,
                },
                |key| {
                    crate::event_bus::validate_project_key(key, crate::event_bus::project_id(gcx))?;
                    Ok(Partition::Project)
                },
            )
            .unwrap();
        connection
    }

    async fn next_snapshot(connection: &mut Connection) -> DataEnvelope {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let WireRecord::Data(data) = connection.next().await.expect("connection open") {
                    if data.data_type != DataType::Unavailable {
                        assert_eq!(data.data_type, DataType::Snapshot);
                        return data;
                    }
                }
            }
        })
        .await
        .expect("attention snapshot published")
    }

    #[tokio::test]
    async fn passive_snapshot_and_replay_do_not_expose_private_previews() {
        let root = tempfile::tempdir().unwrap();
        let path = dunce::canonicalize(root.path()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            path.join("cache"),
            path.join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![path.clone()];
        crate::event_bus::buddy::start(&gcx);
        let mut live = subscribe(&gcx, None).await;
        let before = next_snapshot(&mut live).await;
        assert_eq!(before.payload["rows"], json!([]));

        let mut approval_chat = ChatSession::new("approval-chat".into());
        approval_chat.work_project_root = Some(path.clone());
        approval_chat.messages.push(ChatMessage {
            role: "assistant".into(),
            tool_calls: Some(vec![ChatToolCall {
                id: "private-preview-tool-id".into(),
                index: None,
                function: ChatToolFunction {
                    name: "shell".into(),
                    arguments: json!({
                        "command": "private-preview-literal-command",
                        "field": "private-preview-tool-argument",
                    })
                    .to_string(),
                },
                tool_type: "function".into(),
                extra_content: None,
                started_at_ms: None,
                completed_at_ms: None,
            }]),
            ..Default::default()
        });
        approval_chat.set_paused_with_reasons_and_auto_approved(
            vec![refact_chat_api::PauseReason {
                reason_type: "confirmation".into(),
                tool_name: "shell".into(),
                command: "private-preview-display-command".into(),
                rule: "private-preview-pause-rule".into(),
                tool_call_id: "private-preview-tool-id".into(),
                integr_config_path: None,
            }],
            Vec::new(),
            Some(0),
        );
        approval_chat.pending_questions.push(PendingQuestionSet {
            tool_call_id: "private-preview-question-id".into(),
            questions: vec![PendingQuestion {
                id: "question-1".into(),
                question_type: "free_text".into(),
                text: "private-preview-question-text".into(),
                options: None,
            }],
            asked_at_ms: 1,
            status: PendingQuestionStatus::Pending,
            answers: vec![],
            resolution_id: None,
            response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
            response: None,
        });
        let mut failed = ChatSession::new("failed-chat".into());
        failed.work_project_root = Some(path);
        failed.runtime.state = SessionState::Error;
        failed.runtime.error = Some("private-preview-runtime-error".into());
        {
            let mut sessions = gcx.chat_sessions.write().await;
            sessions.insert("approval-chat".into(), Arc::new(Mutex::new(approval_chat)));
            sessions.insert("failed-chat".into(), Arc::new(Mutex::new(failed)));
        }
        let now = crate::agents::approval::now_ms();
        gcx.agent_approvals
            .register(
                PendingApproval {
                    id: "private-preview-child-request".into(),
                    child_work_id: "test-child".into(),
                    parent_chat_id: "approval-chat".into(),
                    run_generation: 1,
                    tool_call_id: "test-call".into(),
                    tool_name: "private-preview-child-tool".into(),
                    args: json!({"field": "private-preview-child-argument"}),
                    requires_human: true,
                    digest: None,
                    created_at: now,
                    expires_at: now + 60_000,
                    execution: Some(ExecutionApproval {
                        command: "private-preview-child-command".into(),
                        argv: vec![],
                        cwd: "/private-preview-child-cwd".into(),
                        environment_keys: vec![],
                        fingerprint: String::new(),
                        privilege: String::new(),
                        reason: String::new(),
                    }),
                },
                now,
            )
            .unwrap();

        let published = next_snapshot(&mut live).await;
        let fresh = next_snapshot(&mut subscribe(&gcx, None).await).await;
        assert_eq!(fresh.payload, published.payload);

        gcx.chat_sessions.write().await.clear();
        gcx.chat_sessions.1.activity.native_inputs_changed();
        let after = next_snapshot(&mut live).await;
        assert_eq!(after.payload["rows"], json!([]));

        let mut resumed = subscribe(
            &gcx,
            Some(Cursor {
                epoch: before.epoch,
                seq: before.seq,
            }),
        )
        .await;
        let replayed = next_snapshot(&mut resumed).await;
        for data in [fresh, replayed] {
            assert_eq!(data.seq, published.seq);
            assert_eq!(data.payload, published.payload);
            assert!(!data.payload.to_string().contains("private-preview-"));
            let rows = data.payload["rows"].as_array().unwrap();
            let row = |kind: &str| rows.iter().find(|row| row["kind"] == kind).unwrap();
            assert_eq!(rows.len(), 4);
            assert_eq!(row("tool_permission")["effect"], "execute_pending_tool");
            assert_eq!(row("tool_permission")["actionable"], true);
            assert_eq!(row("question")["chat_id"], "approval-chat");
            assert_eq!(row("child_permission")["parent_chat_id"], "approval-chat");
            assert_eq!(row("child_permission")["actionable"], false);
            assert_eq!(
                row("runtime_failure")["reason"],
                "Chat encountered an error"
            );
            for row in rows {
                for field in [
                    "source_version",
                    "literal_command",
                    "display_command",
                    "cwd",
                    "tool_call_id",
                    "question",
                    "run_generation",
                    "expires_at",
                ] {
                    assert_eq!(row.get(field), Some(&Value::Null), "{field}");
                }
                assert!(row.get("tool_arguments").is_none());
            }
        }
        assert_eq!(next_snapshot(&mut resumed).await.seq, after.seq);
    }

    #[tokio::test]
    async fn attention_includes_late_session_and_excludes_foreign_project() {
        let root =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let foreign =
            tempfile::tempdir_in(dunce::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            root.path().join("cache"),
            root.path().join("config"),
        )
        .await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.path().to_path_buf()];
        let app = AppState::from_gcx(gcx).await;
        for i in 0..202 {
            let id = format!("chat-{i:03}");
            let mut session = crate::chat::types::ChatSession::new(id.clone());
            session.work_project_root = Some(if i == 200 {
                foreign.path().to_path_buf()
            } else {
                root.path().to_path_buf()
            });
            if i >= 200 {
                session.runtime.state = refact_chat_api::SessionState::Error;
                session.runtime.error = Some("needs attention".into());
            }
            app.chat
                .sessions
                .write()
                .await
                .insert(id, Arc::new(Mutex::new(session)));
        }
        let snapshot = super::super::buddy_decisions::native_snapshot(
            &app,
            refact_runtime_api::event_bus::Topic::BuddyAttention,
        )
        .await;
        let rows = snapshot["rows"].as_array().unwrap();
        assert!(rows.iter().any(|row| row["chat_id"] == "chat-201"));
        assert!(!rows.iter().any(|row| row["chat_id"] == "chat-200"));
    }
}
