use std::path::Path;

use axum::body::Body;
use axum::extract::Query;
use axum::http::{Method, Request, StatusCode};
use hyper::body::{Bytes, HttpBody};
use refact_runtime_api::caller::Caller;
use refact_runtime_api::event_bus::topic_access::AccessClass;
use refact_runtime_api::resource_access::{ResourceId, ResourceKey};
use refact_runtime_api::route_access::{route_access_class, RouteMethod};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::app_state::AppState;
use crate::chat::versioned_settings::{OrdinaryPatch, ORDINARY_FIELDS};

use super::{member, workspace, Inventory, DENIED};

pub(super) async fn body(request: &mut Request<Body>) -> Result<Value, StatusCode> {
    const LIMIT: usize = 15 * 1024 * 1024;
    let mut data = Vec::new();
    while let Some(chunk) = request.body_mut().data().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        if chunk.len() > LIMIT - data.len() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        data.extend_from_slice(&chunk);
    }
    let bytes = Bytes::from(data);
    *request.body_mut() = Body::from(bytes.clone());
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)
}

pub(super) fn query<T: DeserializeOwned>(request: &Request<Body>) -> Result<T, StatusCode> {
    Query::<T>::try_from_uri(request.uri())
        .map(|query| query.0)
        .map_err(|_| DENIED)
}

pub(super) fn required<'a>(value: &'a Value, name: &str) -> Result<&'a str, StatusCode> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(DENIED)
}

fn only(value: &Value, fields: &[&str]) -> Result<(), StatusCode> {
    let object = value.as_object().ok_or(DENIED)?;
    if object.keys().all(|name| fields.contains(&name.as_str())) {
        Ok(())
    } else {
        Err(DENIED)
    }
}

fn settings(patch: Option<&Value>) -> Result<(), StatusCode> {
    if let Some(patch) = patch.filter(|value| !value.is_null()) {
        OrdinaryPatch::normalize(patch).map_err(|_| DENIED)?;
    }
    Ok(())
}

fn creation(template: &str, json: &Value) -> Result<(), StatusCode> {
    match template {
        "/chats" => {
            only(json, &["client_request_id", "title", "seed"])?;
            required(json, "client_request_id")?;
            settings(json.get("seed"))
        }
        "/tasks" => {
            only(json, &["name", "target_files"])?;
            required(json, "name")?;
            Ok(())
        }
        _ => Err(DENIED),
    }
}

fn comment(json: &Value) -> Result<(), StatusCode> {
    if required(json, "author_role")? != "user" || !json["author_id"].is_null() {
        return Err(DENIED);
    }
    Ok(())
}

fn command(json: &Value) -> Result<Option<&str>, StatusCode> {
    match required(json, "type")? {
        "branch_from_chat" => return required(json, "source_chat_id").map(Some),
        "open_chat" => settings(json.get("seed"))?,
        "set_params_versioned" => settings(json["mutation"].get("patch"))?,
        "resolve_draft_settings" => settings(json.get("patch"))?,
        "set_params" => {
            let fields = json["patch"].as_object().ok_or(DENIED)?;
            if fields.keys().any(|key| {
                !ORDINARY_FIELDS.contains(&key.as_str())
                    && !matches!(key.as_str(), "title" | "reason" | "recovery_policy")
            }) {
                return Err(DENIED);
            }
        }
        "goal_control" if json.get("work").is_none() => {}
        "user_message"
        | "abort"
        | "answer_questions"
        | "submit_question_response"
        | "tool_decision"
        | "tool_decisions"
        | "ide_tool_result"
        | "retry_from_index"
        | "update_message"
        | "remove_message"
        | "regenerate"
        | "update_pending_delivery"
        | "set_goal"
        | "update_goal"
        | "set_goal_budget"
        | "recovery_retry"
        | "recovery_retry_now"
        | "python_approval_decision"
        | "python_run_control"
        | "set_app_workspace"
        | "browser_context_decision" => {}
        "deliver_messages" | "restore_messages" => return Err(DENIED),
        _ => return Err(DENIED),
    }
    Ok(None)
}

fn chat(id: &str) -> Result<ResourceKey, StatusCode> {
    Ok(ResourceKey::Chat(ResourceId::new(id).ok_or(DENIED)?))
}

fn task(id: &str) -> Result<ResourceKey, StatusCode> {
    Ok(ResourceKey::Task(ResourceId::new(id).ok_or(DENIED)?))
}

#[derive(Deserialize)]
struct ArtifactQuery {
    chat_id: String,
    path: Option<String>,
}

async fn body_selected(
    app: &AppState,
    caller: &Caller,
    root: &Path,
    template: &str,
    request: &mut Request<Body>,
    agent_id: Option<&str>,
    inventory: &mut Inventory,
) -> Result<(), StatusCode> {
    let json = body(request).await?;
    match template {
        "/at-command-completion" | "/at-command-preview" => {
            for field in [&json["chat_id"], &json["meta"]["chat_id"]] {
                if field.is_null() || field == "" {
                    continue;
                }
                inventory
                    .resolve(app, root, chat(field.as_str().ok_or(DENIED)?)?)
                    .await?;
            }
            if inventory.choices.is_empty() {
                return member(app, caller, root).await;
            }
        }
        "/links" => {
            inventory
                .resolve(app, root, chat(required(&json["meta"], "chat_id")?)?)
                .await?
        }
        "/trajectory/refresh-tools" | "/at-command-execute" => {
            inventory
                .resolve(app, root, chat(required(&json, "chat_id")?)?)
                .await?;
        }
        "/background-agents/:agent_id/cancel" | "/background-agents/:agent_id/message" => {
            let id = required(&json, "chat_id")?;
            let agent = app
                .agents
                .get_any(agent_id.ok_or(DENIED)?)
                .await
                .map_err(|_| DENIED)?;
            if agent.parent_chat_id != id && agent.parent_root_chat_id.as_deref() != Some(id) {
                return Err(DENIED);
            }
            inventory.resolve(app, root, chat(id)?).await?;
            inventory
                .resolve(app, root, chat(&agent.parent_chat_id)?)
                .await?;
            if let Some(child) = agent.child_chat_id {
                inventory.resolve(app, root, chat(&child)?).await?;
            }
        }
        _ => return Err(DENIED),
    }
    inventory.require(caller, root).await
}

fn method(verb: &Method) -> Result<RouteMethod, StatusCode> {
    match *verb {
        Method::GET => Ok(RouteMethod::Get),
        Method::HEAD => Ok(RouteMethod::Head),
        Method::POST => Ok(RouteMethod::Post),
        Method::DELETE => Ok(RouteMethod::Delete),
        Method::PUT => Ok(RouteMethod::Put),
        Method::PATCH => Ok(RouteMethod::Patch),
        _ => Err(DENIED),
    }
}

pub(super) async fn authorize(
    app: &AppState,
    caller: &Caller,
    root: &Path,
    template: &str,
    request: &mut Request<Body>,
) -> Result<(), StatusCode> {
    let verb = method(request.method())?;
    if verb == RouteMethod::Post && matches!(template, "/chats" | "/tasks") {
        creation(template, &body(request).await?)?;
        return member(app, caller, root).await;
    }
    match route_access_class(verb, template) {
        Some(AccessClass::Workspace) => {
            member(app, caller, root).await?;
            return workspace::authorize(app, root, template, request).await;
        }
        Some(AccessClass::Open)
            if matches!(template, "/at-command-completion" | "/at-command-preview") => {}
        // An account-scoped list: its handler projects only the caller's own rows, filtered by
        // the caller's current access. Admission needs project membership and nothing else.
        Some(AccessClass::OwnList) => {
            return match template {
                "/collaboration/inbox" => member(app, caller, root).await,
                _ => Err(DENIED),
            };
        }
        Some(AccessClass::Chat | AccessClass::Task) => {}
        _ => return Err(DENIED),
    }
    let uri = request.uri().clone();
    let path = uri
        .path()
        .strip_prefix("/v1/")
        .unwrap_or_else(|| uri.path().trim_start_matches('/'));
    let mut params = path.split('/');
    let (mut chat_id, mut task_id, mut agent_id) = (None, None, None);
    for name in template.trim_start_matches('/').split('/') {
        let value = params.next().ok_or(DENIED)?;
        // Resource IDs are issued as ASCII tokens. Never authorize a different
        // spelling from the decoded segment passed to the handler.
        if matches!(name, ":chat_id" | ":task_id" | ":agent_id") && value.contains('%') {
            return Err(DENIED);
        }
        match name {
            ":chat_id" => chat_id = Some(value),
            ":task_id" => task_id = Some(value),
            ":agent_id" => agent_id = Some(value),
            name if name.starts_with(':') || name == value => {}
            _ => return Err(DENIED),
        }
    }
    if params.next().is_some() {
        return Err(DENIED);
    }
    let mut inventory = Inventory::default();
    if let Some(id) = task_id {
        inventory.resolve(app, root, task(id)?).await?;
    }
    if let Some(id) = chat_id {
        inventory.resolve(app, root, chat(id)?).await?;
        if let Some(task_id) = task_id {
            if inventory.key_for(id) != Some(&task(task_id)?) {
                return Err(DENIED);
            }
        }
    }
    match template {
        "/artifacts/resolve" => {
            let query = query::<ArtifactQuery>(request)?;
            // A thread fork has no trajectory or grants of its own. Its preserved artifacts are
            // readable by exactly the current readers of the chat a committed answer linking
            // them was published in; that chat comes from the engine's records, never the URL.
            let chat_id = if crate::chat::collaboration::runner::is_fork(&query.chat_id) {
                let path = query.path.as_deref().ok_or(DENIED)?;
                crate::chat::collaboration::published::origin_chat(app, &query.chat_id, path)
                    .await
                    .map_err(|_| super::UNAVAILABLE)?
                    .ok_or(DENIED)?
            } else {
                query.chat_id
            };
            inventory.resolve(app, root, chat(&chat_id)?).await?;
        }
        "/chats/:chat_id/commands" => {
            let json = body(request).await?;
            if let Some(source) = command(&json)? {
                let target = chat_id.ok_or(DENIED)?;
                let key = chat(target)?;
                if target == source
                    || !inventory
                        .choices
                        .get(&key)
                        .is_some_and(|choice| choice.allowed(caller, None))
                {
                    return Err(DENIED);
                }
                inventory.resolve(app, root, chat(source)?).await?;
                if inventory.key_for(source) == Some(&key) {
                    return Err(DENIED);
                }
            }
        }
        "/tasks/:task_id/planner-chats/from-transition" => {
            let json = body(request).await?;
            inventory
                .resolve(app, root, chat(required(&json, "source_chat_id")?)?)
                .await?;
        }
        "/tasks/:task_id/meta" => only(
            &body(request).await?,
            &["name", "base_branch", "base_commit", "default_agent_model"],
        )?,
        "/tasks/:task_id/board" => {
            let json = body(request).await?;
            match required(&json, "action")? {
                "assign_agent" => return Err(DENIED),
                "add_comment" => comment(&json)?,
                _ => {}
            }
        }
        "/tasks/:task_id/cards/:card_id/comments" | "/tasks/:task_id/cards/comments" => {
            comment(&body(request).await?)?;
        }
        _ if chat_id.is_none() && task_id.is_none() => {
            return body_selected(
                app,
                caller,
                root,
                template,
                request,
                agent_id,
                &mut inventory,
            )
            .await;
        }
        _ => {}
    }
    inventory.require(caller, root).await
}
