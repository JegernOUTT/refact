use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use refact_core::chat_types::PushMode;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AMutex;

use crate::agents::launch_spec::{self, LaunchSpec, ResolvedLaunchContext};
use crate::agents::spawn::{
    NotifyParent, SpawnGoal, SpawnRequest, SpawnWorktreeMode, spawn_background_agent,
};
use crate::agents::types::BgAgentKind;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{ChatContent, ChatMessage, ContextEnum};
use crate::chat::types::{GoalBudget, GoalCriterion};
use crate::global_context::try_load_caps_quickly_if_not_present;
use crate::postprocessing::pp_command_output::OutputFilter;
use crate::tools::tools_description::{Tool, ToolDesc, ToolSource, ToolSourceType};
use crate::tools::tools_list::get_available_tools;

use crate::agents::tool_authority::SUBAGENT_FORCE_TOOLS;

const MODEL_TYPES: &[&str] = &[
    "default",
    "light",
    "thinking",
    "buddy",
    "model_2",
    "task_planner",
];

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct SubagentOutput {
    pub agent_id: Option<String>,
    pub child_chat_id: Option<String>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Clone)]
pub struct ToolSubagent {
    pub config_path: String,
}

#[derive(Clone)]
struct SubagentArgs {
    task: String,
    expected_result: String,
    target_files: Vec<String>,
    tools: Option<Vec<String>>,
    model_type: Option<String>,
    model_name: Option<String>,
    context_tokens_cap: Option<usize>,
    goal: Option<SpawnGoal>,
    plan: Option<String>,
    worktree_mode: SpawnWorktreeMode,
    completion_push: PushMode,
    launch_spec: Option<LaunchSpec>,
    profile: Option<ProfileReference>,
    preview_only: bool,
    overrides: Map<String, Value>,
    system_prompt: Option<String>,
}

#[derive(Clone)]
struct ProfileReference {
    name: String,
    revision: Option<u64>,
}

#[async_trait]
impl Tool for ToolSubagent {
    fn tool_description(&self) -> ToolDesc {
        let context_entry_schema = json!({
            "type": "object",
            "properties": {
                "type": {"type": "string", "enum": ["raw_text", "message_range", "file_range", "task_doc", "memory_ref"]},
                "label": {"type": "string"}, "text": {"type": "string"},
                "start_message_id": {"type": "string"}, "end_message_id": {"type": "string"},
                "path": {"type": "string"}, "line1": {"type": "integer"}, "line2": {"type": "integer"},
                "task_id": {"type": "string"}, "slug": {"type": "string", "description": "Exact task document slug, required for task_doc."},
                "query": {"type": "string"}
            },
            "required": ["type"]
        });
        let goal_schema = json!({
            "description": format!("Optional installed goal: null, a nonempty string, or an object requiring nonempty content. Content must contain non-whitespace text. For criteria[].verify_command: {}", crate::chat::verify_cmd::VERIFY_COMMAND_DESCRIPTION),
            "oneOf": [
                {"type": "null"},
                {"type": "string", "minLength": 1},
                {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string", "minLength": 1, "description": "Full goal body, required and nonempty after trimming whitespace."},
                        "plan": {"type":"object", "properties":{"content":{"type":"string", "minLength":1}}, "required":["content"], "additionalProperties":false},
                        "criteria": {
                            "description": "Optional structured success criteria the verifier checks one by one; omitted or null means no criteria.",
                            "oneOf": [
                                {"type": "null"},
                                {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "id": {"type": "string", "description": "Short stable id, e.g. C1."},
                                            "text": {"type": "string", "description": "The criterion itself."},
                                            "verify_hint": {"oneOf": [{"type": "string"}, {"type": "null"}], "description": "Optional prose hint for the judge. Never executed."},
                                            "verify_command": {"oneOf": [{"type": "string"}, {"type": "null"}], "description": crate::chat::verify_cmd::VERIFY_COMMAND_DESCRIPTION}
                                        },
                                        "required": ["id", "text"]
                                    }
                                }
                            ]
                        }
                    },
                    "required": ["content"]
                }
            ]
        });
        ToolDesc {
            name: "subagent".to_string(),
            display_name: "Subagent".to_string(),
            source: ToolSource {
                source_type: ToolSourceType::Builtin,
                config_path: self.config_path.clone(),
            },
            experimental: false,
            allow_parallel: true,
            description: "Spawn a background-only, stateful child trajectory for research or implementation. Omitted prompt, tools and settings inherit the parent chat, never YAML defaults; explicit parameters override, and approval parameters may only narrow. The child receives its coordination toolset even outside the parent ceiling; task wording such as 'read-only' does not restrict capabilities. Use tools explicitly to restrict callable tools; the child runs under the default execution policy. The child can select a configured model or named model, and may receive a goal and optional goal.plan, target files, and an isolated worktree that auto-merges by default. A trajectory link is returned immediately and completion is auto-pushed. Preview resolves launch settings without dispatch; a tools allowlist is not an OS sandbox. Use `agents_overview` and `agent_message` to coordinate with peers.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task": {"type": "string", "description": "Focused instructions for the background subagent."},
                    "expected_result": {"type": "string", "description": "Concrete outcome the subagent should deliver."},
                    "target_files": {"type": "array", "items": {"type": "string"}, "description": "Optional declared edit targets, used as collision hints. This is declared intent, not an enforced sandbox: it only restricts built-in mutations when the run's scope guard is strict."},
                    "tools": {"type": "string", "description": "Optional comma-separated tool allowlist that narrows inherited authority. Omit or leave empty to inherit all parent-chat tools. Task wording such as 'read-only' does not restrict tools. For read-only research, explicitly list only required read tools (e.g. cat, tree, glob, search_pattern, python; python scripts can also read files outside the project, and scripts of a child without file-editing, mv, rm, shell or process_start tools can write files only under its ARTIFACTS_DIR); omit shell and process tools when command execution is not intended. Exclude subagent and review when nested delegation is not intended. The child coordination toolset is always added."},
                    "model_type": {"type": "string", "enum": MODEL_TYPES, "description": "Configured model slot. Ignored when model_name is supplied."},
                    "model_name": {"type": "string", "description": "Concrete chat model id. Takes precedence over model_type."},
                    "context_tokens_cap": {"type": "integer", "minimum": 1, "description": "Optional child context limit in tokens, at most the selected model's window. Omit to inherit the parent's raw cap, clamped to the child window for requests."},
                    "temperature": {"type": "number", "description": "Override the inherited parent value.", "minimum": 0},
                    "frequency_penalty": {"type": "number", "description": "Override the inherited parent value."},
                    "max_new_tokens": {"type": "integer", "description": "Override the inherited parent value.", "minimum": 1},
                    "parallel_tool_calls": {"type": "boolean", "description": "Override the inherited parent value."},
                    "boost_reasoning": {"type": "boolean", "description": "Override the inherited parent value."},
                    "thinking_budget": {"type": "integer", "description": "Override the inherited parent value.", "minimum": 1},
                    "recovery_policy": {"type": "object", "description": "Override the inherited parent value."},
                    "autonomous_no_confirm": {"type": "boolean", "description": "Narrow parent approval only."},
                    "auto_approve_editing_tools": {"type": "boolean", "description": "Narrow parent approval only."},
                    "auto_approve_dangerous_commands": {"type": "boolean", "description": "Narrow parent approval only."},
                    "system_prompt": {"type": "string", "description": "Override the inherited parent value.", "minLength": 1},
                    "reasoning_effort": {"type":"string", "enum":["none","minimal","low","medium","high","xhigh","max"], "description":"Replace inherited reasoning settings."},
                    "goal": goal_schema,
                    "worktree": {"type": "string", "enum": ["inherit", "isolated"], "default": "inherit", "description": "Use the parent worktree or create an isolated worktree."},
                    "push": PushMode::schema(),
                    "auto_merge": {"type": "boolean", "default": true, "description": "Only for worktree=isolated. Squash-merge completion automatically."},
                    "action": {"type": "string", "enum": ["run", "preview"], "default": "run", "description": "Use `preview` to resolve launch settings without spawning a child."},
                    "profile": {
                        "description": "Optional reusable agent profile: a name string, or {name, revision} to pin an exact revision. The profile supplies defaults (model, tools, role, skills, effort, hooks, path scope, approval, budget); this run may only narrow them. A profile never widens authority.",
                        "oneOf": [
                            {"type": "string"},
                            {
                                "type": "object",
                                "properties": {
                                    "name": {"type": "string"},
                                    "revision": {"type": "integer", "minimum": 1}
                                },
                                "required": ["name"]
                            }
                        ]
                    },
                    "launch_spec": {
                        "type": "object",
                        "description": "Optional parent-controlled child launch specification: custom instructions/profile augmentation and explicit initial context.",
                        "properties": {
                            "custom_instructions": {"type": "string", "description": "Extra instructions appended to the child's task."},
                            "profile_augmentation": {"type": "string", "description": "Extra profile/persona augmentation appended to the child's task."},
                            "history_mode": {"type": "string", "enum": ["fresh", "fork_completed_prefix"], "description": "fresh uses only explicit context; fork_completed_prefix also copies parent history up to its last complete tool boundary. The parent system prompt is inherited separately; copied goals/plans are historical context, not child control state."},
                            "token_budget": {"type": "integer", "minimum": 1, "description": "Cap on estimated tokens for resolved context entries."},
                            "include_parent_goal": {"type": "boolean", "default": false, "description": "Copy the parent's current goal as historical reference context; it never becomes the child's goal."},
                            "deliverable": {
                                "type": "object",
                                "description": "Deliverable contract checked structurally on the child's final message: required Markdown sections, one ```json block validated against a JSON-schema subset, and an Evidence section. An unmet contract is reported to the parent; it is never proof of success.",
                                "properties": {
                                    "required_sections": {"type": "array", "items": {"type": "string"}},
                                    "output_schema": {"type": "object"},
                                    "evidence_required": {"type": "boolean", "default": false}
                                }
                            },
                            "context": {
                                "type": "array",
                                "description": "Explicit discriminated context entries; unmatched or over-budget entries are skipped with a reason, never silently dropped.",
                                "items": context_entry_schema
                            }
                        }
                    }
                },
                "required": ["task", "expected_result"]
            }),
            output_schema: Some(refact_tool_api::tool_output::output_schema_for::<SubagentOutput>()),
            annotations: None,
        }
    }

    async fn tool_execute(
        &mut self,
        ccx: Arc<AMutex<AtCommandsContext>>,
        tool_call_id: &String,
        args: &HashMap<String, Value>,
    ) -> Result<(bool, Vec<ContextEnum>), String> {
        let (
            gcx,
            app,
            parent_chat_id,
            parent_root_chat_id,
            parent_subchat_tx,
            subchat_depth,
            parent_task_meta,
            parent_worktree,
            current_model,
            parent_messages,
        ) = {
            let ccx_lock = ccx.lock().await;
            (
                ccx_lock.app.gcx.clone(),
                ccx_lock.app.clone(),
                ccx_lock.chat_id.clone(),
                ccx_lock.root_chat_id.clone(),
                ccx_lock.subchat_tx.clone(),
                ccx_lock.subchat_depth,
                ccx_lock.task_meta.clone(),
                ccx_lock.execution_scope_worktree(),
                ccx_lock.current_model.clone(),
                ccx_lock.messages.clone(),
            )
        };

        let parent_session = { app.chat.sessions.read().await.get(&parent_chat_id).cloned() }
            .ok_or("parent session unavailable")?;
        let parent_thread = { parent_session.lock().await.thread.clone() };

        let caller = if args
            .get("launch_spec")
            .is_some_and(|value| !value.is_null())
        {
            Some(
                crate::coordination::scope::model_caller(&app, &parent_chat_id, &current_model)
                    .await
                    .map_err(|error| {
                        format!("launch caller scope or model unavailable: {error}")
                    })?,
            )
        } else {
            None
        };
        let limits = match &caller {
            Some(caller) => {
                crate::runtime_settings::coordination_for_project(&caller.source_root).await?
            }
            None => crate::file_activity::settings(),
        };
        let args = parse_subagent_args_with_limits(args, &limits)?;
        if let Some(goal) = &args.goal {
            let policy = crate::chat::verify_cmd::VerifyCommandPolicy::load(gcx.clone()).await;
            crate::chat::evidence::validate_goal_verify_commands(&goal.criteria, &policy)?;
        }
        let profile = match args.profile.as_ref() {
            Some(reference) => Some(
                crate::agents::profile::load_profile(gcx.clone(), &reference.name, &limits)
                    .await
                    .map_err(|error| error.to_string())?,
            ),
            None => None,
        };
        if let Some(model_type) = profile.as_ref().and_then(|p| p.spec.model_type.as_deref()) {
            if !MODEL_TYPES.contains(&model_type) {
                return Err(crate::agents::profile::ProfileError::ProfileMalformed {
                    name: profile.as_ref().map(|p| p.name.clone()).unwrap_or_default(),
                    detail: format!(
                        "model_type `{model_type}` must be one of: {}",
                        MODEL_TYPES.join(", ")
                    ),
                }
                .to_string());
            }
        }
        let (model, model_type) = resolve_model(
            gcx.clone(),
            args.model_name.as_deref().or_else(|| {
                args.model_type
                    .is_none()
                    .then(|| profile.as_ref().and_then(|p| p.spec.model.as_deref()))
                    .flatten()
            }),
            args.model_type
                .as_deref()
                .or_else(|| profile.as_ref().and_then(|p| p.spec.model_type.as_deref())),
            &current_model,
        )
        .await?;
        let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
            .await
            .map_err(|e| e.to_string())?;
        let child_model = crate::caps::resolve_chat_model(caps, &model)?;
        let explicit_effort = args
            .overrides
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                profile
                    .as_ref()
                    .and_then(|p| p.spec.reasoning_effort.as_ref())
                    .map(|v| v.to_string())
            });
        if let Some(effort) = explicit_effort.filter(|effort| effort != "none") {
            if !child_model
                .reasoning_effort_options
                .as_ref()
                .is_some_and(|options| options.contains(&effort))
            {
                return Err(format!(
                    "reasoning_effort `{effort}` is unsupported by child model"
                ));
            }
        }
        if args.overrides.contains_key("thinking_budget")
            && !child_model.supports_thinking_budget
            && !child_model.supports_adaptive_thinking_budget
        {
            return Err("thinking_budget is unsupported by child model".into());
        }
        if args.overrides.get("boost_reasoning") == Some(&Value::Bool(true))
            && !child_model
                .reasoning_effort_options
                .as_ref()
                .is_some_and(|options| !options.is_empty())
            && !child_model.supports_thinking_budget
            && !child_model.supports_adaptive_thinking_budget
        {
            return Err("boost_reasoning is unsupported by child model".into());
        }
        let ceiling = crate::agents::tool_authority::child_launch_ceiling(
            &app,
            &parent_chat_id,
            &model,
            &parent_thread.mode,
        )
        .await?;
        let resolved_profile = match &profile {
            Some(profile) => Some(
                crate::agents::profile::resolve_profile_instance(
                    profile,
                    args.profile
                        .as_ref()
                        .and_then(|reference| reference.revision),
                    &crate::agents::profile::RunNarrowing {
                        tools: args.tools.as_ref().map(|tools| {
                            tools
                                .iter()
                                .filter(|name| {
                                    !SUBAGENT_FORCE_TOOLS.contains(
                                        &crate::agents::tool_authority::canonical(name).as_str(),
                                    )
                                })
                                .cloned()
                                .collect()
                        }),
                        model: args.model_name.clone(),
                        model_type: args.model_type.clone(),
                        target_files: args.target_files.clone(),
                        max_steps: args
                            .goal
                            .as_ref()
                            .and_then(|goal| goal.budget.as_ref())
                            .and_then(|budget| budget.max_turns)
                            .filter(|turns| *turns > 0)
                            .map(|turns| turns as usize),
                    },
                    &ceiling,
                )
                .map_err(|error| error.to_string())?,
            ),
            None => None,
        };
        let target_files = resolved_profile
            .as_ref()
            .map(|profile| profile.target_files.clone())
            .unwrap_or_else(|| args.target_files.clone());
        let mut goal = args.goal.clone();
        if let (Some(goal), Some(budget)) = (
            goal.as_mut(),
            resolved_profile
                .as_ref()
                .and_then(|profile| profile.budget.clone()),
        ) {
            if goal.budget.is_none() {
                goal.budget = Some(budget);
            }
        }
        let requested_tools = match resolved_profile.as_ref() {
            Some(profile) => profile.tools.clone(),
            None => args.tools.clone(),
        };
        let requested = match requested_tools.as_ref() {
            Some(requested) => crate::subchat::ToolsPolicy::from_option(Some(
                normalize_explicit_tools(requested, &available_tools(gcx.clone()).await)?
                    .into_iter()
                    .filter(|name| !SUBAGENT_FORCE_TOOLS.contains(&name.as_str()))
                    .collect(),
            )),
            None => crate::subchat::ToolsPolicy::All,
        };
        let frozen = crate::agents::tool_authority::freeze(
            &app,
            &parent_chat_id,
            &model,
            &parent_thread.mode,
            &requested,
        )
        .await?;
        let mut spawn_tools = match frozen {
            crate::subchat::ToolsPolicy::Only(names) => names,
            // A supervised ceiling is already a concrete, bounded set; the
            // exact names it carries are the only ones this child may get.
            crate::subchat::ToolsPolicy::Supervised {
                tools, ..
            } => tools,
            crate::subchat::ToolsPolicy::None => Vec::new(),
            crate::subchat::ToolsPolicy::All => {
                return Err("concrete child authority unavailable".into())
            }
        };
        for name in SUBAGENT_FORCE_TOOLS {
            if !spawn_tools.iter().any(|tool| tool == name) {
                spawn_tools.push(name.to_string());
            }
        }
        let launch_ceiling = crate::agents::tool_authority::child_launch_ceiling(
            &app,
            &parent_chat_id,
            &model,
            &parent_thread.mode,
        )
        .await?;
        spawn_tools.retain(|tool| launch_ceiling.allows_tool(tool));
        spawn_tools.sort();
        let handoff_limits = crate::agents::handoff::limits_from(&limits);
        let handoff_metric_max_records = limits.handoff_metric_max_records;
        let launch_scope = if let Some(caller) = caller {
            let caps = try_load_caps_quickly_if_not_present(gcx.clone(), 0)
                .await
                .map_err(|_| "launch model unavailable")?;
            let child_model = crate::caps::resolve_chat_model(caps, &model)?.base.clone();
            Some(launch_spec::LaunchScope {
                caller,
                child_model,
                limits,
            })
        } else {
            None
        };
        let resolved_launch = match args.launch_spec.as_ref() {
            Some(spec) => {
                let scope = launch_scope.as_ref().ok_or("launch scope unavailable")?;
                Some(
                    launch_spec::resolve_scoped_launch_spec(
                        gcx.clone(),
                        spec,
                        &parent_messages,
                        scope,
                    )
                    .await,
                )
            }
            None => None,
        };
        let max_steps = crate::runtime_settings::current()
            .coordination
            .subagent_default_steps;
        let peer_snapshot = peer_snapshot(&app, &parent_root_chat_id, &target_files).await;
        let deliverable = args
            .launch_spec
            .as_ref()
            .and_then(|spec| spec.deliverable.clone());
        let prompt = build_subagent_prompt(
            &args.task,
            &args.expected_result,
            &target_files,
            &peer_snapshot,
            goal.is_some(),
            deliverable.as_ref(),
            &handoff_limits,
        );
        let mut req = SpawnRequest {
            parent_inherited_launch: Some(crate::agents::spawn::ParentInheritedLaunch {
                thread: inherited_thread(&parent_thread, &args, resolved_profile.as_ref())?,
                preamble: inherited_preamble(
                    &parent_messages,
                    &parent_thread,
                    args.system_prompt.as_deref(),
                    &gcx,
                )?,
                prompt_source: if args.system_prompt.is_some() {
                    "override"
                } else {
                    "parent"
                }
                .into(),
            }),
            native_supervision_guard: None,
            kind: BgAgentKind::Subagent,
            parent_chat_id: parent_chat_id.clone(),
            parent_root_chat_id: Some(parent_root_chat_id.clone()),
            parent_tool_call_id: Some(tool_call_id.clone()),
            config_name: "subagent".to_string(),
            title: short_title("Subagent", &args.task),
            prompt,
            initial_context_messages: resolved_launch
                .as_ref()
                .map(|resolved| resolved.prepended_messages.clone())
                .unwrap_or_default(),
            history_source_model: args
                .launch_spec
                .as_ref()
                .filter(|spec| {
                    spec.history_mode == Some(launch_spec::HistoryForkMode::ForkCompletedPrefix)
                })
                .map(|_| current_model.clone()),
            custom_instructions: None,
            tools: Some(spawn_tools.clone()),
            target_files: target_files.clone(),
            max_steps,
            model: model.clone(),
            model_type: model_type.clone(),
            context_tokens_cap: args.context_tokens_cap,
            goal: goal.clone(),
            plan: args.plan.clone(),
            deliverable,
            profile: resolved_profile.clone(),
            worktree_mode: args.worktree_mode.clone(),
            parent_subchat_tx: Some(parent_subchat_tx),
            parent_worktree,
            parent_task_meta,
            subchat_depth,
            notify_parent: NotifyParent::Auto,
            completion_push: args.completion_push,
        };
        if args.preview_only {
            let effective = crate::agents::spawn::preview_launch(&app, &req)
                .await
                .and_then(|effective| {
                    if let Some(resolved) = resolved_launch
                        .as_ref()
                        .filter(|resolved| !resolved.skipped.is_empty())
                    {
                        return Err(format!(
                            "launch context could not be fully resolved: {} skipped/withheld entries",
                            resolved.skipped.len()
                        ));
                    }
                    Ok(effective)
                });
            let mut preview = build_launch_preview_tool_result(
                &args,
                resolved_launch.as_ref(),
                resolved_profile.as_ref(),
                effective.as_ref().map_err(String::as_str),
                tool_call_id,
            );
            if let ContextEnum::ChatMessage(message) = &mut preview {
                message
                    .extra
                    .insert("effective_tools".into(), json!(spawn_tools));
                message.extra.insert("effective_model".into(), json!(model));
                if let Some(contract) = args
                    .launch_spec
                    .as_ref()
                    .and_then(|spec| spec.deliverable.as_ref())
                {
                    message.extra.insert("deliverable".into(), json!(contract));
                }
                match effective {
                    Ok(effective) => {
                        let tools = match &effective.tools {
                            crate::subchat::ToolsPolicy::Only(tools)
                            | crate::subchat::ToolsPolicy::Supervised {
                                tools, ..
                            } => tools.clone(),
                            crate::subchat::ToolsPolicy::None => Vec::new(),
                            crate::subchat::ToolsPolicy::All => {
                                return Err("concrete child authority unavailable".into())
                            }
                        };
                        message.extra.insert("effective_tools".into(), json!(tools));
                        message
                            .extra
                            .insert("effective_model".into(), json!(effective.model));
                        message
                            .extra
                            .insert("effective_launch".into(), json!(effective));
                    }
                    Err(error) => {
                        message.extra.insert("launch_blocked".into(), json!(error));
                    }
                }
            }
            let finished_children = app.agents.list_all().await;
            let handoff_key = crate::agents::handoff::metric_key(
                resolved_profile
                    .as_ref()
                    .map(|profile| profile.name.as_str()),
                &req.config_name,
            );
            let handoff_finding = crate::agents::handoff::finding_for(
                &finished_children,
                &handoff_key,
                &handoff_limits,
                crate::agents::handoff::FindingWindow::now(),
            );
            let mut handoff_metric = crate::agents::handoff::metric_for(
                &finished_children,
                &handoff_key,
                &handoff_limits,
                handoff_metric_max_records,
            );
            if let Some(metric) = handoff_metric.as_mut() {
                let destination =
                    crate::agents::handoff::parent_destination(&app, &parent_chat_id).await;
                crate::agents::handoff::redact_metric(&gcx, destination.as_ref(), metric);
            }
            if let (Some(metric), ContextEnum::ChatMessage(message)) =
                (&handoff_metric, &mut preview)
            {
                message.extra.insert("handoff_metric".into(), json!(metric));
                if let ChatContent::SimpleText(text) = &mut message.content {
                    text.push_str("\n\n## Handoff Sufficiency (prior children)\n");
                    text.push_str(&metric.summary_lines().join("\n"));
                }
            }
            if let ContextEnum::ChatMessage(message) = &mut preview {
                message
                    .extra
                    .insert("handoff_finding".into(), json!(handoff_finding));
                if let ChatContent::SimpleText(text) = &mut message.content {
                    text.push_str("\n\n## Handoff Brief Signal\n");
                    text.push_str(&handoff_finding.summary_lines().join("\n"));
                }
            }
            if let ContextEnum::ChatMessage(message) = &mut preview {
                let destination =
                    crate::agents::handoff::parent_destination(&app, &parent_chat_id).await;
                let advice = crate::coordination::decomposition::advise_for_model(
                    &app,
                    destination.as_ref(),
                    &crate::agents::handoff::metric_key(
                        resolved_profile
                            .as_ref()
                            .map(|profile| profile.name.as_str()),
                        &req.config_name,
                    ),
                )
                .await;
                message
                    .extra
                    .insert("decomposition_advice".into(), json!(advice));
                if let ChatContent::SimpleText(text) = &mut message.content {
                    text.push_str("\n\n## Decomposition Cost (prior runs)\n");
                    text.push_str(&crate::coordination::decomposition::render(&advice));
                }
            }
            if let (Some(scope), Some(resolved), ContextEnum::ChatMessage(message)) =
                (&launch_scope, &resolved_launch, &mut preview)
            {
                crate::privacy::records::carry_records_into(message, &resolved.prepended_messages)
                    .map_err(|_| "launch preview provenance unavailable")?;
                crate::privacy::records::carry_records_into(message, &parent_messages)
                    .map_err(|_| "launch parent provenance unavailable")?;
                scope.clear(&gcx, std::slice::from_ref(message))?;
                message.extra.insert(
                    "launch_limits".into(),
                    json!({
                        "tokens": scope.limits.launch_context_tokens,
                        "messages": scope.limits.launch_context_messages,
                        "entries": scope.limits.launch_context_entries,
                        "bytes": scope.limits.launch_context_bytes,
                        "source_bytes": scope.limits.launch_source_bytes,
                    }),
                );
            }
            if let ContextEnum::ChatMessage(message) = &mut preview {
                attach_subagent_output(&mut message.extra);
            }
            return Ok((false, vec![preview]));
        }

        let max_depth = crate::runtime_settings::current()
            .coordination
            .max_subchat_depth;
        if subchat_depth >= max_depth.saturating_sub(1) {
            return Err(format!("subchat depth limit ({max_depth}) exceeded"));
        }

        if let (Some(scope), Some(resolved)) = (&launch_scope, &resolved_launch) {
            if !resolved.skipped.is_empty() {
                let skipped = resolved
                    .skipped
                    .iter()
                    .map(|entry| format!("{}: {}", entry.description, entry.reason))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(format!(
                    "launch context could not be fully resolved: {skipped}"
                ));
            }
            scope.clear(&gcx, &resolved.prepended_messages)?;
            let current =
                crate::coordination::scope::model_caller(&app, &parent_chat_id, &current_model)
                    .await
                    .map_err(|error| {
                        format!("launch caller changed during preparation: {error}")
                    })?;
            if current.source_root != scope.caller.source_root
                || current.checkout_root != scope.caller.checkout_root
            {
                return Err(
                    "launch scope changed during preparation; request a new preview".into(),
                );
            }
        }
        crate::review::runs::prepare_launch(&app, &mut req).await?;
        let handle = spawn_background_agent(app.clone(), req).await?;
        let result = build_background_start_tool_result(
            &handle,
            &args.task,
            &parent_chat_id,
            &model,
            model_type.as_deref(),
            &peer_snapshot,
            tool_call_id,
        );
        Ok((false, vec![result]))
    }

    fn tool_depends_on(&self) -> Vec<String> {
        vec![]
    }
}

fn validate_override(key: &str, value: &Value) -> Result<(), String> {
    let valid = match key {
        "temperature" => value
            .as_f64()
            .is_some_and(|v| v.is_finite() && v >= 0.0 && v <= f32::MAX as f64),
        "frequency_penalty" => value
            .as_f64()
            .is_some_and(|v| v.is_finite() && v.abs() <= f32::MAX as f64),
        "max_new_tokens" | "thinking_budget" => value
            .as_u64()
            .is_some_and(|v| v > 0 && usize::try_from(v).is_ok()),
        "reasoning_effort" => value.as_str().is_some_and(|v| {
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"].contains(&v)
        }),
        "recovery_policy" => {
            let policy: refact_core::recovery::RecoveryPolicyOverrides =
                serde_json::from_value(value.clone())
                    .map_err(|e| format!("invalid recovery_policy: {e}"))?;
            policy.resolve(Default::default())?;
            value.is_object()
        }
        _ => value.is_boolean(),
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid argument `{key}`"))
    }
}

fn inherited_thread(
    parent: &crate::chat::types::ThreadParams,
    args: &SubagentArgs,
    profile: Option<&crate::agents::profile::ResolvedProfile>,
) -> Result<crate::chat::types::ThreadParams, String> {
    let mut thread = crate::chat::types::ThreadParams::default();
    thread.temperature = parent.temperature.clone();
    thread.frequency_penalty = parent.frequency_penalty.clone();
    thread.max_tokens = parent.max_tokens.clone();
    thread.boost_reasoning = parent.boost_reasoning.clone();
    thread.reasoning_effort = parent.reasoning_effort.clone();
    thread.thinking_budget = parent.thinking_budget.clone();
    thread.parallel_tool_calls = parent.parallel_tool_calls.clone();
    thread.context_tokens_cap = parent.context_tokens_cap.clone();
    thread.recovery_policy = parent.recovery_policy.clone();
    thread.include_project_info = parent.include_project_info.clone();
    thread.checkpoints_enabled = parent.checkpoints_enabled.clone();
    thread.auto_enrichment_enabled = parent.auto_enrichment_enabled.clone();
    thread.code_mode_enabled = parent.code_mode_enabled;
    thread.auto_compact_enabled = parent.auto_compact_enabled.clone();
    thread.auto_compression_cap = parent.auto_compression_cap.clone();
    thread.auto_compression_cap_pending = parent.auto_compression_cap_pending.clone();
    thread.autonomous_no_confirm = parent.autonomous_no_confirm.clone();
    thread.auto_approve_editing_tools = parent.auto_approve_editing_tools.clone();
    thread.auto_approve_dangerous_commands = parent.auto_approve_dangerous_commands.clone();
    thread.mode = parent.mode.clone();
    thread.tool_use = parent.tool_use.clone();

    let profile_reasoning = profile.and_then(|p| p.reasoning_effort.as_ref());
    if profile_reasoning.is_some()
        || ["reasoning_effort", "thinking_budget", "boost_reasoning"]
            .iter()
            .any(|key| args.overrides.contains_key(*key))
    {
        thread.reasoning_effort = profile_reasoning.map(|v| v.to_string());
        thread.thinking_budget = None;
        thread.boost_reasoning = None;
    }
    if let Some(profile) = profile {
        thread.autonomous_no_confirm &= profile.approval.autonomous_no_confirm.unwrap_or(true);
        thread.auto_approve_editing_tools &=
            profile.approval.auto_approve_editing_tools.unwrap_or(true);
        thread.auto_approve_dangerous_commands &= profile
            .approval
            .auto_approve_dangerous_commands
            .unwrap_or(true);
    }
    let mut value = serde_json::to_value(&thread).map_err(|e| e.to_string())?;
    for (key, requested) in &args.overrides {
        if [
            "autonomous_no_confirm",
            "auto_approve_editing_tools",
            "auto_approve_dangerous_commands",
        ]
        .contains(&key.as_str())
            && requested == &Value::Bool(true)
            && value[key] != Value::Bool(true)
        {
            return Err(format!("argument `{key}` may only narrow parent approval"));
        }
        value[if key == "max_new_tokens" {
            "max_tokens"
        } else {
            key.as_str()
        }] = requested.clone();
    }
    thread = serde_json::from_value(value).map_err(|e| e.to_string())?;
    if let Some(cap) = args.context_tokens_cap {
        thread.context_tokens_cap = Some(cap);
    }
    Ok(thread)
}

fn inherited_preamble(
    messages: &[ChatMessage],
    parent: &crate::chat::types::ThreadParams,
    override_prompt: Option<&str>,
    gcx: &Arc<crate::global_context::GlobalContext>,
) -> Result<Vec<ChatMessage>, String> {
    let system = override_prompt
        .or_else(|| {
            parent
                .frozen_request_prefix
                .as_ref()
                .and_then(|p| p.system_prompt.as_deref())
                .filter(|text| !text.is_empty())
        })
        .or_else(|| {
            messages
                .iter()
                .find(|m| {
                    m.role == "system"
                        && m.content.content_text_only()
                            != crate::subchat::GUARDED_REPORT_INSTRUCTION
                })
                .and_then(|m| match &m.content {
                    ChatContent::SimpleText(text) if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
        })
        .ok_or("parent system prompt unavailable; pass system_prompt")?;
    let mut copied_system = messages
        .iter()
        .find(|message| {
            message.role == "system"
                && message.content.content_text_only() != crate::subchat::GUARDED_REPORT_INSTRUCTION
        })
        .cloned()
        .unwrap_or_else(|| ChatMessage::new("system".into(), system.into()));
    copied_system.content = ChatContent::SimpleText(system.into());
    let mut result = vec![copied_system];
    for message in messages
        .iter()
        .take_while(|m| !crate::chat::prepare::is_preamble_conversation_start(m))
    {
        if message.role == "context_file"
            && [
                "project_context",
                "memories_context",
                "buddy_project_memory_pulse",
                "skills_context",
            ]
            .contains(&message.tool_call_id.as_str())
        {
            result.push(message.clone());
        }
    }
    for message in &mut result {
        if let ChatContent::ContextFiles(files) = &message.content {
            let paths: Vec<_> = files
                .iter()
                .map(|file| std::path::PathBuf::from(&file.file_name))
                .collect();
            let records = crate::privacy::records::declared_file_records(gcx, paths)?;
            crate::privacy::records::merge_records(message, records);
        }
    }
    let roots = gcx
        .documents_state
        .workspace_folders
        .lock()
        .map_err(|_| "workspace roots unavailable")?
        .clone();
    let records = crate::privacy::records::declared_file_records(gcx, roots)?;
    crate::privacy::records::merge_records(&mut result[0], records);
    Ok(result)
}

#[cfg(test)]
fn parse_subagent_args(args: &HashMap<String, Value>) -> Result<SubagentArgs, String> {
    parse_subagent_args_with_limits(args, &crate::file_activity::settings())
}

fn parse_subagent_args_with_limits(
    args: &HashMap<String, Value>,
    limits: &refact_work_core::CoordinationSettings,
) -> Result<SubagentArgs, String> {
    if args.contains_key("sandbox") {
        return Err("argument `sandbox` is no longer supported; the requested confinement cannot be guaranteed. No child was launched. Omit this field only when the default execution policy is acceptable.".into());
    }
    let task = parse_required_string(args, "task")?;
    let expected_result = parse_required_string(args, "expected_result").map_err(|error| {
        format!("{error}. Supply the required root field, for example {{\"task\":\"Inspect the parser\",\"expected_result\":\"Findings with evidence\"}}")
    })?;
    if args
        .get("launch_spec")
        .and_then(Value::as_object)
        .is_some_and(|spec| spec.contains_key("context_tokens_cap"))
    {
        return Err("launch_spec.context_tokens_cap is not supported; use the root field, for example {\"task\":\"Inspect the parser\",\"expected_result\":\"Findings\",\"context_tokens_cap\":32000}. launch_spec.token_budget bounds initial context entries only, not the child's context window.".into());
    }
    let target_files = parse_target_files(args)?;
    let tools = parse_optional_csv(args, "tools")?;
    let model_type = parse_optional_string(args, "model_type")?;
    if let Some(model_type) = &model_type {
        if !MODEL_TYPES.contains(&model_type.as_str()) {
            return Err(format!(
                "argument `model_type` must be one of: {}",
                MODEL_TYPES.join(", ")
            ));
        }
    }
    let model_name = parse_optional_string(args, "model_name")?;
    let context_tokens_cap = match args.get("context_tokens_cap") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .filter(|cap| *cap > 0)
                .and_then(|cap| usize::try_from(cap).ok())
                .ok_or("argument `context_tokens_cap` must be a positive integer")?,
        ),
    };
    let system_prompt = match args.get("system_prompt") {
        None => None,
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        _ => return Err("argument `system_prompt` must be a non-empty string".into()),
    };
    let mut overrides = Map::new();
    for key in [
        "temperature",
        "frequency_penalty",
        "max_new_tokens",
        "parallel_tool_calls",
        "boost_reasoning",
        "reasoning_effort",
        "thinking_budget",
        "recovery_policy",
        "autonomous_no_confirm",
        "auto_approve_editing_tools",
        "auto_approve_dangerous_commands",
    ] {
        if let Some(value) = args.get(key) {
            validate_override(key, value)?;
            overrides.insert(key.into(), value.clone());
        }
    }
    let goal = parse_goal(args)?;
    if args.contains_key("plan") {
        return Err("subagent.plan was removed; use goal.plan.content".into());
    }
    let plan = args
        .get("goal")
        .and_then(Value::as_object)
        .and_then(|goal| goal.get("plan"))
        .map(|value| {
            serde_json::from_value::<refact_chat_api::GoalPlanInstall>(value.clone())
                .map(|plan| plan.content)
                .map_err(|error| format!("invalid goal.plan: {error}"))
        })
        .transpose()?;
    let worktree =
        parse_optional_string(args, "worktree")?.unwrap_or_else(|| "inherit".to_string());
    // `auto_merge: false` on an inherited checkout asks for nothing, so it is not an error.
    let auto_merge_present = args
        .get("auto_merge")
        .is_some_and(|value| !value.is_null() && value != &Value::Bool(false));
    let worktree_mode = match worktree.as_str() {
        "inherit" => {
            if auto_merge_present {
                return Err(
                    "argument `auto_merge` is only valid when `worktree` is `isolated`".to_string(),
                );
            }
            SpawnWorktreeMode::Inherit
        }
        "isolated" => SpawnWorktreeMode::Isolated {
            auto_merge: parse_optional_bool(args, "auto_merge", true)?,
        },
        _ => return Err("argument `worktree` must be `inherit` or `isolated`".to_string()),
    };
    let action = parse_optional_string(args, "action")?.unwrap_or_else(|| "run".to_string());
    let preview_only = match action.as_str() {
        "run" => false,
        "preview" => true,
        other => {
            return Err(format!(
                "argument `action` must be `run` or `preview`, got `{other}`"
            ))
        }
    };
    let launch_spec = launch_spec::parse_launch_spec_with_limits(args, limits)?;
    let profile = parse_profile_reference(args)?;
    Ok(SubagentArgs {
        overrides,
        system_prompt,
        task,
        expected_result,
        target_files,
        tools,
        model_type,
        model_name,
        context_tokens_cap,
        goal,
        plan,
        worktree_mode,
        completion_push: PushMode::from_args(args)?,
        launch_spec,
        profile,
        preview_only,
    })
}

fn parse_profile_reference(
    args: &HashMap<String, Value>,
) -> Result<Option<ProfileReference>, String> {
    let name_of = |value: &Value| -> Result<String, String> {
        value
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "argument `profile.name` must be a non-empty string".to_string())
    };
    match args.get("profile") {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::String(_)) => Ok(Some(ProfileReference {
            name: name_of(value)?,
            revision: None,
        })),
        Some(Value::Object(object)) => {
            if object
                .keys()
                .any(|key| !matches!(key.as_str(), "name" | "revision"))
            {
                return Err("unsupported field in argument `profile`".to_string());
            }
            let name = name_of(object.get("name").unwrap_or(&Value::Null))?;
            let revision = match object.get("revision") {
                None | Some(Value::Null) => None,
                Some(Value::Number(number)) => Some(
                    number
                        .as_u64()
                        .filter(|revision| *revision > 0)
                        .ok_or_else(|| {
                            "argument `profile.revision` must be a positive integer".to_string()
                        })?,
                ),
                other => {
                    return Err(format!(
                        "argument `profile.revision` must be a positive integer: {other:?}"
                    ))
                }
            };
            Ok(Some(ProfileReference {
                name,
                revision,
            }))
        }
        other => Err(format!(
            "argument `profile` must be a string or object: {other:?}"
        )),
    }
}

fn parse_required_string(args: &HashMap<String, Value>, name: &str) -> Result<String, String> {
    match args.get(name) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        Some(Value::String(_)) | None => Err(format!("Missing argument `{name}`")),
        Some(value) => Err(format!(
            "argument `{name}` must be a non-empty string: {value:?}"
        )),
    }
}

fn parse_optional_string(
    args: &HashMap<String, Value>,
    name: &str,
) -> Result<Option<String>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_string())),
        Some(value) => Err(format!("argument `{name}` must be a string: {value:?}")),
    }
}

fn parse_optional_csv(
    args: &HashMap<String, Value>,
    name: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = parse_optional_string(args, name)? else {
        return Ok(None);
    };
    let tools = value
        .split(',')
        .map(str::trim)
        .filter(|tool| !tool.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    Ok((!tools.is_empty()).then_some(tools))
}

fn parse_target_files(args: &HashMap<String, Value>) -> Result<Vec<String>, String> {
    match args.get("target_files") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                Value::String(path) if !path.trim().is_empty() => Ok(path.trim().to_string()),
                Value::String(_) => {
                    Err("argument `target_files` contains an empty string".to_string())
                }
                other => Err(format!(
                    "argument `target_files` contains a non-string value: {other:?}"
                )),
            })
            .collect(),
        Some(value) => Err(format!(
            "argument `target_files` must be an array of strings: {value:?}"
        )),
    }
}

fn parse_optional_bool(
    args: &HashMap<String, Value>,
    name: &str,
    default: bool,
) -> Result<bool, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => refact_tool_api::coerce_bool(value)
            .ok_or_else(|| format!("argument `{name}` must be true or false: {value:?}")),
    }
}

fn parse_goal(args: &HashMap<String, Value>) -> Result<Option<SpawnGoal>, String> {
    let Some(value) = args.get("goal") else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::String(content) if !content.trim().is_empty() => Ok(Some(SpawnGoal {
            content: content.trim().to_string(),
            criteria: Vec::new(),
            budget: None,
        })),
        Value::String(_) => Err("argument `goal` must not be empty".to_string()),
        Value::Object(object) => {
            let content = object
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|content| !content.is_empty())
                .ok_or_else(|| "argument `goal.content` must be a non-empty string".to_string())?
                .to_string();
            let criteria = match object.get("criteria") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => serde_json::from_value::<Vec<GoalCriterion>>(value.clone())
                    .map_err(|error| format!("argument `goal.criteria` is malformed: {error}"))?,
            };
            let budget = match object.get("budget") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    serde_json::from_value::<GoalBudget>(value.clone())
                        .map_err(|error| format!("argument `goal.budget` is malformed: {error}"))?
                        .without_hard_limits(),
                ),
            };
            Ok(Some(SpawnGoal {
                content,
                criteria,
                budget,
            }))
        }
        other => Err(format!(
            "argument `goal` must be a string or object: {other:?}"
        )),
    }
}

async fn available_tools(gcx: Arc<crate::global_context::GlobalContext>) -> HashSet<String> {
    let mut names = get_available_tools(gcx)
        .await
        .into_iter()
        .map(|tool| tool.tool_description().name)
        .collect::<HashSet<_>>();
    names.extend(SUBAGENT_FORCE_TOOLS.iter().map(|tool| (*tool).to_string()));
    names
}

fn canonical_tool_name(tool: &str) -> String {
    let normalized = tool.trim().to_ascii_lowercase();
    let normalized =
        if normalized.starts_with(crate::llm::adapters::claude_code_compat::MCP_TOOL_PREFIX) {
            crate::llm::adapters::claude_code_compat::cc_resolve_tool_name(&normalized)
        } else {
            normalized
        };
    if normalized == "grep" {
        return "search_pattern".to_string();
    }
    crate::llm::adapters::claude_code_compat::CC_TOOL_RENAMES
        .iter()
        .find_map(|(original, renamed)| (*renamed == normalized).then(|| (*original).to_string()))
        .unwrap_or(normalized)
}

fn normalize_explicit_tools(
    requested: &[String],
    available: &HashSet<String>,
) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for tool in requested {
        let canonical = canonical_tool_name(tool);
        if !available.contains(&canonical) {
            let mut names = available.iter().cloned().collect::<Vec<_>>();
            names.sort();
            return Err(format!(
                "Unknown tool `{}`. Available tools: {}",
                tool.trim(),
                names.join(", ")
            ));
        }
        if seen.insert(canonical.clone()) {
            result.push(canonical);
        }
    }
    Ok(result)
}

async fn resolve_model(
    gcx: Arc<crate::global_context::GlobalContext>,
    model_name: Option<&str>,
    model_type: Option<&str>,
    parent_model: &str,
) -> Result<(String, Option<String>), String> {
    let caps = try_load_caps_quickly_if_not_present(gcx, 0)
        .await
        .map_err(|error| format!("failed to load caps: {error:?}"))?;
    let model_id = if let Some(model_name) = model_name {
        model_name.to_string()
    } else if let Some(model_type) = model_type {
        let slot = match model_type {
            "default" => &caps.defaults.chat_default_model,
            "light" => &caps.defaults.chat_light_model,
            "thinking" => &caps.defaults.chat_thinking_model,
            "buddy" => &caps.defaults.chat_buddy_model,
            "model_2" => &caps.defaults.chat_model_2,
            "task_planner" => &caps.defaults.task_planner_agent_model,
            _ => unreachable!("model type validated before resolution"),
        };
        if slot.trim().is_empty() {
            return Err(format!(
                "model_type `{model_type}` is not configured. Configured model slots: {}",
                configured_model_slots(&caps)
            ));
        }
        slot.clone()
    } else {
        parent_model.to_string()
    };
    let selected_type = model_name
        .is_none()
        .then(|| model_type.map(str::to_string))
        .flatten();
    let model = crate::caps::resolve_chat_model(caps, &model_id)
        .map_err(|error| format!("model `{model_id}` is not available: {error}"))?;
    Ok((model.base.id.clone(), selected_type))
}

fn configured_model_slots(caps: &crate::caps::CodeAssistantCaps) -> String {
    [
        ("default", &caps.defaults.chat_default_model),
        ("light", &caps.defaults.chat_light_model),
        ("thinking", &caps.defaults.chat_thinking_model),
        ("buddy", &caps.defaults.chat_buddy_model),
        ("model_2", &caps.defaults.chat_model_2),
        ("task_planner", &caps.defaults.task_planner_agent_model),
    ]
    .into_iter()
    .filter(|(_, model)| !model.trim().is_empty())
    .map(|(name, model)| format!("{name}={model}"))
    .collect::<Vec<_>>()
    .join(", ")
}

async fn peer_snapshot(
    app: &crate::app_state::AppState,
    root_chat_id: &str,
    target_files: &[String],
) -> String {
    let requested = target_files
        .iter()
        .map(|path| crate::agents::registry::normalize_path_for_overlap(path))
        .collect::<HashSet<_>>();
    let peers = app
        .agents
        .list_all()
        .await
        .into_iter()
        .filter(|record| {
            !record.status.is_terminal()
                && (record.parent_root_chat_id.as_deref() == Some(root_chat_id)
                    || record.parent_chat_id == root_chat_id)
        })
        .collect::<Vec<_>>();
    if peers.is_empty() {
        return "(no active peers)".to_string();
    }
    let mut lines = Vec::new();
    for peer in peers {
        lines.push(format!(
            "- {} — status: {}; target_files: {}; current_tool: {}",
            peer.title,
            peer.status.as_str(),
            files_label(&peer.target_files),
            peer.current_tool.unwrap_or_else(|| "-".to_string()),
        ));
        let overlaps = peer
            .target_files
            .iter()
            .filter(|path| {
                requested.contains(&crate::agents::registry::normalize_path_for_overlap(path))
            })
            .collect::<Vec<_>>();
        if !overlaps.is_empty() {
            lines.push(format!(
                "  ⚠ Overlap warning: {} targets {}",
                peer.title,
                overlaps
                    .into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    lines.join("\n")
}

fn build_subagent_prompt(
    task: &str,
    expected_result: &str,
    target_files: &[String],
    peers: &str,
    goal_installed: bool,
    deliverable: Option<&refact_chat_api::DeliverableContract>,
    handoff_limits: &refact_chat_api::HandoffLimits,
) -> String {
    let mut prompt = format!("# Role\nYou are a background child agent started by a parent chat through the `subagent` tool. The system prompt and project context above come from your parent chat. You do not talk to the user directly; your final message is delivered to the parent.\n\n# Your Task\n{task}\n\n# Expected Result\n{expected_result}\n\n");
    if !target_files.is_empty() {
        prompt.push_str("# Target Files\nONLY edit files in this list:\n");
        for path in target_files {
            prompt.push_str(&format!("- {path}\n"));
        }
        prompt.push('\n');
    }
    prompt.push_str(&format!("# Active peers\n{peers}\n\n"));
    if let Some(contract) = deliverable {
        prompt.push_str(&contract.render_instructions());
        prompt.push_str("\n\n");
    }
    prompt.push_str(&refact_chat_api::handoff::render_instructions(
        handoff_limits,
    ));
    prompt.push_str("\n\n");
    prompt.push_str("# Rules\n- Complete the task and expected result as stated; an installed plan and goal are ground truth. Report what you could not meet instead of narrowing or reinterpreting it.\n- Check `agents_overview` before touching files that peers target; surface conflict markers and overlapping work instead of overwriting another agent's changes.\n- You may run tests, builds and linters when your tools allow it.\n- Publish meaningful progress with `tasks_set` and `progress_report`.\n- Sibling digest notices arrive automatically. Ask the parent precise questions with `agent_message(to=\"parent\", text=\"...\", expects_reply=true)` and watch for `[message from parent/user]` notices.\n");
    if goal_installed {
        prompt.push_str("- An installed goal is ground truth: call `validate_goal` before finishing and report unmet criteria.\n");
    }
    prompt.push_str("\n# Final report\nYour final message must be a complete, self-contained report of findings, changes, verification evidence and concerns. If woken again after finishing, restate the full updated report.\nEnd with exactly:\n\nStatus: DONE | DONE_WITH_CONCERNS | NEEDS_CONTEXT | BLOCKED\n\n- Findings: <what you learned or verified>\n- Changes: <files changed and what changed>\n- Evidence: <paths, commands, outputs, or other proof>\n- Concerns: <risks, assumptions, overlaps; requirements not met; test or CI changes and why>\n- Next action: <one concrete next step>\n");
    prompt
}

pub(crate) fn build_background_start_tool_result(
    handle: &crate::agents::spawn::SpawnHandle,
    task: &str,
    parent_chat_id: &str,
    model: &str,
    model_type: Option<&str>,
    peers: &str,
    tool_call_id: &str,
) -> ContextEnum {
    let mut lines = vec![
        format!(
            "✓ Accepted background subagent: {}",
            truncate_chars(task, 60)
        ),
        format!("- agent_id: {}", handle.agent_id),
        "- status: queued".to_string(),
        format!("- child_chat_id: {}", handle.child_chat_id),
        format!("- model: {model}"),
    ];
    if let Some(model_type) = model_type {
        lines.push(format!("- model_type: {model_type}"));
    }
    if let Some(branch) = &handle.worktree_branch {
        lines.push(format!("- worktree_branch: {branch}"));
        lines.push(format!(
            "- auto_merge: {}",
            handle.auto_merge.unwrap_or(false)
        ));
    }
    lines.extend([
        String::new(),
        format!(
            "Open the child trajectory: [view](refact://chat/{})",
            handle.child_chat_id
        ),
        String::new(),
        "The completion will be pushed back into this chat automatically.".to_string(),
    ]);
    if peers.contains("⚠ Overlap warning") {
        lines.extend([
            String::new(),
            "Peer overlap warnings:".to_string(),
            peers.to_string(),
        ]);
    }
    tool_message(
        lines.join("\n"),
        tool_call_id,
        Map::from_iter([
            ("background_agent_id".to_string(), json!(handle.agent_id)),
            ("background_agent_kind".to_string(), json!("subagent")),
            ("background_agent_status".to_string(), json!("queued")),
            ("child_chat_id".to_string(), json!(handle.child_chat_id)),
            ("launch_revision".to_string(), json!(handle.launch_revision)),
            ("launch_digest".to_string(), json!(handle.launch_digest)),
            ("model".to_string(), json!(model)),
            ("model_type".to_string(), json!(model_type)),
            ("worktree_branch".to_string(), json!(handle.worktree_branch)),
            ("auto_merge".to_string(), json!(handle.auto_merge)),
            (
                "background_agent_parent_chat_id".to_string(),
                json!(parent_chat_id),
            ),
        ]),
    )
}

fn build_launch_preview_tool_result(
    args: &SubagentArgs,
    resolved: Option<&ResolvedLaunchContext>,
    profile: Option<&crate::agents::profile::ResolvedProfile>,
    effective: Result<&crate::agents::spawn::LaunchEffective, &str>,
    tool_call_id: &str,
) -> ContextEnum {
    let mut lines = vec![
        "# Launch Preview (no child spawned)".to_string(),
        String::new(),
        "## Requested Configuration (not applied authority)".to_string(),
        format!("- task: {}", preview_value(&args.task)),
        format!(
            "- model_name: {}",
            preview_value(args.model_name.as_deref().unwrap_or("(not specified)"))
        ),
        format!(
            "- model_type: {}",
            preview_value(args.model_type.as_deref().unwrap_or("(not specified)"))
        ),
        format!(
            "- context_tokens_cap: {}",
            args.context_tokens_cap
                .map_or("(not specified)".to_string(), |cap| cap.to_string())
        ),
        format!(
            "- worktree_mode: {}",
            match &args.worktree_mode {
                SpawnWorktreeMode::Inherit => "inherit".to_string(),
                SpawnWorktreeMode::Isolated {
                    auto_merge,
                } => format!("isolated (auto_merge={auto_merge})"),
            }
        ),
        format!(
            "- tools: {}",
            args.tools
                .as_ref()
                .map(|tools| preview_names(tools))
                .unwrap_or_else(|| "inherit within caller/profile ceiling".to_string())
        ),
        format!(
            "- goal_budget: {}",
            args.goal
                .as_ref()
                .and_then(|goal| goal.budget.as_ref())
                .map(|budget| preview_value(&json!(budget).to_string()))
                .unwrap_or_else(|| "(not specified)".to_string())
        ),
    ];
    lines.push(String::new());
    match effective {
        Ok(effective) => {
            let tools = match &effective.tools {
                crate::subchat::ToolsPolicy::None => "none (0)".to_string(),
                crate::subchat::ToolsPolicy::Only(tools)
                | crate::subchat::ToolsPolicy::Supervised {
                    tools, ..
                } => preview_names(tools),
                crate::subchat::ToolsPolicy::All => "unresolved authority".to_string(),
            };
            lines.extend([
                "## Applied Launch (prepared; not dispatched)".to_string(),
                format!("- model: {}", preview_value(&effective.model)),
                format!(
                    "- context_tokens_cap: {}",
                    effective
                        .context_tokens_cap
                        .map_or("none (model window)".to_string(), |cap| cap.to_string())
                ),
                format!("- temperature: {:?}", effective.temperature),
                format!("- frequency_penalty: {:?}", effective.frequency_penalty),
                format!("- max_tokens: {:?}", effective.max_tokens),
                format!("- boost_reasoning: {:?}", effective.boost_reasoning),
                format!("- reasoning_effort: {:?}", effective.reasoning_effort),
                format!("- thinking_budget: {:?}", effective.thinking_budget),
                format!("- parallel_tool_calls: {:?}", effective.parallel_tool_calls),
                format!("- prompt_source: {:?}", effective.prompt_source),
                format!("- prompt_chars: {:?}", effective.prompt_chars),
                format!(
                    "- inherited_context_markers: {:?}",
                    effective.inherited_context_markers
                ),
                format!("- child_toolset: {:?}", effective.child_toolset),
                format!("- n_ctx: {}", effective.n_ctx),
                format!("- mode: {}", preview_value(&effective.mode)),
                format!("- tools: {tools}"),
                format!(
                    "- worktree_mode: {}",
                    preview_value(&effective.worktree_mode)
                ),
                "- max_steps: unlimited".to_string(),
                "- goal_budget: not part of the applied snapshot".to_string(),
                format!("- subchat_depth: {}", effective.subchat_depth),
                format!("- stateful: {}", effective.stateful),
                format!(
                    "- autonomous_no_confirm: {}",
                    effective.autonomous_no_confirm
                ),
                format!(
                    "- auto_approve_editing_tools: {}",
                    effective.auto_approve_editing_tools
                ),
                format!(
                    "- auto_approve_dangerous_commands: {}",
                    effective.auto_approve_dangerous_commands
                ),
                format!("- prepared_messages: {}", effective.messages),
                format!(
                    "- accepted_bytes: {} / {}",
                    effective.accepted_bytes, effective.accepted_byte_limit
                ),
            ]);
        }
        Err(error) => lines.extend([
            "## Launch Blocked".to_string(),
            format!("- {}", preview_value(error)),
            "- applied_launch: unavailable; requested settings are not applied authority"
                .to_string(),
        ]),
    }
    match profile {
        None => lines.push("- profile: (none; run-only configuration)".to_string()),
        Some(profile) => {
            lines.push(String::new());
            lines.push("## Profile Provenance".to_string());
            lines.push(format!(
                "- profile: {} (revision {})",
                preview_value(&profile.name),
                profile.revision
            ));
            lines.push(format!(
                "- contributed: {}",
                preview_names(&profile.provenance.contributed)
            ));
            lines.push(format!(
                "- narrowed by this run: {}",
                preview_names(&profile.provenance.narrowed)
            ));
            for note in profile.provenance.notes.iter().take(20) {
                lines.push(format!("- note: {}", preview_value(note)));
            }
        }
    }
    match resolved {
        None => lines.push("- launch_spec: (not provided; legacy defaults apply)".to_string()),
        Some(resolved) => {
            lines.push(String::new());
            lines.push("## Resolved Context".to_string());
            if resolved.prepended_messages.is_empty() {
                lines.push("(no context messages resolved)".to_string());
            } else {
                for message in &resolved.prepended_messages {
                    lines.push(format!(
                        "- [{}] {}",
                        message.role,
                        truncate_chars(&message.content.content_text_only(), 120)
                    ));
                }
            }
            if !resolved.skipped.is_empty() {
                lines.push(String::new());
                lines.push("## Skipped/Withheld Entries".to_string());
                for skipped in &resolved.skipped {
                    lines.push(format!("- {}: {}", skipped.description, skipped.reason));
                }
            }
            if !resolved.excluded.is_empty() {
                lines.push("## Fork Exclusions".into());
                for excluded in &resolved.excluded {
                    lines.push(format!("- {}: {}", excluded.description, excluded.reason));
                }
            }
            lines.push(String::new());
            lines.push(format!("- estimated_tokens: {}", resolved.estimated_tokens));
        }
    }
    let mut extra = Map::from_iter([
        ("preview".to_string(), json!(true)),
        (
            "skipped_count".to_string(),
            json!(resolved.map(|r| r.skipped.len()).unwrap_or(0)),
        ),
        (
            "estimated_tokens".to_string(),
            json!(resolved.map(|r| r.estimated_tokens).unwrap_or(0)),
        ),
        (
            "serialized_bytes".to_string(),
            json!(resolved.map(|r| r.serialized_bytes).unwrap_or(0)),
        ),
        (
            "context_sources".into(),
            json!(resolved
                .map(|resolved| resolved
                    .prepended_messages
                    .iter()
                    .filter_map(|message| message.extra.get("launch_context_source"))
                    .collect::<Vec<_>>())
                .unwrap_or_default()),
        ),
        (
            "skipped".into(),
            json!(resolved.map(|r| r.skipped.clone()).unwrap_or_default()),
        ),
        (
            "exclusions".into(),
            json!(resolved.map(|r| r.excluded.clone()).unwrap_or_default()),
        ),
    ]);
    if let Err(reason) = effective {
        extra.insert("launch_blocked".into(), json!(reason));
    }
    if let Some(profile) = profile {
        extra.insert("profile".into(), json!(profile));
    }
    tool_message(lines.join("\n"), tool_call_id, extra)
}

fn preview_value(value: &str) -> String {
    let mut chars = value.trim().chars();
    let mut text = chars
        .by_ref()
        .take(256)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>();
    if chars.next().is_some() {
        text.push_str("… [truncated]");
    }
    text
}

fn preview_names(values: &[String]) -> String {
    let mut names = values
        .iter()
        .take(20)
        .map(|value| preview_value(value))
        .collect::<Vec<_>>()
        .join(", ");
    if values.len() > 20 {
        names.push_str(" … [truncated]");
    }
    format!("{} ({})", names, values.len())
}

fn attach_subagent_output(extra: &mut Map<String, Value>) {
    let output = SubagentOutput {
        agent_id: extra
            .get("background_agent_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        child_chat_id: extra
            .get("child_chat_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: extra
            .get("background_agent_status")
            .and_then(Value::as_str)
            .unwrap_or(if extra.contains_key("launch_blocked") {
                "blocked"
            } else {
                "preview"
            })
            .into(),
        model: extra
            .get("model")
            .or_else(|| extra.get("effective_model"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    extra.insert(
        refact_tool_api::tool_output::TOOL_OUTPUT_EXTRA_KEY.into(),
        serde_json::to_value(output).expect("subagent output is serializable"),
    );
}

fn tool_message(content: String, tool_call_id: &str, mut extra: Map<String, Value>) -> ContextEnum {
    attach_subagent_output(&mut extra);
    ContextEnum::ChatMessage(ChatMessage {
        role: "tool".to_string(),
        content: ChatContent::SimpleText(content),
        tool_call_id: tool_call_id.to_string(),
        preserve: Some(true),
        extra,
        output_filter: Some(OutputFilter::no_limits()),
        ..Default::default()
    })
}

fn files_label(files: &[String]) -> String {
    if files.is_empty() {
        "-".to_string()
    } else {
        files.join(", ")
    }
}

fn short_title(prefix: &str, task: &str) -> String {
    let truncated = truncate_chars(task, 50);
    if task.chars().count() > 50 {
        format!("{prefix}: {truncated}…")
    } else {
        format!("{prefix}: {truncated}")
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use crate::app_state::AppState;
    use crate::caps::{BaseModelRecord, ChatModelRecord, CodeAssistantCaps};
    use crate::subchat::{SubchatResult, ToolsPolicy};
    use serial_test::serial;

    fn args() -> HashMap<String, Value> {
        HashMap::from([
            ("task".to_string(), json!("Implement frog support")),
            ("expected_result".to_string(), json!("Frogs are supported")),
        ])
    }

    #[tokio::test]
    async fn inherited_prompt_is_exact_allowlisted_preamble_and_override_only_replaces_system() {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let mut messages = vec![ChatMessage::new("system".into(), "PARENT".into())];
        for marker in [
            "project_context",
            "memories_context",
            "buddy_project_memory_pulse",
            "skills_context",
            "task_briefing",
            "mcp_lazy_index",
        ] {
            let mut message = ChatMessage::new("context_file".into(), format!("body {marker}"));
            message.tool_call_id = marker.into();
            messages.push(message);
        }
        messages.push(ChatMessage::new("user".into(), "conversation".into()));
        messages.push(ChatMessage::new("assistant".into(), "answer".into()));
        let mut enrichment = ChatMessage::new("context_file".into(), "late".into());
        enrichment.tool_call_id = "project_context".into();
        messages.push(enrichment);
        let thread = crate::chat::types::ThreadParams::default();
        let inherited = inherited_preamble(&messages, &thread, None, &gcx).unwrap();
        assert_eq!(inherited.len(), 5);
        assert_eq!(inherited[0].content.content_text_only(), "PARENT");
        for index in 1..5 {
            assert_eq!(
                serde_json::to_value(&inherited[index]).unwrap(),
                serde_json::to_value(&messages[index]).unwrap()
            );
        }
        let overridden =
            inherited_preamble(&messages, &thread, Some("  OVERRIDE\n"), &gcx).unwrap();
        assert_eq!(overridden[0].content.content_text_only(), "  OVERRIDE\n");
        assert_eq!(
            serde_json::to_value(&overridden[1..]).unwrap(),
            serde_json::to_value(&inherited[1..]).unwrap()
        );
        assert_eq!(
            inherited_preamble(&[], &thread, None, &gcx).unwrap_err(),
            "parent system prompt unavailable; pass system_prompt"
        );
        let nested = inherited_preamble(&inherited, &thread, None, &gcx).unwrap();
        assert_eq!(
            serde_json::to_value(nested).unwrap(),
            serde_json::to_value(inherited).unwrap()
        );
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn inherited_preamble_normal_and_restricted_zones_preserve_nested_prompt() {
        let (ccx, app, _parent, workspace) = profile_parent().await;
        let root = workspace.path().canonicalize().unwrap();
        let mut messages = vec![ChatMessage::new(
            "system".into(),
            "  ORIGINAL PARENT\n".into(),
        )];
        for marker in [
            "project_context",
            "memories_context",
            "buddy_project_memory_pulse",
            "skills_context",
        ] {
            let mut message = ChatMessage::new("context_file".into(), "".into());
            message.tool_call_id = marker.into();
            message.content = serde_json::from_value(json!([{"file_name": root.join("context.md").to_string_lossy(), "file_content":"context", "line1":1,"line2":1}])).unwrap();
            messages.push(message);
        }
        let thread = crate::chat::types::ThreadParams::default();
        let inherited = inherited_preamble(&messages, &thread, None, &app.gcx).unwrap();
        assert_eq!(inherited.len(), messages.len());
        for (copy, original) in inherited.iter().zip(&messages) {
            let mut without_privacy = copy.clone();
            without_privacy.extra.remove("privacy");
            assert_eq!(
                serde_json::to_value(&without_privacy).unwrap(),
                serde_json::to_value(original).unwrap()
            );
            let records =
                crate::privacy::records::records_to_carry(std::slice::from_ref(copy)).unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].zone, "normal");
            assert_eq!(
                records[0].attribution,
                refact_privacy::Attribution::Declared
            );
            assert_eq!(
                records[0].path,
                if copy.role == "system" {
                    root.clone()
                } else {
                    root.join("context.md")
                }
                .to_string_lossy()
            );
        }
        let prepared =
            crate::subchat::prepare_subchat_messages(&app.gcx, inherited, "test/default").unwrap();
        assert_eq!(prepared.len(), 5);
        assert_eq!(
            prepared[0].content.content_text_only(),
            "  ORIGINAL PARENT\n"
        );
        crate::privacy::save_privacy_policy(
            app.gcx.clone(),
            refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "restricted".into(),
                    patterns: vec![
                        format!("{}/**", root.display()),
                        root.to_string_lossy().into_owned(),
                    ],
                    send_to: vec!["test".into()],
                    on_shell_read: refact_privacy::ShellBehavior::Withhold,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let inherited = inherited_preamble(&messages, &thread, None, &app.gcx).unwrap();
        assert!(!crate::privacy::records::records_to_carry(&inherited)
            .unwrap()
            .is_empty());
        let prepared =
            crate::subchat::prepare_subchat_messages(&app.gcx, inherited, "test/default").unwrap();
        assert_eq!(
            prepared[0].content.content_text_only(),
            crate::subchat::GUARDED_REPORT_INSTRUCTION
        );
        let nested = inherited_preamble(&prepared, &thread, None, &app.gcx).unwrap();
        assert_eq!(nested[0].content.content_text_only(), "  ORIGINAL PARENT\n");
        assert_eq!(nested.len(), 5);
        let carried = crate::privacy::records::records_to_carry(&nested).unwrap();
        assert!(!carried.is_empty());
        for message in &prepared[1..] {
            let old_records =
                crate::privacy::records::records_to_carry(std::slice::from_ref(message)).unwrap();
            let copied = nested
                .iter()
                .find(|copy| copy.role == message.role && copy.tool_call_id == message.tool_call_id)
                .unwrap();
            let copied_records =
                crate::privacy::records::records_to_carry(std::slice::from_ref(copied)).unwrap();
            assert!(old_records
                .iter()
                .all(|record| copied_records.contains(record)));
        }
        ccx.lock().await.messages = messages;
        let request = args();
        let mut policy = (*app.gcx.privacy_policy_load.read().unwrap().policy).clone();
        policy.zones[0].send_to = vec!["forbidden".into()];
        crate::privacy::save_privacy_policy(app.gcx.clone(), policy)
            .await
            .unwrap();
        let error = run_subagent(&app, &ccx, "forbidden-inherited", request)
            .await
            .unwrap_err();
        assert_eq!(error, "launch context is no longer permitted");
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        assert_eq!(app.chat.sessions.read().await.len(), 1);
        assert!(app
            .chat
            .sessions
            .read()
            .await
            .contains_key("profile-parent"));
    }

    #[test]
    fn raw_hparams_inherit_and_overrides_replace_reasoning_as_a_unit() {
        let parent = crate::chat::types::ThreadParams {
            mode: "explore".into(),
            tool_use: "cat".into(),
            temperature: Some(0.37),
            frequency_penalty: Some(-0.43),
            max_tokens: Some(1234),
            boost_reasoning: Some(true),
            reasoning_effort: Some("high".into()),
            thinking_budget: Some(345),
            parallel_tool_calls: Some(true),
            context_tokens_cap: Some(98765),
            include_project_info: false,
            checkpoints_enabled: false,
            auto_enrichment_enabled: Some(false),
            code_mode_enabled: Some(false),
            auto_compact_enabled: Some(false),
            auto_compression_cap: Some(6789),
            auto_compression_cap_pending: true,
            active_skill: Some("not inherited".into()),
            previous_response_id: Some("not inherited".into()),
            recovery_policy: Some(refact_core::recovery::RecoveryPolicyOverrides {
                max_retries: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        };
        let parsed = parse_subagent_args(&args()).unwrap();
        let inherited = inherited_thread(&parent, &parsed, None).unwrap();
        let p = serde_json::to_value(&parent).unwrap();
        let c = serde_json::to_value(&inherited).unwrap();
        for field in [
            "mode",
            "tool_use",
            "temperature",
            "frequency_penalty",
            "max_tokens",
            "boost_reasoning",
            "reasoning_effort",
            "thinking_budget",
            "parallel_tool_calls",
            "context_tokens_cap",
            "include_project_info",
            "checkpoints_enabled",
            "auto_enrichment_enabled",
            "code_mode_enabled",
            "auto_compact_enabled",
            "auto_compression_cap",
            "auto_compression_cap_pending",
            "recovery_policy",
        ] {
            assert_eq!(p[field], c[field], "{field}");
        }
        assert!(inherited.active_skill.is_none());
        assert!(inherited.previous_response_id.is_none());
        assert_ne!(inherited.id, parent.id);
        let mut request = args();
        request.insert("reasoning_effort".into(), json!("minimal"));
        request.insert("temperature".into(), json!(0.8));
        let overridden =
            inherited_thread(&parent, &parse_subagent_args(&request).unwrap(), None).unwrap();
        assert_eq!(overridden.reasoning_effort.as_deref(), Some("minimal"));
        assert_eq!(overridden.boost_reasoning, None);
        assert_eq!(overridden.thinking_budget, None);
        assert_eq!(overridden.temperature, Some(0.8));
        for (field, stored, value) in [
            ("temperature", "temperature", json!(0.8_f32)),
            ("frequency_penalty", "frequency_penalty", json!(-0.9_f32)),
            ("max_new_tokens", "max_tokens", json!(9123)),
            ("parallel_tool_calls", "parallel_tool_calls", json!(false)),
            ("boost_reasoning", "boost_reasoning", json!(false)),
            ("thinking_budget", "thinking_budget", json!(456)),
            ("context_tokens_cap", "context_tokens_cap", json!(12345)),
            (
                "recovery_policy",
                "recovery_policy",
                json!({"max_retries":5,"mode":null,"delay_ms":null,"total_timeout_ms":null}),
            ),
        ] {
            let mut request = args();
            request.insert(field.into(), value.clone());
            let thread =
                inherited_thread(&parent, &parse_subagent_args(&request).unwrap(), None).unwrap();
            assert_eq!(
                serde_json::to_value(thread).unwrap()[stored],
                value,
                "{field}"
            );
        }
        for (field, value) in [
            ("reasoning_effort", json!("minimal")),
            ("thinking_budget", json!(456)),
            ("boost_reasoning", json!(false)),
        ] {
            let mut request = args();
            request.insert(field.into(), value.clone());
            let thread =
                inherited_thread(&parent, &parse_subagent_args(&request).unwrap(), None).unwrap();
            let actual = serde_json::to_value(thread).unwrap();
            for reasoning in ["reasoning_effort", "thinking_budget", "boost_reasoning"] {
                assert_eq!(
                    actual[reasoning],
                    if field == reasoning {
                        value.clone()
                    } else {
                        Value::Null
                    },
                    "{field}: {reasoning}"
                );
            }
        }
        for (field, invalid) in [
            ("temperature", json!(-1)),
            ("max_new_tokens", json!(0)),
            ("thinking_budget", json!(1.5)),
            ("reasoning_effort", json!("bogus")),
            ("parallel_tool_calls", json!("yes")),
            ("recovery_policy", json!({"max_retries":999999})),
        ] {
            let mut request = args();
            request.insert(field.into(), invalid);
            assert!(parse_subagent_args(&request).is_err(), "{field}");
        }
    }

    #[test]
    fn all_parent_approval_combinations_are_raw_defaults_and_overrides_only_narrow() {
        for flags in 0..8 {
            let parent = crate::chat::types::ThreadParams {
                autonomous_no_confirm: flags & 1 != 0,
                auto_approve_editing_tools: flags & 2 != 0,
                auto_approve_dangerous_commands: flags & 4 != 0,
                ..Default::default()
            };
            let defaults =
                inherited_thread(&parent, &parse_subagent_args(&args()).unwrap(), None).unwrap();
            assert_eq!(
                (
                    defaults.autonomous_no_confirm,
                    defaults.auto_approve_editing_tools,
                    defaults.auto_approve_dangerous_commands
                ),
                (
                    parent.autonomous_no_confirm,
                    parent.auto_approve_editing_tools,
                    parent.auto_approve_dangerous_commands
                )
            );
            for (field, enabled) in [
                ("autonomous_no_confirm", parent.autonomous_no_confirm),
                (
                    "auto_approve_editing_tools",
                    parent.auto_approve_editing_tools,
                ),
                (
                    "auto_approve_dangerous_commands",
                    parent.auto_approve_dangerous_commands,
                ),
            ] {
                let mut request = args();
                request.insert(field.into(), json!(false));
                assert!(
                    inherited_thread(&parent, &parse_subagent_args(&request).unwrap(), None)
                        .is_ok()
                );
                request.insert(field.into(), json!(true));
                assert_eq!(
                    inherited_thread(&parent, &parse_subagent_args(&request).unwrap(), None)
                        .is_ok(),
                    enabled
                );
            }
        }
    }

    async fn install_test_caps(gcx: Arc<crate::global_context::GlobalContext>) {
        let mut caps = CodeAssistantCaps::default();
        for slot in [
            "default",
            "light",
            "thinking",
            "buddy",
            "model_2",
            "task_planner",
        ] {
            let model_id = format!("test/{slot}");
            caps.chat_models.insert(
                model_id.clone(),
                Arc::new(ChatModelRecord {
                    base: BaseModelRecord {
                        id: model_id.clone(),
                        name: model_id.clone(),
                        n_ctx: 200_000,
                        endpoint: "https://example.com/v1/chat/completions".to_string(),
                        ..Default::default()
                    },
                    supports_tools: true,
                    supports_agent: true,
                    max_output_tokens: Some(16_000),
                    ..Default::default()
                }),
            );
        }
        caps.defaults.chat_default_model = "test/default".to_string();
        caps.defaults.chat_light_model = "test/light".to_string();
        caps.defaults.chat_thinking_model = "test/thinking".to_string();
        caps.defaults.chat_buddy_model = "test/buddy".to_string();
        caps.defaults.chat_model_2 = "test/model_2".to_string();
        caps.defaults.task_planner_agent_model = "test/task_planner".to_string();
        let mut caps_state = gcx.caps_state.write().await;
        caps_state.caps = Some(Arc::new(caps));
        caps_state.last_attempted_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
    }

    async fn test_context(
        parent_chat_id: &str,
    ) -> (Arc<AMutex<AtCommandsContext>>, tempfile::TempDir) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let workspace = tempfile::tempdir().expect("subagent test workspace");
        *gcx.privacy_settings.write().unwrap() = Arc::new(crate::privacy::PrivacySettings {
            loaded_ts: u64::MAX / 2,
            ..Default::default()
        });
        *gcx.documents_state.workspace_folders.lock().unwrap() =
            vec![workspace.path().canonicalize().unwrap()];
        install_test_caps(gcx.clone()).await;
        let app = AppState::from_gcx(gcx).await;
        let context = Arc::new(AMutex::new(
            AtCommandsContext::new_from_app(
                app,
                4096,
                20,
                false,
                vec![ChatMessage::new("system".into(), "PARENT".into())],
                parent_chat_id.to_string(),
                Some("root-chat".to_string()),
                "test/default".to_string(),
                None,
                None,
            )
            .await,
        ));
        (context, workspace)
    }

    #[serial(test_runner)]
    #[tokio::test]
    async fn unsupported_sandbox_is_refused_before_preview_or_launch() {
        let (ccx, workspace) = test_context("parent").await;
        let app = ccx.lock().await.app.clone();
        let mut parent = crate::chat::types::ChatSession::new("parent".into());
        parent.thread.model = "test/default".into();
        parent.work_project_root = Some(dunce::canonicalize(workspace.path()).unwrap());
        app.chat
            .sessions
            .write()
            .await
            .insert("parent".into(), Arc::new(AMutex::new(parent)));
        let _runner =
            crate::agents::spawn::install_test_runner(Arc::new(|_gcx, _messages, _cfg| {
                Box::pin(async {
                    Ok(SubchatResult {
                        messages: vec![],
                        metering: Map::new(),
                        chat_id: None,
                        aborted: false,
                    })
                })
            }));
        for action in ["preview", "run"] {
            for sandbox in [
                json!("read_only"),
                json!("workspace_write"),
                json!("full_access"),
                json!({"obsolete": true}),
                Value::Null,
            ] {
                let mut request = args();
                request.insert("sandbox".into(), sandbox);
                request.insert("action".into(), json!(action));
                let result = ToolSubagent {
                    config_path: String::new(),
                }
                .tool_execute(ccx.clone(), &action.into(), &request)
                .await;
                let error = match result {
                    Err(error) => error,
                    Ok(_) => panic!("explicit sandbox must be refused before {action}"),
                };
                assert_eq!(error, "argument `sandbox` is no longer supported; the requested confinement cannot be guaranteed. No child was launched. Omit this field only when the default execution policy is acceptable.");
                assert!(app.agents.list_all().await.is_empty());
                assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
            }
        }
    }

    #[test]
    fn refused_preview_records_reason_without_applied_settings() {
        let args = parse_subagent_args(&args()).unwrap();
        let result = message(vec![build_launch_preview_tool_result(
            &args,
            None,
            None,
            Err("launch denied"),
            "preview",
        )]);
        assert_eq!(result.extra["launch_blocked"], "launch denied");
        assert!(result.extra.get("effective_launch").is_none());
        assert!(result.extra.get("effective_model").is_none());
    }

    fn message(contexts: Vec<ContextEnum>) -> ChatMessage {
        match contexts.into_iter().next().expect("tool message") {
            ContextEnum::ChatMessage(message) => message,
            _ => panic!("expected chat message"),
        }
    }

    #[tokio::test]
    async fn public_launch_preview_enforces_scope_destination_and_preserves_source_records() {
        let (ccx, workspace) = test_context("launch-parent").await;
        let workspace_root = dunce::canonicalize(workspace.path()).unwrap();
        let app = ccx.lock().await.app.clone();
        let mut parent = crate::chat::types::ChatSession::new("launch-parent".into());
        parent.thread.model = "test/default".into();
        parent.work_project_root = Some(workspace_root.clone());
        app.chat
            .sessions
            .write()
            .await
            .insert("launch-parent".into(), Arc::new(AMutex::new(parent)));
        let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
        app.gcx.caps_state.write().await.loaded_project_root = Some(root);
        let file = workspace_root.join("private.rs");
        std::fs::write(&file, "launch-source-body").unwrap();
        let mut request = args();
        request.insert("action".into(), json!("preview"));
        request.insert(
            "launch_spec".into(),
            json!({"context":[{"type":"file_range","path":"private.rs"}]}),
        );
        let execute = |request: HashMap<String, Value>| {
            let app = app.clone();
            let ccx = ccx.clone();
            async move {
                app.tool_registry
                    .execute_tool(
                        &ccx,
                        "agent",
                        Some("test/default"),
                        "preview",
                        "subagent",
                        request.into_iter().collect(),
                    )
                    .await
            }
        };
        let preview = execute(request.clone())
            .await
            .unwrap()
            .expect("subagent must be publicly reachable");
        let message = preview.messages.first().unwrap();
        let text = message.content.content_text_only();
        let applied = text.split("## Applied Launch").nth(1).unwrap();
        assert!(text.contains("## Requested Configuration (not applied authority)"));
        assert!(text.contains("inherit within caller/profile ceiling"));
        assert!(applied.contains("- model: test/default"));
        assert!(applied.contains("- worktree_mode: inherit"));
        assert!(applied.contains("- max_steps: "));
        assert!(applied.contains("- accepted_bytes: "));
        assert!(!text.contains("- project_root:"));
        assert!(!text.contains("(inherit all)"));
        assert!(message
            .content
            .content_text_only()
            .contains("launch-source-body"));
        assert!(crate::privacy::records::records_to_carry(&preview.messages)
            .unwrap()
            .iter()
            .any(|record| record.path
                == refact_core::chat_types::normalize_file_name(
                    file.to_string_lossy().into_owned()
                )));
        assert!(app.agents.list_all().await.is_empty());
        let effective = &message.extra["effective_launch"];
        assert!(message.extra.get("launch_blocked").is_none());
        assert_eq!(effective["schema_version"], 1);
        assert_eq!(effective["revision"], 1);
        assert_eq!(effective["model"], message.extra["effective_model"]);
        assert_eq!(effective["mode"], "agent");
        match &effective["tools"] {
            Value::String(policy) => {
                assert_eq!(policy, "None");
                assert_eq!(message.extra["effective_tools"], json!([]));
            }
            policy => assert_eq!(policy["Only"], message.extra["effective_tools"]),
        }
        assert_eq!(effective["worktree_mode"], "inherit");
        assert_eq!(effective["stateful"], true);
        assert_eq!(effective["autonomous_no_confirm"], false);
        assert_eq!(effective["auto_approve_editing_tools"], false);
        assert_eq!(effective["auto_approve_dangerous_commands"], false);
        assert!(effective["max_steps"].is_null());
        assert_eq!(effective["subchat_depth"], 1);
        assert!(effective["messages"].as_u64().unwrap() >= 1);
        assert!(effective["accepted_bytes"].as_u64().unwrap() > 0);
        assert!(
            effective["accepted_bytes"].as_u64().unwrap()
                <= effective["accepted_byte_limit"].as_u64().unwrap()
        );
        assert_eq!(message.extra["skipped"], json!([]));
        assert_eq!(message.extra["exclusions"], json!([]));
        assert!(app.agents.list_all().await.is_empty());
        let saved_depth = ccx.lock().await.subchat_depth;
        ccx.lock().await.subchat_depth = crate::runtime_settings::current()
            .coordination
            .max_subchat_depth;
        let blocked = execute(request.clone()).await.unwrap().unwrap();
        assert!(blocked.messages[0].extra["launch_blocked"]
            .as_str()
            .unwrap()
            .contains("depth"));
        assert!(blocked.messages[0].extra.get("effective_launch").is_none());
        assert!(blocked.messages[0]
            .content
            .content_text_only()
            .contains("## Launch Blocked"));
        assert!(!blocked.messages[0]
            .content
            .content_text_only()
            .contains("## Applied Launch"));
        ccx.lock().await.subchat_depth = saved_depth;
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        let settings_path = crate::runtime_settings::project_coordination_path(&workspace_root);
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, "launch_source_bytes: 1\n").unwrap();
        let bounded = execute(request.clone()).await.unwrap().unwrap();
        assert_eq!(bounded.messages[0].extra["skipped_count"], 1);
        assert!(bounded.messages[0].extra.get("launch_blocked").is_some());
        assert!(bounded.messages[0].extra.get("effective_launch").is_none());
        assert_eq!(
            bounded.messages[0].extra["launch_limits"]["source_bytes"],
            1
        );
        assert!(!bounded.messages[0]
            .content
            .content_text_only()
            .contains("launch-source-body"));
        std::fs::write(&settings_path, "launch_source_bytes: 4096\n").unwrap();
        let restored = execute(request.clone()).await.unwrap().unwrap();
        assert_eq!(restored.messages[0].extra["skipped_count"], 0);
        assert!(restored.messages[0]
            .content
            .content_text_only()
            .contains("launch-source-body"));
        std::fs::write(&settings_path, "launch_source_bytes: 0\n").unwrap();
        assert!(execute(request.clone()).await.is_err());
        std::fs::write(&settings_path, "{}\n").unwrap();
        crate::privacy::save_privacy_policy(
            app.gcx.clone(),
            refact_privacy::PrivacyPolicy {
                zones: vec![refact_privacy::Zone {
                    name: "private".into(),
                    patterns: vec![file.to_string_lossy().into_owned()],
                    send_to: vec!["other".into()],
                    on_shell_read: refact_privacy::ShellBehavior::Withhold,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut settings = app.gcx.privacy_settings.write().unwrap();
        *settings = Arc::new(crate::privacy::PrivacySettings {
            privacy_rules: crate::privacy::FilePrivacySettings {
                blocked: settings.privacy_rules.blocked.clone(),
                only_send_to_servers_I_control: settings
                    .privacy_rules
                    .only_send_to_servers_I_control
                    .clone(),
            },
            loaded_ts: 0,
        });
        drop(settings);
        crate::privacy::load_privacy_if_needed(app.gcx.clone()).await;
        let denied = execute(request.clone()).await.unwrap().unwrap();
        assert!(!denied.messages.iter().any(|message| message
            .content
            .content_text_only()
            .contains("launch-source-body")));
        request.insert("action".into(), json!("run"));
        assert!(execute(request.clone()).await.is_err());
        assert!(app.agents.list_all().await.is_empty());
        request.insert("action".into(), json!("preview"));
        request.insert("model_name".into(), json!("missing/model"));
        assert!(execute(request).await.is_err());
    }

    async fn install_profile(gcx: &Arc<crate::global_context::GlobalContext>, yaml: &str) {
        let mut registry =
            crate::yaml_configs::customization_registry::get_project_registry(gcx.clone())
                .await
                .expect("project registry");
        let config: crate::yaml_configs::customization_types::SubagentConfig =
            serde_yaml::from_str(yaml).expect("profile config");
        registry.subagents.insert(config.id.clone(), config);
        let root = crate::files_correction::get_project_dirs(gcx.clone())
            .await
            .first()
            .cloned()
            .expect("project root");
        gcx.project_registry_cache
            .write()
            .unwrap()
            .insert(root, registry);
    }

    fn reviewer_profile(tools: &str) -> String {
        format!(
            "schema_version: 7\nid: reviewer\ntitle: Reviewer\nmessages:\n  system_prompt: reviewer\nagent_profile:\n  tools: {tools}\n  role: Careful reviewer\n  max_steps: 4\n"
        )
    }

    async fn profile_parent() -> (
        Arc<AMutex<AtCommandsContext>>,
        AppState,
        Arc<AMutex<crate::chat::types::ChatSession>>,
        tempfile::TempDir,
    ) {
        let (ccx, workspace) = test_context("profile-parent").await;
        let app = ccx.lock().await.app.clone();
        let mut parent = crate::chat::types::ChatSession::new("profile-parent".into());
        parent.thread.model = "test/default".into();
        parent.thread.mode = "agent".into();
        parent.work_project_root = Some(workspace.path().into());
        let parent = Arc::new(AMutex::new(parent));
        app.chat
            .sessions
            .write()
            .await
            .insert("profile-parent".into(), parent.clone());
        let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
        app.gcx.caps_state.write().await.loaded_project_root = Some(root);
        (ccx, app, parent, workspace)
    }

    async fn run_subagent(
        app: &AppState,
        ccx: &Arc<AMutex<AtCommandsContext>>,
        call: &str,
        request: HashMap<String, Value>,
    ) -> Result<Vec<ChatMessage>, String> {
        app.tool_registry
            .execute_tool(
                ccx,
                "agent",
                Some("test/default"),
                call,
                "subagent",
                request.into_iter().collect(),
            )
            .await
            .map(|result| {
                result
                    .expect("subagent must be publicly reachable")
                    .messages
            })
    }

    #[tokio::test]
    async fn explicit_and_profile_child_tools_are_allowed_outside_parent_ceiling() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
        for profile in [false, true] {
            let mut request = args();
            request.insert("action".into(), json!("preview"));
            if profile {
                install_profile(&app.gcx, &reviewer_profile("[cat, agent_message]")).await;
                request.insert("profile".into(), json!("reviewer"));
            }
            request.insert("tools".into(), json!("cat,agent_message"));
            let result = run_subagent(&app, &ccx, "child-tools", request)
                .await
                .unwrap();
            assert!(
                result[0].extra.get("launch_blocked").is_none(),
                "{:?}",
                result[0].extra
            );
            let tools = result[0].extra["effective_tools"].as_array().unwrap();
            assert!(tools.contains(&json!("cat")));
            for name in SUBAGENT_FORCE_TOOLS {
                assert!(tools.contains(&json!(name)));
            }
        }
    }

    #[tokio::test]
    async fn explicit_non_child_tool_cannot_widen_parent_ceiling() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
        for action in ["preview", "run"] {
            let mut request = args();
            request.insert("action".into(), json!(action));
            request.insert("tools".into(), json!("cat,shell"));
            let error = run_subagent(&app, &ccx, "outside-parent-ceiling", request)
                .await
                .unwrap_err();
            assert!(
                error.contains("exceed the current parent authority"),
                "{error}"
            );
            assert!(app.agents.list_all().await.is_empty());
            assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        }
    }

    #[tokio::test]
    async fn public_preview_ignores_conflicting_yaml_and_shows_parent_settings() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        {
            let mut parent = parent.lock().await;
            parent.thread.mode = "explore".into();
            parent.thread.temperature = Some(0.63);
            parent.thread.frequency_penalty = Some(-0.4);
            parent.thread.max_tokens = Some(4321);
            parent.thread.context_tokens_cap = Some(400_000);
            parent.thread.autonomous_no_confirm = true;
        }
        install_profile(&app.gcx, "schema_version: 7\nid: subagent\nmessages:\n  system_prompt: YAML MUST NOT WIN\nsubchat:\n  temperature: 1.9\n  max_new_tokens: 999\n  n_ctx: 1000\n  autonomous_no_confirm: false\n").await;
        let mut request = args();
        request.insert("action".into(), json!("preview"));
        let result = run_subagent(&app, &ccx, "preview-inheritance", request.clone())
            .await
            .unwrap();
        let effective = &result[0].extra["effective_launch"];
        assert_eq!(effective["mode"], json!("explore"));
        assert_eq!(effective["temperature"], json!(0.63_f32));
        assert_eq!(effective["frequency_penalty"], json!(-0.4_f32));
        assert_eq!(effective["max_tokens"], json!(4321));
        assert_eq!(effective["context_tokens_cap"], json!(400_000));
        assert_eq!(effective["n_ctx"], json!(200_000));
        assert_eq!(effective["autonomous_no_confirm"], json!(true));
        assert_eq!(effective["auto_approve_editing_tools"], json!(false));
        assert_eq!(effective["prompt_source"], json!("parent"));
        assert_eq!(effective["prompt_chars"], json!(6));
        assert_eq!(effective["child_toolset"], json!(SUBAGENT_FORCE_TOOLS));
        assert!(!result[0]
            .content
            .content_text_only()
            .contains("YAML MUST NOT WIN"));
        request.insert("context_tokens_cap".into(), json!(400_000));
        let blocked = run_subagent(&app, &ccx, "preview-explicit-cap", request.clone())
            .await
            .unwrap();
        assert!(blocked[0].extra.get("launch_blocked").is_some());
        request.remove("context_tokens_cap");
        request.insert("reasoning_effort".into(), json!("high"));
        assert!(run_subagent(&app, &ccx, "unsupported-reasoning", request)
            .await
            .unwrap_err()
            .contains("unsupported"));
    }

    #[tokio::test]
    async fn launch_caller_failure_reports_its_cause() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        let mut request = args();
        request.insert(
            "launch_spec".into(),
            json!({"deliverable":{"evidence_required":true}}),
        );
        parent.lock().await.thread.model =
            "https://secret-user:secret-token@private.invalid".into();

        let error = ToolSubagent {
            config_path: String::new(),
        }
        .tool_execute(ccx.clone(), &"call".into(), &request)
        .await
        .unwrap_err();
        assert!(
            error.starts_with("launch caller scope or model unavailable: "),
            "{error}"
        );
        assert!(
            error.contains("caller model changed; request a new launch"),
            "{error}"
        );
        assert!(!error.contains("secret-user"));
        assert!(!error.contains("secret-token"));
        assert!(!error.contains("private.invalid"));

        parent.lock().await.thread.model = "test/default".into();
        parent.lock().await.work_project_root = None;
        let error = ToolSubagent {
            config_path: String::new(),
        }
        .tool_execute(ccx.clone(), &"scope-failure".into(), &request)
        .await
        .unwrap_err();
        assert!(
            error.starts_with("launch caller scope or model unavailable: "),
            "{error}"
        );
        assert!(
            error.contains("caller chat has no trusted project scope"),
            "{error}"
        );
        parent.lock().await.work_project_root = Some(_workspace.path().into());
        parent.lock().await.thread.model = "missing/model".into();
        ccx.lock().await.current_model = "missing/model".into();
        let error = ToolSubagent {
            config_path: String::new(),
        }
        .tool_execute(ccx.clone(), &"model-failure".into(), &request)
        .await
        .unwrap_err();
        assert!(
            error.starts_with("launch caller scope or model unavailable: "),
            "{error}"
        );
        assert!(
            error.contains("caller model is not available in the current catalog"),
            "{error}"
        );
        app.chat.sessions.write().await.remove("profile-parent");
        let error = ToolSubagent {
            config_path: String::new(),
        }
        .tool_execute(ccx, &"call".into(), &request)
        .await
        .unwrap_err();
        assert!(error.contains("parent session unavailable"), "{error}");
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    }

    #[tokio::test]
    async fn launch_spec_preview_waits_for_parent_update() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        let mut update = parent.lock().await;
        let mut request = args();
        request.insert("action".into(), json!("preview"));
        request.insert(
            "launch_spec".into(),
            json!({"deliverable":{"evidence_required":true}}),
        );
        let mut tool = ToolSubagent {
            config_path: String::new(),
        };
        let call = "contended-preview".to_string();
        let result = tool.tool_execute(ccx.clone(), &call, &request);
        tokio::pin!(result);
        assert!(futures::poll!(&mut result).is_pending());
        assert!(ccx.try_lock().is_ok());
        update.last_activity = std::time::Instant::now();
        drop(update);

        let (_, messages) = result.await.unwrap();
        let preview = message(messages);
        assert_eq!(preview.extra["preview"], true);
        assert_eq!(preview.extra["effective_model"], "test/default");
        assert_eq!(preview.extra["deliverable"]["evidence_required"], true);
        assert!(preview.extra.get("launch_blocked").is_none());
        assert!(app.agents.list_all().await.is_empty());
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn accepted_profile_revision_is_pinned_against_a_later_profile_edit() {
        let (ccx, app, _parent, _workspace) = profile_parent().await;
        for marker in [
            "project_context",
            "memories_context",
            "buddy_project_memory_pulse",
            "skills_context",
        ] {
            let mut message = ChatMessage::new("context_file".into(), marker.into());
            message.tool_call_id = marker.into();
            ccx.lock().await.messages.push(message);
        }
        install_profile(&app.gcx, &reviewer_profile("[cat]")).await;
        let captured = Arc::new(std::sync::Mutex::new(None));
        let output = captured.clone();
        let _runner =
            crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
                *output.lock().unwrap() = Some((messages.clone(), config.tools.clone()));
                Box::pin(async move {
                    Ok(SubchatResult {
                        messages,
                        metering: Map::new(),
                        chat_id: config.chat_id,
                        aborted: false,
                    })
                })
            }));
        let mut request = args();
        request.insert("profile".into(), json!("reviewer"));

        let mut preview = request.clone();
        preview.insert("action".into(), json!("preview"));
        let previewed = run_subagent(&app, &ccx, "preview", preview.clone())
            .await
            .unwrap();
        let message = &previewed[0];
        assert_eq!(message.extra["profile"]["name"], "reviewer");
        let revision = message.extra["profile"]["revision"].as_u64().unwrap();
        assert!(revision > 0);
        assert!(message
            .content
            .content_text_only()
            .contains("## Profile Provenance"));
        assert!(message
            .content
            .content_text_only()
            .contains("- contributed: "));
        let contributed = message.extra["profile"]["provenance"]["contributed"]
            .as_array()
            .unwrap();
        assert!(contributed.iter().any(|entry| entry == "tools"));
        assert!(contributed.iter().any(|entry| entry == "instructions"));
        assert!(!contributed.iter().any(|entry| entry == "max_steps"));
        let effective_tools = message.extra["effective_tools"].as_array().unwrap();
        assert!(effective_tools.iter().any(|tool| tool == "cat"));
        assert!(!effective_tools.iter().any(|tool| tool == "shell"));
        assert!(message.extra["effective_launch"]["max_steps"].is_null());
        assert!(app.agents.list_all().await.is_empty());

        let launched = run_subagent(&app, &ccx, "launch", request.clone())
            .await
            .unwrap();
        let agent = launched[0].extra["background_agent_id"]
            .as_str()
            .unwrap()
            .to_string();
        app.agents
            .wait("profile-parent", &agent, Duration::from_secs(5))
            .await
            .unwrap();
        let (child_messages, child_tools) = captured.lock().unwrap().clone().expect("child ran");
        let nested = inherited_preamble(
            &child_messages,
            &crate::chat::types::ThreadParams::default(),
            None,
            &app.gcx,
        )
        .unwrap();
        assert_eq!(nested.len(), 5);
        for marker in [
            "project_context",
            "memories_context",
            "buddy_project_memory_pulse",
            "skills_context",
        ] {
            assert!(nested.iter().any(|message| message.tool_call_id == marker));
        }
        assert!(child_messages.iter().any(|message| message
            .content
            .content_text_only()
            .contains("Careful reviewer")));
        assert!(child_tools.allows_tool("cat"));
        assert!(!child_tools.allows_tool("shell"));
        let accepted = app
            .agents
            .accepted_launch("profile-parent", &agent, 1024 * 1024)
            .await
            .unwrap();
        let accepted_bytes = accepted.as_bytes().to_vec();
        assert_eq!(
            accepted.decode::<Value>().unwrap()["profile"]["revision"],
            revision
        );

        install_profile(&app.gcx, &reviewer_profile("[cat, shell]")).await;
        let after_edit = run_subagent(&app, &ccx, "preview-2", preview.clone())
            .await
            .unwrap();
        let edited_revision = after_edit[0].extra["profile"]["revision"].as_u64().unwrap();
        assert_ne!(edited_revision, revision);
        let unchanged = app
            .agents
            .accepted_launch("profile-parent", &agent, 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(unchanged.as_bytes(), accepted_bytes.as_slice());
        assert_eq!(
            unchanged.decode::<Value>().unwrap()["profile"]["revision"],
            revision
        );

        let mut pinned = preview;
        pinned.insert(
            "profile".into(),
            json!({"name": "reviewer", "revision": revision}),
        );
        let error = run_subagent(&app, &ccx, "pinned", pinned)
            .await
            .unwrap_err();
        assert!(error.contains("is pinned"), "{error}");
    }

    fn handoff_block(path: &str) -> String {
        format!(
            "Status: DONE\n\n```handoff\n{{\"gaps\":[{{\"category\":\"missing_file\",\"detail\":\"needed the retry rule\",\"path\":\"{path}\",\"extra_steps\":3}}]}}\n```\n"
        )
    }

    #[tokio::test]
    async fn unknown_profile_is_refused_before_any_record_or_ticket() {
        let (ccx, app, _parent, _workspace) = profile_parent().await;
        let mut request = args();
        request.insert("profile".into(), json!("not-defined"));
        let error = run_subagent(&app, &ccx, "unknown", request.clone())
            .await
            .unwrap_err();
        assert!(error.contains("not defined"), "{error}");
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);

        install_profile(
            &app.gcx,
            "schema_version: 7\nid: broken\nmessages:\n  system_prompt: broken\nagent_profile:\n  mdoel: typo\n",
        )
        .await;
        request.insert("profile".into(), json!("broken"));
        let error = run_subagent(&app, &ccx, "malformed", request)
            .await
            .unwrap_err();
        assert!(error.contains("is malformed"), "{error}");
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
    }

    #[tokio::test]
    async fn profile_tools_narrow_to_the_caller_ceiling_and_runs_cannot_widen_the_profile() {
        let (ccx, app, parent, _workspace) = profile_parent().await;
        install_profile(&app.gcx, &reviewer_profile("[cat, shell]")).await;
        parent.lock().await.active_command.allowed_tools = vec!["cat".into()];
        let mut request = args();
        request.insert("profile".into(), json!("reviewer"));
        request.insert("model_name".into(), json!("test/light"));
        request.insert("model_type".into(), json!("thinking"));
        request.insert(
            "goal".into(),
            json!({"content":"Review", "budget":{"max_turns":3}}),
        );
        request.insert("action".into(), json!("preview"));
        let narrowed = run_subagent(&app, &ccx, "narrowed", request.clone())
            .await
            .unwrap();
        let message = &narrowed[0];
        let mut expected = vec!["cat".to_string()];
        expected.extend(SUBAGENT_FORCE_TOOLS.iter().map(|tool| (*tool).to_string()));
        expected.sort();
        assert_eq!(message.extra["effective_tools"], json!(expected));
        let text = message.content.content_text_only();
        let applied = text
            .split("## Applied Launch")
            .nth(1)
            .unwrap()
            .split("## Profile Provenance")
            .next()
            .unwrap();
        assert!(applied.contains(&format!("- tools: {}", preview_names(&expected))));
        assert!(text.contains("- model_type: thinking"));
        assert!(applied.contains("- model: test/light"));
        assert!(applied.contains("- max_steps: unlimited"));
        assert!(!applied.contains("shell"));
        let notes = message.extra["profile"]["provenance"]["notes"]
            .as_array()
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].as_str().unwrap().contains("shell"));
        assert!(notes[0].as_str().unwrap().contains("not granted"));
        assert!(message.extra.get("launch_blocked").is_none());
        assert!(app.agents.list_all().await.is_empty());

        request.insert("tools".into(), json!("apply"));
        let error = run_subagent(&app, &ccx, "widened", request)
            .await
            .unwrap_err();
        assert!(error.contains("cannot widen"), "{error}");
        assert!(app.agents.list_all().await.is_empty());
        assert_eq!(app.work_scheduler.snapshot().outstanding, 0);
        assert!(preview_value(&"x".repeat(300)).ends_with("[truncated]"));
        assert!(!preview_value("first\nsecond").contains('\n'));
        assert!(preview_names(&vec!["cat".into(); 21]).ends_with("[truncated] (21)"));
    }

    #[test]
    fn the_tools_hint_says_that_python_reads_outside_the_project() {
        let schema = ToolSubagent {
            config_path: String::new(),
        }
        .tool_description()
        .input_schema;
        let hint = schema["properties"]["tools"]["description"]
            .as_str()
            .unwrap();
        assert!(
            hint.contains("python scripts can also read files outside the project"),
            "{hint}"
        );
        assert!(
            hint.contains("without file-editing, mv, rm, shell or process_start tools can write files only under its ARTIFACTS_DIR"),
            "{hint}"
        );
    }

    #[test]
    fn schema_is_background_only() {
        let schema = ToolSubagent {
            config_path: String::new(),
        }
        .tool_description()
        .input_schema;
        assert_eq!(schema["type"], "object");
        for union in ["oneOf", "anyOf", "allOf"] {
            assert!(schema.get(union).is_none());
        }
        let properties = schema["properties"].as_object().unwrap();
        for absent in ["wait", "max_steps", "notify_parent", "plan", "sandbox"] {
            assert!(
                !properties.contains_key(absent),
                "{absent} must not be exposed"
            );
        }
        for present in [
            "task",
            "expected_result",
            "target_files",
            "tools",
            "model_type",
            "model_name",
            "goal",
            "worktree",
            "auto_merge",
            "push",
        ] {
            assert!(
                properties.contains_key(present),
                "{present} must be exposed"
            );
        }
        let goal_variants = properties["goal"]["oneOf"].as_array().unwrap();
        assert_eq!(goal_variants.len(), 3);
        assert_eq!(goal_variants[0]["type"], "null");
        assert_eq!(goal_variants[1]["type"], "string");
        assert_eq!(goal_variants[1]["minLength"], 1);
        let goal_object = &goal_variants[2];
        assert_eq!(goal_object["type"], "object");
        assert_eq!(goal_object["required"], json!(["content"]));
        assert_eq!(goal_object["properties"]["content"]["minLength"], 1);
        let goal_properties = &goal_object["properties"];
        let criterion = &goal_properties["criteria"]["oneOf"][1]["items"];
        assert_eq!(criterion["required"], json!(["id", "text"]));
        assert_eq!(
            criterion["properties"]["verify_command"]["description"],
            crate::chat::verify_cmd::VERIFY_COMMAND_DESCRIPTION
        );
        assert!(goal_properties.get("budget").is_none());
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn public_fork_launch_uses_completed_snapshot_and_reports_queued_without_side_effects() {
        let (ccx, workspace) = test_context("fork-parent").await;
        let app = ccx.lock().await.app.clone();
        let mut parent = crate::chat::types::ChatSession::new("fork-parent".into());
        parent.thread.model = "test/default".into();
        parent.work_project_root = Some(workspace.path().into());
        app.chat
            .sessions
            .write()
            .await
            .insert("fork-parent".into(), Arc::new(AMutex::new(parent)));
        let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
        app.gcx.caps_state.write().await.loaded_project_root = Some(root);
        let completed = ChatMessage {
            message_id: "completed-answer".into(),
            role: "assistant".into(),
            content: ChatContent::SimpleText("completed parent answer".into()),
            thinking_blocks: Some(vec![
                json!({"type":"thinking","thinking":"exact thinking","signature":"opaque-signature"}),
            ]),
            ..Default::default()
        };
        let pending: ChatMessage = serde_json::from_value(json!({
            "message_id":"unfinished", "role":"assistant", "content":"pending",
            "tool_calls":[{"id":"pending-call","type":"function","function":{"name":"shell","arguments":"{}"}}]
        })).unwrap();
        ccx.lock().await.messages = vec![
            ChatMessage::new("system".into(), "parent policy is not child policy".into()),
            completed.clone(),
            pending,
        ];
        app.work_scheduler
            .configure(refact_work_core::CoordinationSettings {
                max_active_engine: 1,
                max_active_project: 1,
                max_active_root: 1,
                ..Default::default()
            })
            .unwrap();
        let blocker = app
            .work_scheduler
            .reserve(refact_work_core::AdmissionRequest::new(
                refact_work_core::WorkKey::background_agent("blocker").run(1),
                refact_work_core::WorkScope::new(
                    refact_work_core::ProjectKey::new("blocker"),
                    refact_work_core::CheckoutKey::new("blocker"),
                ),
            ))
            .unwrap()
            .acquire()
            .await
            .unwrap();
        let captured = Arc::new(std::sync::Mutex::new(None));
        let output = captured.clone();
        let _runner =
            crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
                *output.lock().unwrap() = Some((
                    crate::subchat::prepare_child_history(&messages, &config),
                    config,
                ));
                Box::pin(async move {
                    Ok(SubchatResult {
                        messages,
                        metering: Map::new(),
                        chat_id: None,
                        aborted: false,
                    })
                })
            }));
        let mut request = args();
        request.insert(
            "launch_spec".into(),
            json!({"history_mode":"fork_completed_prefix"}),
        );
        let result = app
            .tool_registry
            .execute_tool(
                &ccx,
                "agent",
                Some("test/default"),
                "fork-call",
                "subagent",
                request.into_iter().collect(),
            )
            .await
            .unwrap()
            .expect("public fork launch");
        let receipt = &result.messages[0];
        assert_eq!(receipt.extra["background_agent_status"], "queued");
        assert!(receipt.extra["worktree_branch"].is_null());
        let agent = receipt.extra["background_agent_id"].as_str().unwrap();
        let child = receipt.extra["child_chat_id"].as_str().unwrap();
        assert!(captured.lock().unwrap().is_none());
        assert!(!app.chat.sessions.read().await.contains_key(child));
        let launch_limit = crate::runtime_settings::coordination_for_project(workspace.path())
            .await
            .unwrap()
            .launch_context_bytes;
        let accepted_bytes = app
            .agents
            .accepted_launch("fork-parent", agent, launch_limit)
            .await
            .unwrap();
        let accepted = accepted_bytes.decode::<Value>().unwrap();
        assert_eq!(accepted["revision"], 1);
        assert_eq!(receipt.extra["launch_revision"], accepted["revision"]);
        assert_eq!(receipt.extra["launch_digest"], {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(accepted_bytes.as_bytes()))
        });
        assert_eq!(accepted["config"]["chat_id"], child);
        assert_eq!(accepted["config"]["model"], "test/default");
        assert_eq!(accepted["config"]["autonomous_no_confirm"], false);
        assert!(accepted["config"].get("parent_subchat_tx").is_none());
        assert!(app
            .agents
            .accepted_launch("foreign-parent", agent, launch_limit)
            .await
            .is_err());
        assert!(app
            .agents
            .save_accepted_launch(agent, &accepted_bytes)
            .await
            .is_err());
        let parent = app
            .chat
            .sessions
            .read()
            .await
            .get("fork-parent")
            .unwrap()
            .clone();
        parent.lock().await.thread.autonomous_no_confirm = true;
        ccx.lock().await.messages.clear();
        drop(blocker);
        app.agents
            .wait("fork-parent", agent, Duration::from_secs(5))
            .await
            .unwrap();
        let (messages, config) = captured.lock().unwrap().clone().expect("child ran");
        assert!(!config.autonomous_no_confirm);
        assert!(!config.auto_approve_editing_tools);
        assert!(!config.auto_approve_dangerous_commands);
        assert_eq!(
            app.agents
                .accepted_launch("fork-parent", agent, launch_limit)
                .await
                .unwrap()
                .decode::<Value>()
                .unwrap(),
            accepted
        );
        assert_eq!(config.history_source_model.as_deref(), Some("test/default"));
        let source = messages
            .iter()
            .find(|message| message.message_id == "completed-answer")
            .unwrap();
        assert_eq!(source.thinking_blocks, completed.thinking_blocks);
        assert_eq!(
            source.extra["launch_context_source"]["type"],
            "completed_prefix"
        );
        assert!(!messages
            .iter()
            .any(|message| message.message_id == "unfinished"));
        assert_eq!(messages[0].role, "system");
        assert_eq!(
            messages[0].content.content_text_only(),
            "parent policy is not child policy"
        );
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn public_launch_binds_deliverable_contract_and_reports_structural_outcome() {
        for met in [false, true] {
            let (ccx, workspace) = test_context("contract-parent").await;
            let app = ccx.lock().await.app.clone();
            let mut parent = crate::chat::types::ChatSession::new("contract-parent".into());
            parent.thread.model = "test/default".into();
            parent.work_project_root = Some(workspace.path().into());
            crate::chat::goal_role::install_goal(
                &mut parent,
                "agent",
                "Parent goal body",
                true,
                refact_chat_api::GoalBudget::default(),
            );
            crate::chat::plan_role::install_plan(&mut parent, "agent", "Parent plan body");
            parent
                .queue_processor_running
                .store(true, std::sync::atomic::Ordering::SeqCst);
            parent
                .messages
                .insert(0, ChatMessage::new("system".into(), "PARENT".into()));
            let parent_messages = parent.messages.clone();
            app.chat
                .sessions
                .write()
                .await
                .insert("contract-parent".into(), Arc::new(AMutex::new(parent)));
            ccx.lock().await.messages = parent_messages;
            let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
            app.gcx.caps_state.write().await.loaded_project_root = Some(root);
            let captured = Arc::new(std::sync::Mutex::new(None));
            let output = captured.clone();
            let _runner = crate::agents::spawn::install_test_runner(Arc::new(
                move |_gcx, mut messages, config| {
                    *output.lock().unwrap() = Some((messages.clone(), config.tools.clone()));
                    let final_text = if met {
                        "# Findings\nfound it\n# Evidence\ncargo test exit 0\n```json\n{\"status\":\"done\"}\n```\n"
                    } else {
                        "Status: DONE\nNo sections at all."
                    };
                    messages.push(ChatMessage::new("assistant".into(), final_text.into()));
                    Box::pin(async move {
                        Ok(SubchatResult {
                            messages,
                            metering: Map::new(),
                            chat_id: config.chat_id,
                            aborted: false,
                        })
                    })
                },
            ));
            let contract = json!({
                "required_sections": ["Findings"],
                "output_schema": {"type":"object","required":["status"],"properties":{"status":{"type":"string"}}},
                "evidence_required": true
            });
            let mut request = args();
            request.insert(
                "launch_spec".into(),
                json!({"include_parent_goal": true, "deliverable": contract}),
            );
            let mut preview = request.clone();
            preview.insert("action".into(), json!("preview"));
            let previewed = app
                .tool_registry
                .execute_tool(
                    &ccx,
                    "agent",
                    Some("test/default"),
                    "preview",
                    "subagent",
                    preview.into_iter().collect(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(previewed.messages[0].extra["deliverable"], contract);
            let sources = previewed.messages[0].extra["context_sources"]
                .as_array()
                .unwrap();
            assert!(sources.iter().any(|source| source["type"] == "parent_goal"
                && source["trusted_as_instructions"] == false));
            assert!(sources
                .iter()
                .any(|source| source["type"] == "parent_goal" && source["historical"] == true));
            assert!(app.agents.list_all().await.is_empty());
            let result = app
                .tool_registry
                .execute_tool(
                    &ccx,
                    "agent",
                    Some("test/default"),
                    "launch",
                    "subagent",
                    request.into_iter().collect(),
                )
                .await
                .unwrap()
                .unwrap();
            let agent = result.messages[0].extra["background_agent_id"]
                .as_str()
                .unwrap()
                .to_string();
            let record = app
                .agents
                .wait("contract-parent", &agent, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(
                record.status,
                crate::agents::types::BgAgentStatus::Completed
            );
            assert_eq!(
                serde_json::to_value(record.deliverable.as_ref().unwrap()).unwrap(),
                contract
            );
            let status = record.deliverable_status.clone().expect("evaluated");
            assert_eq!(status.check, refact_chat_api::DELIVERABLE_CHECK_STRUCTURAL);
            assert_eq!(status.met, met);
            if !met {
                assert_eq!(status.missing_sections, vec!["Findings"]);
                assert!(status.evidence_missing);
                assert!(status.schema_error.is_some());
            }
            let (messages, tools) = captured.lock().unwrap().clone().unwrap();
            assert!(matches!(tools, ToolsPolicy::Only(_)));
            let prompt = messages
                .iter()
                .map(|message| message.content.content_text_only())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(prompt.contains("# Deliverable contract"));
            assert!(prompt.contains("`# Findings`"));
            assert!(prompt.contains("Parent goal body"));
            assert!(prompt.contains("Parent plan body"));
            assert!(prompt.contains("It is not the child's goal"));
            let child_goal = crate::chat::goal_snapshot_from_messages(&messages, None);
            assert!(child_goal.is_none());
            let parent_session = app
                .chat
                .sessions
                .read()
                .await
                .get("contract-parent")
                .cloned()
                .unwrap();
            let notice = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let found = {
                        let session = parent_session.lock().await;
                        session
                            .messages
                            .iter()
                            .chain(
                                session
                                    .pending_deliveries
                                    .iter()
                                    .flat_map(|delivery| delivery.messages.iter()),
                            )
                            .map(|message| message.content.content_text_only())
                            .find(|text| text.contains("[background subagent finished]"))
                    };
                    if let Some(found) = found {
                        break found;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("completion notice");
            assert!(notice.contains(if met {
                "deliverable_contract: met"
            } else {
                "deliverable_contract: UNMET"
            }));
            if !met {
                assert!(notice.contains("missing sections: Findings"));
                assert!(notice.contains("claims are unverified"));
            }
            let summary = crate::agents::types::BackgroundAgentSummary::from(&record);
            assert_eq!(
                summary.deliverable_status.as_ref().map(|status| status.met),
                Some(met)
            );
        }
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn queued_public_launch_rechecks_scope_and_privacy_before_runner() {
        for change_scope in [false, true] {
            let (ccx, workspace) = test_context("queued-parent").await;
            let app = ccx.lock().await.app.clone();
            let mut parent = crate::chat::types::ChatSession::new("queued-parent".into());
            parent.thread.model = "test/default".into();
            parent.work_project_root = Some(workspace.path().into());
            let parent = Arc::new(AMutex::new(parent));
            app.chat
                .sessions
                .write()
                .await
                .insert("queued-parent".into(), parent.clone());
            let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
            app.gcx.caps_state.write().await.loaded_project_root = Some(root);
            std::fs::write(workspace.path().join("context.txt"), "accepted source body").unwrap();
            app.work_scheduler
                .configure(refact_work_core::CoordinationSettings {
                    max_active_engine: 1,
                    max_active_project: 1,
                    max_active_root: 1,
                    ..Default::default()
                })
                .unwrap();
            let blocker = app
                .work_scheduler
                .reserve(refact_work_core::AdmissionRequest::new(
                    refact_work_core::WorkKey::background_agent("blocker").run(1),
                    refact_work_core::WorkScope::new(
                        refact_work_core::ProjectKey::new("blocker"),
                        refact_work_core::CheckoutKey::new("blocker"),
                    ),
                ))
                .unwrap()
                .acquire()
                .await
                .unwrap();
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed = ran.clone();
            let _runner =
                crate::agents::spawn::install_test_runner(Arc::new(move |_, messages, _| {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        Ok(SubchatResult {
                            messages,
                            metering: Map::new(),
                            chat_id: None,
                            aborted: false,
                        })
                    })
                }));
            let mut request = args();
            request.insert(
                "launch_spec".into(),
                json!({"context":[{"type":"file_range","path":"context.txt"}]}),
            );
            let result = app
                .tool_registry
                .execute_tool(
                    &ccx,
                    "agent",
                    Some("test/default"),
                    "queued-call",
                    "subagent",
                    request.into_iter().collect(),
                )
                .await
                .unwrap()
                .unwrap();
            let receipt = &result.messages[0];
            let agent = receipt.extra["background_agent_id"].as_str().unwrap();
            let child = receipt.extra["child_chat_id"].as_str().unwrap();
            let foreign = tempfile::tempdir().unwrap();
            if change_scope {
                parent.lock().await.work_project_root = Some(foreign.path().into());
            } else {
                app.gcx.privacy_policy_load.write().unwrap().policy =
                    Arc::new(refact_privacy::PrivacyPolicy {
                        blocked: vec!["context.txt".into()],
                        ..Default::default()
                    });
            }
            drop(blocker);
            let stopped = app
                .agents
                .wait("queued-parent", agent, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(stopped.status, crate::agents::types::BgAgentStatus::Failed);
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!app.chat.sessions.read().await.contains_key(child));
            assert!(stopped.worktree_id.is_none());
        }
    }

    #[tokio::test]
    #[serial(test_runner)]
    async fn queued_inherited_normal_provenance_rechecks_tightened_destination_before_runner() {
        for restrict_root in [false, true] {
            let (ccx, workspace) = test_context("queued-parent").await;
            let app = ccx.lock().await.app.clone();
            let mut parent = crate::chat::types::ChatSession::new("queued-parent".into());
            parent.thread.model = "test/default".into();
            parent.work_project_root = Some(workspace.path().into());
            let parent = Arc::new(AMutex::new(parent));
            app.chat
                .sessions
                .write()
                .await
                .insert("queued-parent".into(), parent.clone());
            let (root, _) = crate::caps::project_model_defaults_state(app.gcx.clone()).await;
            app.gcx.caps_state.write().await.loaded_project_root = Some(root);
            std::fs::write(workspace.path().join("context.txt"), "accepted source body").unwrap();
            app.work_scheduler
                .configure(refact_work_core::CoordinationSettings {
                    max_active_engine: 1,
                    max_active_project: 1,
                    max_active_root: 1,
                    ..Default::default()
                })
                .unwrap();
            let blocker = app
                .work_scheduler
                .reserve(refact_work_core::AdmissionRequest::new(
                    refact_work_core::WorkKey::background_agent("blocker").run(1),
                    refact_work_core::WorkScope::new(
                        refact_work_core::ProjectKey::new("blocker"),
                        refact_work_core::CheckoutKey::new("blocker"),
                    ),
                ))
                .unwrap()
                .acquire()
                .await
                .unwrap();
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed = ran.clone();
            let _runner =
                crate::agents::spawn::install_test_runner(Arc::new(move |_, messages, _| {
                    observed.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async move {
                        Ok(SubchatResult {
                            messages,
                            metering: Map::new(),
                            chat_id: None,
                            aborted: false,
                        })
                    })
                }));
            let mut context = ChatMessage::new("context_file".into(), "".into());
            context.tool_call_id = "project_context".into();
            context.content = serde_json::from_value(json!([{
                "file_name": workspace.path().join("context.txt").to_string_lossy(),
                "file_content": "accepted source body", "line1": 1, "line2": 1
            }]))
            .unwrap();
            ccx.lock().await.messages.push(context);
            let inherited = inherited_preamble(
                &ccx.lock().await.messages,
                &parent.lock().await.thread,
                None,
                &app.gcx,
            )
            .unwrap();
            let records = crate::privacy::records::records_to_carry(&inherited).unwrap();
            assert_eq!(records.len(), 2);
            assert!(records.iter().all(|record| record.zone == "normal"
                && record.attribution == refact_privacy::Attribution::Declared));
            let request = args();
            let result = app
                .tool_registry
                .execute_tool(
                    &ccx,
                    "agent",
                    Some("test/default"),
                    "queued-call",
                    "subagent",
                    request.into_iter().collect(),
                )
                .await
                .unwrap()
                .unwrap();
            let receipt = &result.messages[0];
            let agent = receipt.extra["background_agent_id"].as_str().unwrap();
            let child = receipt.extra["child_chat_id"].as_str().unwrap();
            crate::privacy::save_privacy_policy(
                app.gcx.clone(),
                refact_privacy::PrivacyPolicy {
                    zones: vec![refact_privacy::Zone {
                        name: "restricted".into(),
                        patterns: vec![if restrict_root {
                            workspace.path().to_string_lossy().into_owned()
                        } else {
                            "context.txt".into()
                        }],
                        send_to: vec!["other".into()],
                        on_shell_read: refact_privacy::ShellBehavior::Withhold,
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            drop(blocker);
            let stopped = app
                .agents
                .wait("queued-parent", agent, Duration::from_secs(5))
                .await
                .unwrap();
            assert_eq!(stopped.status, crate::agents::types::BgAgentStatus::Failed);
            assert!(
                stopped
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("launch context is no longer permitted")),
                "{:?}",
                stopped.error
            );
            assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!app.chat.sessions.read().await.contains_key(child));
            assert!(stopped.worktree_id.is_none());
        }
    }

    #[test]
    fn goal_string_and_object_parse() {
        assert!(parse_subagent_args(&args()).unwrap().goal.is_none());
        let mut string = args();
        string.insert("goal".to_string(), json!("Ship frogs"));
        let parsed = parse_subagent_args(&string).unwrap();
        assert_eq!(parsed.goal.unwrap().content, "Ship frogs");

        let mut object = args();
        object.insert(
            "goal".to_string(),
            json!({
                "content": "Ship frogs",
                "criteria": [{"id": "C1", "text": "tests", "verify_hint": "inspect results", "verify_command": "git diff --check"}],
                "budget": {"max_turns": 3, "max_minutes": 0, "max_tokens": 200, "max_cost_cents": 0, "no_progress_turns": null, "cooldown_ms": 0, "no_progress_token_threshold": 0}
            }),
        );
        let parsed = parse_subagent_args(&object).unwrap();
        let goal = parsed.goal.unwrap();
        assert_eq!(goal.criteria[0].id, "C1");
        assert_eq!(
            goal.criteria[0].verify_command.as_deref(),
            Some("git diff --check")
        );
        assert_eq!(goal.budget.unwrap().max_turns, None);

        for accepted in [
            Value::Null,
            json!({"content": "Ship frogs"}),
            json!({"content": "Ship frogs", "criteria": null, "budget": null}),
            json!({"content": "Ship frogs", "criteria": [{"id": "C1", "text": "tests", "verify_hint": null, "verify_command": null}], "budget": {}}),
        ] {
            object.insert("goal".to_string(), accepted.clone());
            assert!(parse_subagent_args(&object).is_ok(), "{accepted}");
        }
        for rejected in [
            json!(""),
            json!(" "),
            json!({"budget": {"max_turns": 16}}),
            json!({"content": " "}),
            json!({"content": "Ship frogs", "criteria": [{"text": "tests"}]}),
            json!({"content": "Ship frogs", "criteria": [{"id": "C1"}]}),
            json!({"content": "Ship frogs", "budget": {"max_turns": -1}}),
            json!({"content": "Ship frogs", "budget": {"cooldown_ms": null}}),
            json!({"content": "Ship frogs", "budget": {"no_progress_token_threshold": null}}),
        ] {
            object.insert("goal".to_string(), rejected.clone());
            assert!(parse_subagent_args(&object).is_err(), "{rejected}");
        }
    }

    #[test]
    fn malformed_subagent_arguments_point_to_valid_root_fields() {
        let mut missing = args();
        missing.remove("expected_result");
        let error = parse_subagent_args(&missing).err().unwrap();
        assert!(error.contains("required root field"));
        assert!(error.contains("\"expected_result\":\"Findings with evidence\""));
        let mut misplaced = args();
        misplaced.insert("launch_spec".into(), json!({"context_tokens_cap": 32000}));
        let error = parse_subagent_args(&misplaced).err().unwrap();
        assert!(error.contains("use the root field"));
        assert!(error.contains("token_budget bounds initial context entries only"));
        misplaced.remove("launch_spec");
        misplaced.insert("context_tokens_cap".into(), json!(32000));
        assert_eq!(
            parse_subagent_args(&misplaced).unwrap().context_tokens_cap,
            Some(32000)
        );
    }

    #[test]
    fn worktree_auto_merge_validation() {
        let parsed = parse_subagent_args(&args()).unwrap();
        assert!(matches!(parsed.worktree_mode, SpawnWorktreeMode::Inherit));
        let mut isolated = args();
        isolated.insert("worktree".to_string(), json!("isolated"));
        assert!(matches!(
            parse_subagent_args(&isolated).unwrap().worktree_mode,
            SpawnWorktreeMode::Isolated {
                auto_merge: true
            }
        ));
        let mut inherited = args();
        inherited.insert("auto_merge".to_string(), json!(true));
        assert!(matches!(
            parse_subagent_args(&inherited),
            Err(error) if error.contains("only valid")
        ));
    }

    #[serial(test_runner)]
    #[tokio::test]
    async fn omitted_tools_always_add_child_toolset_outside_parent_mode() {
        let (ccx, workspace) = test_context("restricted-parent").await;
        let app = ccx.lock().await.app.clone();
        let parent_session = Arc::new(AMutex::new(crate::chat::types::ChatSession::new(
            "restricted-parent".to_string(),
        )));
        parent_session.lock().await.thread.mode = "NO_TOOLS".to_string();
        parent_session.lock().await.work_project_root =
            Some(workspace.path().canonicalize().unwrap());
        app.chat
            .sessions
            .write()
            .await
            .insert("restricted-parent".to_string(), parent_session);
        let mut expected = crate::tools::tools_list::get_tools_for_mode(
            app.gcx.clone(),
            "NO_TOOLS",
            Some("test/default"),
        )
        .await
        .into_iter()
        .map(|tool| tool.tool_description().name)
        .collect::<Vec<_>>();
        expected.sort();
        assert!(!expected.is_empty());
        assert!(SUBAGENT_FORCE_TOOLS
            .iter()
            .any(|tool| !expected.iter().any(|name| name == tool)));
        for tool in SUBAGENT_FORCE_TOOLS {
            if !expected.iter().any(|name| name == tool) {
                expected.push((*tool).into());
            }
        }
        expected.sort();
        let captured = Arc::new(std::sync::Mutex::new(None));
        let captured_runner = captured.clone();
        let _runner =
            crate::agents::spawn::install_test_runner(Arc::new(move |_gcx, messages, config| {
                *captured_runner.lock().unwrap() = Some(config.tools);
                Box::pin(async move {
                    Ok(SubchatResult {
                        messages,
                        metering: Map::new(),
                        chat_id: Some("ignored".to_string()),
                        aborted: false,
                    })
                })
            }));
        let mut tool = ToolSubagent {
            config_path: String::new(),
        };
        tool.tool_execute(ccx, &"call".to_string(), &args())
            .await
            .unwrap();
        let record = app
            .agents
            .list_all()
            .await
            .into_iter()
            .find(|record| record.title.starts_with("Subagent:"))
            .expect("spawned agent");
        app.agents
            .wait(
                "restricted-parent",
                &record.agent_id,
                Duration::from_secs(2),
            )
            .await
            .expect("agent completion");

        assert!(matches!(
            captured.lock().unwrap().clone(),
            Some(ToolsPolicy::Only(tools)) if tools == expected
        ));
    }
}
