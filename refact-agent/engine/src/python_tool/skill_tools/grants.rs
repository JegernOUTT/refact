//! Host-owned trust. Neither skill files nor tool arguments can create grants.
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::inventory::{ActiveSkillRevision, Revision, SkillToolGrant};

const MAX_GRANTS: usize = 64;
const MAX_CONFIG_BYTES: usize = 64 * 1024;
const ENV: &str = "REFACT_SKILL_TOOL_GRANTS_JSON";

#[derive(Clone)]
struct Grant {
    record: SkillToolGrant,
    lifetime: CancellationToken,
}

/// Each temporary grant has its own revocation token, and is looked up by the
/// trusted active identity, never by a model-provided ID. There is no wire setter.
#[derive(Default)]
pub(crate) struct SkillToolGrants {
    operator: OnceLock<Vec<Grant>>,
    temporary: Mutex<Vec<Grant>>,
}

impl SkillToolGrants {
    /// Internal entry point for a trusted temporary snapshot owner. The owner
    /// must cancel `lifetime` at expiry/revocation, even if no run is active.
    #[allow(dead_code)] // used by integration fixtures; no user-facing trust setter
    pub(crate) fn allow_temporary(
        &self,
        record: SkillToolGrant,
        lifetime: CancellationToken,
    ) -> bool {
        let mut grants = self.temporary.lock().unwrap();
        if lifetime.is_cancelled() {
            return false;
        }
        if let Some(pos) = grants
            .iter()
            .position(|grant| same_scope(&grant.record.active, &record.active))
        {
            grants.remove(pos).lifetime.cancel();
        } else if grants.len() == MAX_GRANTS {
            // Keep revoked slots as tombstones instead of falling back to operator trust.
            return false;
        }
        if let Some(operator) = self.operator.get() {
            for old in operator
                .iter()
                .filter(|g| same_scope(&g.record.active, &record.active))
            {
                old.lifetime.cancel();
            }
        }
        grants.push(Grant {
            record,
            lifetime,
        });
        true
    }

    pub(crate) fn revoke_root(&self, root: &std::path::Path) {
        let temporary = self.temporary.lock().unwrap();
        for grant in temporary.iter().chain(self.operator_grants()) {
            if grant.record.active.canonical_root == root {
                grant.lifetime.cancel();
            }
        }
    }

    pub(super) fn for_active(
        &self,
        active: &ActiveSkillRevision,
    ) -> Option<(SkillToolGrant, CancellationToken)> {
        let temporary = self.temporary.lock().unwrap();
        if let Some(grant) = temporary
            .iter()
            .find(|grant| same_scope(&grant.record.active, active))
        {
            return matching(grant, active);
        }
        self.operator_grants()
            .iter()
            .find_map(|grant| matching(grant, active))
    }

    fn operator_grants(&self) -> &[Grant] {
        self.operator.get_or_init(|| {
            let Ok(config) = std::env::var(ENV) else {
                return Vec::new();
            };
            match parse(&config) {
                Some(grants) => grants,
                None => {
                    tracing::warn!("invalid operator skill tool grants; no grants loaded");
                    Vec::new()
                }
            }
        })
    }
}

fn same_scope(a: &ActiveSkillRevision, b: &ActiveSkillRevision) -> bool {
    a.chat_id == b.chat_id && a.checkout == b.checkout && a.skill_id == b.skill_id
}

fn matching(
    grant: &Grant,
    active: &ActiveSkillRevision,
) -> Option<(SkillToolGrant, CancellationToken)> {
    (&grant.record.active == active && !grant.lifetime.is_cancelled())
        .then(|| (grant.record.clone(), grant.lifetime.child_token()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    chat_id: String,
    checkout: Option<PathBuf>,
    skill_id: String,
    canonical_root: PathBuf,
    skill_sha256: String,
    manifest_sha256: String,
    entrypoints: BTreeMap<String, String>,
}

fn parse(config: &str) -> Option<Vec<Grant>> {
    fn digest(hex: &str) -> Option<Revision> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(hex, &mut bytes).ok()?;
        Some(bytes)
    }
    if config.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let records = serde_json::from_str::<Vec<Record>>(config).ok()?;
    if records.len() > MAX_GRANTS {
        return None;
    }
    let mut grants = Vec::<Grant>::with_capacity(records.len());
    for r in records {
        let active = ActiveSkillRevision {
            chat_id: r.chat_id,
            checkout: r.checkout,
            skill_id: r.skill_id,
            canonical_root: r.canonical_root,
            skill_sha256: digest(&r.skill_sha256)?,
        };
        if grants.iter().any(|g| same_scope(&g.record.active, &active)) {
            return None;
        }
        let record = SkillToolGrant {
            active,
            manifest_sha256: digest(&r.manifest_sha256)?,
            entrypoints: r
                .entrypoints
                .into_iter()
                .map(|(path, sha)| Some((path, digest(&sha)?)))
                .collect::<Option<_>>()?,
        };
        grants.push(Grant {
            record,
            lifetime: CancellationToken::new(),
        });
    }
    Some(grants)
}
