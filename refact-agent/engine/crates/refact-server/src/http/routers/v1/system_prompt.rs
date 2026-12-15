use axum::extract::State;
use axum::http::{Response, StatusCode};
use hyper::Body;
use serde::{Deserialize, Serialize};

use crate::app_state::AppState;
use crate::call_validation::{canonical_mode_id, ChatContent, ChatMessage, ChatMeta};
use crate::chat::prompts::prepend_the_right_system_prompt_and_maybe_more_initial_messages;
use crate::chat::trajectories::{
    ensure_frozen_prefix_for_exposure, find_trajectory_or_buddy_path, load_trajectory_for_chat,
    validate_trajectory_id,
};
use crate::chat::{get_or_create_session_with_trajectory, request_tool_availability_notice};
use crate::custom_error::ScratchError;
use crate::indexing_utils::wait_for_indexing_if_needed;
use crate::scratchpads::scratchpad_utils::HasRagResults;
use crate::tools::tools_list::{
    chat_execution_catalog_in_scope, provider_model_supports_tools, provider_tool_specs,
    same_provider_thread,
};
use crate::yaml_configs::mode_scope::{committed_mode_config, ModeScope, ScopeBinding};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrependSystemPromptPost {
    pub messages: Vec<ChatMessage>,
    pub chat_meta: ChatMeta,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::trajectories::new_frozen_request_prefix;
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
            let session =
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, &chat_id)
                    .await
                    .unwrap();
            let binding = {
                let mut live = session.lock().await;
                assert_eq!(live.work_project_root.as_deref(), Some(root.as_path()));
                live.thread.mode = canonical.into();
                ScopeBinding::of(&live)
            };
            let scope = binding.resolve(&gcx);
            assert_eq!(scope, ModeScope::Project(root.clone()));
            assert!(
                committed_mode_config(&gcx, &scope, canonical, None)
                    .await
                    .is_some(),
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
                State(app.clone()),
                serde_json::to_vec(&post).unwrap().into(),
            )
            .await
            .unwrap();
            let preview: PrependSystemPromptResponse =
                serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                    .unwrap();
            assert_eq!(preview.messages[0].role, "system");
            assert_eq!(
                StartupWorkflow::from_preamble(canonical, &preview.messages).is_some(),
                expects_startup
            );
            assert_eq!(
                preview
                    .messages
                    .iter()
                    .filter(|message| message.role == "system")
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn live_preview_freezes_the_exact_provider_contract() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            dir.path(),
        )
        .await;
        let mut caps = crate::caps::CodeAssistantCaps::default();
        for (id, supports_tools) in [("test/tools", true), ("test/text", false)] {
            caps.chat_models.insert(
                id.into(),
                Arc::new(crate::caps::ChatModelRecord {
                    base: crate::caps::BaseModelRecord {
                        id: id.into(),
                        ..Default::default()
                    },
                    supports_tools,
                    ..Default::default()
                }),
            );
        }
        crate::global_context::tests::install_stamped_caps(&gcx, Arc::new(caps), 1).await;
        for (chat_id, mode, model, supports_tools) in [
            ("tools-preview", "agent", "test/tools", true),
            ("text-preview", "ask", "test/text", false),
        ] {
            let session =
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                    .await
                    .unwrap();
            {
                let mut live = session.lock().await;
                live.thread.mode = mode.into();
                live.thread.model = model.into();
                live.thread.code_mode_enabled = Some(false);
            }
            let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
                State(app.clone()), serde_json::to_vec(&json!({
                    "messages": [{"role":"system", "content":"not the live prompt"},
                                 {"role":"user", "content":"hello"}],
                    "chat_meta": {"chat_id":chat_id, "chat_mode":mode, "include_project_info":false},
                })).unwrap().into(),
            ).await.unwrap();
            let preview: PrependSystemPromptResponse =
                serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                    .unwrap();
            let base = crate::chat::prompts::BASE_SYSTEM_PROMPT;
            assert_eq!(preview.messages[0].role, "system");
            assert_eq!(preview.messages[0].content.content_text_only(), base);
            assert_eq!(
                preview
                    .messages
                    .iter()
                    .filter(|message| message.role == "system")
                    .count(),
                1
            );
            assert_eq!(preview.messages_to_stream_back[0]["content"], base);
            assert_eq!(
                preview.messages.iter().any(|message| {
                    message
                        .content
                        .content_text_only()
                        .contains("No tools are available in this run.")
                }),
                !supports_tools
            );
            let live = session.lock().await;
            let prefix = live.thread.frozen_request_prefix.as_ref().unwrap();
            assert_eq!(prefix.system_prompt.as_deref(), Some(base));
            assert_eq!(
                prefix.tools_canonical,
                Some(json!(provider_tool_specs(supports_tools)))
            );
            assert_eq!(prefix.code_mode, supports_tools);
        }
    }

    #[tokio::test]
    async fn historical_preview_uses_the_stored_prompt_without_opening_or_rewriting() {
        let dir = tempfile::tempdir().unwrap();
        let (_, app) = make_app_with_workspace(dir.path()).await;
        let id = "legacy-preview-no-write";
        let folder = dir.path().join(".refact/trajectories").join(id);
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let path = folder.join(format!("{id}.json"));
        let bytes = serde_json::to_vec(&json!({
            "id":id,"mode":"retired-mode","model":"legacy-model","tool_use":"agent",
            "created_at":"2024-01-01T00:00:00Z","updated_at":"2024-01-01T00:00:00Z",
            "messages":[{"role":"system","content":"historic system"},{"role":"user","content":"hello"}],
            "frozen_request_prefix": {"schema_version":1,"created_at":"2024-01-01T00:00:00Z",
                "system_prompt":"historic system","tools_canonical":[{"type":"function","function":{"name":"cat"}}]},
        })).unwrap();
        tokio::fs::write(&path, &bytes).await.unwrap();
        let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
            State(app.clone()), serde_json::to_vec(&json!({
                "messages":[{"role":"system","content":"caller text"},{"role":"user","content":"hello"}],
                "chat_meta":{"chat_id":id,"chat_mode":"retired-mode","include_project_info":false},
            })).unwrap().into(),
        ).await.unwrap();
        let preview: PrependSystemPromptResponse =
            serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap())
                .unwrap();
        assert_eq!(
            preview.messages[0].content.content_text_only(),
            "historic system"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), bytes);
        assert!(app.chat.sessions.committed_session(id).is_none());
    }

    async fn preview(app: &AppState, id: &str, mode: &str) -> PrependSystemPromptResponse {
        let response = handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
            State(app.clone()),
            serde_json::to_vec(&json!({
                "messages":[{"role":"user","content":"hello"}],
                "chat_meta":{"chat_id":id,"chat_mode":mode,"include_project_info":false},
            }))
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        serde_json::from_slice(&hyper::body::to_bytes(response.into_body()).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn frozen_prefix_init_applies_live_and_is_published() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            dir.path(),
        )
        .await;
        let chat_id = "init-freeze-normal";
        let session =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        session.lock().await.thread.mode = "agent".into();
        let preview = preview(&app, chat_id, "agent").await;
        let system = preview.messages[0].content.content_text_only();
        assert_eq!(system, crate::chat::prompts::BASE_SYSTEM_PROMPT);
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let path = dir
            .path()
            .join(".refact/trajectories")
            .join(chat_id)
            .join(format!("{chat_id}.json"));
        let raw: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(path).await.unwrap()).unwrap();
        assert_eq!(raw["frozen_request_prefix"]["system_prompt"], system);
    }

    #[tokio::test]
    async fn frozen_prefix_init_uses_task_session_path_not_generic_path() {
        let dir = tempfile::tempdir().unwrap();
        let (gcx, app) = make_app_with_workspace(dir.path()).await;
        crate::yaml_configs::customization_registry::tests::commit_project_registry(
            &gcx,
            dir.path(),
        )
        .await;
        let task_id = "task-freeze-init";
        let agent_id = "agent-1";
        let chat_id = "task-agent-freeze-init";
        tokio::fs::create_dir_all(dir.path().join(".refact/tasks").join(task_id))
            .await
            .unwrap();
        let mut session = ChatSession::new(chat_id.to_string());
        session.thread.mode = "task_agent".into();
        session.thread.task_meta = Some(TaskMeta {
            task_id: task_id.into(),
            role: "agents".into(),
            agent_id: Some(agent_id.into()),
            card_id: Some("T-1".into()),
            planner_chat_id: None,
        });
        let session = Arc::new(tokio::sync::Mutex::new(session));
        app.chat
            .sessions
            .write()
            .await
            .insert(chat_id.into(), session.clone());
        let response = preview(&app, chat_id, "task_agent").await;
        assert_eq!(
            response.messages[0].content.content_text_only(),
            crate::chat::prompts::BASE_SYSTEM_PROMPT
        );
        crate::chat::trajectories::wait_live_writer_for_test(&app, &session).await;
        let generic_path = dir
            .path()
            .join(".refact/trajectories")
            .join(format!("{chat_id}.json"));
        let task_path = dir
            .path()
            .join(".refact/tasks")
            .join(task_id)
            .join("trajectories/agents")
            .join(agent_id)
            .join(format!("{chat_id}.json"));
        assert!(!tokio::fs::try_exists(generic_path).await.unwrap());
        let raw: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(task_path).await.unwrap()).unwrap();
        assert_eq!(
            raw["frozen_request_prefix"]["system_prompt"],
            crate::chat::prompts::BASE_SYSTEM_PROMPT
        );
    }

    #[tokio::test]
    async fn historical_live_preview_leaves_existing_prefix_and_version_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "init-freeze-existing";
        let session =
            get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                .await
                .unwrap();
        let original = prefix("original frozen");
        let version = {
            let mut live = session.lock().await;
            live.thread.frozen_request_prefix = Some(original.clone());
            live.add_message(ChatMessage::new("user".into(), "hello".into()));
            live.trajectory_version
        };
        let response = preview(&app, chat_id, "agent").await;
        assert_eq!(
            response.messages[0].content.content_text_only(),
            "original frozen"
        );
        let live = session.lock().await;
        assert_eq!(live.thread.frozen_request_prefix.as_ref(), Some(&original));
        assert_eq!(live.trajectory_version, version);
    }

    #[tokio::test]
    async fn legacy_buddy_preview_never_freezes_missing_schemas_or_creates_generic_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (_gcx, app) = make_app_with_workspace(dir.path()).await;
        let chat_id = "legacy-buddy-freeze";
        let buddy_dir = dir.path().join(".refact/buddy/chats/conversations");
        tokio::fs::create_dir_all(&buddy_dir).await.unwrap();
        let path = buddy_dir.join(format!("{chat_id}.json"));
        let raw = serde_json::to_vec(&json!({
            "id":chat_id,"title":"Buddy Legacy","model":"model","mode":"buddy","tool_use":"agent",
            "messages":[{"role":"system","content":"buddy system"},{"role":"user","content":"hello buddy"}],
            "created_at":"2024-01-01T00:00:00Z","updated_at":"2024-01-01T00:00:00Z",
            "buddy_meta":{"is_buddy_chat":true,"buddy_chat_kind":"investigation"},
        })).unwrap();
        tokio::fs::write(&path, &raw).await.unwrap();
        let response = preview(&app, chat_id, "buddy").await;
        assert_eq!(
            response.messages[0].content.content_text_only(),
            "buddy system"
        );
        let generic_path = dir
            .path()
            .join(".refact/trajectories")
            .join(format!("{chat_id}.json"));
        assert!(!tokio::fs::try_exists(generic_path).await.unwrap());
        assert_eq!(tokio::fs::read(path).await.unwrap(), raw);
        assert!(app.chat.sessions.committed_session(chat_id).is_none());
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrependSystemPromptResponse {
    pub messages: Vec<ChatMessage>,
    pub messages_to_stream_back: Vec<serde_json::Value>,
}

fn preview_response(
    messages: Vec<ChatMessage>,
    messages_to_stream_back: Vec<serde_json::Value>,
) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(
            serde_json::to_string(&PrependSystemPromptResponse {
                messages,
                messages_to_stream_back,
            })
            .unwrap(),
        ))
        .unwrap()
}

fn historical_preview(
    mut messages: Vec<ChatMessage>,
    stored: &[ChatMessage],
    prefix: Option<&refact_chat_api::FrozenRequestPrefix>,
) -> Response<Body> {
    let original = stored.iter().find(|message| message.role == "system");
    let system = match prefix.and_then(|prefix| prefix.system_prompt.as_ref()) {
        Some(prompt) => {
            let mut system = original
                .cloned()
                .unwrap_or_else(|| ChatMessage::new("system".into(), String::new()));
            system.content = ChatContent::SimpleText(prompt.clone());
            Some(system)
        }
        None => original.cloned(),
    };
    let already_had_system = messages
        .first()
        .is_some_and(|message| message.role == "system");
    messages.retain(|message| message.role != "system");
    let mut stream = Vec::new();
    if let Some(system) = system {
        if !already_had_system {
            stream.push(serde_json::json!(&system));
        }
        messages.insert(0, system);
    }
    preview_response(messages, stream)
}

pub async fn handle_v1_prepend_system_prompt_and_maybe_more_initial_messages(
    State(app): State<AppState>,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    let gcx = app.gcx.clone();
    let mut post = serde_json::from_slice::<PrependSystemPromptPost>(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("JSON problem: {e}"),
        )
    })?;
    let invalid_mode = |e: String| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid chat mode: {e}"),
        )
    };
    let mode_id = canonical_mode_id(&post.chat_meta.chat_mode).map_err(invalid_mode)?;
    let chat_id = &post.chat_meta.chat_id;
    let session = if chat_id.is_empty() {
        None
    } else {
        validate_trajectory_id(chat_id)?;
        if let Some(session) = app.chat.sessions.committed_session(chat_id) {
            Some(session)
        } else if find_trajectory_or_buddy_path(gcx.clone(), chat_id)
            .await
            .is_some()
        {
            // Ordinary session open may persist compatibility repairs. Archive preview must not.
            let stored = load_trajectory_for_chat(gcx.clone(), chat_id)
                .await
                .ok_or_else(|| {
                    ScratchError::new(
                        StatusCode::CONFLICT,
                        "Cannot read the stored trajectory".into(),
                    )
                })?;
            return Ok(historical_preview(
                post.messages,
                &stored.messages,
                stored.thread.frozen_request_prefix.as_ref(),
            ));
        } else {
            Some(
                get_or_create_session_with_trajectory(app.clone(), &app.chat.sessions, chat_id)
                    .await
                    .map_err(|error| ScratchError::new(StatusCode::CONFLICT, error.to_string()))?,
            )
        }
    };

    let (scope, mut thread, model_override, allowed_tools) = match session.as_ref() {
        Some(session) => {
            let session = session.lock().await;
            if session.thread.sent_provider_history.is_some()
                || session
                    .messages
                    .iter()
                    .any(|message| message.role == "system")
                || (!session.messages.is_empty() && session.thread.frozen_request_prefix.is_some())
            {
                return Ok(historical_preview(
                    post.messages,
                    &session.messages,
                    session.thread.frozen_request_prefix.as_ref(),
                ));
            }
            (
                ScopeBinding::of(&session).resolve(&gcx),
                session.thread.clone(),
                session.active_command.model_override.clone(),
                session.active_command.allowed_tools.clone(),
            )
        }
        None => (
            ModeScope::for_new_chat(&gcx),
            refact_chat_api::ThreadParams::default(),
            None,
            Vec::new(),
        ),
    };
    wait_for_indexing_if_needed(&gcx).await?;
    let is_live_mode = thread.mode == mode_id;
    thread.mode = mode_id.clone();
    post.chat_meta.chat_mode = mode_id.clone();
    post.chat_meta.worktree = thread.worktree.clone();
    let model = crate::chat::effective_generation_model(&thread.model, model_override.as_deref());
    committed_mode_config(&gcx, &scope, &mode_id, Some(model))
        .await
        .ok_or_else(|| invalid_mode(format!("Mode '{mode_id}' does not exist in registry")))?;
    let supports_tools = provider_model_supports_tools(&app, model).await;
    let execution_scope = thread
        .worktree
        .as_ref()
        .map(|worktree| worktree.root.to_string_lossy());
    let intent = crate::chat::tool_catalog_intent_for_thread(&app, &thread).await;
    let catalog = chat_execution_catalog_in_scope(
        &app,
        &thread,
        (!model.is_empty()).then_some(model),
        execution_scope.as_deref(),
        intent,
        &scope,
    )
    .await;
    let tool_names = catalog
        .index
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    // Caller-provided system text is not a live system prompt. Archived text is returned above.
    post.messages.retain(|message| message.role != "system");
    let mut stream = HasRagResults::new();
    let (mut messages, _) = prepend_the_right_system_prompt_and_maybe_more_initial_messages(
        app.clone(),
        post.messages,
        &post.chat_meta,
        &thread.task_meta,
        &mut stream,
        tool_names,
        &mode_id,
        model,
        Some(&scope),
    )
    .await
    .map_err(|reason| ScratchError::new(StatusCode::UNPROCESSABLE_ENTITY, reason))?;
    if messages.is_empty() {
        let base = crate::chat::prompts::base_system_message();
        stream.push_in_json(serde_json::json!(&base));
        messages.push(base);
    }
    if let Some(notice) = request_tool_availability_notice(
        &app,
        &thread,
        supports_tools,
        &catalog,
        allowed_tools.clone(),
        &scope,
        &messages,
    )
    .await
    {
        stream.push_in_json(serde_json::json!(&notice));
        messages.push(notice);
    }

    if let Some(session_arc) = session.filter(|_| is_live_mode) {
        let installed = {
            let mut session = session_arc.lock().await;
            if session.messages.is_empty()
                && session.thread.frozen_request_prefix.is_none()
                && session.thread.sent_provider_history.is_none()
                && same_provider_thread(&session.thread, &thread)
                && session.active_command.model_override == model_override
                && session.active_command.allowed_tools == allowed_tools
                && ScopeBinding::of(&session).resolve(&gcx) == scope
            {
                ensure_frozen_prefix_for_exposure(
                    &mut session,
                    Some(crate::chat::prompts::BASE_SYSTEM_PROMPT.into()),
                    Some(serde_json::Value::Array(provider_tool_specs(
                        supports_tools,
                    ))),
                    supports_tools,
                )
                .is_some()
            } else {
                false
            }
        };
        if installed {
            crate::chat::trajectories::maybe_save_trajectory_background(app, session_arc);
        }
    }
    Ok(preview_response(messages, stream.in_json))
}
