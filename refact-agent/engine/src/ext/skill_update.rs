//! One receipt-driven upstream staging and commit path for the Skills UI and Code Mode.
use std::path::{Path, PathBuf};

use refact_skills::{
    install_plan::{self, StagedSkill, UpdatePlan},
    provenance::{InstallScope, InstalledSkillId, UpdateTracking},
    staged_review::ReviewChange,
};
use serde::{Deserialize, Serialize};

use super::{
    extensions_marketplace::{self as market, ApproveSkillRequest},
    skill_review::{self as review, InstalledBaseline, SnapshotReview, StagedInstall},
    skill_sources::{self, SourceContext},
};
use crate::app_state::AppState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateRequest {
    pub skill_id: String,
    pub scope: InstallScope,
}

fn scope_name(scope: InstallScope) -> &'static str {
    match scope {
        InstallScope::Local => "local",
        InstallScope::Global => "global",
    }
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum UpdateStatus {
    NoTrackedSource,
    UpstreamUnavailable {
        message: String,
    },
    Current,
    Pinned,
    UpdateAvailable {
        stage_id: uuid::Uuid,
        review: Box<SnapshotReview>,
    },
    Cancelled,
    Updated {
        scope: String,
        file_path: String,
        name: String,
    },
}

pub(crate) struct Target {
    base: PathBuf,
    id: InstalledSkillId,
    prior: InstalledBaseline,
}

pub(crate) async fn target(
    app: &AppState,
    project: &Path,
    req: UpdateRequest,
) -> Result<Option<Target>, String> {
    let id = InstalledSkillId::new(req.scope, req.skill_id).map_err(|e| e.to_string())?;
    let base = market::skill_install_base(app, project, scope_name(req.scope))?;
    let Some(prior) = review::read_baseline(&base, id.name()).await? else {
        return Ok(None);
    };
    let Some(receipt) = &prior.receipt else {
        return Ok(None);
    };
    if receipt.id() != &id {
        return Err("Installed receipt does not belong to the selected skill and scope".into());
    }
    Ok(Some(Target {
        base,
        id,
        prior,
    }))
}

impl Target {
    pub(crate) fn remote_source(&self) -> Option<&str> {
        skill_sources::tracked_network_source(self.prior.receipt.as_ref()?.requested())
    }

    pub(crate) async fn stage(self, context: SourceContext<'_>) -> Result<UpdateStatus, String> {
        let local = review::installed_snapshot(&self.prior.tree)?;
        let installed = self.prior.receipt.as_ref().expect("target has provenance");
        let baseline = install_plan::prepare_update(&self.id, Some(installed), Some(&local))
            .map_err(|e| format!("Invalid installed skill baseline: {e:?}"))?;
        let selector = baseline.selector();
        let unavailable = |message: String| {
            Ok(UpdateStatus::UpstreamUnavailable {
                message,
            })
        };
        let upstream = match context.resolve_tracked(&selector).await {
            Ok(pack) => pack,
            Err(e) => return unavailable(e.to_string()),
        };
        let pack = upstream.pack;
        if pack.metadata.name != self.id.name() || (!cfg!(unix) && !pack.executable.is_empty()) {
            return unavailable(
                "Upstream pack does not match the installed identity or host".into(),
            );
        }
        if let Some(bytes) = pack
            .files
            .get(refact_skills::staged_review::TOOL_MANIFEST_PATH)
        {
            let manifest = match refact_skills::tool_manifest::SkillToolManifest::parse(bytes) {
                Ok(manifest) => manifest,
                Err(e) => return unavailable(format!("Invalid upstream tool manifest: {e}")),
            };
            if manifest
                .inventory()
                .iter()
                .any(|tool| !pack.files.contains_key(&tool.entrypoint))
            {
                return unavailable("Upstream tool manifest references a missing file".into());
            }
        }
        let mut snapshot = match review::describe(
            &pack,
            &upstream.origin,
            Some(&self.prior.tree),
            upstream.public_preview,
        ) {
            Ok(snapshot) => snapshot,
            Err(e) => return unavailable(e),
        };
        let staged = match review::pack_snapshot(&pack).and_then(|tree| {
            StagedSkill::new(selector, upstream.revision, tree).map_err(|e| e.to_string())
        }) {
            Ok(staged) => staged,
            Err(e) => return unavailable(e),
        };
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        let plan = match baseline.plan(&staged, now.max(installed.updated_at_ms())) {
            UpdatePlan::Unchanged => {
                return Ok(
                    if installed.requested().tracking() == UpdateTracking::Pinned {
                        UpdateStatus::Pinned
                    } else {
                        UpdateStatus::Current
                    },
                )
            }
            UpdatePlan::Conflict(reason) => {
                return unavailable(format!(
                    "Upstream does not match tracked provenance: {reason:?}"
                ))
            }
            UpdatePlan::Replace(plan) => *plan,
        };
        if let ReviewChange::Update {
            destructive,
            removed_files,
            ..
        } = &mut snapshot.report.change
        {
            // SK-18 already lists removed files. Include explicit directories being removed, too.
            *removed_files = plan.changes.removed.clone();
            *destructive |= !removed_files.is_empty();
        }
        snapshot.installed_revision = Some(installed.resolved().clone());
        snapshot.destination = Some(review::ReviewDestination {
            scope: scope_name(self.id.scope()).into(),
            path: self.base.join("skills").join(self.id.name()),
        });
        let stage = StagedInstall::for_update(pack, &snapshot, self.base, self.prior, plan)?;
        let stage_id = context.app.integrations.skill_review_stages.put(stage)?;
        Ok(UpdateStatus::UpdateAvailable {
            stage_id,
            review: Box::new(snapshot),
        })
    }
}

pub(crate) async fn decide(
    app: &AppState,
    approval: ApproveSkillRequest,
    confirmed: bool,
) -> Result<UpdateStatus, String> {
    let stage =
        app.integrations
            .skill_review_stages
            .take(approval.stage_id, &approval.digest, true)?;
    if !confirmed {
        return Ok(UpdateStatus::Cancelled);
    }
    let result = market::promote_skill(app, stage).await?;
    Ok(UpdateStatus::Updated {
        scope: result.scope,
        file_path: result.file_path,
        name: result.name,
    })
}
