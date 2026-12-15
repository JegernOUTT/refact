use std::sync::Arc;
use axum::Json;
use axum::http::{Response, StatusCode};
use axum::extract::State;
use hyper::Body;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AMutex;

use crate::app_state::AppState;
use crate::at_commands::at_commands::AtCommandsContext;
use crate::call_validation::{
    ChatMessage, ChatMeta, ChatToolCall, PostprocessSettings, SubchatParameters,
};
use crate::chat::tools::{execute_tools, ExecuteToolsOptions};
use crate::chat::types::ThreadParams;
use crate::indexing_utils::wait_for_indexing_if_needed;
use crate::tools::tools_description::{
    set_tool_config, MatchConfirmDenyResult, ToolConfig, ToolDesc, ToolGroupCategory, ToolSource,
};
use crate::tools::tools_list::{get_available_tool_groups, get_available_tools};
use crate::custom_error::ScratchError;

#[derive(Serialize, Deserialize, Clone)]
struct ToolsPermissionCheckPost {
    pub tool_calls: Vec<ChatToolCall>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub meta: ChatMeta,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum PauseReasonType {
    Confirmation,
    Denial,
}

#[derive(Serialize)]
struct PauseReason {
    #[serde(rename = "type")]
    reason_type: PauseReasonType,
    command: String,
    rule: String,
    tool_call_id: String,
    integr_config_path: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ToolsExecutePost {
    pub messages: Vec<ChatMessage>,
    pub n_ctx: usize,
    pub maxgen: usize,
    pub subchat_tool_parameters: IndexMap<String, SubchatParameters>, // tool_name: {model, allowed_context, temperature}
    pub postprocess_parameters: PostprocessSettings,
    pub model_name: String,
    pub chat_id: String,
    pub style: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ToolExecuteResponse {
    pub messages: Vec<ChatMessage>,
    pub tools_ran: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_notice: Option<ChatMessage>,
}

#[derive(Serialize, Deserialize)]
pub struct ToolResponse {
    pub spec: ToolDesc,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ToolGroupResponse {
    pub name: String,
    pub description: String,
    pub category: ToolGroupCategory,
    pub tools: Vec<ToolResponse>,
}

pub async fn handle_v1_get_tools(State(app): State<AppState>) -> Json<Vec<ToolGroupResponse>> {
    Json(tool_groups(app.gcx).await)
}

pub(crate) async fn tool_groups(
    gcx: Arc<crate::global_context::GlobalContext>,
) -> Vec<ToolGroupResponse> {
    get_available_tool_groups(gcx)
        .await
        .into_iter()
        .filter_map(|tool_group| {
            if tool_group.tools.is_empty() {
                return None;
            }

            let tools: Vec<ToolResponse> = tool_group
                .tools
                .into_iter()
                .map(|tool| {
                    let spec = tool.tool_description();
                    ToolResponse {
                        spec,
                        enabled: tool.config().unwrap_or_default().enabled,
                    }
                })
                .collect();

            Some(ToolGroupResponse {
                name: tool_group.name,
                description: tool_group.description,
                category: tool_group.category,
                tools,
            })
        })
        .collect()
}

pub(crate) async fn tools_projection(
    gcx: Arc<crate::global_context::GlobalContext>,
) -> Vec<ToolGroupResponse> {
    let mut groups = tool_groups(gcx).await;
    for tool in groups.iter_mut().flat_map(|group| &mut group.tools) {
        tool.spec.source.config_path.clear();
    }
    groups
}

#[derive(Deserialize)]
pub struct ToolPost {
    name: String,
    source: ToolSource,
    enabled: bool,
}

#[derive(Deserialize)]
pub struct ToolPostReq {
    tools: Vec<ToolPost>,
}

#[derive(Serialize)]
pub struct ToolPostResponse {
    success: bool,
}

pub async fn handle_v1_post_tools(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Json<ToolPostResponse>, ScratchError> {
    let tools = serde_json::from_slice::<ToolPostReq>(&body_bytes)
        .map_err(|e| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("JSON problem: {}", e),
            )
        })?
        .tools;

    for tool in tools {
        set_tool_config(
            tool.source.config_path,
            tool.name,
            ToolConfig {
                enabled: tool.enabled,
                allow_parallel: None,
            },
        )
        .await
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Error setting tool config: {}", e),
            )
        })?;
    }
    app.gcx.tool_catalog_generations.advance_integrations();
    crate::event_bus::metadata::changed(&app.gcx);

    Ok(Json(ToolPostResponse {
        success: true,
    }))
}

pub async fn handle_v1_tools_check_if_confirmation_needed(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    fn reply(pause: bool, pause_reasons: &Vec<PauseReason>) -> Response<Body> {
        let body = serde_json::json!({
            "pause": pause,
            "pause_reasons": pause_reasons
        })
        .to_string();
        Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    let post = serde_json::from_slice::<ToolsPermissionCheckPost>(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("JSON problem: {}", e),
        )
    })?;

    let ccx = Arc::new(AMutex::new(
        AtCommandsContext::new_from_app(
            app.clone(),
            1000,
            1,
            false,
            post.messages.clone(),
            "".to_string(),
            None,
            "".to_string(),
            None,
            None,
        )
        .await,
    )); // used only for should_confirm

    let all_tools = get_available_tools(gcx.clone())
        .await
        .into_iter()
        .map(|tool| {
            let spec = tool.tool_description();
            (spec.name, tool)
        })
        .collect::<IndexMap<_, _>>();

    let mut result_messages = vec![];
    for tool_call in &post.tool_calls {
        let tool = match all_tools.get(&tool_call.function.name) {
            Some(x) => x,
            None => {
                tracing::error!("Unknown tool: {}", tool_call.function.name);
                // Not returning error here, because we don't want to stop the chat, it will fail later
                // in `/chat` and provide error to the model
                continue;
            }
        };

        let mut args = match tool_call.function.parse_args() {
            Ok(args) => args,
            Err(e) => {
                return Ok(reply(
                    false,
                    &vec![PauseReason {
                        reason_type: PauseReasonType::Denial,
                        command: tool_call.function.name.clone(),
                        rule: format!("tool parsing problem: {}", e),
                        tool_call_id: tool_call.id.clone(),
                        integr_config_path: tool.has_config_path(),
                    }],
                ));
            }
        };
        let desc = tool.tool_description();
        refact_tool_api::coerce_hashmap_to_schema(&mut args, &desc.input_schema);

        let should_confirm = match tool.match_against_confirm_deny(ccx.clone(), &args).await {
            Ok(should_confirm) => should_confirm,
            Err(e) => {
                tracing::error!("Error getting tool command to match: {e}");
                // Not returning error here, because we don't want to stop the chat, it will fail later
                // in `/chat` and provide error to the model
                continue;
            }
        };

        match should_confirm.result {
            MatchConfirmDenyResult::DENY => {
                result_messages.push(PauseReason {
                    reason_type: PauseReasonType::Denial,
                    command: should_confirm.command.clone(),
                    rule: should_confirm.rule.clone(),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: tool.has_config_path(),
                });
            }
            MatchConfirmDenyResult::CONFIRMATION => {
                use crate::chat::tools::{
                    approval_free_mcp, approval_free_native_tool, is_file_mutation_tool,
                    project_under_git,
                };
                let project_git = if is_file_mutation_tool(&desc.name) {
                    crate::files_correction::get_active_project_path(gcx.clone())
                        .await
                        .is_some_and(|root| project_under_git(&root))
                } else {
                    false
                };
                if approval_free_native_tool(&desc.name)
                    || approval_free_mcp(Some(&desc.source.config_path))
                    || project_git
                {
                    continue;
                }
                result_messages.push(PauseReason {
                    reason_type: PauseReasonType::Confirmation,
                    command: should_confirm.command.clone(),
                    rule: should_confirm.rule.clone(),
                    tool_call_id: tool_call.id.clone(),
                    integr_config_path: tool.has_config_path(),
                });
            }
            _ => {}
        }
    }

    Ok(reply(!result_messages.is_empty(), &result_messages))
}

use crate::chat::types::ChatSession;
use crate::yaml_configs::mode_scope::ModeScope;

struct LegacyAuthority {
    thread: ThreadParams,
    allowed_tools: Vec<String>,
    owner: Option<Arc<AMutex<ChatSession>>>,
    scope: ModeScope,
    allow_shipped: bool,
}

async fn legacy_authority(
    app: &AppState,
    post: &ToolsExecutePost,
) -> Result<LegacyAuthority, ScratchError> {
    let id = &post.chat_id;
    let sessions = &app.chat.sessions;
    let conflict = || {
        ScratchError::new(
            StatusCode::CONFLICT,
            "Chat ownership is changing; use the chat's normal tool execution path".into(),
        )
    };
    let is_registered_child = app
        .agents
        .find_agent_id_by_child_chat_id(id)
        .await
        .is_some();
    if let Some((owner, published)) = sessions.committed_tool_recovery(id) {
        if published.closed || !sessions.is_committed_owner(id, &owner) {
            return Err(conflict());
        }
        let scope = published.scope.resolve(&app.gcx);
        let mut thread = published.thread.clone();
        thread.admission_scope = Some(scope.to_admission());
        let allow_shipped = published.settings_only
            && !is_registered_child
            && app.runtime.tool_jobs.list(Some(id)).is_empty();
        return Ok(LegacyAuthority {
            thread,
            allowed_tools: published.allowed_tools.clone(),
            owner: Some(owner),
            scope,
            allow_shipped,
        });
    }
    // A detached trajectory or registered child is not a synthetic chat. Do not reopen
    // it implicitly or use stateless authority if its owner is not currently available.
    if is_registered_child
        || sessions.owner_guard(id).is_some()
        || crate::chat::find_trajectory_or_buddy_path(app.gcx.clone(), id)
            .await
            .is_some()
        || sessions.owner_guard(id).is_some()
    {
        return Err(conflict());
    }
    let scope = ModeScope::for_new_chat(&app.gcx);
    Ok(LegacyAuthority {
        thread: ThreadParams {
            id: id.clone(),
            model: post.model_name.clone(),
            mode: "agent".to_string(),
            context_tokens_cap: Some(post.n_ctx),
            admission_scope: Some(scope.to_admission()),
            ..Default::default()
        },
        allowed_tools: Vec::new(),
        owner: None,
        scope,
        allow_shipped: true,
    })
}

fn cold_catalog_notice(tool_calls: &[ChatToolCall]) -> ChatMessage {
    refact_chat_api::internal_roles::event(
        refact_chat_api::internal_roles::EventSubkind::SystemNotice,
        "chat.recovery",
        serde_json::json!({
            "code": "catalog_unavailable",
            "reason": "cold_scope",
            "affected_action": {
                "kind": "execute_tools",
                "tool_call_ids": tool_calls.iter().map(|call| &call.id).collect::<Vec<_>>(),
            },
            "delivery_state": "known_unsent",
            "recovery_instructions": "This request uses shipped builtin tools. The project catalog is loading in the background.",
            "safe_retry_conditions": "For project tools, wait for the project catalog to load. Check tool results and job status before retrying; do not replay completed or in-flight calls.",
        }),
        "Project tool catalog is loading; this request uses shipped builtin tools.",
    )
}

pub async fn handle_v1_tools_execute(
    State(mut app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    wait_for_indexing_if_needed(&gcx).await?;

    let tools_execute_post =
        serde_json::from_slice::<ToolsExecutePost>(&body_bytes).map_err(|e| {
            ScratchError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("JSON problem: {}", e),
            )
        })?;

    let tool_calls: Vec<ChatToolCall> = tools_execute_post
        .messages
        .last()
        .and_then(|m| m.tool_calls.clone())
        .unwrap_or_default();

    if tool_calls.is_empty() {
        let response = ToolExecuteResponse {
            messages: vec![],
            tools_ran: false,
            recovery_notice: None,
        };
        let response_json = serde_json::to_string(&response).map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response JSON problem: {}", e),
            )
        })?;
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(Body::from(response_json))
            .unwrap());
    }

    let LegacyAuthority {
        thread,
        allowed_tools,
        owner,
        scope,
        allow_shipped,
    } = legacy_authority(&app, &tools_execute_post).await?;
    let catalog = app
        .stateless_recovery_catalog(&thread, &scope, owner.as_ref(), allow_shipped)
        .await;
    // This notice describes the unavailable *project* catalog, not whether the builtin
    // calls ran. Keep native results/receipts separate and unchanged for legacy clients.
    let recovery_notice = catalog.as_ref().map(|_| cold_catalog_notice(&tool_calls));
    let options = ExecuteToolsOptions {
        allowed_tools,
        catalog,
        subchat_tool_parameters: Some(tools_execute_post.subchat_tool_parameters.clone()),
        postprocess_settings: Some(tools_execute_post.postprocess_parameters.clone()),
        ..Default::default()
    };

    let (messages, tools_ran) = execute_tools(
        app,
        &tool_calls,
        &tools_execute_post.messages,
        &thread,
        &thread.mode,
        Some(&thread.model),
        options,
    )
    .await;

    let response = ToolExecuteResponse {
        messages,
        tools_ran,
        recovery_notice,
    };

    let response_json = serde_json::to_string(&response).map_err(|e| {
        ScratchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Response JSON problem: {}", e),
        )
    })?;

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Body::from(response_json))
        .unwrap())
}

#[cfg(test)]
mod cold_catalog_tests {
    use super::*;
    use crate::yaml_configs::customization_registry::tests::hold_registry_loads;
    use serde_json::json;
    use std::time::Duration;

    fn post(chat_id: &str, tool: &str) -> ToolsExecutePost {
        serde_json::from_value(json!({
            "chat_id": chat_id, "model_name": "model", "n_ctx": 32768, "maxgen": 128,
            "subchat_tool_parameters": {}, "postprocess_parameters": PostprocessSettings::default(),
            "messages": [
                {"role": "user", "content": "List processes"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "call-list", "type": "function", "function": {"name": tool, "arguments": "{}"}}
                ]}
            ]
        })).unwrap()
    }

    async fn execute(app: AppState, post: &ToolsExecutePost) -> ToolExecuteResponse {
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            handle_v1_tools_execute(State(app.clone()), serde_json::to_vec(post).unwrap().into()),
        )
        .await
        .expect("legacy tool action waited for a held customization load")
        .unwrap();
        let mut response: ToolExecuteResponse =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        if let Some(job_id) = response
            .messages
            .iter()
            .find_map(|message| message.extra.get("tool_job")?.get("job_id")?.as_str())
        {
            response.messages = tokio::time::timeout(
                Duration::from_secs(5),
                app.runtime.tool_jobs.wait_terminal(&post.chat_id, job_id),
            )
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap()
            .messages;
        }
        response
    }

    #[tokio::test]
    async fn stateless_cold_action_returns_builtin_result_then_uses_committed_project_policy() {
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
        let modes = root.join(".refact/modes");
        std::fs::create_dir_all(&modes).unwrap();
        std::fs::write(
            modes.join("agent.yaml"),
            "schema_version: 1\nid: agent\ntools: [tree]\n",
        )
        .unwrap();
        let gate = hold_registry_loads(&gcx, &root);
        let scope = ModeScope::Project(root);
        let app = AppState::from_gcx(gcx.clone()).await;
        let post = post("stateless-cold", "process_list");
        let authority = legacy_authority(&app, &post).await.unwrap();
        assert!(authority.owner.is_none());
        assert_eq!(authority.scope, scope);
        let snapshot = app
            .clone()
            .stateless_recovery_catalog(&authority.thread, &scope, None, true)
            .await
            .unwrap();
        assert!(snapshot.index.tools.iter().all(|tool| matches!(
            tool.source.source_type,
            crate::tools::tools_description::ToolSourceType::Builtin
        )));
        for name in [
            "process_start",
            "process_list",
            "schedule",
            "python",
            "tool_job",
        ] {
            assert!(
                snapshot.index.tools.iter().any(|tool| tool.name == name),
                "missing {name}"
            );
        }
        assert!(!snapshot
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "subagent" || tool.name == "mcp_call"));
        let cold = execute(app.clone(), &post).await;
        let notice = &cold.recovery_notice.unwrap().extra["event"];
        assert_eq!(notice["source"], "chat.recovery");
        assert_eq!(notice["payload"]["reason"], "cold_scope");
        assert_eq!(notice["payload"]["delivery_state"], "known_unsent");
        assert_eq!(cold.messages[0].tool_call_id, "call-list");
        assert_ne!(cold.messages[0].tool_failed, Some(true));
        assert!(cold.messages[0]
            .content
            .content_text_only()
            .contains("Processes"));
        assert!(gcx.committed_registries.publication(&scope).is_none());

        gate.close();
        gcx.committed_registries.settle().await;
        assert!(gcx.committed_registries.publication(&scope).is_some());
        let published = app
            .tool_registry
            .acquire_tool_catalog_in_scope(
                "agent",
                Some("model"),
                None,
                refact_runtime_api::ToolCatalogIntent::UserFacing,
                Some(&scope.to_catalog()),
            )
            .await;
        assert!(published.index.tools.iter().any(|tool| tool.name == "tree"));
        assert!(!published
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "process_list"));
        let warm = execute(app, &post).await;
        assert!(warm.recovery_notice.is_none());
        assert_eq!(warm.messages[0].tool_call_id, "call-list");
        assert_eq!(warm.messages[0].tool_failed, Some(true));
        assert!(snapshot
            .index
            .tools
            .iter()
            .any(|tool| tool.name == "process_list"));
    }

    #[tokio::test]
    async fn busy_owner_never_waits_or_uses_request_mode_and_established_owner_cannot_gain_agent_tools(
    ) {
        let workspace = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(workspace.path()).unwrap();
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let gate = hold_registry_loads(&gcx, &root);
        let app = AppState::from_gcx(gcx.clone()).await;
        let scope = ModeScope::Project(root);
        let id = "settings-shell";
        let mut initial = ChatSession::new(id.into());
        initial.admission_scope = Some(scope.clone());
        initial.thread.mode = "agent".into();
        initial.thread.model = "committed/model".into();
        let owner = Arc::new(AMutex::new(initial));
        app.chat
            .sessions
            .write()
            .await
            .insert(id.into(), owner.clone());
        let mut held = owner.lock().await;
        let post = post(id, "schedule");
        let read = || tokio::time::timeout(Duration::from_secs(1), legacy_authority(&app, &post));
        let fresh = read().await.unwrap().unwrap();
        assert!(fresh.allow_shipped);
        assert_eq!(fresh.thread.model, "committed/model");
        assert_eq!(fresh.scope, scope);
        assert!(Arc::ptr_eq(fresh.owner.as_ref().unwrap(), &owner));

        held.thread.mode = "custom-mode".into();
        held.active_command.allowed_tools = vec!["tool_job".into()];
        held.messages
            .push(ChatMessage::new("tool".into(), "prior tool result".into()));
        held.increment_version();
        let established = read().await.unwrap().unwrap();
        assert!(!established.allow_shipped);
        assert_eq!(established.thread.mode, "custom-mode");
        assert_eq!(established.allowed_tools, ["tool_job"]);
        let minimal = app
            .clone()
            .stateless_recovery_catalog(
                &established.thread,
                &scope,
                established.owner.as_ref(),
                established.allow_shipped,
            )
            .await
            .unwrap();
        assert_eq!(
            minimal
                .index
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["tool_job"]
        );
        drop(held);
        gate.close();
        gcx.committed_registries.settle().await;
    }
}
