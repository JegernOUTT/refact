//! Run-local lazy discovery and dispatch. No native catalog or alias lookup.
use std::{sync::Arc, time::Instant};

use refact_chat_api::{ActiveSkill, PythonCallStatus};
use refact_python_catalog::{
    SKILL_DIAGNOSE, SKILL_ENABLE, SKILL_INSPECT, SKILL_INSTALL, SKILL_SEARCH, SKILL_UPDATE,
    SKILL_TOOL_CALL, SKILL_TOOL_SEARCH,
};
use refact_python_kernel::{
    convert::{fits_result, json_size, result_nodes_for},
    protocol::HostResult,
};
use serde_json::{json, Value};

use super::{
    identity, inventory::AuthorizedSkillTools, is_skill_helper, is_skill_only_name, Authority,
    SkillToolError as Error,
};
pub(super) use super::Live;
use crate::{app_state::AppState, ext::skill_activation};
use crate::python_tool::{
    dispatcher::{NestedDispatcher, NestedOutcome},
    envelope::preview,
};

const MAX_RESULTS: usize = 16;
const MAX_SEARCH_BYTES: usize = 32 * 1024;
const MAX_QUERY_BYTES: usize = 256;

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
                return Err(Error::Denied(
                    "skill tools are disabled for this chat".into(),
                ));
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
                SKILL_SEARCH
                    | SKILL_DIAGNOSE
                    | SKILL_INSPECT
                    | SKILL_ENABLE
                    | SKILL_INSTALL
                    | SKILL_UPDATE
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
