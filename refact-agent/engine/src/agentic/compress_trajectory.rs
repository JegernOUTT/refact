use crate::call_validation::ChatMessage;
use crate::global_context::GlobalContext;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct CompressedTrajectory {
    pub text: String,
}

pub async fn compress_trajectory(
    gcx: Arc<GlobalContext>,
    messages: &Vec<ChatMessage>,
    parent_chat_id: Option<&str>,
) -> Result<CompressedTrajectory, String> {
    use refact_core::active_context::{active_context, legacy_rebuild_input, requires_explicit_rebuild};
    let mode_scope = parent_chat_id.and_then(|id| {
        crate::yaml_configs::mode_scope::mode_scope_of_chats(&gcx, [id], None)
    });
    let input = if requires_explicit_rebuild(messages) {
        legacy_rebuild_input(messages)
    } else {
        active_context(messages).map(|view| view.messages)
    }
    .map_err(|e| e.to_string())?;
    let outcome = crate::agentic::mode_transition::reconstruct_context(
        gcx,
        crate::agentic::mode_transition::ReconstructionRequest {
            messages: &input,
            mode_scope,
            target_mode: "agent",
            target_mode_description: "Continue the current conversation",
            parent_chat_id,
            model_override: None,
            chat_model: None,
            abort_flag: None,
            abort_token: None,
            hints: None,
            target_budget_symbols: None,
            preserve_goal_messages: true,
            live_agents_scope: None,
        },
    )
    .await?;
    let text = outcome
        .messages
        .iter()
        .map(|m| {
            let projected = refact_core::edit_results::project_edit_result(m);
            format!(
                "[{}]\n{}",
                projected.role,
                projected.content.content_text_only()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(CompressedTrajectory { text })
}
