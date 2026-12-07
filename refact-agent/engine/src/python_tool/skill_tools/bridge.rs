//! Run-local lazy discovery and dispatch. No native catalog or alias lookup.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use refact_chat_api::{ActiveSkill, PythonCallStatus, ThreadParams};
use refact_python_catalog::{
    PYTHON_TOOL_NAME, SKILL_DIAGNOSE, SKILL_ENABLE, SKILL_INSPECT, SKILL_INSTALL, SKILL_SEARCH,
    SKILL_UPDATE,
    SKILL_TOOL_CALL, SKILL_TOOL_SEARCH,
};
use refact_python_kernel::{
    convert::{fits_result, json_size, result_nodes_for},
    protocol::HostResult,
};
use refact_runtime_api::ToolCatalogSnapshot;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::{
    inventory::{valid_skill_id, ActiveSkillRevision, AuthorizedSkillTools},
    SkillToolError as Error,
};
use crate::{
    app_state::AppState,
    at_commands::at_commands::AtCommandsContext,
    chat::types::ChatSession,
    ext::skill_activation::{self, Activation},
    worktrees::scope::ExecutionScope,
};
use crate::python_tool::{
    dispatcher::{authorize_tool, NestedDispatcher, NestedOutcome},
    envelope::preview,
};

const MAX_RESULTS: usize = 16;
const MAX_SEARCH_BYTES: usize = 32 * 1024;
const MAX_QUERY_BYTES: usize = 256;
const MAX_ID_BYTES: usize = 280;

/// Reserve only the exact helpers and the disjoint, qualified manifest grammar.
/// In particular, do not reserve a guessed provider alias or an unqualified name.
pub(crate) fn is_skill_helper(name: &str) -> bool {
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

pub(crate) fn is_skill_only_name(name: &str) -> bool {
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
pub(crate) struct RunSkillTools {
    packs: Vec<BoundPack>,
    session: Option<std::sync::Weak<Mutex<ChatSession>>>,
}

struct BoundPack {
    pin: ActiveSkill,
    tools: AuthorizedSkillTools,
}

pub(crate) struct Authority<'a> {
    pub app: &'a AppState,
    pub ccx: &'a Arc<Mutex<AtCommandsContext>>,
    pub chat: &'a str,
    pub catalog: Option<&'a ToolCatalogSnapshot>,
    pub allowed_tools: &'a [String],
    pub project: &'a Path,
    pub run_model: &'a str,
}

pub(super) type Live = (Arc<Mutex<ChatSession>>, ThreadParams, Option<PathBuf>);

impl Authority<'_> {
    async fn live(&self) -> Result<Live, Error> {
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
            || !crate::chat::compute_code_mode_status(self.app, &thread, vec![], None)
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

pub(crate) fn identity(
    activation: &Activation,
    chat: &str,
    checkout: Option<PathBuf>,
) -> Option<ActiveSkillRevision> {
    Some(ActiveSkillRevision {
        chat_id: chat.into(),
        checkout,
        skill_id: match activation.temporary_snapshot {
            Some(snapshot) => format!("temporary-{}:{}", snapshot.simple(), activation.pin.id.strip_prefix("temporary:")?),
            None => activation.pin.id.clone(),
        },
        canonical_root: activation.companion_dir.clone()?,
        skill_sha256: activation.raw_sha256,
    })
}

impl RunSkillTools {
    pub(crate) async fn bind(authority: Authority<'_>) -> Self {
        let Ok((session, thread, checkout)) = authority.live().await else {
            return Self::default();
        };
        let owner = Some(Arc::downgrade(&session));
        if !thread.allow_skills_tools {
            return Self { packs: Vec::new(), session: owner };
        }
        let candidates: Vec<_> = {
            let live = session.lock().await;
            live.active_skill_instances
                .iter()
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
            let grant = if pin.id.starts_with(crate::ext::temporary_skills::SKILL_PREFIX) {
                crate::ext::temporary_skills::tool_grant(&*session.lock().await, &pin, &active)
            } else {
                authority.app.python_tool.skill_tool_grants.for_active(&active)
            };
            let Some((grant, lifetime)) = grant else { continue; };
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

    pub(crate) fn discovery_bound(&self) -> bool {
        self.session.is_some()
    }

    pub(crate) fn is_bound(&self) -> bool {
        !self.packs.is_empty()
    }

    pub(crate) fn project_catalog(&self, catalog: &mut refact_python_catalog::PythonCatalog) {
        if self.discovery_bound() {
            catalog.bind_skill_source_helpers();
        }
        if self.is_bound() {
            catalog.bind_skill_tool_helpers();
        }
    }
}

impl NestedDispatcher {
    fn skill_authority(&self) -> Authority<'_> {
        let c = &self.config;
        Authority {
            app: &c.app,
            ccx: &c.ccx,
            chat: &c.chat_id,
            catalog: c.tool_catalog.as_deref(),
            allowed_tools: &c.allowed_tools,
            project: &c.project_root,
            run_model: c.model_id.as_deref().unwrap_or_default(),
        }
    }

    pub(super) async fn live_skill_authority(&self) -> Result<Live, Error> {
        let owner = self
            .config
            .skill_tools
            .session
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or(Error::Stale)?;
        let live = self.skill_authority().live().await?;
        if !Arc::ptr_eq(&owner, &live.0) {
            return Err(Error::Stale);
        }
        Ok(live)
    }

    pub(crate) async fn dispatch_skill_tool(
        &self,
        seq: u32,
        function: &str,
        kwargs: Value,
        too_large: Option<String>,
        site: (Option<u32>, Option<u32>),
    ) -> NestedOutcome {
        let start = Instant::now();
        let id = kwargs["tool_name"]
            .as_str()
            .filter(|id| id.contains('/') && is_skill_only_name(id));
        let audit_name = if function == SKILL_TOOL_CALL {
            id.unwrap_or(function)
        } else {
            function
        };
        let mut record = self.new_record(seq, audit_name, &kwargs, site);
        self.config.sink.call_started(&record);
        let result = async {
            let _gate = self.enter_call().await.ok_or(Error::Cancelled)?;
            if !self.charge_nested_call() {
                return Err(Error::Denied("nested call budget exhausted".into()));
            }
            if matches!(function, SKILL_TOOL_SEARCH | SKILL_TOOL_CALL)
                && !self.config.thread.allow_skills_tools
            {
                return Err(Error::Denied("skill tools are disabled for this chat".into()));
            }
            let catalog = &self.config.catalog;
            let binding = catalog
                .helpers
                .iter()
                .find(|f| f.py_name == function && f.tool_name == function && f.is_async)
                .filter(|_| {
                    if matches!(function, SKILL_TOOL_SEARCH | SKILL_TOOL_CALL) {
                        self.config.skill_tools.is_bound()
                    } else {
                        is_skill_helper(function) && self.config.skill_tools.discovery_bound()
                    }
                })
                .ok_or(Error::Stale)?;
            if too_large.is_some() {
                return Err(Error::InputLimit);
            }
            refact_tool_api::schema_validate::validate(&binding.input_schema, &kwargs)
                .map_err(|_| Error::InputSchema)?;
            if function == SKILL_TOOL_SEARCH {
                return self
                    .search_skills(kwargs["query"].as_str().ok_or(Error::InputSchema)?)
                    .await;
            }
            if matches!(
                function,
                SKILL_SEARCH | SKILL_DIAGNOSE | SKILL_INSPECT | SKILL_ENABLE | SKILL_INSTALL | SKILL_UPDATE
            ) {
                let data = self
                    .dispatch_skill_discovery(
                        function,
                        &kwargs,
                        &record.call_id,
                        &mut record.approval,
                    )
                    .await?;
                let result = envelope(data, false);
                if !fits(&result, self.config.max_nested_result_bytes) {
                    return Err(Error::OutputLimit);
                }
                return Ok(result);
            }
            if self.config.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let id = id.ok_or(Error::UnknownTool)?;
            let (pack, _) = id.split_once('/').ok_or(Error::UnknownTool)?;
            let mut bound = self
                .config
                .skill_tools
                .packs
                .iter()
                .filter(|entry| entry.tools.active.skill_id == pack);
            let entry = bound.next().ok_or(Error::UnknownTool)?;
            if bound.next().is_some() {
                return Err(Error::Stale);
            }
            let call_id = record.call_id.clone();
            let max_data = self.config.max_nested_result_bytes.saturating_sub(256);
            let value = super::invoke(
                self,
                &entry.tools,
                &entry.pin,
                &call_id,
                id,
                kwargs["args"].clone(),
                &mut record.approval,
                max_data,
            )
            .await?;
            let result = envelope(value, false);
            if !fits(&result, self.config.max_nested_result_bytes) {
                return Err(Error::OutputLimit);
            }
            Ok(result)
        }
        .await;
        let (result, stop) = match result {
            Ok(envelope) => {
                record.status = PythonCallStatus::Ok;
                record.summary = match function {
                    SKILL_TOOL_SEARCH => "Active skill tool inventory searched",
                    SKILL_SEARCH => "Skill discovery searched",
                    SKILL_INSPECT => "Skill source inspected",
                    SKILL_UPDATE => "Tracked skill update checked",
                    SKILL_INSTALL => "Skill installed without activation",
                    SKILL_DIAGNOSE => "Skill load diagnosed",
                    SKILL_ENABLE => "Skill source activated for this chat",
                    _ => "Skill tool completed",
                }
                .into();
                (HostResult::Ok(envelope), false)
            }
            Err(error) => {
                let (exc, status, stop) = match error {
                    Error::Cancelled => ("RuntimeError", PythonCallStatus::Cancelled, true),
                    Error::Denied(_)
                    | Error::Stale
                    | Error::UnknownTool
                    | Error::Unverified
                    | Error::ManifestFile
                    | Error::Entrypoint(_)
                    | Error::Manifest(_) => ("PermissionError", PythonCallStatus::Denied, false),
                    Error::InputLimit | Error::InputSchema => {
                        ("TypeError", PythonCallStatus::Failed, false)
                    }
                    _ => ("RuntimeError", PythonCallStatus::Failed, false),
                };
                let message = error.to_string();
                record.status = status;
                record.summary = preview(&message);
                (
                    HostResult::Err {
                        exc_type: exc.into(),
                        message,
                    },
                    stop,
                )
            }
        };
        self.finish_call(seq, record, start, &kwargs, None, result, vec![], stop)
            .await
    }

    async fn search_skills(&self, query: &str) -> Result<Value, Error> {
        if query.len() > MAX_QUERY_BYTES {
            return Err(Error::InputLimit);
        }
        let c = &self.config;
        tokio::select! {
            biased;
            _ = c.cancel.cancelled() => Err(Error::Cancelled),
            result = async {
                let live = self.live_skill_authority().await?;
                if !live.1.allow_skills_tools {
                    return Err(Error::Denied("skill tools are disabled for this chat".into()));
                }
                let query = query.trim().to_ascii_lowercase();
                let cap = c.max_nested_result_bytes.min(MAX_SEARCH_BYTES);
                let mut tools = Vec::new();
                let mut truncated = false;
                for (index, pack) in c.skill_tools.packs.iter().enumerate() {
                    if c.skill_tools.packs.iter().enumerate().any(|(other, p)| other != index && p.pin.id == pack.pin.id)
                    {
                        continue;
                    }
                    if verify_activation(&live, &c.app, &pack.tools, &pack.pin).await.is_err()
                        || pack.tools.check_files().await.is_err()
                    {
                        pack.tools.valid_until.cancel();
                        continue;
                    }
                    for (id, tool) in pack.tools.inventory() {
                        if !(id.to_ascii_lowercase().contains(&query) || tool.description.to_ascii_lowercase().contains(&query))
                            || super::check_visibility(self, &pack.tools, &live.1, id).await.is_err()
                            || pack.tools.valid_until.is_cancelled()
                        {
                            continue;
                        }
                        if tools.len() == MAX_RESULTS {
                            truncated = true;
                            break;
                        }
                        tools.push(json!({"tool_name":id,"description":tool.description,"input_schema":tool.input_schema,"output_schema":tool.output_schema}));
                        if !fits(&envelope(json!({"tools":tools}), false), cap) {
                            tools.pop();
                            truncated = true;
                        }
                    }
                }
                let result = envelope(json!({"tools":tools}), truncated);
                fits(&result, cap).then_some(result).ok_or(Error::OutputLimit)
            } => result,
        }
    }

    pub(super) async fn check_skill_call(
        &self,
        tools: &AuthorizedSkillTools,
        pin: &ActiveSkill,
        id: &str,
    ) -> Result<(), Error> {
        let live = self.live_skill_authority().await?;
        if let Err(error) = verify_activation(&live, &self.config.app, tools, pin).await {
            tools.valid_until.cancel();
            return Err(error);
        }
        super::check_visibility(self, tools, &live.1, id).await
    }
}

async fn verify_activation(
    live: &Live,
    app: &AppState,
    tools: &AuthorizedSkillTools,
    pin: &ActiveSkill,
) -> Result<(), Error> {
    if tools.valid_until.is_cancelled() || live.2 != tools.active.checkout {
        return Err(Error::Stale);
    }
    let activation = skill_activation::resolve_chat_pin(app, &live.0, pin)
        .await
        .map_err(|_| Error::Stale)?;
    if identity(&activation, &live.1.id, live.2.clone()).as_ref() != Some(&tools.active) {
        return Err(Error::Stale);
    }
    let session = live.0.lock().await;
    if session.closed
        || session.thread.code_mode_enabled != Some(true)
        || !session.active_command.allowed_tools.is_empty()
        || session.thread.mode != live.1.mode
        || session.thread.worktree != live.1.worktree
        || !session.active_skill_instances.iter().any(|active| {
            active.pin == *pin
                && identity(active, &session.chat_id, live.2.clone()).as_ref()
                    == Some(&tools.active)
        })
        || !session
            .thread
            .active_skills
            .as_ref()
            .is_some_and(|pins| pins.contains(pin))
    {
        return Err(Error::Stale);
    }
    Ok(())
}

fn envelope(data: Value, truncated: bool) -> Value {
    json!({"ok":true,"data":data,"text":"","files":[],"diffs":[],"images":[],"images_dropped":0,"error":null,"truncated":truncated})
}

fn fits(value: &Value, max_bytes: usize) -> bool {
    let max_bytes = max_bytes as u64;
    fits_result(&json_size(value), result_nodes_for(max_bytes), max_bytes)
}
