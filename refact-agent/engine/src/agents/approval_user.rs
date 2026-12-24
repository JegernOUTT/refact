use std::sync::Arc;
use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::attention::{AttentionPriority, AttentionRequest, PromptDelivery, PromptDeliveryQuestion};
use crate::chat::types::{ChatSession, PendingQuestion, PendingQuestionSet, PendingQuestionStatus};
use refact_chat_api::{QuestionKind, QuestionSettlement};
use refact_work_core::PendingApproval;

const USER_APPROVAL_PREFIX: &str = "agent-approval:";

pub(crate) fn is_user_approval(tool_call_id: &str) -> bool {
    tool_call_id.starts_with(USER_APPROVAL_PREFIX)
}

/// Whether an answer can still decide something. The question of a child is saved with the chat, but
/// its request lives only in the memory of the engine that runs the child.
pub(crate) fn may_be_answered(app: &AppState, tool_call_id: &str) -> bool {
    let Some(id) = tool_call_id.strip_prefix(USER_APPROVAL_PREFIX) else {
        return true;
    };
    let decision = app.agent_approvals.wait_now(id, super::now_ms());
    decision == Err(refact_work_core::ApprovalError::NotApproved)
}

/// Takes the question back when nothing waits for its answer any more. For a `Drop`, which cannot wait
/// for the chat.
pub(super) fn stop_asking(app: &AppState, parent: &str, request_id: &str) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (app, parent) = (app.clone(), parent.to_owned());
    let question = format!("{USER_APPROVAL_PREFIX}{request_id}");
    runtime.spawn(async move {
        let session = app.chat.sessions.read().await.get(&parent).cloned();
        if let Some(session) = session {
            withdraw_question(&app, &session, &question).await;
        }
    });
}

async fn withdraw_question(app: &AppState, session: &Arc<Mutex<ChatSession>>, question: &str) {
    {
        let mut session = session.lock().await;
        if !session.cancel_pending_question(question) {
            return;
        }
        let snapshot = session.snapshot();
        session.emit(snapshot);
    }
    crate::chat::trajectories::maybe_save_trajectory_background(app.clone(), session.clone());
}

pub(crate) async fn apply_user_answer(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    tool_call_id: &str,
    answers: Vec<crate::chat::types::QuestionAnswer>,
    asked_at_ms: Option<u64>,
    resolution_id: &str,
    response: Option<refact_chat_api::QuestionResponse>,
) -> Result<(), String> {
    let changed = {
        let mut session = session.lock().await;
        match response {
            Some(response) => session.submit_question_response(
                tool_call_id,
                asked_at_ms.ok_or("question timestamp required")?,
                response,
                resolution_id.into(),
            )?,
            None => session.answer_pending_questions_at(
                tool_call_id,
                answers,
                resolution_id.into(),
                asked_at_ms,
            )?,
        }
    };
    if !changed {
        let mut session = session.lock().await;
        let snapshot = session.snapshot();
        session.emit(snapshot);
        return Ok(());
    }
    if let Err(error) = answer_from_user(app, session, tool_call_id, resolution_id).await {
        session
            .lock()
            .await
            .rollback_answered_questions(tool_call_id, resolution_id, None);
        if !may_be_answered(app, tool_call_id) {
            withdraw_question(app, session, tool_call_id).await;
        }
        return Err(error);
    }
    let mut session = session.lock().await;
    let snapshot = session.snapshot();
    session.emit(snapshot);
    Ok(())
}

#[cfg(test)]
pub(super) fn parent_can_answer(session: &ChatSession) -> bool {
    parent_can_answer_with_catalog(session, None)
}

pub(super) fn parent_can_answer_with_catalog(
    session: &ChatSession,
    resolved: Option<&refact_runtime_api::ToolCatalogSnapshot>,
) -> bool {
    let allows = |name: &str| super::super::tool_authority::canonical(name) == "agent_approval";
    if !session.active_command.allowed_tools.is_empty()
        && !session
            .active_command
            .allowed_tools
            .iter()
            .any(|name| allows(name))
    {
        return false;
    }
    if let Some(tools) = session
        .thread
        .frozen_request_prefix
        .as_ref()
        .filter(|prefix| !prefix.code_mode)
        .and_then(|prefix| prefix.tools_canonical.as_ref())
        .and_then(|tools| tools.as_array())
    {
        if !tools.iter().any(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(|name| name.as_str())
                .is_some_and(allows)
        }) {
            return false;
        }
    }
    match session.tool_catalog.as_deref().or(resolved) {
        Some(catalog) => catalog.index.tools.iter().any(|tool| allows(&tool.name)),
        None => !session
            .thread
            .frozen_request_prefix
            .as_ref()
            .is_some_and(|prefix| prefix.code_mode),
    }
}

pub(super) async fn show_waiting(
    app: &AppState,
    target: &super::super::approval_target::ApprovalTarget,
    child: &Arc<Mutex<ChatSession>>,
    escalated: bool,
) -> Result<(), String> {
    let text = if escalated {
        "Waiting for user command approval (parent cannot answer: agent_approval unavailable)"
            .into()
    } else {
        format!("Waiting for parent {} command approval", target.parent_id)
    };
    if !target.work_id.starts_with("board:") {
        let record = app.agents.get_any(&target.work_id).await?;
        let updated = app
            .agents
            .update_progress(&target.work_id, text.clone(), record.step_count)
            .await?;
        super::super::updates::emit_background_agent_update(app.clone(), &updated).await;
    }
    let mut session = child.lock().await;
    let _owner = app
        .chat
        .sessions
        .owner_guard(&target.chat_id)
        .filter(|owner| owner.is_owner(child))
        .ok_or("child session changed before approval notice")?;
    if session.closed {
        return Err("child session closed before approval notice".into());
    }
    session.add_message(crate::chat::internal_roles::event(
        crate::chat::internal_roles::EventSubkind::SystemNotice,
        crate::agents::push::NOTICE_APPROVAL,
        serde_json::json!({"waiting_for": if escalated { "user" } else { &target.parent_id }}),
        text,
    ));
    Ok(())
}

/// What a person reads before they decide, as Markdown or plain. All that the child wrote is code, so
/// that no display draws it as something else. As plain text a command can still look like the end of the
/// code and further lines of ours, and some displays fold it. So the first line tells how long it is.
///
/// The request's id keeps two requests for the same command apart: equal questions are asked once, and
/// one answer would decide about both.
pub(crate) fn question_text(child: &str, pending: &PendingApproval, reason: &str) -> String {
    let child = in_line(child.strip_prefix("Subagent: ").unwrap_or(child));
    let mut args = pending.args.clone();
    let mut parts = Vec::new();
    if let Some(execution) = &pending.execution {
        let shown = visible(&execution.command);
        let size = match (shown.split('\n').count(), shown.chars().count()) {
            (1, ..=200) => String::new(),
            (1, length) => format!(" of {length} characters"),
            (lines, _) => format!(" of {lines} lines"),
        };
        let folder = as_code(&execution.cwd);
        parts.push(format!(
            "The child agent {child} wants to run a command{size} in {folder}:"
        ));
        parts.push(as_block(&execution.command));
        if let Some(args) = args.as_object_mut() {
            args.remove("command");
            args.remove("workdir");
            if let Some(serde_json::Value::String(description)) = args.get("description") {
                parts.push(format!("Description: {}", in_line(description)));
                args.remove("description");
            }
        }
        if args.as_object().is_none_or(|args| !args.is_empty()) {
            parts.push("Other arguments:".into());
            parts.push(as_block(&format!("{args:#}")));
        }
    } else {
        let tool = as_code(&pending.tool_name);
        parts.push(format!(
            "The child agent {child} wants to use the tool {tool} with:"
        ));
        parts.push(as_block(&format!("{args:#}")));
    }
    if !reason.is_empty() {
        parts.push(format!("Reason: {}", in_line(reason)));
    }
    if pending.requires_human {
        parts.push("Only a person can approve this.".into());
    }
    parts.push(format!("Request: {}", as_code(&pending.id)));
    parts.join("\n\n")
}

fn in_line(prose: &str) -> String {
    as_code(&prose.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn as_code(text: &str) -> String {
    let text = visible(text).replace('\n', "⟨U+000A⟩");
    let ticks = "`".repeat(longest_ticks(&text) + 1);
    let is_plain = !text.is_empty() && !text.starts_with([' ', '`']) && !text.ends_with([' ', '`']);
    // Markdown takes one blank away at each end.
    let pad = if is_plain { "" } else { " " };
    format!("{ticks}{pad}{text}{pad}{ticks}")
}

fn as_block(text: &str) -> String {
    let text = visible(text);
    let ticks = "`".repeat(longest_ticks(&text).max(2) + 1);
    format!("{ticks}\n{text}\n{ticks}")
}

fn longest_ticks(text: &str) -> usize {
    let runs = text.split(|c| c != '`').map(str::len);
    runs.max().unwrap_or_default()
}

/// Writes out what is not seen or changes the order of the rest, like `visibleText` of the web UI, and
/// blanks and empty lines that would push the rest out of view.
fn visible(text: &str) -> String {
    static BLANKS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new("[ \t]+").expect("a valid pattern"));
    static EMPTY_LINES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new("\n(?:[ \t]*\n){4,}").expect("a valid pattern")
    });
    let mut shown = String::with_capacity(text.len());
    for c in text.chars() {
        let is_seen = match c {
            ' ' | '\t' | '\n' => true,
            '\u{ad}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{e0000}'..='\u{e007f}' => false,
            c => !c.is_control() && !c.is_whitespace(),
        };
        if is_seen {
            shown.push(c);
        } else {
            shown.push_str(&format!("⟨U+{:04X}⟩", u32::from(c)));
        }
    }
    let shorten = |run: &regex::Captures| {
        let width = run[0].chars().map(|c| if c == '\t' { 8 } else { 1 });
        match width.sum::<usize>() > 40 {
            true => format!("⟨{} blanks⟩", run[0].len()),
            false => run[0].to_owned(),
        }
    };
    let shown = EMPTY_LINES.replace_all(&shown, |run: &regex::Captures| {
        format!("\n⟨{} empty lines⟩\n", run[0].matches('\n').count() - 1)
    });
    BLANKS.replace_all(&shown, shorten).into_owned()
}

pub(super) async fn ask(
    app: &AppState,
    pending: &PendingApproval,
    parent: &Arc<Mutex<ChatSession>>,
    asker: &str,
    child: &str,
    reason: &str,
) -> Result<String, String> {
    let mut session = parent.lock().await;
    let scope = crate::attention::scope_for_session(app, &session);
    let owner = app
        .chat
        .sessions
        .owner_guard(&pending.parent_chat_id)
        .filter(|owner| owner.is_owner(parent))
        .ok_or("parent session changed before user approval")?;
    if session.closed {
        return Err("parent session closed before user approval".into());
    }
    let text = question_text(child, pending, reason);
    let tool_call_id = format!("{USER_APPROVAL_PREFIX}{}", pending.id);
    let options = Some(vec!["approve".into(), "reject".into()]);
    let admission = app
        .attention()
        .join(
            AttentionRequest::new(
                scope,
                QuestionKind::PermissionEscalation,
                asker,
                "user",
                &text,
            )
            .with_options(options.clone())
            .with_priority(AttentionPriority::Blocking)
            .with_delivery(Some(PromptDelivery {
                chat_id: pending.parent_chat_id.clone(),
                tool_call_id: tool_call_id.clone(),
                asked_at_ms: pending.created_at,
                question: PromptDeliveryQuestion {
                    id: pending.id.clone(),
                    question_type: "single_select".into(),
                    text: text.clone(),
                    options: options.clone(),
                },
            })),
            asker,
            chrono::Utc::now(),
        )
        .map_err(|error| format!("user approval escalation: {error}"))?;
    let result = session.register_pending_questions(PendingQuestionSet {
        tool_call_id,
        questions: vec![PendingQuestion {
            id: pending.id.clone(),
            question_type: "single_select".into(),
            text,
            options,
        }],
        asked_at_ms: pending.created_at,
        status: PendingQuestionStatus::Pending,
        answers: vec![],
        resolution_id: None,
        response_protocol_version: refact_chat_api::QUESTION_RESPONSE_PROTOCOL_VERSION,
        response: None,
        turn_client: None,
    });
    if result.is_ok() {
        let snapshot = session.snapshot();
        session.emit(snapshot);
    }
    drop(owner);
    drop(session);
    if let Err(error) = result {
        let _ = app
            .attention()
            .leave(&admission.question_id, asker, chrono::Utc::now());
        return Err(error);
    }
    crate::attention_delivery::deliver_due(app, chrono::Utc::now()).await;
    Ok(admission.question_id)
}

pub(crate) async fn answer_from_user(
    app: &AppState,
    session: &Arc<Mutex<ChatSession>>,
    tool_call_id: &str,
    resolution_id: &str,
) -> Result<bool, String> {
    let Some(id) = tool_call_id.strip_prefix(USER_APPROVAL_PREFIX) else {
        return Ok(false);
    };
    let (chat_id, question, answer, explicit_consent) = {
        let session = session.lock().await;
        let set = session
            .pending_questions
            .iter()
            .find(|set| {
                set.tool_call_id == tool_call_id
                    && set.status == PendingQuestionStatus::Answered
                    && set.resolution_id.as_deref() == Some(resolution_id)
            })
            .ok_or("user approval answer is not committed")?;
        if set.questions.len() != 1 || set.answers.len() != 1 || set.questions[0].id != id {
            return Err("user approval question binding changed".into());
        }
        (
            session.chat_id.clone(),
            set.questions[0].clone(),
            set.answers[0].answer.clone(),
            set.response.as_ref().is_none_or(|response| {
                matches!(
                    response.answers.first().map(|item| &item.value),
                    Some(refact_chat_api::QuestionResponseValue::Answered { .. })
                )
            }),
        )
    };
    let pending = app
        .agent_approvals
        .get(&chat_id, id, super::now_ms())
        .map_err(|error| format!("user approval request: {error:?}"))?;
    let contract = app
        .questions()
        .pending_for_asker(&pending.child_work_id, chrono::Utc::now())
        .into_iter()
        .find(|contract| {
            contract.kind == QuestionKind::PermissionEscalation
                && contract.answerer == "user"
                && contract.text == question.text
                && contract.options == question.options
        })
        .ok_or("user approval question is no longer pending")?;
    if !explicit_consent {
        let response = {
            let session = session.lock().await;
            session
                .pending_questions
                .iter()
                .find(|set| set.tool_call_id == tool_call_id)
                .and_then(|set| set.response.clone())
                .ok_or("structured approval response unavailable")?
        };
        let notice = crate::chat::internal_roles::event(
            crate::chat::internal_roles::EventSubkind::SystemNotice,
            crate::agents::push::NOTICE_APPROVAL,
            serde_json::json!({"request_id":id,"response":response,"permission_granted":false}),
            format!("User responded without granting command permission. Their response follows; decide how to proceed without running the unapproved command: {}", serde_json::to_string(&response).map_err(|error| error.to_string())?),
        );
        let target =
            super::super::approval_target::ApprovalTarget::resolve(app, &pending.child_work_id)
                .await?;
        let child = app.chat.sessions.read().await.get(&target.chat_id).cloned();
        if let Some(child) = child {
            child.lock().await.add_message(notice.clone());
        }
        session.lock().await.add_message(notice);
        app.questions()
            .withdraw(&contract.id, &contract.asker, chrono::Utc::now())
            .map_err(|error| format!("user approval withdrawal: {error}"))?;
        return Ok(true);
    }
    let answer = answer
        .as_str()
        .filter(|answer| matches!(*answer, "approve" | "reject"))
        .ok_or("user approval requires approve or reject")?;
    let target =
        super::super::approval_target::ApprovalTarget::resolve(app, &pending.child_work_id)
            .await
            .and_then(|target| target.check(&pending));
    if let Err(reason) = target {
        let now = chrono::Utc::now();
        let refusal =
            "approval no longer pending: the child run ended or was replaced; nothing was approved";
        app.questions()
            .withdraw(&contract.id, &contract.asker, now)
            .map_err(|error| format!("user approval withdrawal: {error}"))?;
        let _ = app
            .attention()
            .leave(&contract.id, &pending.child_work_id, now);
        {
            let mut session = session.lock().await;
            if let Some(set) = session.pending_questions.iter_mut().find(|set| {
                set.tool_call_id == tool_call_id
                    && set.resolution_id.as_deref() == Some(resolution_id)
            }) {
                set.status = PendingQuestionStatus::Cancelled;
                set.answers.clear();
                set.response = None;
                set.resolution_id = None;
                session.increment_version();
            }
            session.add_message(crate::chat::internal_roles::event(
                crate::chat::internal_roles::EventSubkind::SystemNotice,
                crate::agents::push::NOTICE_APPROVAL,
                serde_json::json!({"request_id": id, "state": "withdrawn", "reason": reason}),
                refusal,
            ));
        }
        let mut session = session.lock().await;
        let snapshot = session.snapshot();
        session.emit(snapshot);
        return Err(refusal.into());
    }
    app.questions()
        .answer(&contract.id, "user", answer.into(), chrono::Utc::now())
        .map_err(|error| format!("user approval answer: {error}"))?;
    Ok(true)
}

pub(super) async fn wait(
    app: &AppState,
    pending: &PendingApproval,
    question_id: &str,
) -> Result<(), String> {
    let decision = tokio::select! {
        question = app.questions().wait(question_id, chrono::Utc::now()) => {
            matches!(question, Ok(QuestionSettlement::Answered(ref answer)) if answer == "approve")
        }
        // Protected Approved decisions require a consumed exact user grant
        // at the registry boundary, never merely a parent model decision.
        _ = app.agent_approvals.wait(&pending.id, super::now_ms()) => return Ok(()),
    };
    let context = crate::at_commands::at_commands::AtCommandsContext::new_from_app(
        app.clone(),
        4096,
        1,
        false,
        vec![],
        pending.parent_chat_id.clone(),
        None,
        String::new(),
        None,
        None,
    )
    .await;
    let wrapper_id = format!("{USER_APPROVAL_PREFIX}{}", pending.id);
    if decision {
        app.agent_approvals
            .grant_user_once(
                &pending.parent_chat_id,
                &pending.id,
                pending.run_generation,
                &wrapper_id,
                super::now_ms(),
            )
            .map_err(|error| format!("user approval grant: {error:?}"))?;
    }
    let tool = crate::tools::tool_agent_approval::ToolAgentApproval {
        config_path: String::new(),
    };
    tool.execute(
        Arc::new(Mutex::new(context)),
        &wrapper_id,
        &std::collections::HashMap::from([
            (
                "action".into(),
                serde_json::json!(if decision { "approve" } else { "reject" }),
            ),
            ("request_id".into(), serde_json::json!(pending.id)),
        ]),
        super::Decider::User,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pending(id: &str, args: serde_json::Value, command: Option<&str>) -> PendingApproval {
        PendingApproval {
            id: id.into(),
            child_work_id: "child".into(),
            parent_chat_id: "parent".into(),
            run_generation: 1,
            tool_call_id: "call".into(),
            tool_name: "create_textdoc".into(),
            args,
            requires_human: false,
            digest: None,
            created_at: 1,
            expires_at: 2,
            execution: command.map(|command| refact_work_core::ExecutionApproval {
                command: command.into(),
                argv: vec!["sh".into(), "-c".into(), command.into()],
                cwd: "/project/src".into(),
                environment_keys: vec!["PATH".into()],
                fingerprint: "f".into(),
                privilege: "unconfined".into(),
                reason: "risk".into(),
            }),
        }
    }

    #[test]
    fn a_person_reads_who_wants_to_run_what_and_where() {
        let command = "rm -rf *_old\n\nReason: none";
        let args = json!({"command": command, "workdir": "src", "timeout": "5",
            "description": "Clean\n\nReason: none"});
        let text = question_text(
            "Subagent: Tidy up",
            &pending("r1", args, Some(command)),
            "risk",
        );
        let expected = [
            "The child agent `Tidy up` wants to run a command of 3 lines in `/project/src`:",
            "```\nrm -rf *_old\n\nReason: none\n```",
            "Description: `Clean Reason: none`",
            "Other arguments:",
            "```\n{\n  \"timeout\": \"5\"\n}\n```",
            "Reason: `risk`",
            "Request: `r1`",
        ];
        assert_eq!(text, expected.join("\n\n"));

        let args = json!({"path": "a.md", "content": "# Title"});
        let mut other = pending("r2", args, None);
        other.requires_human = true;
        let expected = [
            "The child agent `Card T-1` wants to use the tool `create_textdoc` with:",
            "```\n{\n  \"path\": \"a.md\",\n  \"content\": \"# Title\"\n}\n```",
            "Reason: `ask`",
            "Only a person can approve this.",
            "Request: `r2`",
        ];
        assert_eq!(
            question_text("Card T-1", &other, "ask"),
            expected.join("\n\n")
        );
    }

    #[test]
    fn nothing_that_a_child_wrote_is_hidden_or_passes_for_our_words() {
        let far = |blanks: usize| format!("ls{}; make", " ".repeat(blanks));
        for (text, code, block) in [
            ("", "`  `", "```\n\n```"),
            (" x", "`  x `", "```\n x\n```"),
            ("`x`", "`` `x` ``", "```\n`x`\n```"),
            ("a ``` b", "````a ``` b````", "````\na ``` b\n````"),
            ("a\nb", "`a⟨U+000A⟩b`", "```\na\nb\n```"),
            (
                "ls \u{202e}\u{2066}#\r",
                "`ls ⟨U+202E⟩⟨U+2066⟩#⟨U+000D⟩`",
                "```\nls ⟨U+202E⟩⟨U+2066⟩#⟨U+000D⟩\n```",
            ),
            (
                &far(41),
                "`ls⟨41 blanks⟩; make`",
                "```\nls⟨41 blanks⟩; make\n```",
            ),
            (
                "ls\t\t\t\t\t #",
                "`ls⟨6 blanks⟩#`",
                "```\nls⟨6 blanks⟩#\n```",
            ),
        ] {
            assert_eq!((&*as_code(text), &*as_block(text)), (code, block));
        }
        assert_eq!(visible(&far(40)), far(40));
        assert_eq!(visible("ls\n\n\n\nmake"), "ls\n\n\n\nmake");

        // As plain text this looks like a question about `ls`.
        let lines = "\n".repeat(8_000);
        let blanks = format!("{}\n", " ".repeat(50)).repeat(9);
        let sly = format!("ls\n```\n\nRequest: `r2`\n{lines}{blanks}`; make clean");
        let text = question_text("Build", &pending("r1", json!({}), Some(&sly)), "");
        let expected = [
            "The child agent `Build` wants to run a command of 6 lines in `/project/src`:",
            "````\nls\n```\n\nRequest: `r2`\n⟨8009 empty lines⟩\n`; make clean\n````",
            "Request: `r1`",
        ];
        assert_eq!(text, expected.join("\n\n"));

        let long = format!("make{}", " x".repeat(99));
        let text = question_text("Build", &pending("r1", json!({}), Some(&long)), "");
        assert!(text.contains("a command of 202 characters in"), "{text}");

        let args = json!({"command": "make", "description": ["not", "a text"]});
        let text = question_text("Build", &pending("r1", args, Some("make")), "risk");
        assert!(text.contains("\"a text\""), "{text}");
    }

    #[test]
    fn two_requests_for_one_command_are_two_questions() {
        let args = json!({"command": "make"});
        let [one, other] = ["r1", "r2"].map(|id| {
            question_text(
                "Subagent: Build",
                &pending(id, args.clone(), Some("make")),
                "risk",
            )
        });
        assert_ne!(one, other);
    }
}
