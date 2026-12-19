//! Predicates for Buddy companion chats that the chat runtime needs (moved from
//! `buddy::companion`; companion creation and its context stay in Buddy).

use crate::chat::types::ThreadParams;

pub fn is_companion(thread: &ThreadParams) -> bool {
    thread.buddy_meta.as_ref().is_some_and(|meta| {
        meta.buddy_chat_kind == "companion"
            || meta.source_chat_id.is_some()
            || meta.source_created_at.is_some()
    })
}

pub fn command_allowed(command: &refact_chat_api::ChatCommand) -> bool {
    matches!(
        command,
        refact_chat_api::ChatCommand::UserMessage { .. }
            | refact_chat_api::ChatCommand::Abort { .. }
    )
}

pub fn is_buddy_background_run(thread: &ThreadParams) -> bool {
    thread.buddy_meta.as_ref().is_some_and(|meta| {
        meta.is_buddy_chat && meta.buddy_chat_kind == "system" && meta.workflow_id.is_some()
    })
}

fn background_run_command_allowed(command: &refact_chat_api::ChatCommand) -> bool {
    use refact_chat_api::ChatCommand;
    matches!(
        command,
        ChatCommand::Abort { .. }
            | ChatCommand::ToolDecision { .. }
            | ChatCommand::ToolDecisions { .. }
            | ChatCommand::PythonApprovalDecision { .. }
            | ChatCommand::PythonRunControl { .. }
            | ChatCommand::AnswerQuestions { .. }
            | ChatCommand::SubmitQuestionResponse { .. }
            | ChatCommand::IdeToolResult { .. }
            | ChatCommand::CleanBackgroundProcesses { .. }
            | ChatCommand::PatchMessages { .. }
    )
}

/// Buddy background runs keep their unattended approvals, so clients may not start turns or
/// change settings on them.
pub fn command_rejection(
    thread: &ThreadParams,
    command: &refact_chat_api::ChatCommand,
) -> Option<&'static str> {
    if is_companion(thread) && !command_allowed(command) {
        return Some(
            "Companion conversations cannot change execution settings or restore another session",
        );
    }
    if is_buddy_background_run(thread) && !background_run_command_allowed(command) {
        return Some(
            "Buddy workflow runs are read-only; start a Buddy chat to follow up on this report",
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use refact_chat_api::BuddyThreadMeta;

    fn thread_with(meta: BuddyThreadMeta) -> ThreadParams {
        ThreadParams {
            buddy_meta: Some(meta),
            ..Default::default()
        }
    }

    fn meta(kind: &str) -> BuddyThreadMeta {
        BuddyThreadMeta {
            is_buddy_chat: true,
            buddy_chat_kind: kind.into(),
            workflow_id: None,
            source_chat_id: None,
            source_project: None,
            source_created_at: None,
        }
    }

    #[test]
    fn workflow_chat_with_source_project_is_not_a_companion() {
        let workflow = thread_with(BuddyThreadMeta {
            workflow_id: Some("buddy_model_cost_optimizer".into()),
            source_project: Some("/repo".into()),
            ..meta("system")
        });
        assert!(!is_companion(&workflow));
        assert!(!crate::python_tool::catalog_binding::python_only(
            &workflow, None
        ));
    }

    #[test]
    fn companion_bindings_stay_python_only() {
        let full = thread_with(BuddyThreadMeta {
            source_chat_id: Some("source".into()),
            source_project: Some("/repo".into()),
            source_created_at: Some("origin".into()),
            ..meta("companion")
        });
        assert!(is_companion(&full));
        assert!(crate::python_tool::catalog_binding::python_only(
            &full, None
        ));
        for partial in [
            meta("companion"),
            BuddyThreadMeta {
                source_chat_id: Some("source".into()),
                ..meta("system")
            },
            BuddyThreadMeta {
                source_created_at: Some("origin".into()),
                ..meta("system")
            },
        ] {
            assert!(is_companion(&thread_with(partial)));
        }
        assert!(!is_companion(&ThreadParams::default()));
    }

    #[test]
    fn buddy_background_runs_refuse_follow_up_turns_and_settings() {
        use refact_chat_api::ChatCommand;
        let parsed =
            |value: serde_json::Value| serde_json::from_value::<ChatCommand>(value).unwrap();
        let workflow = thread_with(BuddyThreadMeta {
            workflow_id: Some("buddy_daily_digest".into()),
            source_project: Some("/repo".into()),
            ..meta("system")
        });
        let follow_up = ChatCommand::UserMessage {
            content: serde_json::json!("Delete the stale branches now"),
            attachments: vec![],
            context_files: vec![],
            suppress_auto_enrichment: false,
            client_message_id: None,
            app_context_ids: vec![],
        };
        for command in [
            follow_up.clone(),
            parsed(serde_json::json!({"type": "set_params", "patch": {"mode": "agent"}})),
            parsed(serde_json::json!({"type": "regenerate"})),
            parsed(
                serde_json::json!({"type": "recovery_retry_now", "run_id": "run", "expected_revision": 1}),
            ),
        ] {
            let rejection = command_rejection(&workflow, &command);
            assert!(rejection
                .is_some_and(|error| error.starts_with("Buddy workflow runs are read-only")));
        }
        for command in [
            parsed(serde_json::json!({"type": "abort"})),
            parsed(
                serde_json::json!({"type": "tool_decision", "tool_call_id": "call", "accepted": false}),
            ),
        ] {
            assert_eq!(command_rejection(&workflow, &command), None);
        }
        for kind in ["conversation", "investigation", "setup", "system"] {
            assert_eq!(
                command_rejection(&thread_with(meta(kind)), &follow_up),
                None
            );
        }
        let companion = thread_with(BuddyThreadMeta {
            source_chat_id: Some("source".into()),
            ..meta("companion")
        });
        assert_eq!(command_rejection(&companion, &follow_up), None);
        let regenerate = parsed(serde_json::json!({"type": "regenerate"}));
        assert!(command_rejection(&companion, &regenerate)
            .is_some_and(|error| error.starts_with("Companion conversations")));
    }
}
