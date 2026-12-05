//! Execution substrate for the dedicated Code Mode bridge. Not a registered native Tool.
mod error;
mod inventory;
mod runner;

pub(crate) use inventory::AuthorizedSkillTools;
// The activation caller lands with SK-4.
#[allow(unused_imports)]
pub(crate) use inventory::{ActiveSkillRevision, SkillToolGrant};

use refact_python_catalog::PYTHON_TOOL_NAME;
use serde_json::Value;
use super::approvals::{ApprovalAsk, ApprovalOutcome};
use super::dispatcher::{authorize_tool, NestedDispatcher};
use crate::chat::tools::ForcedAsk;
use crate::ext::hooks_runner::ControlVerdict;
use crate::yaml_configs::customization_registry::{
    get_mode_config, map_legacy_mode_to_id, match_tool_confirm_action,
};

pub(crate) use error::SkillToolError;

/// Callable inside `python_tool` only. SK-4 supplies the authority-owned snapshot and
/// records the call/reply on the ordinary nested-call sink. IDs and arguments are the
/// only model-controlled fields; `call_id` is allocated by the bridge.
pub(super) async fn invoke(
    bridge: &NestedDispatcher,
    snapshot: &AuthorizedSkillTools,
    call_id: &str,
    id: &str,
    args: Value,
) -> Result<Value, SkillToolError> {
    let c = &bridge.config;
    if snapshot.active.chat_id != c.chat_id {
        return Err(SkillToolError::Stale);
    }
    let prepared = runner::prepare(snapshot, id, args)?;
    let _gate = tokio::select! {
        biased;
        _ = snapshot.valid_until.cancelled() => return Err(SkillToolError::Stale),
        guard = bridge.enter_call() => guard.ok_or(SkillToolError::Cancelled)?,
    };
    if !bridge.charge_nested_call() {
        return Err(SkillToolError::Denied(
            "nested call budget exhausted".into(),
        ));
    }
    let args = prepared.args().clone();
    let entrypoint = prepared.entrypoint();
    let revision_summary = format!(
        "Isolated Python (no host access)\nSkill SHA-256: {}\nManifest SHA-256: {}\nEntrypoint {} SHA-256: {}",
        hex::encode(snapshot.active.skill_sha256),
        hex::encode(snapshot.manifest_revision()),
        entrypoint,
        hex::encode(snapshot.entrypoint_revision(entrypoint)),
    );
    let approve = async {
        check_context(bridge, snapshot, id).await?;
        match bridge.pre_tool_use(id, args.clone(), call_id).await {
            ControlVerdict::Allow => {}
            ControlVerdict::Deny(reason) => return Err(SkillToolError::Denied(reason)),
            ControlVerdict::Rewrite(_) => {
                return Err(SkillToolError::Denied(
                    "skill tool arguments cannot be rewritten by hooks".into(),
                ))
            }
        }
        let outcome = c
            .app
            .python_tool
            .approvals
            .request(
                &c.app,
                ApprovalAsk {
                    chat_id: c.chat_id.clone(),
                    tool_call_id: c.outer_tool_call_id.clone(),
                    run_id: c.run_id.clone(),
                    call_id: call_id.to_owned(),
                    tool_name: id.to_owned(),
                    args_preview: args.to_string(),
                    command: Some(revision_summary),
                    rule: ForcedAsk::SkillToolExecution.rule().into(),
                    editing_tool: false,
                    engine: None,
                },
            )
            .await;
        let _permit = match outcome {
            ApprovalOutcome::Allowed {
                for_chat: false,
            } => tokio::select! {
                biased;
                _ = c.cancel.cancelled() => return Err(SkillToolError::Cancelled),
                permit = bridge.parallel.acquire() => permit.map_err(|_| SkillToolError::Cancelled)?,
            },
            ApprovalOutcome::Cancelled | ApprovalOutcome::Stopped => {
                return Err(SkillToolError::Cancelled)
            }
            _ => {
                return Err(SkillToolError::Denied(
                    "one-call approval was not granted".into(),
                ))
            }
        };
        check_context(bridge, snapshot, id).await?;
        Ok(_permit)
    };
    let program = || {
        refact_python_kernel::client::running_image_program().map_err(|_| SkillToolError::Worker)
    };
    prepared
        .run(approve, program, &c.cancel, c.max_nested_result_bytes)
        .await
}

async fn check_context(
    bridge: &NestedDispatcher,
    snapshot: &AuthorizedSkillTools,
    id: &str,
) -> Result<(), SkillToolError> {
    let c = &bridge.config;
    let restricted =
        || SkillToolError::Denied("skill tools are unavailable in restricted chats".into());
    let checkout = {
        let context = c.ccx.lock().await;
        if context.chat_id != c.chat_id
            || context.background_agent_id.is_some()
            || context
                .child_tool_ceiling
                .as_ref()
                .is_some_and(|policy| !matches!(policy, crate::subchat::ToolsPolicy::All))
        {
            return Err(restricted());
        }
        context
            .execution_scope
            .as_ref()
            .map(|scope| scope.effective_root().to_path_buf())
    };
    if snapshot.active.chat_id != c.chat_id || snapshot.active.checkout != checkout {
        return Err(SkillToolError::Stale);
    }
    if !c.allowed_tools.is_empty()
        || crate::tools::tools_list::python_engine_hidden(&c.app, &c.chat_id).await
        || crate::tools::tools_list::chat_has_parent_agent(&c.app, &c.chat_id).await
    {
        return Err(restricted());
    }
    authorize_tool(
        &c.ccx,
        c.tool_catalog.as_deref(),
        &c.allowed_tools,
        PYTHON_TOOL_NAME,
    )
    .await
    .map_err(SkillToolError::Denied)?;
    let session = c
        .app
        .chat
        .sessions
        .committed_session(&c.chat_id)
        .ok_or(SkillToolError::Stale)?;
    let (mode, model) = {
        let session = session.lock().await;
        if session.closed || !session.active_command.allowed_tools.is_empty() {
            return Err(restricted());
        }
        let live_checkout = crate::worktrees::scope::ExecutionScope::from_thread(&session.thread)
            .map(|scope| scope.effective_root().to_path_buf());
        if live_checkout != checkout {
            return Err(SkillToolError::Stale);
        }
        (session.thread.mode.clone(), session.thread.model.clone())
    };
    let privacy =
        crate::privacy::filename_filter::committed(&c.app.gcx).map_err(SkillToolError::Denied)?;
    let paths = snapshot.paths();
    privacy
        .audit(
            &c.app.gcx,
            &crate::privacy::records::provider_destination(&model),
            paths.iter().map(|path| path.as_path()),
        )
        .map_err(|_| {
            SkillToolError::Denied(
                "skill files are outside the chat filename privacy policy".into(),
            )
        })?;
    let mode = get_mode_config(
        c.app.gcx.clone(),
        map_legacy_mode_to_id(&mode),
        Some(&model),
    )
    .await
    .ok_or_else(|| SkillToolError::Denied("cannot resolve current mode policy".into()))?;
    if [PYTHON_TOOL_NAME, id].iter().any(|name| {
        match_tool_confirm_action(&mode.tool_confirm.rules, name).as_deref() == Some("deny")
    }) {
        return Err(SkillToolError::Denied("mode policy denies the call".into()));
    }
    Ok(())
}
