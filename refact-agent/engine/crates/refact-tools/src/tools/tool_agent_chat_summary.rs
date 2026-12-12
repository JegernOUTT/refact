use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::Mutex as AMutex;

use crate::at_commands::at_commands::{AtCommandsContext, MAX_SUBCHAT_DEPTH};
use crate::call_validation::{ChatContent, ChatMessage, ChatToolCall, ContextEnum};
use crate::subchat::{run_subchat, SubchatConfig, ToolsPolicy, TraceParent};
use crate::tasks::storage;
use crate::tools::task_tool_helpers::require_bound_planner_task;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use refact_runtime_api::ChatSessionFacade;

const TOOL_ARG_LIMIT: usize = 300;
const TRANSCRIPT_CHAR_BUDGET: usize = 35_000;
const MESSAGE_CONTENT_LIMIT: usize = 4_000;
const SUMMARY_N_CTX: usize = 12_000;
const SUMMARY_MAX_NEW_TOKENS: usize = 2_000;
const SUMMARY_TIMEOUT_SECS: u64 = 30;

pub struct ToolAgentChatSummary;

impl ToolAgentChatSummary {
    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentChatSummary {
    decisions: Vec<String>,
    files_touched: Vec<String>,
    blockers: Vec<String>,
    next_steps: Vec<String>,
    current_state: String,
    confidence_score: u8,
}

fn required_string(args: &HashMap<String, Value>, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("Missing '{}'", key))
}

fn optional_string(args: &HashMap<String, Value>, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    if limit == 0 {
        return String::new();
    }
    let take = limit.saturating_sub(1);
    format!("{}…", text.chars().take(take).collect::<String>())
}

fn truncate_with_marker(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    format!("{} [truncated]", truncate_chars(text, limit))
}

fn render_tool_call(tool_call: &ChatToolCall) -> String {
    let args = tool_call.function.arguments.trim();
    if args.is_empty() {
        return format!("{}()", tool_call.function.name);
    }
    format!(
        "{}({})",
        tool_call.function.name,
        truncate_chars(args, TOOL_ARG_LIMIT)
    )
}

fn render_message_block(index: usize, message: &ChatMessage) -> String {
    let mut lines = vec![format!("Message {} [{}]", index + 1, message.role)];

    if message.role == "tool" && !message.tool_call_id.is_empty() {
        lines.push(format!("Tool result for: {}", message.tool_call_id));
    }

    let content = message.content.to_text_with_image_placeholders();
    let content = content.trim();
    if !content.is_empty() {
        lines.push(truncate_with_marker(content, MESSAGE_CONTENT_LIMIT));
    }

    if let Some(tool_calls) = &message.tool_calls {
        for tool_call in tool_calls {
            lines.push(format!("Tool call: {}", render_tool_call(tool_call)));
        }
    }

    lines.join("\n")
}

fn linearize_transcript(messages: &[ChatMessage]) -> String {
    let blocks = messages
        .iter()
        .filter(|message| !refact_chat_api::diagnostics::is_never_model_visible(message))
        .enumerate()
        .map(|(index, message)| render_message_block(index, message))
        .collect::<Vec<_>>();

    let mut selected = Vec::new();
    let mut used = 0usize;
    let mut omitted = 0usize;

    for block in blocks.iter().rev() {
        let block_len = block.len().saturating_add(2);
        if used.saturating_add(block_len) > TRANSCRIPT_CHAR_BUDGET && !selected.is_empty() {
            omitted += 1;
            continue;
        }
        used = used.saturating_add(block_len);
        selected.push(block.clone());
    }

    selected.reverse();
    let mut transcript = String::new();
    if omitted > 0 {
        transcript.push_str(&format!(
            "[{} older transcript messages omitted to fit summary budget]\n\n",
            omitted
        ));
    }
    transcript.push_str(&selected.join("\n\n"));
    transcript
}

fn build_summary_prompt(focus: Option<&str>, transcript: &str) -> String {
    let focus = focus.unwrap_or("general audit");
    format!(
        "Summarize the following agent transcript for the planner.\nFocus: {}\nReturn structured JSON with: decisions, files_touched, blockers, next_steps, current_state, confidence_score (0-100).\nReturn JSON only.\nTranscript:\n{}",
        focus, transcript
    )
}

fn extract_json_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if serde_json::from_str::<Value>(trimmed).is_ok() {
        return Some(trimmed.to_string());
    }
    for fence in ["```json", "```"] {
        if let Some(start) = trimmed.find(fence) {
            let after = &trimmed[start + fence.len()..];
            let after = after.strip_prefix('\n').unwrap_or(after).trim_start();
            if let Some(end) = after.find("```") {
                return Some(after[..end].trim().to_string());
            }
        }
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| trimmed[start..=end].to_string())
}

fn value_to_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        Value::Object(map) => {
            let path = map
                .get("path")
                .or_else(|| map.get("file"))
                .or_else(|| map.get("filename"))
                .and_then(|value| value.as_str());
            let note = map
                .get("note")
                .or_else(|| map.get("summary"))
                .or_else(|| map.get("status"))
                .or_else(|| map.get("description"))
                .and_then(|value| value.as_str());
            match (path, note) {
                (Some(path), Some(note)) => Some(format!("{} ({})", path, note)),
                (Some(path), None) => Some(path.to_string()),
                _ => serde_json::to_string(value).ok(),
            }
        }
        _ => None,
    }
}

fn value_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(value_to_text).collect(),
        Some(value) => value_to_text(value).into_iter().collect(),
        None => Vec::new(),
    }
}

fn value_string(value: Option<&Value>) -> String {
    value.and_then(value_to_text).unwrap_or_default()
}

fn value_confidence(value: Option<&Value>) -> u8 {
    let raw = match value {
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|v| v as u64)),
        Some(Value::String(text)) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
    .unwrap_or(0);
    raw.min(100) as u8
}

fn parse_summary_response(raw: &str) -> Option<AgentChatSummary> {
    let json_text = extract_json_text(raw)?;
    let value = serde_json::from_str::<Value>(&json_text).ok()?;
    let map = value.as_object()?;
    Some(AgentChatSummary {
        decisions: value_list(map.get("decisions")),
        files_touched: value_list(map.get("files_touched")),
        blockers: value_list(
            map.get("blockers")
                .or_else(|| map.get("blockers_encountered")),
        ),
        next_steps: value_list(map.get("next_steps")),
        current_state: value_string(map.get("current_state")),
        confidence_score: value_confidence(map.get("confidence_score")),
    })
}

fn render_items(items: &[String]) -> String {
    if items.is_empty() {
        return "- None\n".to_string();
    }
    items
        .iter()
        .map(|item| format!("- {}\n", item.trim()))
        .collect()
}

fn render_structured_summary(card_id: &str, summary: &AgentChatSummary) -> String {
    let current_state = if summary.current_state.trim().is_empty() {
        "unknown"
    } else {
        summary.current_state.trim()
    };
    format!(
        "# Agent Chat Summary: {}\n\n**Confidence:** {}/100\n**Current state:** {}\n\n## Decisions\n{}\n## Files touched\n{}\n## Blockers encountered\n{}\n## Next steps\n{}",
        card_id,
        summary.confidence_score,
        current_state.replace('\n', " "),
        render_items(&summary.decisions),
        render_items(&summary.files_touched),
        render_items(&summary.blockers),
        render_items(&summary.next_steps),
    )
}

fn render_summary_response(card_id: &str, raw: &str) -> String {
    match parse_summary_response(raw) {
        Some(summary) => render_structured_summary(card_id, &summary),
        None => {
            let raw = raw.trim();
            if raw.is_empty() {
                render_unavailable(card_id, "empty subchat response")
            } else {
                format!("# Agent Chat Summary: {}\n\n{}", card_id, raw)
            }
        }
    }
}

fn render_unavailable(card_id: &str, error: &str) -> String {
    format!(
        "# Agent Chat Summary: {}\n\nSummary unavailable: {}",
        card_id, error
    )
}

fn render_no_messages(card_id: &str) -> String {
    format!(
        "# Agent Chat Summary: {}\n\nNo messages found for this agent session.",
        card_id
    )
}

fn tool_message(tool_call_id: &String, content: String, failed: bool) -> (bool, Vec<ContextEnum>) {
    (
        false,
        vec![ContextEnum::ChatMessage(ChatMessage {
            role: "tool".to_string(),
            content: ChatContent::SimpleText(content),
            tool_calls: None,
            tool_call_id: tool_call_id.clone(),
            tool_failed: Some(failed),
            ..Default::default()
        })],
    )
}

fn summary_result_message(
    tool_call_id: &String,
    card_id: &str,
    result: Result<String, String>,
) -> (bool, Vec<ContextEnum>) {
    match result {
        Ok(raw) => tool_message(
            tool_call_id,
            render_summary_response(card_id, &raw),
            raw.trim().is_empty(),
        ),
        Err(error) => tool_message(tool_call_id, render_unavailable(card_id, &error), true),
    }
}

async fn with_summary_timeout<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(Duration::from_secs(SUMMARY_TIMEOUT_SECS), future)
        .await
        .map_err(|_| format!("timed out after {}s", SUMMARY_TIMEOUT_SECS))?
}

async fn load_agent_messages(
    gcx: Arc<crate::global_context::GlobalContext>,
    chat_facade: Arc<dyn ChatSessionFacade>,
    task_id: &str,
    card: &crate::tasks::types::BoardCard,
) -> Result<Vec<ChatMessage>, String> {
    let Some(chat_id) = card.agent_chat_id.as_deref() else {
        return Ok(Vec::new());
    };
    let agent_id = card
        .assignee
        .as_deref()
        .ok_or("Worker assignment missing")?;
    let (thread, messages) = if let Some((snapshot, _)) =
        chat_facade.existing_session_snapshot(chat_id).await?
    {
        (snapshot.thread, snapshot.messages)
    } else {
        storage::validate_task_id(agent_id)?;
        crate::chat::trajectories::validate_trajectory_id(chat_id)
            .map_err(|error| error.message)?;
        let task_dir = storage::find_task_dir(gcx, task_id).await?;
        let mut dir = task_dir.clone();
        for name in ["trajectories", "agents", agent_id] {
            dir.push(name);
            match tokio::fs::symlink_metadata(&dir).await {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                _ => return Err("Assigned worker trajectory directory is not canonical".into()),
            }
        }
        let file = dir.join(format!("{chat_id}.json"));
        if let Err(error) = tokio::fs::symlink_metadata(&file).await {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Ok(Vec::new());
            }
            return Err("Assigned worker trajectory is unavailable".into());
        }
        storage::require_regular_task_file(&file).await?;
        let body = crate::coordination::board_bootstrap::read_bounded(
            &file,
            &dir,
            crate::file_activity::settings().max_work_history_bytes,
        )
        .await
        .map_err(|_| "Assigned worker trajectory unavailable or outside its accepted directory")?;
        let mut value: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        let messages = crate::chat::trajectories::parse_stored_messages(value["messages"].take())
            .map_err(|e| e.to_string())?;
        (
            serde_json::from_value(value).map_err(|e| e.to_string())?,
            messages,
        )
    };
    if !super::task_tool_helpers::matches_assigned_worker(
        &thread, task_id, &card.id, agent_id, chat_id,
    ) {
        return Err("The observed chat does not match this task's worker assignment".into());
    }
    Ok(messages)
}

async fn run_summary_subchat(
    ccx: Arc<AMutex<AtCommandsContext>>,
    prompt: String,
    tool_call_id: String,
) -> Result<String, String> {
    let (
        gcx,
        current_model,
        parent_chat_id,
        root_chat_id,
        parent_subchat_tx,
        abort_flag,
        abort_token,
        parent_depth,
        task_meta,
        worktree,
    ) = {
        let ccx_lock = ccx.lock().await;
        (
            ccx_lock.app.gcx.clone(),
            ccx_lock.current_model.clone(),
            ccx_lock.chat_id.clone(),
            ccx_lock.root_chat_id.clone(),
            ccx_lock.subchat_tx.clone(),
            ccx_lock.abort_flag.clone(),
            ccx_lock.execution_cancellation.clone(),
            ccx_lock.subchat_depth,
            ccx_lock.task_meta.clone(),
            ccx_lock.execution_scope_worktree(),
        )
    };

    if parent_depth + 1 >= MAX_SUBCHAT_DEPTH {
        return Err(format!(
            "subchat depth limit ({}) exceeded",
            MAX_SUBCHAT_DEPTH
        ));
    }

    let bound_scope = crate::yaml_configs::mode_scope::mode_scope_of_chats(
        &gcx,
        [parent_chat_id.as_str(), root_chat_id.as_str()],
        worktree.as_ref(),
    );
    let trace_parent = TraceParent::rooted(&parent_chat_id, &root_chat_id);

    let config = SubchatConfig {
        parent_inherited_launch: None,
        runner_lease_token: None,
        native_job_fence: None,
        unlimited_configured_steps: false,
        history_source_model: None,
        tool_name: "agent_chat_summary".to_string(),
        stateful: false,
        autonomous_no_confirm: false,
        auto_approve_editing_tools: false,
        auto_approve_dangerous_commands: false,
        chat_id: None,
        title: Some("Agent Chat Summary".to_string()),
        parent_id: Some(parent_chat_id),
        link_type: Some("agent_chat_summary".to_string()),
        root_chat_id: Some(root_chat_id),
        tools: ToolsPolicy::None,
        max_steps: 1,
        prepend_system_prompt: false,
        wrap_up: None,
        task_meta,
        worktree,
        model: current_model,
        mode: "NO_TOOLS".to_string(),
        n_ctx: SUMMARY_N_CTX,
        implicit_context_window: false,
        max_new_tokens: SUMMARY_MAX_NEW_TOKENS,
        temperature: Some(0.0),
        reasoning_effort: None,
        cache_control: crate::llm::params::CacheControl::Ephemeral,
        parent_tool_call_id: Some(tool_call_id),
        parent_subchat_tx: Some(parent_subchat_tx),
        abort_flag: Some(abort_flag),
        abort_token: Some(abort_token),
        soft_abort: false,
        activity_stamp: None,
        background_agent_id: None,
        subchat_depth: parent_depth + 1,
        final_step_force_answer: false,
        buddy_meta: None,
        step_progress: None,
        trace_parent,
        bound_scope,
    };

    let messages = vec![ChatMessage::new("user".to_string(), prompt)];
    let result = with_summary_timeout(run_subchat(gcx, messages, config)).await?;

    result
        .messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
        .map(|message| message.content.content_text_only())
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| "subchat returned no assistant summary".to_string())
}

#[async_trait]
impl Tool for ToolAgentChatSummary {
    fn tool_description(&self) -> ToolDesc {
        ToolDesc {
            name: "agent_chat_summary".to_string(),
            display_name: "Agent Chat Summary".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: String::new(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Planner-only LLM summary of one task agent transcript with decisions, files touched, blockers, next steps, current state, and confidence.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "card_id": {"type": "string", "description": "Card ID whose agent transcript to summarize"},
                    "focus": {"type": "string", "description": "Optional focus for the audit summary"},
                    "task_id": {"type": "string", "description": "Task ID (optional if chat is bound to a task)"}
                },
                "required": ["card_id"]
            }),
            output_schema: None,
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let is_planner = {
            let ccx_lock = ccx.lock().await;
            ccx_lock
                .task_meta
                .as_ref()
                .map(|meta| meta.role == "planner")
                .unwrap_or(false)
        };
        if !is_planner {
            return Err(
                "agent_chat_summary can only be called by the task planner. Switch to the planner chat to audit agent transcripts."
                    .to_string(),
            );
        }

        let card_id = required_string(args, "card_id")?;
        let focus = optional_string(args, "focus");
        let task_id = require_bound_planner_task(&ccx, args).await?;
        let (gcx, chat_facade, planner) = {
            let ccx_lock = ccx.lock().await;
            (
                ccx_lock.app.gcx.clone(),
                ccx_lock.app.chat.facade.clone(),
                ccx_lock.chat_id.clone(),
            )
        };
        let binding = storage::bound_planner_binding(gcx.clone(), &task_id, &planner).await?;
        let observed = binding
            .scope(async {
                let board = storage::load_board(gcx.clone(), &task_id).await?;
                let card = board
                    .get_card(&card_id)
                    .ok_or_else(|| format!("Card {} not found", card_id))?;
                load_agent_messages(gcx, chat_facade, &task_id, card).await
            })
            .await;
        let messages = match observed {
            Ok(messages) => messages,
            Err(error) => {
                return Ok(tool_message(
                    tool_call_id,
                    render_unavailable(&card_id, &error),
                    true,
                ))
            }
        };
        if messages.is_empty() {
            return Ok(tool_message(
                tool_call_id,
                render_no_messages(&card_id),
                false,
            ));
        }

        let transcript = linearize_transcript(&messages);
        let prompt = build_summary_prompt(focus.as_deref(), &transcript);
        let result = run_summary_subchat(ccx, prompt, tool_call_id.clone()).await;
        Ok(summary_result_message(tool_call_id, &card_id, result))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_transcript_excludes_bare_errors_and_ui_only_messages() {
        let mut hidden = ChatMessage::new("assistant".into(), "UI_SECRET".into());
        hidden.extra.insert("_ui_only".into(), json!(true));
        let messages = vec![
            ChatMessage::new("user".into(), "question".into()),
            ChatMessage::new("error".into(), "ERROR_SECRET".into()),
            hidden,
            ChatMessage::new("tool".into(), "ordinary tool failure".into()),
        ];
        let prompt = build_summary_prompt(None, &linearize_transcript(&messages));
        assert!(!prompt.contains("ERROR_SECRET"));
        assert!(!prompt.contains("UI_SECRET"));
        assert!(prompt.contains("question"));
        assert!(prompt.contains("ordinary tool failure"));
    }

    use crate::app_state::AppState;
    use crate::chat::types::TaskMeta as ThreadTaskMeta;
    use crate::tasks::types::{BoardCard, TaskBoard, TaskMeta, TaskStatus};
    use crate::tools::tools_description::Tool;
    use refact_chat_api::ChatCommand;
    use refact_runtime_api::{
        ChatSessionSnapshot, ChatSessionUpdate, CreateSessionRequest, RuntimeTrajectorySnapshot,
        SessionState,
    };
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct MockChatSessionFacade {
        snapshots: StdMutex<HashMap<String, Result<ChatSessionSnapshot, String>>>,
        states: StdMutex<HashMap<String, Result<Option<SessionState>, String>>>,
    }

    #[async_trait]
    impl ChatSessionFacade for MockChatSessionFacade {
        async fn session_snapshot(&self, chat_id: &str) -> Result<ChatSessionSnapshot, String> {
            self.snapshots
                .lock()
                .unwrap()
                .get(chat_id)
                .cloned()
                .unwrap_or_else(|| Err("missing session".to_string()))
        }

        async fn update_session(
            &self,
            _chat_id: &str,
            _update: ChatSessionUpdate,
        ) -> Result<(), String> {
            Ok(())
        }

        async fn create_session(&self, _request: CreateSessionRequest) -> Result<(), String> {
            Ok(())
        }

        async fn push_command(&self, _chat_id: &str, _command: ChatCommand) -> Result<(), String> {
            Ok(())
        }

        async fn session_state(&self, chat_id: &str) -> Result<Option<SessionState>, String> {
            self.states
                .lock()
                .unwrap()
                .get(chat_id)
                .cloned()
                .unwrap_or(Ok(None))
        }

        async fn maybe_save_session(&self, _chat_id: &str) -> Result<(), String> {
            Ok(())
        }

        async fn save_trajectory_snapshot(
            &self,
            _snapshot: RuntimeTrajectorySnapshot,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn test_card(agent_chat_id: Option<String>) -> BoardCard {
        BoardCard {
            id: "T-29".to_string(),
            title: "check_agents redesign".to_string(),
            column: "doing".to_string(),
            priority: "P1".to_string(),
            depends_on: vec![],
            instructions: String::new(),
            assignee: Some("agent-1".to_string()),
            agent_chat_id,
            status_updates: vec![],
            comments: vec![],
            final_report: None,
            final_report_structured: None,
            verifier_report: None,
            created_at: "2026-05-22T00:00:00Z".to_string(),
            started_at: None,
            last_heartbeat_at: None,
            paused_at: None,
            paused_by: None,
            completed_at: None,
            agent_branch: None,
            agent_worktree: None,
            agent_worktree_name: None,
            base_branch: None,
            base_commit: None,
            ab_variants: None,
            team_members: vec![],
            target_files: vec![],
            scope_guard_mode: Default::default(),
            attention: None,
            deliverable: None,
            verification: Vec::new(),
        }
    }

    fn task_meta() -> TaskMeta {
        TaskMeta {
            schema_version: 1,
            id: "task-1".to_string(),
            name: "Task".to_string(),
            status: TaskStatus::Active,
            created_at: "2026-05-22T00:00:00Z".to_string(),
            updated_at: "2026-05-22T00:00:00Z".to_string(),
            cards_total: 1,
            cards_done: 0,
            cards_failed: 0,
            agents_active: 1,
            base_branch: None,
            base_commit: None,
            default_agent_model: None,
            is_name_generated: false,
            last_agents_summary_at: None,
            planner_session_state: None,
            created_by: None,
        }
    }

    async fn write_task(
        root: &std::path::Path,
        card: BoardCard,
    ) -> Arc<crate::global_context::GlobalContext> {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let task_dir = root.join(".refact").join("tasks").join("task-1");
        tokio::fs::create_dir_all(&task_dir).await.unwrap();
        let mut board = TaskBoard::default();
        board.cards.push(card);
        tokio::fs::write(
            task_dir.join("meta.yaml"),
            serde_yaml::to_string(&task_meta()).unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::write(
            task_dir.join("board.yaml"),
            serde_yaml::to_string(&board).unwrap(),
        )
        .await
        .unwrap();
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.to_path_buf()];
        gcx
    }

    async fn planner_ccx(
        gcx: Arc<crate::global_context::GlobalContext>,
        role: &str,
        facade: Arc<dyn ChatSessionFacade>,
    ) -> Arc<AMutex<AtCommandsContext>> {
        let mut app = AppState::from_gcx(gcx).await;
        app.chat.facade = facade;
        Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app,
                200_000,
                20,
                false,
                vec![],
                "planner-chat".to_string(),
                None,
                "model".to_string(),
                Some(ThreadTaskMeta {
                    task_id: "task-1".to_string(),
                    role: role.to_string(),
                    agent_id: None,
                    card_id: None,
                    planner_chat_id: None,
                }),
                None,
            )
            .await,
        ))
    }

    #[tokio::test]
    async fn saved_worker_summary_uses_only_assigned_trajectory() {
        let temp = tempfile::tempdir().unwrap();
        let chat = "worker-collision";
        let card = test_card(Some(chat.into()));
        let gcx = write_task(temp.path(), card.clone()).await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let assigned = temp
            .path()
            .join(".refact/tasks/task-1/trajectories/agents/agent-1");
        let other = temp.path().join(".refact/trajectories");
        let write = |dir: &std::path::Path, marker: &str| {
            std::fs::create_dir_all(dir).unwrap();
            let mut thread = refact_chat_api::ThreadParams::default();
            thread.id = chat.into();
            thread.task_meta = Some(ThreadTaskMeta {
                role: "agents".into(),
                task_id: "task-1".into(),
                agent_id: Some("agent-1".into()),
                card_id: Some(card.id.clone()),
                planner_chat_id: Some("planner".into()),
            });
            let mut json = serde_json::to_value(thread).unwrap();
            json["messages"] = json!([ChatMessage::new("user".into(), marker.into())]);
            std::fs::write(
                dir.join(format!("{chat}.json")),
                serde_json::to_vec(&json).unwrap(),
            )
            .unwrap();
        };
        write(&other, "unrelated saved message");
        let read = || load_agent_messages(gcx.clone(), app.chat.facade.clone(), "task-1", &card);
        assert!(read().await.unwrap().is_empty());
        write(&assigned, "assigned worker message");
        let messages = read().await.unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content.content_text_only(),
            "assigned worker message"
        );
        assert!(!app.chat.sessions.read().await.contains_key(chat));
    }

    #[tokio::test]
    async fn live_worker_status_ignores_unbound_same_id_including_interruption() {
        let temp = tempfile::tempdir().unwrap();
        let chat = "worker-status";
        let card = test_card(Some(chat.into()));
        let gcx = write_task(temp.path(), card.clone()).await;
        let app = AppState::from_gcx(gcx.clone()).await;
        let mut occupant = crate::chat::types::ChatSession::new(chat.into());
        occupant.runtime.interruption = Some(refact_chat_api::BoardInterruption {
            condition: "fixture interruption".into(),
            expected: None,
            actual: None,
            owner_chat_id: Some("planner".into()),
            at: String::new(),
        });
        let occupant = Arc::new(AMutex::new(occupant));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat.into(), occupant.clone());
        let inspect = || {
            crate::tools::tool_task_check_agents::get_agent_statuses(
                gcx.clone(),
                app.chat.facade.clone(),
                "task-1",
            )
        };
        let status = inspect().await.unwrap().remove(0);
        assert!(status.session_state.is_none());
        assert!(status.last_status_update.is_none());
        occupant.lock().await.thread.task_meta = Some(ThreadTaskMeta {
            role: "agents".into(),
            task_id: "task-1".into(),
            agent_id: card.assignee.clone(),
            card_id: Some(card.id.clone()),
            planner_chat_id: Some("planner".into()),
        });
        let status = inspect().await.unwrap().remove(0);
        assert_eq!(status.session_state, Some(SessionState::Interrupted));
        assert!(status
            .last_status_update
            .unwrap()
            .contains("fixture interruption"));
        assert!(Arc::ptr_eq(
            &app.chat.sessions.read().await[chat],
            &occupant
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn summary_timeout_is_failed_and_retains_unavailable_output() {
        let future = with_summary_timeout(std::future::pending::<Result<String, String>>());
        tokio::pin!(future);
        assert!(futures::poll!(&mut future).is_pending());
        tokio::time::advance(Duration::from_secs(SUMMARY_TIMEOUT_SECS)).await;
        let (_, messages) = summary_result_message(&"summary-call".into(), "T-29", future.await);
        let ContextEnum::ChatMessage(message) = &messages[0] else {
            panic!("missing tool result")
        };
        assert_eq!(message.tool_call_id, "summary-call");
        assert_eq!(message.tool_failed, Some(true));
        assert_eq!(
            message.content.content_text_only(),
            "# Agent Chat Summary: T-29\n\nSummary unavailable: timed out after 30s"
        );
        let (_, no_messages) = tool_message(&"empty".into(), render_no_messages("T-29"), false);
        let ContextEnum::ChatMessage(message) = &no_messages[0] else {
            panic!("missing tool result")
        };
        assert_eq!(message.tool_failed, Some(false));
    }

    #[tokio::test]
    async fn tool_agent_chat_summary_rejects_non_planner_role() {
        let temp = tempfile::tempdir().unwrap();
        let gcx = write_task(temp.path(), test_card(Some("agent-chat-1".to_string()))).await;
        let ccx = planner_ccx(gcx, "agents", Arc::new(MockChatSessionFacade::default())).await;
        let mut tool = ToolAgentChatSummary::new();
        let args = HashMap::from([("card_id".to_string(), json!("T-29"))]);

        let err = tool
            .tool_execute(ccx, &"call".to_string(), &args)
            .await
            .unwrap_err();

        assert!(err.contains("can only be called by the task planner"));
    }
}
