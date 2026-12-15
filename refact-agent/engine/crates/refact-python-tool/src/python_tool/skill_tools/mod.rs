//! Execution substrate for the dedicated Code Mode bridge. Not a registered native Tool.
mod bridge;
mod discovery;
mod runner;
#[cfg(all(test, unix))]
mod tests;
mod workspace_search;

// The grants and per-run binding are core's; dispatch, discovery and the runner are here.
pub(crate) use refact_lsp::python_tool::skill_tools::{
    identity, inventory, is_skill_helper, is_skill_only_name, Authority, Live, RunSkillTools,
};
use inventory::AuthorizedSkillTools;

use refact_chat_api::{ActiveSkill, PythonCallApproval, ThreadParams};
use refact_python_catalog::PYTHON_TOOL_NAME;
use serde_json::Value;
use super::approvals::{ApprovalAsk, ApprovalOutcome};
use super::dispatcher::NestedDispatcher;
use crate::chat::tools::ForcedAsk;
use crate::ext::hooks_runner::ControlVerdict;
use crate::yaml_configs::customization_registry::{
    get_mode_config, map_legacy_mode_to_id, match_tool_confirm_action,
};

pub(crate) use refact_lsp::python_tool::skill_tools::SkillToolError;

/// Callable inside `python_tool` only. IDs and arguments are the
/// only model-controlled fields; `call_id` is allocated by the bridge.
pub(super) async fn invoke(
    bridge: &NestedDispatcher,
    snapshot: &AuthorizedSkillTools,
    pin: &ActiveSkill,
    call_id: &str,
    id: &str,
    args: Value,
    approval: &mut PythonCallApproval,
    max_data_bytes: usize,
) -> Result<Value, SkillToolError> {
    let c = &bridge.config;
    if snapshot.active.chat_id != c.chat_id {
        return Err(SkillToolError::Stale);
    }
    let prepared = runner::prepare(snapshot, id, args)?;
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
        bridge.check_skill_call(snapshot, pin, id).await?;
        match bridge.pre_tool_use(id, args.clone(), call_id).await {
            ControlVerdict::Allow => {}
            ControlVerdict::Deny(reason) => return Err(SkillToolError::Denied(reason)),
            ControlVerdict::Rewrite(_) => {
                return Err(SkillToolError::Denied(
                    "skill tool arguments cannot be rewritten by hooks".into(),
                ))
            }
        }
        *approval = PythonCallApproval::Cancelled;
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
            } => {
                *approval = PythonCallApproval::Allowed;
                tokio::select! {
                    biased;
                    _ = c.cancel.cancelled() => return Err(SkillToolError::Cancelled),
                    permit = bridge.parallel.acquire() => permit.map_err(|_| SkillToolError::Cancelled)?,
                }
            }
            ApprovalOutcome::Cancelled | ApprovalOutcome::Stopped => {
                return Err(SkillToolError::Cancelled)
            }
            _ => {
                *approval = PythonCallApproval::Denied;
                return Err(SkillToolError::Denied(
                    "one-call approval was not granted".into(),
                ));
            }
        };
        bridge.check_skill_call(snapshot, pin, id).await?;
        Ok(_permit)
    };
    #[cfg(not(test))]
    let program = || {
        refact_python_kernel::client::running_image_program().map_err(|_| SkillToolError::Worker)
    };
    #[cfg(test)]
    let program = || Ok(std::path::PathBuf::new());
    let result = prepared
        .run(approve, program, &c.cancel, max_data_bytes)
        .await;
    if matches!(
        result,
        Err(SkillToolError::Unverified
            | SkillToolError::ManifestFile
            | SkillToolError::Manifest(_)
            | SkillToolError::Entrypoint(_))
    ) {
        snapshot.valid_until.cancel();
    }
    result
}

async fn check_visibility(
    bridge: &NestedDispatcher,
    snapshot: &AuthorizedSkillTools,
    thread: &ThreadParams,
    id: &str,
) -> Result<(), SkillToolError> {
    if !thread.allow_skills_tools {
        return Err(SkillToolError::Denied(
            "skill tools are disabled for this chat".into(),
        ));
    }
    let c = &bridge.config;
    crate::agents::tool_authority::ensure_skill_tool(&c.app, &c.chat_id, id)
        .await
        .map_err(SkillToolError::Denied)?;
    let model = &thread.model;
    let privacy =
        crate::privacy::filename_filter::committed(&c.app.gcx).map_err(SkillToolError::Denied)?;
    let paths = snapshot.paths();
    privacy
        .audit(
            &c.app.gcx,
            &crate::privacy::records::provider_destination(model),
            paths.iter().map(|path| path.as_path()),
        )
        .map_err(|_| {
            SkillToolError::Denied(
                "skill files are outside the chat filename privacy policy".into(),
            )
        })?;
    let mode = get_mode_config(
        c.app.gcx.clone(),
        map_legacy_mode_to_id(&thread.mode),
        Some(model),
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
