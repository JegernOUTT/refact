//! Landing a worktree under the available merge lease, with the checks its target requires. Moved
//! down from `tools::tool_task_merge_agent` (now in `refact-agents-rt`): the `worktree_merge`
//! tool and the worktree HTTP routes land through it too.

use std::sync::Arc;

use crate::global_context::GlobalContext;
use crate::tasks::types::VerificationOutcome;
use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::{MergeWorktreeRequest, MergeWorktreeResponse};

pub async fn merge_under_available_lease<F, Fut>(
    app: &crate::app_state::AppState,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    post_merge_check: Option<crate::chat::post_merge_check::PostMergeCheckRequest>,
    check: F,
) -> Result<
    (
        MergeWorktreeResponse,
        Option<crate::coordination::merge_gate::MergeVerification>,
        bool,
    ),
    String,
>
where
    F: FnOnce(Arc<GlobalContext>, crate::chat::post_merge_check::PostMergeCheckRequest) -> Fut,
    Fut: std::future::Future<
        Output = Result<crate::chat::post_merge_check::PostMergeCheckResult, String>,
    >,
{
    // Boxed so the callers' futures, some of which run inline in a turn, do not grow.
    let (response, post_merge, lease_used, _) = Box::pin(merge_with_optional_integrated_check(
        app,
        service,
        worktree_id,
        request,
        post_merge_check,
        check,
        None,
    ))
    .await?;
    Ok((response, post_merge, lease_used))
}

/// Lands a candidate. With `required`, or when the target's landing policy requires checks, the
/// checks must pass on the exact tree the merge would produce. The checks run without
/// the merge permit or target lease; the guarded apply lands exactly the checked commits.
/// Returns the landing and the passing integrated check, if one ran.
pub async fn land_under_available_lease(
    app: &crate::app_state::AppState,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    required: Option<crate::coordination::merge_gate::IntegratedCheck>,
) -> Result<
    (
        MergeWorktreeResponse,
        Option<crate::coordination::merge_gate::MergeVerification>,
    ),
    String,
> {
    let (response, _, _, integrated) = Box::pin(merge_with_optional_integrated_check(
        app,
        service,
        worktree_id,
        request,
        None,
        |_, _| async { Err("No post-merge check requested".into()) },
        required,
    ))
    .await?;
    Ok((response, integrated))
}

/// A target whose committed landing policy requires checks never takes an unchecked merge: every
/// landing on it runs the target's checks on the integrated tree, whoever asked for it.
async fn protected_target_check(
    app: &crate::app_state::AppState,
    service: &WorktreeService,
    worktree_id: &str,
    target: &str,
) -> Result<Option<crate::coordination::merge_gate::IntegratedCheck>, String> {
    let required = crate::coordination::merge_gate::current_target_requirements(service, target)
        .await
        .map_err(|error| error.to_string())?;
    Ok((!required.commands.is_empty()).then(|| {
        crate::coordination::merge_gate::required_commands_check(
            app.gcx.clone(),
            format!("worktree:{worktree_id}"),
            Vec::new(),
        )
    }))
}

async fn merge_with_optional_integrated_check<F, Fut>(
    app: &crate::app_state::AppState,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    post_merge_check: Option<crate::chat::post_merge_check::PostMergeCheckRequest>,
    check: F,
    required: Option<crate::coordination::merge_gate::IntegratedCheck>,
) -> Result<
    (
        MergeWorktreeResponse,
        Option<crate::coordination::merge_gate::MergeVerification>,
        bool,
        Option<crate::coordination::merge_gate::MergeVerification>,
    ),
    String,
>
where
    F: FnOnce(Arc<GlobalContext>, crate::chat::post_merge_check::PostMergeCheckRequest) -> Fut,
    Fut: std::future::Future<
        Output = Result<crate::chat::post_merge_check::PostMergeCheckResult, String>,
    >,
{
    let target = match request.target_branch.clone() {
        Some(target) => target,
        None => service
            .get_worktree(worktree_id)
            .await?
            .meta
            .base_branch
            .ok_or("Merge target branch is required")?,
    };
    let request = MergeWorktreeRequest {
        target_branch: Some(target.clone()),
        ..request
    };
    let service = crate::worktrees::service::fenced_service(
        service.clone(),
        app.runtime.tool_jobs.scopes.clone(),
    )
    .fence_merge_worktree(worktree_id, Some(&target))
    .await?;
    let required = match required {
        Some(required) => Some(required),
        None => protected_target_check(app, &service, worktree_id, &target).await?,
    };
    let Some(leases) =
        crate::coordination::leases::merge_leases_for(app, service.source_workspace_root()).await?
    else {
        use crate::coordination::merge_gate::{
            apply_checked_landing, prepare_checked_landing, refuse_unchecked_on_protected,
        };
        let checked = match required {
            Some(required) => Some(
                Box::pin(prepare_checked_landing(
                    &service,
                    worktree_id,
                    &target,
                    &request,
                    required,
                ))
                .await
                .map_err(landing_error)?,
            ),
            None => None,
        };
        let service = service
            .acquire_merge_permit()
            .await?
            .for_merge_target(&target)
            .await?;
        service.checkpoint_merge_phase().await?;
        let delete_requested = request.delete_after_merge;
        let request = MergeWorktreeRequest {
            delete_after_merge: false,
            ..request
        };
        let (mut response, integrated) = match checked {
            Some(checked) => {
                let (response, integrated) = Box::pin(apply_checked_landing(
                    &service,
                    worktree_id,
                    &target,
                    request,
                    checked,
                ))
                .await
                .map_err(landing_error)?;
                (response, Some(integrated))
            }
            None => {
                refuse_unchecked_on_protected(&service, &target)
                    .await
                    .map_err(landing_error)?;
                (service.merge_worktree(worktree_id, request).await?, None)
            }
        };
        let verification = if response.merged && !response.source_kept {
            crate::coordination::merge_gate::MERGE_PHASE_SCOPE
                .scope(
                    service.clone(),
                    verify_merged_checkout(
                        app.gcx.clone(),
                        check,
                        post_merge_check,
                        service.merge_checkout_root().to_path_buf(),
                        response.merge_commit.clone(),
                    ),
                )
                .await
        } else {
            None
        };
        let applied = response.merged;
        let late = |response: &mut MergeWorktreeResponse,
                    result: Result<(), String>,
                    context: &str|
         -> Result<(), String> {
            match result {
                Ok(()) => Ok(()),
                Err(error) if applied => {
                    response
                        .warnings
                        .push(format!("The merge was applied, but {context}: {error}"));
                    Ok(())
                }
                Err(error) => Err(error),
            }
        };
        let after_merge = service.checkpoint_merge_phase().await;
        let authority_ok = after_merge.is_ok();
        late(
            &mut response,
            after_merge,
            "merge authority was lost afterwards",
        )?;
        if authority_ok
            && delete_requested
            && !crate::coordination::merge_gate::source_kept(&response)
            && (response.merged || response.status == "nothing_to_merge")
            && verification
                .as_ref()
                .map_or(true, |result| result.passed || result.auto_reverted)
        {
            match service.delete_worktree(worktree_id, true, true).await {
                Ok(cleanup) => {
                    response.cleanup = Some(crate::worktrees::types::WorktreeRemovalResult {
                        worktree_deleted: cleanup.deleted,
                        branch_deleted: cleanup.branch_deleted,
                        registry_deleted: cleanup.deleted,
                        stale_path: cleanup.stale_path,
                        warnings: cleanup.warnings,
                    })
                }
                Err(error) => late(
                    &mut response,
                    Err(error),
                    "the source worktree could not be cleaned up and was kept",
                )?,
            }
        }
        let target_cleanup = service.cleanup_merge_target().await;
        late(
            &mut response,
            target_cleanup,
            "cleaning up the merge target failed",
        )?;
        return Ok((response, verification, false, integrated));
    };
    let settings = crate::file_activity::settings();
    let gate = crate::coordination::merge_gate::MergeGate::new(leases, &settings);
    let gcx = app.gcx.clone();
    let verify = move |checkout, merge_commit| {
        verify_merged_checkout(gcx, check, post_merge_check, checkout, merge_commit)
    };
    let outcome = match required {
        Some(required) => {
            crate::coordination::merge_gate::land_protected(
                &gate,
                &service,
                worktree_id,
                request,
                required,
                verify,
            )
            .await
        }
        None => {
            crate::coordination::merge_gate::merge_under_lease(
                &gate,
                &service,
                worktree_id,
                request,
                None,
                verify,
            )
            .await
        }
    }
    .map_err(landing_error)?;
    let post_merge = outcome.post_merge.clone();
    let integrated = outcome.pre_merge.clone();
    let mut response = outcome.response;
    if let Some(cleanup) = outcome.cleanup {
        response.cleanup = Some(crate::worktrees::types::WorktreeRemovalResult {
            worktree_deleted: cleanup.deleted,
            branch_deleted: cleanup.branch_deleted,
            registry_deleted: cleanup.deleted,
            stale_path: cleanup.stale_path,
            warnings: cleanup.warnings,
        });
    }
    Ok((response, post_merge, true, integrated))
}

fn landing_error(error: crate::coordination::merge_gate::MergeGateError) -> String {
    use crate::coordination::merge_gate::MergeGateError;
    let code = match &error {
        MergeGateError::Busy(_) => "merge_busy",
        MergeGateError::StaleCheck {
            ..
        } => "merge_stale_check",
        _ => return error.to_string(),
    };
    crate::coordination::error::WorkError::new(code, error.to_string(), true).to_string()
}

async fn verify_merged_checkout<F, Fut>(
    gcx: Arc<GlobalContext>,
    check: F,
    request: Option<crate::chat::post_merge_check::PostMergeCheckRequest>,
    checkout: std::path::PathBuf,
    merge_commit: Option<String>,
) -> Option<crate::coordination::merge_gate::MergeVerification>
where
    F: FnOnce(Arc<GlobalContext>, crate::chat::post_merge_check::PostMergeCheckRequest) -> Fut,
    Fut: std::future::Future<
        Output = Result<crate::chat::post_merge_check::PostMergeCheckResult, String>,
    >,
{
    let Some(mut request) = request else {
        return None;
    };
    let Some(merge_commit) = merge_commit.filter(|commit| !commit.trim().is_empty()) else {
        return Some(post_merge_infrastructure_failure(
            "merge produced no commit".to_string(),
        ));
    };
    request.workspace_root = checkout;
    request.expected_merge_commit = merge_commit.clone();
    Some(post_merge_verification(
        check(gcx, request).await,
        merge_commit,
    ))
}

fn post_merge_infrastructure_failure(
    error: String,
) -> crate::coordination::merge_gate::MergeVerification {
    crate::coordination::merge_gate::MergeVerification {
        stage: crate::coordination::merge_gate::VerificationStage::PostMerge,
        command: "post_merge_check".to_string(),
        passed: false,
        exit_code: None,
        output_tail: error,
        auto_reverted: false,
        merge_commit: None,
        revert_commit: None,
        fix_card_id: None,
        skipped_reason: None,
        revert_skipped_reason: Some("post-merge verification could not run".to_string()),
        outcome: VerificationOutcome::InfrastructureFailed,
        checks: Vec::new(),
    }
}

fn post_merge_verification(
    result: Result<crate::chat::post_merge_check::PostMergeCheckResult, String>,
    merge_commit: String,
) -> crate::coordination::merge_gate::MergeVerification {
    use crate::coordination::merge_gate::{MergeVerification, VerificationStage};

    match result {
        Ok(result) => MergeVerification {
            stage: VerificationStage::PostMerge,
            command: result.command.unwrap_or_default(),
            passed: result.checked && result.outcome == VerificationOutcome::Passed,
            exit_code: result.exit_code,
            output_tail: result.output_tail,
            auto_reverted: result.auto_reverted,
            merge_commit: result.merge_commit.or(Some(merge_commit)),
            revert_commit: result.revert_commit,
            fix_card_id: result.fix_card_id,
            skipped_reason: result.skipped_reason,
            revert_skipped_reason: result.revert_skipped_reason,
            outcome: result.outcome,
            checks: Vec::new(),
        },
        Err(error) => {
            let mut verification = post_merge_infrastructure_failure(error);
            verification.merge_commit = Some(merge_commit);
            verification
        }
    }
}

#[cfg(test)]
#[path = "worktree_landing_lease_tests.rs"]
mod lease_tests;
