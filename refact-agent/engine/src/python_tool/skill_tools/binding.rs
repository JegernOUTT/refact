//! Run-local skill-tool binding: which skill tools and skill-source helpers a run may use. The
//! Python tool runtime's dispatch of those calls is in `refact-python-tool`.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use refact_chat_api::{ActiveSkill, ThreadParams};
use refact_python_catalog::{
    PYTHON_TOOL_NAME, SKILL_DIAGNOSE, SKILL_ENABLE, SKILL_INSPECT, SKILL_INSTALL, SKILL_SEARCH,
    SKILL_UPDATE, SKILL_TOOL_CALL, SKILL_TOOL_SEARCH,
};
use refact_runtime_api::ToolCatalogSnapshot;
use tokio::sync::Mutex;

use super::{
    inventory::{valid_skill_id, ActiveSkillRevision, AuthorizedSkillTools},
    SkillToolError as Error,
};
use crate::{
    agents::tool_authority::authorize_tool,
    app_state::AppState,
    at_commands::at_commands::AtCommandsContext,
    chat::types::ChatSession,
    ext::skill_activation::{self, Activation},
    worktrees::scope::ExecutionScope,
};

const MAX_ID_BYTES: usize = 280;

/// Reserve only the exact helpers and the disjoint, qualified manifest grammar.
/// In particular, do not reserve a guessed provider alias or an unqualified name.
pub fn is_skill_helper(name: &str) -> bool {
    matches!(
        name,
        SKILL_TOOL_SEARCH
            | SKILL_TOOL_CALL
            | SKILL_SEARCH
            | SKILL_DIAGNOSE
            | SKILL_INSPECT
            | SKILL_ENABLE
            | SKILL_INSTALL
            | SKILL_UPDATE
    )
}

pub fn is_skill_only_name(name: &str) -> bool {
    if is_skill_helper(name) {
        return true;
    }
    name.len() <= MAX_ID_BYTES
        && name.split_once('/').is_some_and(|(pack, tool)| {
            valid_skill_id(pack)
                && tool
                    .parse::<refact_skills::tool_manifest::SkillToolId>()
                    .is_ok()
        })
}

#[derive(Default)]
pub struct RunSkillTools {
    pub packs: Vec<BoundPack>,
    pub session: Option<std::sync::Weak<Mutex<ChatSession>>>,
}

pub struct BoundPack {
    pub pin: ActiveSkill,
    pub tools: AuthorizedSkillTools,
}

pub struct Authority<'a> {
    pub app: &'a AppState,
    pub ccx: &'a Arc<Mutex<AtCommandsContext>>,
    pub chat: &'a str,
    pub catalog: Option<&'a ToolCatalogSnapshot>,
    pub allowed_tools: &'a [String],
    pub project: &'a Path,
    pub run_model: &'a str,
}

pub type Live = (Arc<Mutex<ChatSession>>, ThreadParams, Option<PathBuf>);

impl Authority<'_> {
    pub async fn live(&self) -> Result<Live, Error> {
        let blocked = || {
            Error::Denied("skill tools require Code Mode in an unrestricted top-level chat".into())
        };
        let run_scope = {
            let context = self.ccx.lock().await;
            if context.chat_id != self.chat
                || context.root_chat_id != self.chat
                || context.subchat_depth != 0
                || context.background_agent_id.is_some()
                || context.child_tool_ceiling.is_some()
                || context.local_subchat_history.is_some()
            {
                return Err(blocked());
            }
            context.execution_scope.clone()
        };
        if !self.allowed_tools.is_empty()
            || crate::tools::tools_list::chat_has_parent_agent(self.app, self.chat).await
            || self.catalog.is_none()
        {
            return Err(blocked());
        }
        let session = self
            .app
            .chat
            .sessions
            .committed_session(self.chat)
            .ok_or_else(blocked)?;
        let (mut thread, model_override) = {
            let live = session.lock().await;
            if live.closed
                || !live.active_command.allowed_tools.is_empty()
                || matches!(
                    live.thread.link_type.as_deref(),
                    Some("subagent" | "delegate" | "task_agent")
                )
                || live
                    .thread
                    .task_meta
                    .as_ref()
                    .is_some_and(|meta| matches!(meta.role.as_str(), "agent" | "agents"))
            {
                return Err(blocked());
            }
            (
                live.thread.clone(),
                live.active_command.model_override.clone(),
            )
        };
        let scope = ExecutionScope::from_thread(&thread);
        if scope != run_scope {
            return Err(Error::Stale);
        }
        let project = match &scope {
            Some(scope) => {
                scope.ensure_active_root().map_err(|_| Error::Stale)?;
                scope.effective_root().to_owned()
            }
            None => crate::files_correction::get_active_project_path(self.app.gcx.clone())
                .await
                .ok_or(Error::Stale)?,
        };
        let model =
            crate::chat::effective_generation_model(&thread.model, model_override.as_deref());
        if !model.is_empty() && model != self.run_model {
            return Err(blocked());
        }
        // An unconfigured thread can get its concrete model at generation time.
        thread.model = self.run_model.to_owned();
        if project != self.project
            || !crate::chat::compute_code_mode_status(self.app, &thread, None)
                .await
                .is_some_and(|status| status.active)
        {
            return Err(blocked());
        }
        authorize_tool(self.ccx, self.catalog, self.allowed_tools, PYTHON_TOOL_NAME)
            .await
            .map_err(Error::Denied)?;
        Ok((
            session,
            thread,
            scope.map(|scope| scope.effective_root().to_owned()),
        ))
    }
}

pub fn identity(
    activation: &Activation,
    chat: &str,
    checkout: Option<PathBuf>,
) -> Option<ActiveSkillRevision> {
    Some(ActiveSkillRevision {
        chat_id: chat.into(),
        checkout,
        skill_id: match activation.temporary_snapshot {
            Some(snapshot) => format!(
                "temporary-{}:{}",
                snapshot.simple(),
                activation.pin.id.strip_prefix("temporary:")?
            ),
            None => activation.pin.id.clone(),
        },
        canonical_root: activation.companion_dir.clone()?,
        skill_sha256: activation.raw_sha256,
    })
}

impl RunSkillTools {
    pub async fn bind(authority: Authority<'_>) -> Self {
        let Ok((session, thread, checkout)) = authority.live().await else {
            return Self::default();
        };
        let owner = Some(Arc::downgrade(&session));
        if !thread.allow_skills_tools {
            return Self {
                packs: Vec::new(),
                session: owner,
            };
        }
        let candidates: Vec<_> = {
            let live = session.lock().await;
            live.active_skill_instances
                .iter()
                .filter(|activation| {
                    activation.pin.origin != refact_chat_api::SkillActivationOrigin::BuiltinStartup
                })
                .take(skill_activation::MAX_ACTIVE_SKILLS)
                .filter(|activation| {
                    live.thread
                        .active_skills
                        .as_ref()
                        .is_some_and(|pins| pins.contains(&activation.pin))
                })
                .filter(|activation| activation.fork_agent.is_none())
                .filter_map(|activation| {
                    let active = identity(activation, authority.chat, checkout.clone())?;
                    Some((activation.pin.clone(), active))
                })
                .collect()
        };
        let mut packs = Vec::new();
        for (pin, active) in candidates {
            let grant = if pin
                .id
                .starts_with(crate::ext::temporary_skills::SKILL_PREFIX)
            {
                crate::ext::temporary_skills::tool_grant(&*session.lock().await, &pin, &active)
            } else {
                authority
                    .app
                    .python_tool
                    .skill_tool_grants
                    .for_active(&active)
            };
            let Some((grant, lifetime)) = grant else {
                continue;
            };
            let Ok(resolved) =
                skill_activation::resolve_chat_pin(authority.app, &session, &pin).await
            else {
                continue;
            };
            if identity(&resolved, authority.chat, checkout.clone()).as_ref() != Some(&active) {
                continue;
            }
            let Ok(tools) = AuthorizedSkillTools::bind(active, grant, lifetime).await else {
                continue;
            };
            packs.push(BoundPack {
                pin,
                tools,
            });
        }
        Self {
            packs,
            session: owner,
        }
    }

    pub fn discovery_bound(&self) -> bool {
        self.session.is_some()
    }

    pub fn is_bound(&self) -> bool {
        !self.packs.is_empty()
    }

    pub fn project_catalog(&self, catalog: &mut refact_python_catalog::PythonCatalog) {
        if self.discovery_bound() {
            catalog.bind_skill_source_helpers();
        }
        if self.is_bound() {
            catalog.bind_skill_tool_helpers();
        }
    }
}
