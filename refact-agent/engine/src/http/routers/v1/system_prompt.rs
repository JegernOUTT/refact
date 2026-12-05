use axum::http::{Response, StatusCode};
use axum::extract::State;
use hyper::Body;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::call_validation::{canonical_mode_id, ChatContent, ChatMessage, ChatMeta};
use crate::chat::get_or_create_session_with_trajectory;
use crate::chat::prepare::build_canonical_openai_tools;
use crate::chat::trajectories::{ensure_frozen_prefix_for_exposure, new_frozen_request_prefix};
use crate::custom_error::ScratchError;
use crate::indexing_utils::wait_for_indexing_if_needed;
use crate::scratchpads::chat_utils_prompts::prepend_the_right_system_prompt_and_maybe_more_initial_messages;
use crate::scratchpads::scratchpad_utils::HasRagResults;
use crate::tools::tools_list::{
    apply_mcp_lazy_filter, chat_execution_catalog, get_tools_for_mode, project_provider_tools,
    provider_tool_allowed, provider_tool_ceiling,
};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrependSystemPromptPost {
    pub messages: Vec<ChatMessage>,
    pub chat_meta: ChatMeta,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::get_or_create_session_with_trajectory;
    use crate::chat::types::{ChatSession, TaskMeta};
    use refact_chat_api::FrozenRequestPrefix;
    use serde_json::json;
    use std::sync::Arc;

    async fn make_app_with_workspace(
        root: &std::path::Path,
    ) -> (Arc<crate::global_context::GlobalContext>, AppState) {
        let gcx = crate::global_context::tests::make_test_gcx().await;
        let app = AppState::from_gcx(gcx.clone()).await;
        *app.workspace
            .documents_state
            .workspace_folders
            .lock()
            .unwrap() = vec![root.to_path_buf()];
        (gcx, app)
    }

    fn prefix(system_prompt: &str) -> FrozenRequestPrefix {
        new_frozen_request_prefix(
            Some(system_prompt.to_string()),
            json!([{"type":"function","function":{"name":"cat"}}]),
        )
    }

    #[tokio::test]
    async fn skill_activation_api_resolves_review_task_planner_and_plan_separately() {
        use crate::ext::skill_activation::StartupWorkflow;
        use crate::yaml_configs::customization_registry::tests::commit_project_registry;
        use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope, ScopeBinding};

        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (gcx, app) = make_app_with_workspace(&root).await;
        commit_project_registry(&gcx, &root).await;
        for (requested, canonical, expects_startup) in [
            ("REVIEW", "review", true),
            (" TASK_PLANNER ", "task_planner", true),
            ("PLAN", "plan", false),
        ] {
            let chat_id = format!("workflow-preview-{canonical}");
            let session = get_or_create_session_with_trajectory(
                app.clone(), &app.chat.sessions, &chat_id,
            ).await.unwrap();
            let binding = {
                let mut live = session.lock().await;
                assert_eq!(live.work_project_root.as_deref(), Some(root.as_path()));
                live.thread.mode = canonical.into();
                ScopeBinding::of(&live)
            };
            let scope = binding.resolve(&gcx);
            assert_eq!(scope, ModeScope::Project(root.clone()));
            assert!(
                committed_mode_config(&gcx, &scope, canonical, None).await.is_some(),
                "fixture mode {canonical} is not committed for {scope:?}"
            );
            let post = PrependSystemPromptPost {
                messages: vec![ChatMessage::new("user".into(), "hello".into())],
                chat_meta: ChatMeta {
                    chat_id,
                    chat_mode: requested.into(),
                    include_project_info: false,
                    ..Default::default()
                },
            };
            let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
                State(app.clone()), serde_json::to_vec(&post).unwrap().into(),
            ).await.unwrap();
            let preview: PrependSystemPromptResponse = serde_json::from_slice(
                &hyper::body::to_bytes(response.into_body()).await.unwrap(),
            ).unwrap();
            assert_eq!(preview.messages[0].role, "system");
            assert_eq!(StartupWorkflow::from_preamble(canonical, &preview.messages).is_some(), expects_startup);
            assert_eq!(preview.messages.iter().filter(|message| message.role == "system").count(), 1);
        }
    }

    #[tokio::test]
    async fn code_mode_preview_freezes_projected_schemas() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "code-mode-preview";
        let session =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        session.lock().await.thread.mode = "agent".into();
        let post = PrependSystemPromptPost {
            messages: vec![ChatMessage::new("user".into(), "hello".into())],
            chat_meta: serde_json::from_value(
                json!({"chat_id":chat_id,"chat_mode":"agent","include_project_info":false}),
            )
            .unwrap(),
        };
        let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
            State(app),
            serde_json::to_vec(&post).unwrap().into(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let live = session.lock().await;
        let prefix = live.thread.frozen_request_prefix.as_ref().unwrap();
        assert!(prefix.code_mode);
        let tools = prefix.tools_canonical.as_ref().unwrap().as_array().unwrap();
        assert!(tools
            .iter()
            .any(|tool| tool["function"]["name"] == "python"));
        assert!(!tools.iter().any(|tool| tool["function"]["name"] == "cat"));
    }

    #[tokio::test]
    async fn frozen_prefix_init_applies_live_and_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "init-freeze-normal";
        let session_arc =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        {
            let mut session = session_arc.lock().await;
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
        }

        persist_init_frozen_prefix(app.clone(), chat_id, prefix("frozen system"))
            .await
            .unwrap();

        assert_eq!(session_arc.lock().await.thread.frozen_request_prefix.as_ref().and_then(|prefix| prefix.system_prompt.as_deref()), Some("frozen system"));
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "frozen system"
        );
    }

    #[tokio::test]
    async fn frozen_prefix_init_uses_task_session_path_not_generic_path() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let task_id = "task-freeze-init";
        let agent_id = "agent-1";
        let chat_id = "task-agent-freeze-init";
        tokio::fs::create_dir_all(dir.path().join(".refact").join("tasks").join(task_id))
            .await
            .unwrap();
        let session_arc = Arc::new(tokio::sync::Mutex::new(ChatSession::new(
            chat_id.to_string(),
        )));
        {
            let mut session = session_arc.lock().await;
            session.thread.task_meta = Some(TaskMeta {
                task_id: task_id.to_string(),
                role: "agents".to_string(),
                agent_id: Some(agent_id.to_string()),
                card_id: Some("T-1".to_string()),
                planner_chat_id: None,
            });
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
        }
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.to_string(), session_arc.clone());

        persist_init_frozen_prefix(app.clone(), chat_id, prefix("task frozen"))
            .await
            .unwrap();

        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let generic_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact")
            .join("tasks")
            .join(task_id)
            .join("trajectories")
            .join("agents")
            .join(agent_id)
            .join(format!("{chat_id}.json"));
        assert!(!tokio::fs::try_exists(generic_path).await.unwrap());
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(task_path).await.unwrap()).unwrap();
        assert_eq!(raw["frozen_request_prefix"]["system_prompt"], "task frozen");
    }

    #[tokio::test]
    async fn frozen_prefix_init_preserves_existing_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "init-freeze-existing";
        let session_arc =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        {
            let mut session = session_arc.lock().await;
            session.thread.frozen_request_prefix = Some(prefix("original frozen"));
            session.add_message(ChatMessage::new("user".to_string(), "hello".to_string()));
            session.increment_version();
        }

        persist_init_frozen_prefix(app.clone(), chat_id, prefix("replacement frozen"))
            .await
            .unwrap();
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;

        let path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let raw: serde_json::Value =
            serde_json::from_str(&tokio::fs::read_to_string(path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "original frozen"
        );
    }

    #[tokio::test]
    async fn frozen_prefix_legacy_buddy_migration_does_not_create_generic_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "legacy-buddy-freeze";
        let buddy_dir = dir
            .path()
            .join(".refact")
            .join("buddy")
            .join("chats")
            .join("conversations");
        tokio::fs::create_dir_all(&buddy_dir).await.unwrap();
        tokio::fs::write(
            buddy_dir.join(format!("{chat_id}.json")),
            serde_json::to_string(&json!({
                "id": chat_id,
                "title": "Buddy Legacy",
                "model": "model",
                "mode": "buddy",
                "tool_use": "agent",
                "messages": [
                    {"role":"system","content":"buddy system"},
                    {"role":"user","content":"hello buddy"}
                ],
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "include_project_info": true,
                "checkpoints_enabled": true,
                "buddy_meta": {"is_buddy_chat": true, "buddy_chat_kind": "investigation"}
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        let session_arc =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        {
            let session = session_arc.lock().await;
            assert!(session.thread.buddy_meta.is_some());
            let prefix = session.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(prefix.system_prompt.as_deref(), Some("buddy system"));
            assert!(prefix.tools_canonical.is_none());
        }

        crate::chat::trajectories::wait_live_writer_for_test(&app, &session_arc).await;
        let generic_path = dir
            .path()
            .join(".refact")
            .join("trajectories")
            .join(format!("{chat_id}.json"));
        let raw: serde_json::Value = serde_json::from_str(
            &tokio::fs::read_to_string(buddy_dir.join(format!("{chat_id}.json")))
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(!tokio::fs::try_exists(generic_path).await.unwrap());
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            "buddy system"
        );
        assert!(raw["frozen_request_prefix"]["tools_canonical"].is_null());
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrependSystemPromptResponse {
    pub messages: Vec<ChatMessage>,
    pub messages_to_stream_back: Vec<serde_json::Value>,
}

async fn persist_init_frozen_prefix(
    app: AppState,
    chat_id: &str,
    frozen_prefix: refact_chat_api::FrozenRequestPrefix,
) -> Result<(), crate::chat::session_runtime::SessionOpenError> {
    let session_arc =
        get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id).await?;
    let installed = {
        let mut session = session_arc.lock().await;
        ensure_frozen_prefix_for_exposure(
            &mut session,
            frozen_prefix.system_prompt.clone(),
            frozen_prefix.tools_canonical.clone(),
            frozen_prefix.code_mode,
        )
        .is_some()
    };
    if installed {
        crate::chat::trajectories::maybe_save_trajectory_background(
            app,
            session_arc,
        );
    }
    Ok(())
}

pub async fn handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    wait_for_indexing_if_needed(&gcx).await?;

    let post = serde_json::from_slice::<PrependSystemPromptPost>(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("JSON problem: {}", e),
        )
    })?;
    let mut has_rag_results = HasRagResults::new();

    let invalid_mode = |e: String| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid chat mode: {}", e),
        )
    };
    let mode_id = canonical_mode_id(&post.chat_meta.chat_mode).map_err(invalid_mode)?;

    let session = if post.chat_meta.chat_id.is_empty() {
        None
    } else {
        Some(
            get_or_create_session_with_trajectory(
                app.clone(),
                &app.chat.sessions,
                &post.chat_meta.chat_id,
            )
            .await
            .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error.to_string()))?,
        )
    };
    // The preview validates against the same committed scope a Send in this chat resolves in,
    // known once the chat is open (a restore binds it).
    let scope = match session.as_ref() {
        Some(session) => {
            let binding = crate::yaml_configs::mode_scope::ScopeBinding::of(&*session.lock().await);
            binding.resolve(&gcx)
        }
        None => crate::yaml_configs::mode_scope::ModeScope::for_new_chat(&gcx),
    };
    crate::yaml_configs::mode_scope::committed_mode_config(&gcx, &scope, &mode_id, None)
        .await
        .ok_or_else(|| invalid_mode(format!("Mode '{mode_id}' does not exist in registry")))?;
    let (mut thread, model_override) = match session.as_ref() {
        Some(session) => {
            let session = session.lock().await;
            (
                session.thread.clone(),
                session.active_command.model_override.clone(),
            )
        }
        None => (refact_chat_api::ThreadParams::default(), None),
    };
    let live_mode = thread.mode == mode_id;
    thread.mode = mode_id.clone();
    let enabled = thread.code_mode_enabled == Some(true);
    let effective_model =
        crate::chat::effective_generation_model(&thread.model, model_override.as_deref());
    let catalog = if enabled {
        let model = (!effective_model.is_empty()).then_some(effective_model);
        Some(chat_execution_catalog(&app, &thread, model).await)
    } else {
        None
    };
    let authority = if enabled {
        provider_tool_ceiling(&app, &post.chat_meta.chat_id).await
    } else {
        Default::default()
    };
    let supports_tools = !enabled
        || crate::tools::tools_list::provider_model_supports_tools(&app, effective_model).await;
    let (active_projection, status) = if let Some(catalog) = &catalog {
        let (tools, status) = project_provider_tools(
            &app,
            &thread,
            supports_tools,
            &catalog.index.tools,
            |name| provider_tool_allowed(&authority, name),
        )
        .await;
        let projection = if status.as_ref().is_some_and(|status| status.active) {
            let mut tools = tools.into_owned();
            let (authorized, mcp_lazy, restricted) =
                crate::tools::tools_list::render_code_mode_authority(
                    &scope,
                    &catalog.index,
                    &authority,
                    &mut tools,
                )
                .await;
            Some((tools, authorized, mcp_lazy, restricted))
        } else {
            None
        };
        (projection, status)
    } else {
        (None, None)
    };
    let active = active_projection.is_some();
    if let Some(session) = session.as_ref().filter(|_| live_mode) {
        let mut session = session.lock().await;
        if crate::tools::tools_list::same_provider_thread(&session.thread, &thread)
            && (!enabled || session.active_command.model_override == model_override)
        {
            session.set_code_mode_status(status);
        }
    }
    let (tools, authorized, mcp_lazy, restricted) = if let Some(projection) = active_projection {
        projection
    } else {
        let mut mode_tools =
            apply_mcp_lazy_filter(get_tools_for_mode(gcx.clone(), &mode_id, None).await);
        let options =
            crate::python_tool::catalog_binding::BindOptions::for_project(gcx.clone()).await;
        crate::python_tool::catalog_binding::bind(
            &mut mode_tools.tools,
            mode_tools.mcp_lazy_mode,
            options,
        );
        let tools: Vec<_> = mode_tools
            .tools
            .into_iter()
            .map(|tool| tool.tool_description())
            .collect();
        (tools.clone(), std::borrow::Cow::Owned(tools), false, false)
    };
    let (mut messages, _) = prepend_the_right_system_prompt_and_maybe_more_initial_messages(
        app.clone(),
        post.messages,
        &post.chat_meta,
        &None,
        &mut has_rag_results,
        authorized.iter().map(|tool| tool.name.clone()).collect(),
        &mode_id,
        "",
        Some(&scope),
    )
    .await
    .map_err(|reason| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    if active {
        crate::chat::prompts::refresh_code_mode_prompt(
            &app,
            &mut messages,
            &thread,
            &authorized,
            &tools,
            true,
            mcp_lazy,
            restricted,
        )
        .await;
    }

    let system_prompt = messages.iter().find_map(|message| {
        if message.role == "system" {
            match &message.content {
                ChatContent::SimpleText(text) => Some(text.clone()),
                _ => None,
            }
        } else {
            None
        }
    });
    let canonical_tools = build_canonical_openai_tools(gcx.clone(), &tools, false, true).await;
    let mut frozen_prefix = new_frozen_request_prefix(
        system_prompt,
        serde_json::Value::Array(canonical_tools.tools),
    );
    frozen_prefix.code_mode = active;
    persist_init_frozen_prefix(app.clone(), &post.chat_meta.chat_id, frozen_prefix).await?;
    let mut messages_to_stream_back = has_rag_results.in_json;
    if active {
        if let Some(system) = messages.iter().find(|message| message.role == "system") {
            for value in messages_to_stream_back
                .iter_mut()
                .filter(|value| value["role"] == "system")
            {
                *value = serde_json::to_value(system).unwrap();
            }
        }
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(
            serde_json::to_string(&PrependSystemPromptResponse {
                messages,
                messages_to_stream_back,
            })
            .unwrap(),
        ))
        .unwrap())
}
