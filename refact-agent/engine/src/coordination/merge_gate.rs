//! Serialized worktree merges with dirty-baseline refusal and post-merge
//! reverification (M3).
//!
//! Three rules, and each of them exists because the opposite has already gone
//! wrong here:
//!
//! * **One merge at a time per target checkout.** Two merges rewriting the same
//!   working tree interleave into a state neither of them verified. The lock is
//!   an M3 lease (`leases.rs`) keyed on the target [`CheckoutKey`], so merges
//!   into *different* checkouts never wait on each other, and a merge that
//!   cannot take the lease fails as retryable instead of blocking forever.
//! * **Uncommitted work in the target is not ours to move.** It is reported and
//!   the merge is refused; the acknowledged path stashes and restores it. It is
//!   never discarded either way.
//! * **A branch verified in isolation says nothing about the combined tree.**
//!   The pre-merge result is carried through untouched and the merged checkout
//!   is verified again, separately. [`GuardedMerge::merged_tree_verified`]
//!   counts only the post-merge run, and the source worktree is not deleted
//!   until that run passes.
//!
//! **The T-12 wait-for graph cannot see this edge.** Its nodes are runs
//! ([`refact_work_core::RunKey`]) and its targets are runs or the user, while a
//! merge lease is held by an *engine instance* — there is no run to point the
//! edge at. Making it visible would mean recording the holding run on the lease
//! row, which M3 leases do not carry. The wait is bounded by
//! `merge_lease_wait_ms` and the lease itself expires, so a blocked merge ends
//! in a structured error rather than an invisible deadlock; that bound is the
//! guarantee here, not graph visibility.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use refact_work_core::settings::CoordinationSettings;
use refact_work_core::store::records::now_ms;
use refact_work_core::CheckoutKey;
use serde::Serialize;

use crate::worktrees::service::WorktreeService;
use crate::worktrees::types::{
    DeleteWorktreeResponse, DirtyBaseline, MergePin, MergeWorktreeRequest, MergeWorktreeResponse,
    WorktreeConflictState,
};
use crate::tasks::types::VerificationOutcome;

use super::leases::{LeaseError, LeaseHolder, LeaseManager, LeaseRenewal};

/// Identity of a checkout a merge writes into.
pub fn checkout_key(root: &Path) -> CheckoutKey {
    CheckoutKey::new(
        dunce::canonicalize(root)
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .to_string(),
    )
}

/// The lease that serializes merges into one checkout.
pub fn merge_lease_key(checkout: &CheckoutKey) -> String {
    format!("merge:{}", checkout.as_str())
}

/// Someone else is merging into this checkout right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MergeBusy {
    pub checkout: String,
    pub lease_key: String,
    pub holder_instance: String,
    pub held_for_ms: i64,
    pub waited_ms: i64,
    /// Always true: a busy checkout is a transient state, not a rejection.
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeGateError {
    Busy(Box<MergeBusy>),
    Lease(LeaseError),
    Merge(String),
    /// A checked commit changed before the landing transaction could start.
    StaleCheck {
        branch: String,
        side: &'static str,
    },
    /// The candidate's required check failed on the tree it would produce on the target;
    /// nothing was merged.
    IntegratedCheckFailed(Box<MergeVerification>),
}

impl std::fmt::Display for MergeGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MergeGateError::Busy(busy) => write!(
                f,
                "checkout `{}` is being merged into by engine `{}` (held for {}ms); \
                 waited {}ms for the merge lease, retry later",
                busy.checkout, busy.holder_instance, busy.held_for_ms, busy.waited_ms
            ),
            MergeGateError::Lease(error) => write!(f, "{error}"),
            MergeGateError::Merge(error) => f.write_str(error),
            MergeGateError::StaleCheck { branch, side } => write!(
                f,
                "{side} branch '{branch}' moved after the integrated check; nothing was landed. Retry to check it against the current commits"
            ),
            MergeGateError::IntegratedCheckFailed(check) => {
                write!(
                    f,
                    "`{}` failed on the tree this candidate would produce on the target (exit {}); \
                     nothing was merged. Merge the current target into the candidate, fix the \
                     failure and land again.",
                    check.command,
                    check
                        .exit_code
                        .map_or_else(|| "unknown".to_string(), |code| code.to_string())
                )?;
                let tail = check.output_tail.trim();
                if !tail.is_empty() {
                    let skip = tail.chars().count().saturating_sub(INTEGRATED_FAILURE_TAIL_CHARS);
                    write!(f, "\n\nOutput tail:\n{}", tail.chars().skip(skip).collect::<String>())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for MergeGateError {}

impl MergeGateError {
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            MergeGateError::Busy(_) | MergeGateError::StaleCheck { .. }
        )
    }
}

/// The right to merge into one checkout, for as long as the lease is held.
pub struct MergeSlot {
    leases: Arc<LeaseManager>,
    holder: LeaseHolder,
    checkout: CheckoutKey,
    waited_ms: i64,
}

impl std::fmt::Debug for MergeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeSlot")
            .field("checkout", &self.checkout)
            .field("lease_key", &self.holder.lease_key)
            .field("fencing_generation", &self.holder.fencing_generation)
            .field("waited_ms", &self.waited_ms)
            .finish()
    }
}

impl MergeSlot {
    pub fn checkout(&self) -> &CheckoutKey {
        &self.checkout
    }

    pub fn holder(&self) -> &LeaseHolder {
        &self.holder
    }

    /// How long this merge queued behind another one.
    pub fn waited_ms(&self) -> i64 {
        self.waited_ms
    }

    /// Give the checkout back. A slot dropped without this leaves the lease to
    /// expire on its TTL rather than wedging the checkout forever.
    pub async fn release(self) -> Result<bool, LeaseError> {
        self.leases.release(&self.holder).await
    }
}

/// Hands out one merge slot per checkout.
pub struct MergeGate {
    leases: Arc<LeaseManager>,
    wait: Duration,
    poll: Duration,
    #[cfg(test)]
    held_observed: Option<Arc<tokio::sync::Notify>>,
}

impl MergeGate {
    pub fn new(leases: Arc<LeaseManager>, settings: &CoordinationSettings) -> MergeGate {
        MergeGate {
            leases,
            wait: Duration::from_millis(settings.merge_lease_wait_ms),
            poll: Duration::from_millis(settings.merge_lease_poll_interval_ms),
            #[cfg(test)]
            held_observed: None,
        }
    }

    /// Wait for the checkout, bounded. Call this **outside** any held admission
    /// permit: a merge holding a scheduler permit while queueing for a lease
    /// another permit-holder owns is the one cycle this cannot see.
    pub async fn acquire(&self, checkout: &CheckoutKey) -> Result<MergeSlot, MergeGateError> {
        let lease_key = merge_lease_key(checkout);
        let started_at_ms = now_ms();
        let deadline_ms = self.wait.as_millis() as i64;
        loop {
            match self.leases.acquire(&lease_key, now_ms()).await {
                Ok(holder) => {
                    let waited_ms = now_ms().saturating_sub(started_at_ms).max(0);
                    super::metrics::record_queue_latency("merge_lease_granted", waited_ms);
                    return Ok(MergeSlot {
                        leases: self.leases.clone(),
                        holder,
                        checkout: checkout.clone(),
                        waited_ms,
                    });
                }
                Err(LeaseError::Held(stale)) => {
                    #[cfg(test)]
                    if let Some(observed) = &self.held_observed {
                        observed.notify_one();
                    }
                    let waited_ms = now_ms().saturating_sub(started_at_ms).max(0);
                    if waited_ms >= deadline_ms {
                        super::metrics::record_queue_latency("merge_lease_refused", waited_ms);
                        super::metrics::explain(super::metrics::Explanation::new(
                            super::metrics::Decision::MergeRefusal,
                            "refused",
                            "merge_gate.lease_held_past_wait_deadline",
                            vec![
                                (
                                    "reason".to_string(),
                                    format!(
                                        "merge lease held for {}ms, waited {}ms of {}ms",
                                        stale.held_for_ms, waited_ms, deadline_ms
                                    ),
                                ),
                                ("source".to_string(), stale.holder_instance.clone()),
                                ("result".to_string(), "retryable".to_string()),
                            ],
                        ));
                        return Err(MergeGateError::Busy(Box::new(MergeBusy {
                            checkout: checkout.as_str().to_string(),
                            lease_key,
                            holder_instance: stale.holder_instance,
                            held_for_ms: stale.held_for_ms,
                            waited_ms,
                            retryable: true,
                        })));
                    }
                    tokio::time::sleep(self.poll).await;
                }
                Err(error) => return Err(MergeGateError::Lease(error)),
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStage {
    /// Ran in the source worktree, before the merge existed.
    PreMerge,
    /// Ran in the target checkout, against the merged tree.
    PostMerge,
    /// Ran on the tree the merge would produce, built under the merge lease before applying.
    Integrated,
}

impl Default for VerificationStage {
    fn default() -> Self {
        Self::PostMerge
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct MergeVerification {
    pub stage: VerificationStage,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub output_tail: String,
    #[serde(default)]
    pub auto_reverted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_card_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_skipped_reason: Option<String>,
    #[serde(default)]
    pub outcome: VerificationOutcome,
    /// The required checks that passed on the integrated tree, the target's own first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
}

impl MergeVerification {}

/// One merge, with the two verification results kept apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardedMerge {
    pub checkout: String,
    pub waited_for_lease_ms: i64,
    pub response: MergeWorktreeResponse,
    /// What the branch proved about itself in isolation. Never evidence about
    /// the merged tree.
    pub pre_merge: Option<MergeVerification>,
    /// What the merged checkout proved. `None` means nobody checked.
    pub post_merge: Option<MergeVerification>,
    pub cleanup: Option<DeleteWorktreeResponse>,
}

impl GuardedMerge {
    /// Only a post-merge pass counts. A green branch merged into a tree nobody
    /// re-ran is unverified, whatever the pre-merge result said.
    pub fn merged_tree_verified(&self) -> bool {
        self.post_merge
            .as_ref()
            .is_some_and(|verification| verification.passed)
    }

    pub fn refused_dirty_baseline(&self) -> Option<&DirtyBaseline> {
        self.response.dirty_baseline.as_ref()
    }

    pub fn conflict(&self) -> Option<&WorktreeConflictState> {
        self.response.conflict.as_ref()
    }

    /// True while the source worktree is still on disk to be inspected.
    pub fn source_preserved(&self) -> bool {
        !self.cleanup.as_ref().is_some_and(|cleanup| cleanup.deleted)
    }
}

pub(crate) fn source_kept(response: &MergeWorktreeResponse) -> bool {
    response.source_kept
}

fn source_cleanup_allowed(post_merge: Option<&MergeVerification>) -> bool {
    post_merge.map_or(true, |verification| {
        verification.passed || verification.auto_reverted
    })
}

const INTEGRATED_FAILURE_TAIL_CHARS: usize = 2000;

/// The checks a protected landing runs on the integrated tree, one after another under the same
/// acceptance policy as goal `verify_command`s: first what the target's landing policy requires,
/// then the caller's own commands. The first check that does not pass decides, and a check that
/// changes the tree it checks fails, because that tree is what lands.
pub(crate) fn required_commands_check(
    gcx: Arc<crate::global_context::GlobalContext>,
    requested_by: String,
    commands: Vec<String>,
) -> IntegratedCheck {
    use crate::chat::evidence::{
        EvidenceContext, EvidenceDefaults, EvidenceService, EvidenceVerdict, SpecAuthority,
        SystemEvidenceRunner, VerificationSpec,
    };
    Box::new(move |tree: PathBuf, target: TargetChecks| {
        Box::pin(async move {
            let planned: Vec<(String, SpecAuthority)> = target
                .commands
                .iter()
                .map(|command| {
                    (
                        command.clone(),
                        SpecAuthority::Operator {
                            operator: target.policy.clone(),
                        },
                    )
                })
                .chain(
                    commands
                        .into_iter()
                        .filter(|command| !target.commands.contains(command))
                        .map(|command| {
                            (
                                command,
                                SpecAuthority::AgentProposal {
                                    agent: requested_by.clone(),
                                },
                            )
                        }),
                )
                .collect();
            if planned.is_empty() {
                return integrated_failure(
                    "required_checks".to_string(),
                    "no required check was given and the target requires none".to_string(),
                );
            }
            let checked_tree = match git_in(&tree, &["write-tree"]).await {
                Ok(checked_tree) => checked_tree,
                Err(error) => return integrated_failure("git write-tree".into(), error),
            };
            let defaults = EvidenceDefaults::from_settings();
            let service = EvidenceService::new(
                crate::chat::verify_cmd::VerifyCommandPolicy::load(gcx.clone()).await,
                EvidenceContext {
                    worktree: tree.clone(),
                    commit: None,
                    scope: format!("integrated:{requested_by}"),
                },
            );
            let mut runner = SystemEvidenceRunner {
                gcx,
            };
            let mut ran = Vec::new();
            let mut last = None;
            for (index, (command, authority)) in planned.into_iter().enumerate() {
                let spec = VerificationSpec::propose(
                    format!("integrated-{}", index + 1),
                    command.clone(),
                    authority,
                    &defaults,
                );
                let record = service.accept_and_execute(spec, &mut runner).await;
                if tree_changed(&tree, &checked_tree).await {
                    return integrated_failure(
                        command,
                        "the check modified tracked files of the integrated tree; checks must leave the tree they check unchanged".into(),
                    );
                }
                let ok = record.verdict == EvidenceVerdict::Passed;
                let output_tail = match (&record.reason, ok) {
                    (Some(reason), false) if !reason.trim().is_empty() => {
                        format!("{reason}\n{}", record.output_tail)
                    }
                    _ => record.output_tail,
                };
                let verification = MergeVerification {
                    stage: VerificationStage::Integrated,
                    command: command.clone(),
                    passed: ok,
                    exit_code: record.exit_code,
                    output_tail,
                    auto_reverted: false,
                    merge_commit: None,
                    revert_commit: None,
                    fix_card_id: None,
                    skipped_reason: None,
                    revert_skipped_reason: None,
                    outcome: record.outcome,
                    checks: Vec::new(),
                };
                if !ok {
                    return verification;
                }
                ran.push(command);
                last = Some(verification);
            }
            match last {
                Some(verification) => MergeVerification {
                    checks: ran,
                    ..verification
                },
                None => integrated_failure(
                    "required_checks".to_string(),
                    "no required check ran".to_string(),
                ),
            }
        })
    })
}

/// True when the checkout no longer holds `expected`, in its index or in its tracked files.
async fn tree_changed(checkout: &Path, expected: &str) -> bool {
    let unstaged = tokio::process::Command::new("git")
        .args(["diff", "--quiet", "--exit-code"])
        .current_dir(checkout)
        .kill_on_drop(true)
        .status()
        .await
        .map_or(true, |status| !status.success());
    unstaged
        || git_in(checkout, &["write-tree"])
            .await
            .map_or(true, |tree| tree != expected)
}

/// What a target's committed landing policy requires of every landing, and where it was read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetChecks {
    pub commands: Vec<String>,
    pub policy: String,
}

/// A required check, run on the tree a candidate would produce on its target, given what the
/// target itself requires.
pub type IntegratedCheck = Box<
    dyn FnOnce(PathBuf, TargetChecks) -> futures::future::BoxFuture<'static, MergeVerification>
        + Send,
>;

/// Where a repository declares its protected targets. The policy is read from the target's own
/// commit, never from the candidate, so a candidate cannot weaken the checks it is held to, and a
/// change of policy is itself a landed, reviewable commit.
pub const LANDING_POLICY_PATH: &str = ".refact/landing.yaml";
const MAX_TARGET_CHECKS: usize = 10;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LandingPolicy {
    #[serde(default)]
    protected_targets: std::collections::BTreeMap<String, ProtectedTarget>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedTarget {
    required_checks: Vec<String>,
}

fn parse_target_requirements(text: &str, target: &str) -> Result<Vec<String>, String> {
    let policy: LandingPolicy = serde_yaml::from_str(text).map_err(|error| error.to_string())?;
    let Some(protected) = policy.protected_targets.get(target) else {
        return Ok(Vec::new());
    };
    let checks: Vec<String> = protected
        .required_checks
        .iter()
        .map(|command| command.trim().to_string())
        .collect();
    if checks.is_empty() || checks.iter().any(String::is_empty) {
        return Err(format!(
            "protected target `{target}` must list at least one non-empty required check"
        ));
    }
    if checks.len() > MAX_TARGET_CHECKS {
        return Err(format!(
            "protected target `{target}` lists more than {MAX_TARGET_CHECKS} required checks"
        ));
    }
    Ok(checks)
}

/// What `target` requires of every landing according to the landing policy committed at
/// `commit`. No commands means the target is advisory. A policy that cannot be read refuses the
/// landing: whether the target is protected is then unknown.
pub(crate) async fn target_requirements(
    repository: &Path,
    commit: &str,
    target: &str,
) -> Result<TargetChecks, String> {
    let policy = format!("{LANDING_POLICY_PATH} at {} for {target}", short(commit));
    let listed = |names: &'static str| async move {
        let list = [
            "ls-tree",
            names,
            "--name-only",
            commit,
            "--",
            LANDING_POLICY_PATH,
        ];
        git_in(repository, &list).await.map_err(|error| {
            format!("could not read the landing policy of `{target}` at {commit}: {error}")
        })
    };
    if listed("--full-tree").await?.is_empty() {
        // The project may be in a subfolder, and somebody may expect the policy to count there.
        let in_project = listed("--full-name").await?;
        if !in_project.is_empty() {
            return Err(format!(
                "{in_project} at {} is not read, because the landing policy belongs to the whole repository. Nothing lands on `{target}` until it is moved to {LANDING_POLICY_PATH} at the top of the repository, or removed",
                short(commit)
            ));
        }
        return Ok(TargetChecks {
            commands: Vec::new(),
            policy,
        });
    }
    let text = git_in(
        repository,
        &["show", &format!("{commit}:{LANDING_POLICY_PATH}")],
    )
    .await
    .map_err(|error| format!("could not read {policy}: {error}"))?;
    let commands = parse_target_requirements(&text, target).map_err(|error| {
        format!("{policy} is not a valid landing policy, so nothing lands on `{target}` until it is fixed: {error}")
    })?;
    Ok(TargetChecks {
        commands,
        policy,
    })
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The commit a local branch points at, resolved as `refs/heads/<branch>` so a tag or another ref
/// with the same short name never stands in for the branch the merge lands on.
async fn resolve_commit(repository: &Path, branch: &str) -> Result<String, MergeGateError> {
    git_in(
        repository,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .await
    .map_err(|error| MergeGateError::Merge(format!("cannot resolve branch {branch}: {error}")))
}

/// What the target requires right now, read at its current head.
pub(crate) async fn current_target_requirements(
    service: &WorktreeService,
    target: &str,
) -> Result<TargetChecks, MergeGateError> {
    let repository = service.source_workspace_root();
    let head = resolve_commit(repository, target).await?;
    target_requirements(repository, &head, target)
        .await
        .map_err(MergeGateError::Merge)
}

/// An unchecked merge never lands on a protected target. Production landings route protected
/// targets through the checked path before they queue for the lease; this refuses one that a
/// policy landed while it waited.
pub(crate) async fn refuse_unchecked_on_protected(
    service: &WorktreeService,
    target: &str,
) -> Result<(), MergeGateError> {
    let required = current_target_requirements(service, target).await?;
    if required.commands.is_empty() {
        return Ok(());
    }
    Err(MergeGateError::Merge(format!(
        "`{target}` is a protected target ({} requires {}); an unchecked merge cannot land on it, and nothing was landed. Land it again so the target's required checks run on the integrated tree",
        required.policy,
        quoted_checks(&required.commands)
    )))
}

/// A legacy task worktree lands without the integrated check, so it never lands on a protected
/// target. Called under the merge lease, before anything is touched.
pub async fn refuse_legacy_landing_on_protected(
    service: &WorktreeService,
    target: &str,
) -> Result<(), String> {
    let required = current_target_requirements(service, target)
        .await
        .map_err(|error| error.to_string())?;
    if required.commands.is_empty() {
        return Ok(());
    }
    Err(format!(
        "`{target}` is a protected target ({} requires {}); a legacy task worktree cannot run those checks on the integrated tree, so nothing was landed. Land the card's branch from a registered worktree with worktree_merge so the target's checks run",
        required.policy,
        quoted_checks(&required.commands)
    ))
}

fn quoted_checks(commands: &[String]) -> String {
    commands
        .iter()
        .map(|command| format!("`{command}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Merge `worktree_id` into `service`'s checkout while holding that checkout's
/// merge lease, then verify the merged tree.
///
/// `verify_merged_tree` is handed the target checkout after the merge landed;
/// returning `None` means no verification was configured, which is reported as
/// unverified rather than as a pass. The source worktree is deleted only when
/// the merge landed, deletion was asked for, and the post-merge verification
/// did not fail — a failed merge or a failed reverification always leaves it
/// intact and inspectable.
pub async fn merge_under_lease<F, Fut>(
    gate: &MergeGate,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    pre_merge: Option<MergeVerification>,
    verify_merged_tree: F,
) -> Result<GuardedMerge, MergeGateError>
where
    F: FnOnce(PathBuf, Option<String>) -> Fut,
    Fut: Future<Output = Option<MergeVerification>>,
{
    merge_under_lease_with(
        gate,
        service,
        worktree_id,
        request,
        pre_merge,
        None,
        verify_merged_tree,
    )
    .await
}

/// Lands a candidate on a protected target only if `required` passes on the exact tree the
/// merge would produce. Checks run without the repository permit or target lease. The
/// guarded apply refuses if either branch has moved since the check.
pub async fn land_protected<F, Fut>(
    gate: &MergeGate,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    required: IntegratedCheck,
    verify_merged_tree: F,
) -> Result<GuardedMerge, MergeGateError>
where
    F: FnOnce(PathBuf, Option<String>) -> Fut,
    Fut: Future<Output = Option<MergeVerification>>,
{
    merge_under_lease_with(
        gate,
        service,
        worktree_id,
        request,
        None,
        Some(required),
        verify_merged_tree,
    )
    .await
}

async fn git_in(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// A detached scratch checkout of the integrated tree. The guard exists before the checkout is
/// added, so it is removed when the check finishes and, should the landing be cancelled at any
/// point, when the guard is dropped.
struct ScratchCheckout {
    repository: PathBuf,
    path: Option<PathBuf>,
}

impl ScratchCheckout {
    async fn remove(mut self) {
        if let Some(path) = self.path.take() {
            let arg = path.to_string_lossy().into_owned();
            let removed = git_in(&self.repository, &["worktree", "remove", "--force", &arg]).await;
            if path.exists() {
                if let Err(error) = tokio::fs::remove_dir_all(&path).await {
                    tracing::warn!(%error, ?removed, "the integrated scratch checkout was not removed");
                }
            }
        }
    }
}

impl Drop for ScratchCheckout {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::process::Command::new("git")
                .args(["worktree", "remove", "--force"])
                .arg(&path)
                .current_dir(&self.repository)
                .output();
            if path.exists() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }
}

fn integrated_failure(command: String, output_tail: String) -> MergeVerification {
    MergeVerification {
        stage: VerificationStage::Integrated,
        command,
        passed: false,
        exit_code: None,
        output_tail,
        auto_reverted: false,
        merge_commit: None,
        revert_commit: None,
        fix_card_id: None,
        skipped_reason: None,
        revert_skipped_reason: None,
        outcome: Default::default(),
        checks: Vec::new(),
    }
}

/// The candidate's branch head as an exact commit id.
async fn candidate_head(
    service: &WorktreeService,
    worktree_id: &str,
) -> Result<String, MergeGateError> {
    let branch = service
        .get_worktree(worktree_id)
        .await
        .map_err(MergeGateError::Merge)?
        .meta
        .branch
        .ok_or_else(|| MergeGateError::Merge("the candidate worktree has no branch".into()))?;
    resolve_commit(service.source_workspace_root(), &branch).await
}

/// Builds the squash of exactly `pin.source_head` onto exactly `pin.target_head` in a scratch
/// checkout, records the tree it stages, runs `required` there and removes the scratch checkout
/// again. Returns the verification and the checked tree.
async fn check_integrated_tree(
    service: &WorktreeService,
    pin: &MergePin,
    required: IntegratedCheck,
    target: TargetChecks,
) -> Result<(MergeVerification, Option<String>), MergeGateError> {
    let repository = service.source_workspace_root().to_path_buf();
    let path = std::env::temp_dir().join(format!("refact-integrated-{}", uuid::Uuid::new_v4()));
    let path_arg = path.to_string_lossy().into_owned();
    let scratch = ScratchCheckout {
        repository: repository.clone(),
        path: Some(path.clone()),
    };
    let no_hooks = crate::worktrees::git::NO_HOOKS;
    git_in(
        &repository,
        &[
            "-c",
            no_hooks,
            "worktree",
            "add",
            "--detach",
            &path_arg,
            &pin.target_head,
        ],
    )
    .await
    .map_err(|error| {
        MergeGateError::Merge(format!("could not build the integrated tree: {error}"))
    })?;
    let (verification, tree) = match git_in(
        &path,
        &["-c", no_hooks, "merge", "--squash", &pin.source_head],
    )
    .await
    {
        Ok(_) => match git_in(&path, &["write-tree"]).await {
            Ok(tree) => (required(path, target).await, Some(tree)),
            Err(error) => (integrated_failure("git write-tree".into(), error), None),
        },
        Err(error) => (
            integrated_failure(format!("git merge --squash {}", pin.source_head), error),
            None,
        ),
    };
    scratch.remove().await;
    Ok((
        MergeVerification {
            stage: VerificationStage::Integrated,
            ..verification
        },
        tree,
    ))
}

pub(crate) enum CheckedLanding {
    Refused(Box<MergeWorktreeResponse>),
    Ready {
        pin: MergePin,
        committed: Option<String>,
        verification: Box<MergeVerification>,
    },
}

/// The caller holds the source effect fence, but must not hold the repository permit
/// or target lease. Take a short permit for the snapshot (which can commit the source),
/// then release it before building and checking the integrated tree.
pub(crate) async fn prepare_checked_landing(
    service: &WorktreeService,
    worktree_id: &str,
    target: &str,
    request: &MergeWorktreeRequest,
    required: IntegratedCheck,
) -> Result<CheckedLanding, MergeGateError> {
    if request.strategy != crate::worktrees::types::WorktreeMergeStrategy::Squash {
        return Err(MergeGateError::Merge(
            "Protected landing uses the squash strategy so the landed tree is the checked tree; nothing was landed".into(),
        ));
    }
    let (mut pin, committed, target_checks) = {
        let snapshot = service
            .acquire_merge_permit()
            .await
            .map_err(MergeGateError::Merge)?
            .for_merge_target(target)
            .await
            .map_err(MergeGateError::Merge)?;
        // Refuse a dirty target or unreadable policy before committing the source.
        if let Some(refusal) = snapshot
            .dirty_target_refusal(worktree_id, request)
            .await
            .map_err(MergeGateError::Merge)?
        {
            return Ok(CheckedLanding::Refused(Box::new(refusal)));
        }
        let repository = snapshot.source_workspace_root();
        let target_head = resolve_commit(repository, target).await?;
        let target_checks = target_requirements(repository, &target_head, target)
            .await
            .map_err(MergeGateError::Merge)?;
        let committed = if request.include_uncommitted {
            let message = request
                .commit_message
                .as_deref()
                .filter(|message| !message.trim().is_empty())
                .unwrap_or("Uncommitted changes checked for protected landing");
            snapshot
                .commit_source_for_landing(worktree_id, message)
                .await
                .map_err(MergeGateError::Merge)?
        } else {
            None
        };
        let pin = MergePin {
            source_head: candidate_head(&snapshot, worktree_id).await?,
            target_head,
            tree: None,
        };
        (pin, committed, target_checks)
    };

    let (verification, tree) =
        check_integrated_tree(service, &pin, required, target_checks).await?;
    if !verification.passed {
        return Err(MergeGateError::IntegratedCheckFailed(Box::new(
            verification,
        )));
    }
    pin.tree = tree;
    Ok(CheckedLanding::Ready {
        pin,
        committed,
        verification: Box::new(verification),
    })
}

/// Apply the prepared result under the repository permit and the target lease (when
/// configured). The worktree service checks the pins again inside the Git transaction.
pub(crate) async fn apply_checked_landing(
    service: &WorktreeService,
    worktree_id: &str,
    target: &str,
    request: MergeWorktreeRequest,
    checked: CheckedLanding,
) -> Result<(MergeWorktreeResponse, MergeVerification), MergeGateError> {
    let CheckedLanding::Ready {
        pin,
        committed,
        verification,
    } = checked
    else {
        let CheckedLanding::Refused(refusal) = checked else {
            unreachable!()
        };
        let skipped = MergeVerification {
            skipped_reason: Some("the target checkout has uncommitted changes".into()),
            ..integrated_failure("required checks".into(), String::new())
        };
        return Ok((*refusal, skipped));
    };
    service
        .checkpoint_merge_phase()
        .await
        .map_err(MergeGateError::Merge)?;
    if resolve_commit(service.source_workspace_root(), target).await? != pin.target_head {
        return Err(MergeGateError::StaleCheck {
            branch: target.into(),
            side: "Target",
        });
    }
    if candidate_head(service, worktree_id).await? != pin.source_head {
        let branch = service
            .get_worktree(worktree_id)
            .await
            .map_err(MergeGateError::Merge)?
            .meta
            .branch
            .ok_or_else(|| MergeGateError::Merge("Source branch missing".into()))?;
        return Err(MergeGateError::StaleCheck {
            branch,
            side: "Source",
        });
    }
    let mut response = service
        .merge_worktree_pinned(
            worktree_id,
            MergeWorktreeRequest {
                include_uncommitted: false,
                target_branch: Some(target.into()),
                ..request
            },
            pin,
        )
        .await
        .map_err(MergeGateError::Merge)?;
    if response.committed_uncommitted.is_none() {
        response.committed_uncommitted = committed;
    }
    Ok((response, *verification))
}

async fn merge_under_lease_with<F, Fut>(
    gate: &MergeGate,
    service: &WorktreeService,
    worktree_id: &str,
    request: MergeWorktreeRequest,
    pre_merge: Option<MergeVerification>,
    required: Option<IntegratedCheck>,
    verify_merged_tree: F,
) -> Result<GuardedMerge, MergeGateError>
where
    F: FnOnce(PathBuf, Option<String>) -> Fut,
    Fut: Future<Output = Option<MergeVerification>>,
{
    // Drain effects before taking either the service permit or the merge lease.
    // The returned service carries the private fence token through nested clones.
    let service = service
        .fence_merge_worktree(worktree_id, request.target_branch.as_deref())
        .await
        .map_err(MergeGateError::Merge)?;
    let target = match request.target_branch.clone() {
        Some(target) => target,
        None => service
            .get_worktree(worktree_id)
            .await
            .map_err(MergeGateError::Merge)?
            .meta
            .default_merge_target()
            .map_err(MergeGateError::Merge)?,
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
            .await?,
        ),
        None => None,
    };
    let service = service
        .acquire_merge_permit()
        .await
        .map_err(MergeGateError::Merge)?
        .for_merge_target(&target)
        .await
        .map_err(MergeGateError::Merge)?;
    let checkout = checkout_key(service.merge_checkout_root());
    let slot = gate.acquire(&checkout).await?;
    let service = service.with_merge_authority(slot.leases.phase_validator(slot.holder.clone()));
    let renewal = LeaseRenewal::spawn(slot.leases.clone(), slot.holder.clone());
    let waited_for_lease_ms = slot.waited_ms();
    let operation = async {
        service
            .checkpoint_merge_phase()
            .await
            .map_err(MergeGateError::Merge)?;
        let delete_requested = request.delete_after_merge;
        let request = MergeWorktreeRequest {
            delete_after_merge: false,
            ..request
        };
        let (mut response, pre_merge) = match checked {
            Some(checked) => {
                let (response, verification) = Box::pin(apply_checked_landing(
                    &service,
                    worktree_id,
                    &target,
                    request,
                    checked,
                ))
                .await?;
                (response, Some(verification))
            }
            None => {
                refuse_unchecked_on_protected(&service, &target).await?;
                (
                    service
                        .merge_worktree(worktree_id, request)
                        .await
                        .map_err(MergeGateError::Merge)?,
                    pre_merge,
                )
            }
        };
        let applied = response.merged;
        let late = |response: &mut MergeWorktreeResponse,
                    result: Result<(), String>,
                    context: &str|
         -> Result<(), MergeGateError> {
            match result {
                Ok(()) => Ok(()),
                Err(error) if applied => {
                    response
                        .warnings
                        .push(format!("The merge was applied, but {context}: {error}"));
                    Ok(())
                }
                Err(error) => Err(MergeGateError::Merge(error)),
            }
        };
        #[cfg(any(test, feature = "test-support"))]
        let after_merge = match post_apply_fault::take(service.merge_checkout_root()) {
            true => Err("injected lease loss after the merge was applied".to_string()),
            false => service.checkpoint_merge_phase().await,
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let after_merge = service.checkpoint_merge_phase().await;
        let mut authority_ok = after_merge.is_ok();
        late(
            &mut response,
            after_merge,
            "merge authority was lost afterwards",
        )?;
        let post_merge = match response.merged && !source_kept(&response) {
            true => {
                MERGE_PHASE_SCOPE
                    .scope(
                        service.clone(),
                        verify_merged_tree(
                            service.merge_checkout_root().to_path_buf(),
                            response.merge_commit.clone(),
                        ),
                    )
                    .await
            }
            false => None,
        };
        let after_verify = service.checkpoint_merge_phase().await;
        authority_ok &= after_verify.is_ok();
        late(
            &mut response,
            after_verify,
            "merge authority was lost after verification",
        )?;
        let cleanup = match authority_ok
            && delete_requested
            && source_cleanup_allowed(post_merge.as_ref())
            && !source_kept(&response)
            && (response.merged || response.status == "nothing_to_merge")
        {
            true => match service.delete_worktree(worktree_id, true, true).await {
                Ok(cleanup) => Some(cleanup),
                Err(error) => {
                    tracing::warn!(
                        worktree_id,
                        "merged worktree could not be cleaned up, it stays on disk: {error}"
                    );
                    None
                }
            },
            false => None,
        };
        let before_target_cleanup = service.checkpoint_merge_phase().await;
        let target_cleanup = match before_target_cleanup {
            Ok(()) => service.cleanup_merge_target().await,
            Err(error) => Err(error),
        };
        late(
            &mut response,
            target_cleanup,
            "cleaning up the merge target failed",
        )?;
        Ok(GuardedMerge {
            checkout: checkout.as_str().to_string(),
            waited_for_lease_ms,
            response,
            pre_merge,
            post_merge,
            cleanup,
        })
    }
    .await;
    shutdown_renewal(renewal).await;
    operation
}

/// Injects a lease loss right after a merge applies, for the tests of the landings that run
/// through it (core's and `refact-agents-rt`'s). Inert until a test installs a root.
#[cfg(any(test, feature = "test-support"))]
pub mod post_apply_fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    fn key(root: &Path) -> PathBuf {
        dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
    }

    pub fn install(root: &Path) {
        ROOTS.lock().unwrap().push(key(root));
    }

    pub(super) fn take(root: &Path) -> bool {
        let root = key(root);
        let mut roots = ROOTS.lock().unwrap();
        match roots.iter().position(|path| *path == root) {
            Some(index) => {
                roots.remove(index);
                true
            }
            None => false,
        }
    }
}

tokio::task_local! {
    pub static MERGE_PHASE_SCOPE: WorktreeService;
}

pub fn verification_service() -> Option<WorktreeService> {
    MERGE_PHASE_SCOPE.try_with(Clone::clone).ok()
}

async fn shutdown_renewal(mut renewal: LeaseRenewal) {
    if let Err(error) = renewal.shutdown().await {
        tracing::warn!("merge lease renewal could not release the lease: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Mutex;

    use refact_work_core::store::CoordinationStore;
    use refact_work_core::ProjectKey;
    use uuid::Uuid;

    use crate::worktrees::types::{CreateWorktreeRequest, WorktreeMergeStrategy};

    use super::*;

    const LEASE_TTL_MS: u64 = 30_000;

    fn settings() -> CoordinationSettings {
        CoordinationSettings {
            lease_ttl_ms: LEASE_TTL_MS,
            lease_renew_interval_ms: 10_000,
            merge_lease_wait_ms: 10_000,
            merge_lease_poll_interval_ms: 10,
            ..CoordinationSettings::default()
        }
    }

    async fn lease_manager(instance: &str, project: &str) -> Arc<LeaseManager> {
        let store = Arc::new(
            CoordinationStore::open_in_memory(&settings())
                .await
                .unwrap(),
        );
        let access = store.authorize(ProjectKey::new(project));
        Arc::new(LeaseManager::new(store, access, instance, &settings()).unwrap())
    }

    async fn shared_gate(project: &str) -> (MergeGate, Arc<LeaseManager>) {
        let leases = lease_manager("engine-1", project).await;
        (MergeGate::new(leases.clone(), &settings()), leases)
    }

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|error| panic!("git {args:?}: {error}"));
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn init_repo(root: &Path) {
        std::fs::create_dir_all(root).unwrap();
        run_git(root, &["init"]);
        run_git(root, &["config", "core.autocrlf", "false"]);
        run_git(root, &["checkout", "-b", "main"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
        std::fs::write(root.join("file.txt"), "hello\n").unwrap();
        run_git(root, &["add", "file.txt"]);
        run_git(root, &["commit", "-m", "initial"]);
    }

    fn commit_file(root: &Path, file: &str, content: &str) {
        if let Some(parent) = root.join(file).parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(root.join(file), content).unwrap();
        run_git(root, &["add", file]);
        run_git(root, &["commit", "-m", &format!("add {file}")]);
    }

    async fn worktree_with_commit(
        service: &WorktreeService,
        branch: &str,
        file: &str,
        content: &str,
    ) -> (String, PathBuf) {
        let created = service
            .create_worktree(CreateWorktreeRequest {
                branch: Some(branch.to_string()),
                kind: Some("chat".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        commit_file(&created.worktree.meta.root, file, content);
        (created.worktree.meta.id, created.worktree.meta.root)
    }

    fn merge_request() -> MergeWorktreeRequest {
        MergeWorktreeRequest {
            strategy: WorktreeMergeStrategy::Squash,
            delete_after_merge: false,
            target_branch: Some("main".to_string()),
            commit_message: Some("merge under lease".to_string()),
            ..Default::default()
        }
    }

    fn verification(stage: VerificationStage, passed: bool) -> MergeVerification {
        MergeVerification {
            stage,
            command: "cargo test --lib".to_string(),
            passed,
            exit_code: Some(i32::from(!passed)),
            output_tail: String::new(),
            auto_reverted: false,
            merge_commit: None,
            revert_commit: None,
            fix_card_id: None,
            skipped_reason: None,
            revert_skipped_reason: None,
            outcome: if passed {
                VerificationOutcome::Passed
            } else {
                VerificationOutcome::CommandFailed
            },
            checks: Vec::new(),
        }
    }

    async fn nothing_verified(
        _checkout: PathBuf,
        _merge_commit: Option<String>,
    ) -> Option<MergeVerification> {
        None
    }

    #[tokio::test]
    #[serial_test::serial(coordination_metrics)]
    async fn a_merge_that_cannot_take_the_lease_fails_retryably_instead_of_blocking() {
        let project = Uuid::new_v4().to_string();
        let (holding_gate, _leases) = shared_gate(&project).await;
        let checkout = CheckoutKey::new("/repo/contended");
        let held = holding_gate.acquire(&checkout).await.unwrap();
        let impatient = MergeGate::new(
            holding_gate.leases.clone(),
            &CoordinationSettings {
                merge_lease_wait_ms: 120,
                merge_lease_poll_interval_ms: 10,
                ..settings()
            },
        );

        use crate::coordination::metrics as work_metrics;
        work_metrics::recorder().reset();
        let started = std::time::Instant::now();
        let error = impatient.acquire(&checkout).await.unwrap_err();
        let elapsed = started.elapsed();

        let explained = work_metrics::recorder().snapshot();
        let refusals = explained.explanations_for(work_metrics::Decision::MergeRefusal);
        assert_eq!(refusals.len(), 1, "the refusal was not explained");
        assert_eq!(
            refusals[0].rule, "merge_gate.lease_held_past_wait_deadline",
            "a merge refusal must name the rule that fired"
        );
        assert!(
            refusals[0]
                .inputs
                .iter()
                .any(|(name, value)| name == "reason" && value.contains("waited")),
            "a merge refusal must name the inputs that produced it: {:?}",
            refusals[0].inputs
        );

        match error {
            MergeGateError::Busy(busy) => {
                assert!(busy.retryable);
                assert_eq!(busy.checkout, "/repo/contended");
                assert_eq!(busy.lease_key, merge_lease_key(&checkout));
                assert_eq!(busy.holder_instance, "engine-1");
                assert!(busy.waited_ms >= 120, "gave up after {}ms", busy.waited_ms);
            }
            other => panic!("expected a retryable busy error, got {other}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "waiting for a busy checkout must be bounded, took {elapsed:?}"
        );
        held.release().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_concurrent_merges_into_one_checkout_both_land() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (mut gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let held_observed = Arc::new(tokio::sync::Notify::new());
        gate.held_observed = Some(held_observed.clone());
        let (first_id, _) = worktree_with_commit(&service, "refact/chat/a", "a.txt", "a\n").await;
        let (second_id, _) = worktree_with_commit(&service, "refact/chat/b", "b.txt", "b\n").await;

        let held = gate.acquire(&checkout_key(&source)).await.unwrap();
        let mut first = Box::pin(merge_under_lease(
            &gate,
            &service,
            &first_id,
            merge_request(),
            None,
            nothing_verified,
        ));
        let mut second = Box::pin(merge_under_lease(
            &gate,
            &service,
            &second_id,
            merge_request(),
            None,
            nothing_verified,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                result = first.as_mut() => panic!("merge bypassed held lease: {result:?}"),
                _ = held_observed.notified() => {}
            }
        })
        .await
        .unwrap();
        assert!(futures::poll!(second.as_mut()).is_pending());
        assert!(!source.join("a.txt").exists());
        assert!(!source.join("b.txt").exists());
        assert!(held.release().await.unwrap());
        let (first, second) = tokio::join!(first, second);

        let first = first.unwrap();
        let second = second.unwrap();
        assert!(first.response.merged, "{:?}", first.response.status);
        assert!(second.response.merged, "{:?}", second.response.status);
        assert!(source.join("a.txt").exists(), "first merge was lost");
        assert!(source.join("b.txt").exists(), "second merge was lost");
    }

    /// The required check of the target: exactly one migration may exist.
    fn one_migration() -> IntegratedCheck {
        Box::new(|tree: PathBuf, _target: TargetChecks| {
            Box::pin(async move {
                let count = std::fs::read_dir(tree.join("migrations"))
                    .map(|entries| entries.count())
                    .unwrap_or(0);
                MergeVerification {
                    stage: VerificationStage::Integrated,
                    command: "count migrations".into(),
                    passed: count == 1,
                    exit_code: Some(i32::from(count != 1)),
                    output_tail: format!("{count} migrations"),
                    auto_reverted: false,
                    merge_commit: None,
                    revert_commit: None,
                    fix_card_id: None,
                    skipped_reason: None,
                    revert_skipped_reason: None,
                    outcome: Default::default(),
                    checks: Vec::new(),
                }
            })
        })
    }

    fn protected_service(temp: &tempfile::TempDir, source: &Path) -> WorktreeService {
        crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.to_path_buf()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        )
    }

    /// A check that passes after `during` ran while it was checking.
    fn passing_after(during: impl FnOnce() + Send + 'static) -> IntegratedCheck {
        Box::new(move |_tree: PathBuf, _target: TargetChecks| {
            Box::pin(async move {
                during();
                MergeVerification {
                    stage: VerificationStage::Integrated,
                    command: "fixture".into(),
                    passed: true,
                    exit_code: Some(0),
                    output_tail: String::new(),
                    auto_reverted: false,
                    merge_commit: None,
                    revert_commit: None,
                    fix_card_id: None,
                    skipped_reason: None,
                    revert_skipped_reason: None,
                    outcome: Default::default(),
                    checks: Vec::new(),
                }
            })
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_landing_checks_uncommitted_changes_with_the_commits() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) =
            worktree_with_commit(&service, "refact/chat/dirty", "migrations/001_a.sql", "a\n")
                .await;
        std::fs::write(root.join("migrations/002_b.sql"), "b\n").unwrap();
        let outcome = land_protected(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                include_uncommitted: true,
                ..merge_request()
            },
            one_migration(),
            nothing_verified,
        )
        .await;
        match outcome {
            Err(MergeGateError::IntegratedCheckFailed(check)) => {
                assert_eq!(
                    check.output_tail, "2 migrations",
                    "the dirty file was part of the check"
                )
            }
            other => panic!("the failing uncommitted change must refuse the landing: {other:?}"),
        }
        assert!(
            !source.join("migrations").exists(),
            "nothing reached the target"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_landing_refuses_a_source_that_moved_after_its_check() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) = worktree_with_commit(
            &service,
            "refact/chat/moving",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let late = root.clone();
        let outcome = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            passing_after(move || commit_file(&late, "migrations/002_late.sql", "late\n")),
            nothing_verified,
        )
        .await;
        let error = outcome.expect_err("a source that moved during its check must not land");
        assert!(error.is_retryable());
        assert!(matches!(
            error,
            MergeGateError::StaleCheck {
                side: "Source",
                ..
            }
        ));
        assert!(
            !source.join("migrations").exists(),
            "nothing reached the target"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_landing_refuses_a_target_that_moved_during_the_check() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, _) = worktree_with_commit(
            &service,
            "refact/chat/stale-target",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let target = source.clone();
        let outcome = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            passing_after(move || commit_file(&target, "external.txt", "landed elsewhere\n")),
            nothing_verified,
        )
        .await;
        let error =
            outcome.expect_err("a target that moved during its check must not take the merge");
        assert!(error.is_retryable());
        assert!(matches!(
            error,
            MergeGateError::StaleCheck {
                side: "Target",
                ..
            }
        ));
        assert!(
            !source.join("migrations").exists(),
            "nothing reached the target"
        );
        assert!(source.join("external.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_landing_refuses_a_dirty_target_before_touching_the_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) = worktree_with_commit(
            &service,
            "refact/chat/dirty-target",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        std::fs::write(root.join("notes.txt"), "uncommitted\n").unwrap();
        let source_head = run_git(&root, &["rev-parse", "HEAD"]);
        std::fs::write(source.join("file.txt"), "target edit\n").unwrap();
        let landed = land_protected(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                include_uncommitted: true,
                ..merge_request()
            },
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap();
        assert_eq!(landed.response.status, "dirty_baseline", "{landed:?}");
        assert!(!landed.response.merged);
        assert_eq!(
            run_git(&root, &["rev-parse", "HEAD"]),
            source_head,
            "the source was not committed"
        );
        assert!(root.join("notes.txt").exists());
        assert!(!run_git(&root, &["status", "--porcelain"]).trim().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_pinned_merge_refuses_a_tree_other_than_the_checked_one() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (id, root) = worktree_with_commit(
            &service,
            "refact/chat/wrong-tree",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let target_head = run_git(&source, &["rev-parse", "main"]).trim().to_string();
        let pin = MergePin {
            source_head: run_git(&root, &["rev-parse", "HEAD"]).trim().to_string(),
            target_head: target_head.clone(),
            tree: Some("4b825dc642cb6eb9a060e54bf8d69288fbee4904".into()),
        };
        let request = MergeWorktreeRequest {
            include_uncommitted: false,
            ..merge_request()
        };
        let error = service
            .merge_worktree_pinned(&id, request, pin)
            .await
            .unwrap_err();
        assert!(error.contains("not the checked tree"), "{error}");
        assert_eq!(
            run_git(&source, &["rev-parse", "main"]).trim(),
            target_head,
            "nothing landed"
        );
        assert!(
            run_git(&source, &["status", "--porcelain"])
                .trim()
                .is_empty(),
            "the target was cleaned up"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commit_hook_cannot_add_unchecked_content_to_a_protected_landing() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, _) = worktree_with_commit(
            &service,
            "refact/chat/hooked",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let hooks = source.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        // `--no-verify` would skip only the first; the last amends the commit after it was made.
        for (name, body) in [
            ("pre-commit", "echo unchecked > hooked.txt\ngit add hooked.txt\n"),
            ("prepare-commit-msg", "echo prepared > prepared.txt\ngit add prepared.txt\n"),
            (
                "post-commit",
                "echo amended > amended.txt\ngit add amended.txt\ngit -c core.hooksPath=/dev/null commit -q --amend --no-edit\n",
            ),
        ] {
            let hook = hooks.join(name);
            std::fs::write(&hook, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let landed = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap();
        assert!(landed.response.merged, "{landed:?}");
        let files = run_git(&source, &["ls-tree", "-r", "--name-only", "main"]);
        for unchecked in ["hooked.txt", "prepared.txt", "amended.txt"] {
            assert!(
                !files.contains(unchecked),
                "the landed tree is the checked tree: {files}"
            );
            assert!(
                !source.join(unchecked).exists(),
                "no hook ran for the protected commit"
            );
        }
        assert!(files.contains("migrations/001_a.sql"), "{files}");
    }

    #[test]
    fn a_landing_policy_protects_only_the_targets_it_names() {
        let policy = "protected_targets:\n  main:\n    required_checks:\n      - cargo check\n      - ' cargo test '\n";
        assert_eq!(
            parse_target_requirements(policy, "main").unwrap(),
            vec!["cargo check", "cargo test"]
        );
        assert!(
            parse_target_requirements(policy, "feature")
                .unwrap()
                .is_empty(),
            "an unnamed target is advisory"
        );
        for broken in [
            "protected_targets:\n  main:\n    required_checks: []\n",
            "protected_targets:\n  main:\n    required_checks: ['  ']\n",
            "protected:\n  main:\n    required_checks: [cargo check]\n",
            "protected_targets: [\n",
        ] {
            assert!(
                parse_target_requirements(broken, "main").is_err(),
                "{broken}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_protected_target_holds_every_landing_to_its_own_policy() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        commit_file(
            &source,
            LANDING_POLICY_PATH,
            "protected_targets:\n  main:\n    required_checks:\n      - test -f file.txt\n",
        );
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, _) = worktree_with_commit(
            &service,
            "refact/chat/weaken",
            LANDING_POLICY_PATH,
            "protected_targets: {}\n",
        )
        .await;
        let target_head = run_git(&source, &["rev-parse", "main"]);

        let unchecked = merge_under_lease(
            &gate,
            &service,
            &id,
            merge_request(),
            None,
            nothing_verified,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            unchecked.contains("protected target") && unchecked.contains("`test -f file.txt`"),
            "{unchecked}"
        );
        assert_eq!(
            run_git(&source, &["rev-parse", "main"]),
            target_head,
            "nothing landed"
        );

        let seen = Arc::new(std::sync::Mutex::new(None));
        let observed = seen.clone();
        let check: IntegratedCheck = Box::new(move |_tree: PathBuf, target: TargetChecks| {
            *observed.lock().unwrap() = Some(target);
            Box::pin(async { verification(VerificationStage::Integrated, false) })
        });
        let refused = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            check,
            nothing_verified,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(refused, MergeGateError::IntegratedCheckFailed(_)),
            "{refused}"
        );
        let target = seen.lock().unwrap().clone().expect("the check ran");
        assert_eq!(
            target.commands,
            vec!["test -f file.txt"],
            "the target's policy, not the candidate's"
        );
        assert!(
            target.policy.starts_with(LANDING_POLICY_PATH),
            "{}",
            target.policy
        );
        assert_eq!(
            run_git(&source, &["rev-parse", "main"]),
            target_head,
            "nothing landed"
        );
        assert!(
            !run_git(&source, &["worktree", "list"]).contains("refact-integrated"),
            "the scratch checkout is gone"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tag_named_like_a_protected_target_does_not_make_it_advisory() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        run_git(&source, &["tag", "main"]);
        commit_file(
            &source,
            LANDING_POLICY_PATH,
            "protected_targets:\n  main:\n    required_checks:\n      - test -f file.txt\n",
        );
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, _) = worktree_with_commit(
            &service,
            "refact/chat/tagged",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let target_head = run_git(&source, &["rev-parse", "refs/heads/main"]);

        let refused = merge_under_lease(
            &gate,
            &service,
            &id,
            merge_request(),
            None,
            nothing_verified,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            refused.contains("protected target") && refused.contains("`test -f file.txt`"),
            "{refused}"
        );
        assert_eq!(
            run_git(&source, &["rev-parse", "refs/heads/main"]),
            target_head,
            "nothing landed"
        );

        let landed = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap();
        assert!(
            landed.response.merged,
            "the checked landing is held to the branch, not the tag: {landed:?}"
        );
        let files = run_git(
            &source,
            &["ls-tree", "-r", "--name-only", "refs/heads/main"],
        );
        assert!(files.contains("migrations/001_a.sql"), "{files}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tags_named_like_the_branches_do_not_redirect_a_protected_landing() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        commit_file(
            &source,
            LANDING_POLICY_PATH,
            "protected_targets:\n  main:\n    required_checks:\n      - test -f file.txt\n",
        );
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) = worktree_with_commit(
            &service,
            "refact/chat/tagged",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let candidate = run_git(&root, &["rev-parse", "HEAD"]);
        run_git(&source, &["tag", "main", candidate.trim()]);
        run_git(&source, &["tag", "refact/chat/tagged", "HEAD~1"]);

        let landed = land_protected(
            &gate,
            &service,
            &id,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap();
        assert!(
            landed.response.merged,
            "the landing follows the branches, not the tags: {landed:?}"
        );
        let files = run_git(
            &source,
            &["ls-tree", "-r", "--name-only", "refs/heads/main"],
        );
        assert!(files.contains("migrations/001_a.sql"), "{files}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreadable_landing_policy_refuses_before_the_source_is_touched() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        commit_file(&source, LANDING_POLICY_PATH, "protected_targets: [\n");
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) = worktree_with_commit(
            &service,
            "refact/chat/policy",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        std::fs::write(root.join("notes.txt"), "uncommitted\n").unwrap();
        let source_head = run_git(&root, &["rev-parse", "HEAD"]);
        let refused = land_protected(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                include_uncommitted: true,
                ..merge_request()
            },
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("not a valid landing policy"), "{refused}");
        assert_eq!(
            run_git(&root, &["rev-parse", "HEAD"]),
            source_head,
            "the source was not committed"
        );
        assert!(root.join("notes.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn integrated_check_allows_same_repo_worktree_creation_and_a_competing_landing() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = protected_service(&temp, &source);
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (first_id, _) = worktree_with_commit(
            &service,
            "refact/chat/race-a",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        let (entered, check_started) = tokio::sync::oneshot::channel();
        let (resume, proceed) = tokio::sync::oneshot::channel();
        let paused_check: IntegratedCheck = Box::new(move |tree, target| {
            Box::pin(async move {
                entered.send(tree.clone()).unwrap();
                proceed.await.unwrap();
                one_migration()(tree, target).await
            })
        });
        let first = land_protected(
            &gate,
            &service,
            &first_id,
            merge_request(),
            paused_check,
            nothing_verified,
        );
        tokio::pin!(first);
        let (scratch, winner) = {
            let competing = async {
                let scratch = check_started.await.unwrap();
                let (second_id, _) = worktree_with_commit(
                    &service,
                    "refact/chat/race-b",
                    "migrations/001_b.sql",
                    "b\n",
                )
                .await;
                let winner = land_protected(
                    &gate,
                    &service,
                    &second_id,
                    merge_request(),
                    one_migration(),
                    nothing_verified,
                )
                .await
                .unwrap();
                (scratch, winner)
            };
            tokio::select! {
                result = &mut first => panic!("the first check is paused: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(10), competing) => {
                    result.expect("worktree creation and landing must not wait for the paused check")
                }
            }
        };
        assert!(winner.response.merged);
        assert!(winner.pre_merge.unwrap().passed);
        resume.send(()).unwrap();
        let stale = first
            .await
            .expect_err("the earlier check must not authorize a stale landing");
        assert!(matches!(
            stale,
            MergeGateError::StaleCheck {
                side: "Target",
                ..
            }
        ));
        assert!(!scratch.exists(), "the scratch checkout was not removed");
        assert_eq!(
            std::fs::read_dir(source.join("migrations"))
                .unwrap()
                .count(),
            1
        );

        let retry = land_protected(
            &gate,
            &service,
            &first_id,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await;
        match retry {
            Err(MergeGateError::IntegratedCheckFailed(check)) => {
                assert_eq!(check.output_tail, "2 migrations");
            }
            other => panic!("the retry must check on top of the winning landing: {other:?}"),
        }
        assert_eq!(
            std::fs::read_dir(source.join("migrations"))
                .unwrap()
                .count(),
            1
        );
    }

    /// Release gate 2, headless: a candidate that arrives first but fails its check on the
    /// integrated tree does not win; the later candidate that passes lands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_gate_a_failing_first_arrival_loses_to_a_later_passing_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (failing, failing_root) = worktree_with_commit(
            &service,
            "refact/chat/early-bad",
            "migrations/001_a.sql",
            "a\n",
        )
        .await;
        commit_file(&failing_root, "migrations/002_a.sql", "a2\n");
        let (passing, _) = worktree_with_commit(
            &service,
            "refact/chat/late-good",
            "migrations/001_b.sql",
            "b\n",
        )
        .await;
        let target_head = run_git(&source, &["rev-parse", "main"]);

        let refused = land_protected(
            &gate,
            &service,
            &failing,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(refused, MergeGateError::IntegratedCheckFailed(_)),
            "{refused}"
        );
        assert_eq!(
            run_git(&source, &["rev-parse", "main"]),
            target_head,
            "the failing arrival changed nothing"
        );

        let landed = land_protected(
            &gate,
            &service,
            &passing,
            merge_request(),
            one_migration(),
            nothing_verified,
        )
        .await
        .unwrap();
        assert!(landed.response.merged, "{landed:?}");
        let files = run_git(&source, &["ls-tree", "-r", "--name-only", "main"]);
        assert!(files.contains("migrations/001_b.sql"), "{files}");
        assert!(!files.contains("migrations/001_a.sql"), "{files}");
    }

    #[tokio::test]
    async fn a_dirty_target_checkout_refuses_the_merge_and_the_user_changes_survive() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) =
            worktree_with_commit(&service, "refact/chat/dirty", "merged.txt", "merged\n").await;
        std::fs::write(source.join("file.txt"), "user was editing this\n").unwrap();
        std::fs::write(source.join("scratch.txt"), "untracked work\n").unwrap();

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            None,
            nothing_verified,
        )
        .await
        .unwrap();

        assert!(!outcome.response.merged);
        assert_eq!(outcome.response.status, "dirty_baseline");
        let baseline = outcome.refused_dirty_baseline().expect("dirty baseline");
        assert_eq!(baseline.branch.as_deref(), Some("main"));
        assert_eq!(baseline.unstaged_count, 1);
        assert_eq!(baseline.untracked_count, 1);
        assert_eq!(
            std::fs::read_to_string(source.join("file.txt")).unwrap(),
            "user was editing this\n",
            "the merge trampled uncommitted user work"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("scratch.txt")).unwrap(),
            "untracked work\n"
        );
        assert!(!source.join("merged.txt").exists(), "nothing may be merged");
        assert!(run_git(&source, &["stash", "list"]).trim().is_empty());
        assert!(worktree_root.exists(), "a refused merge keeps its worktree");
        assert!(outcome.source_preserved());
    }

    #[tokio::test]
    async fn an_acknowledged_dirty_baseline_merges_and_restores_the_user_changes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, _) =
            worktree_with_commit(&service, "refact/chat/ack", "merged.txt", "merged\n").await;
        std::fs::write(source.join("scratch.txt"), "untracked work\n").unwrap();

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                acknowledge_dirty_baseline: true,
                ..merge_request()
            },
            None,
            nothing_verified,
        )
        .await
        .unwrap();

        assert!(outcome.response.merged, "{}", outcome.response.status);
        assert!(outcome.refused_dirty_baseline().is_none());
        assert!(source.join("merged.txt").exists());
        assert_eq!(
            std::fs::read_to_string(source.join("scratch.txt")).unwrap(),
            "untracked work\n",
            "acknowledged dirt is restored, never discarded"
        );
    }

    #[tokio::test]
    async fn lease_lost_after_an_applied_merge_is_a_warning_not_an_error() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, root) =
            worktree_with_commit(&service, "refact/chat/late-loss", "merged.txt", "merged\n").await;
        std::fs::write(source.join("scratch.txt"), "untracked work\n").unwrap();
        post_apply_fault::install(&source);

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                acknowledge_dirty_baseline: true,
                delete_after_merge: true,
                ..merge_request()
            },
            None,
            nothing_verified,
        )
        .await
        .expect("an applied merge is never reported as an error");

        assert!(outcome.response.merged, "{}", outcome.response.status);
        assert!(
            outcome
                .response
                .warnings
                .iter()
                .any(|warning| warning.contains("injected lease loss")),
            "{:?}",
            outcome.response.warnings
        );
        assert!(source.join("merged.txt").exists());
        assert_eq!(
            std::fs::read_to_string(source.join("scratch.txt")).unwrap(),
            "untracked work\n"
        );
        assert!(outcome.cleanup.is_none(), "source cleanup needs authority");
        assert!(root.exists());
    }

    #[tokio::test]
    async fn post_merge_verification_is_reported_apart_from_the_pre_merge_result() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) =
            worktree_with_commit(&service, "refact/chat/verify", "feature.txt", "feature\n").await;
        let verified_tree = Arc::new(Mutex::new(Vec::new()));
        let seen = verified_tree.clone();

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            Some(verification(VerificationStage::PreMerge, true)),
            |checkout: PathBuf, _merge_commit: Option<String>| async move {
                seen.lock()
                    .unwrap()
                    .push(checkout.join("feature.txt").exists());
                Some(verification(VerificationStage::PostMerge, false))
            },
        )
        .await
        .unwrap();

        assert!(outcome.response.merged);
        assert_eq!(
            verified_tree.lock().unwrap().as_slice(),
            [true],
            "reverification must run against the merged tree"
        );
        assert!(outcome.pre_merge.as_ref().is_some_and(|pre| pre.passed));
        assert!(outcome
            .post_merge
            .as_ref()
            .is_some_and(|post| !post.passed && post.stage == VerificationStage::PostMerge));
        assert!(
            !outcome.merged_tree_verified(),
            "a pre-merge pass must never read as a post-merge pass"
        );
        assert!(
            worktree_root.exists() && outcome.source_preserved(),
            "a failed reverification keeps the source worktrees on disk"
        );
    }

    #[tokio::test]
    async fn infrastructure_verification_failure_preserves_source_without_auto_revert() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) = worktree_with_commit(
            &service,
            "refact/chat/infrastructure",
            "feature.txt",
            "feature\n",
        )
        .await;

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            None,
            |_checkout, _merge_commit| async {
                Some(MergeVerification {
                    stage: VerificationStage::PostMerge,
                    command: "cargo test".into(),
                    passed: false,
                    exit_code: None,
                    output_tail: "runner unavailable".into(),
                    auto_reverted: false,
                    merge_commit: None,
                    revert_commit: None,
                    fix_card_id: None,
                    skipped_reason: None,
                    revert_skipped_reason: Some("verification infrastructure failed".into()),
                    outcome: VerificationOutcome::InfrastructureFailed,
                    checks: Vec::new(),
                })
            },
        )
        .await
        .unwrap();

        let verification = outcome.post_merge.as_ref().unwrap();
        assert_eq!(
            verification.outcome,
            VerificationOutcome::InfrastructureFailed
        );
        assert_eq!(verification.output_tail, "runner unavailable");
        assert!(!verification.auto_reverted);
        assert!(worktree_root.exists());
        assert!(outcome.source_preserved());
        assert!(source.join("feature.txt").exists());
    }

    #[tokio::test]
    async fn a_verified_merge_is_the_only_one_that_retires_its_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) =
            worktree_with_commit(&service, "refact/chat/green", "green.txt", "green\n").await;

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            None,
            |_checkout: PathBuf, _merge_commit: Option<String>| async move {
                Some(verification(VerificationStage::PostMerge, true))
            },
        )
        .await
        .unwrap();

        assert!(outcome.merged_tree_verified());
        assert!(outcome.cleanup.is_some_and(|cleanup| cleanup.deleted));
        assert!(!worktree_root.exists());
    }

    #[tokio::test]
    async fn post_merge_revalidation_runs_fresh_evidence_against_the_merged_tree() {
        use crate::chat::evidence::{
            EvidenceContext, EvidenceDefaults, EvidenceRunner, EvidenceService, SpecAuthority,
            VerificationSpec,
        };
        use crate::chat::evidence_cache::{
            execute_cached, revalidate_merged_tree, test_cache, CacheMode, MergedTreeRevalidation,
        };
        use crate::chat::verify_cmd::VerifyCommandPolicy;
        use crate::tasks::types::{VerificationOutcome, VerificationResult};

        struct FixedRunner {
            exit_code: i32,
            seen: Arc<Mutex<Vec<PathBuf>>>,
        }

        #[async_trait::async_trait]
        impl EvidenceRunner for FixedRunner {
            async fn run(
                &mut self,
                worktree: &Path,
                spec: &VerificationSpec,
            ) -> VerificationResult {
                self.seen.lock().unwrap().push(worktree.to_path_buf());
                VerificationResult {
                    command: spec.command.clone(),
                    exit_code: Some(self.exit_code),
                    passed: self.exit_code == 0,
                    output_tail: "merged tree output".to_string(),
                    outcome: match self.exit_code {
                        0 => VerificationOutcome::Passed,
                        _ => VerificationOutcome::CommandFailed,
                    },
                    from_cache: false,
                    executed_at: None,
                }
            }
        }

        fn contract() -> VerificationSpec {
            let mut spec = VerificationSpec::propose(
                "T-1#0",
                "cargo test --lib",
                SpecAuthority::CardInstructions,
                &EvidenceDefaults {
                    timeout_secs: 60,
                    output_cap_bytes: 4_000,
                },
            );
            spec.cache.deterministic_inputs = vec!["feature.txt".to_string()];
            spec
        }

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) = worktree_with_commit(
            &service,
            "refact/chat/revalidate",
            "feature.txt",
            "feature\n",
        )
        .await;
        let cache = test_cache();

        let branch_service = crate::chat::evidence::EvidenceService::new(
            VerifyCommandPolicy::permissive(),
            crate::chat::evidence::EvidenceContext {
                worktree: worktree_root.clone(),
                commit: None,
                scope: "T-1".to_string(),
            },
        );
        let mut green = FixedRunner {
            exit_code: 0,
            seen: Arc::new(Mutex::new(Vec::new())),
        };
        let branch_evidence = execute_cached(
            &branch_service,
            &cache,
            contract(),
            &mut green,
            CacheMode::Replay,
            1_000,
        )
        .await;
        assert!(
            branch_evidence.verdict.is_passed(),
            "the branch proved itself green"
        );

        let checkouts = Arc::new(Mutex::new(Vec::new()));
        let seen = checkouts.clone();
        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            Some(verification(VerificationStage::PreMerge, true)),
            |checkout: PathBuf, merge_commit: Option<String>| async move {
                let service = EvidenceService::new(
                    VerifyCommandPolicy::permissive(),
                    EvidenceContext {
                        worktree: checkout.clone(),
                        commit: merge_commit,
                        scope: "T-1".to_string(),
                    },
                );
                let mut red = FixedRunner {
                    exit_code: 1,
                    seen,
                };
                let cache = test_cache();
                match revalidate_merged_tree(&service, vec![contract()], &cache, &mut red).await {
                    MergedTreeRevalidation::Ran(records) => {
                        let record = records.last()?;
                        Some(MergeVerification {
                            stage: VerificationStage::PostMerge,
                            command: record.command.clone(),
                            passed: record.verdict.is_passed(),
                            exit_code: record.exit_code,
                            output_tail: record.output_tail.clone(),
                            auto_reverted: false,
                            merge_commit: None,
                            revert_commit: None,
                            fix_card_id: None,
                            skipped_reason: None,
                            revert_skipped_reason: None,
                            outcome: if record.verdict.is_passed() {
                                VerificationOutcome::Passed
                            } else if record.verdict
                                == crate::chat::evidence::EvidenceVerdict::Failed
                            {
                                VerificationOutcome::CommandFailed
                            } else {
                                VerificationOutcome::InfrastructureFailed
                            },
                            checks: Vec::new(),
                        })
                    }
                    MergedTreeRevalidation::NoContract | MergedTreeRevalidation::Refused(_) => None,
                }
            },
        )
        .await
        .unwrap();

        assert!(outcome.response.merged);
        assert_eq!(
            checkouts.lock().unwrap().as_slice(),
            [dunce::canonicalize(&source).unwrap()],
            "revalidation must execute against the merged checkout, not the branch worktree"
        );
        let post_merge = outcome
            .post_merge
            .as_ref()
            .expect("the merged tree is verified");
        assert_eq!(post_merge.stage, VerificationStage::PostMerge);
        assert!(
            !post_merge.passed,
            "a cached green branch result must never stand in for the merged tree"
        );
        assert_eq!(post_merge.exit_code, Some(1));
        assert!(outcome.pre_merge.as_ref().is_some_and(|pre| pre.passed));
        assert!(!outcome.merged_tree_verified());
        assert!(
            worktree_root.exists() && outcome.source_preserved(),
            "a failed reverification keeps the source worktree on disk"
        );
    }

    #[tokio::test]
    async fn a_conflicting_merge_reports_its_files_and_preserves_both_worktrees() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("repo");
        init_repo(&source);
        let service = crate::worktrees::service::fenced_service(
            WorktreeService::new(temp.path().join("cache"), source.clone()).unwrap(),
            Arc::new(crate::tool_jobs::scope::ScopeCoordinator::default()),
        );
        let (gate, _leases) = shared_gate(&Uuid::new_v4().to_string()).await;
        let (id, worktree_root) =
            worktree_with_commit(&service, "refact/chat/conflict", "file.txt", "agent side\n")
                .await;
        commit_file(&source, "file.txt", "target side\n");

        let outcome = merge_under_lease(
            &gate,
            &service,
            &id,
            MergeWorktreeRequest {
                delete_after_merge: true,
                ..merge_request()
            },
            None,
            nothing_verified,
        )
        .await
        .unwrap();

        assert!(!outcome.response.merged);
        assert_eq!(outcome.response.status, "conflict");
        let conflict = outcome.conflict().expect("conflict state");
        assert_eq!(conflict.files, vec!["file.txt".to_string()]);
        assert!(
            !conflict.merge_in_progress,
            "conflicts are never left half-applied"
        );
        assert!(outcome.post_merge.is_none());
        assert!(worktree_root.exists() && outcome.source_preserved());
        assert_eq!(
            std::fs::read_to_string(source.join("file.txt")).unwrap(),
            "target side\n"
        );
    }
}
