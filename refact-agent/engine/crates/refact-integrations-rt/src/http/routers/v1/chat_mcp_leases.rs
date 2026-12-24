//! Leases of the MCP servers an editor lends to one chat (`refact-acp/README.md`).

use std::path::PathBuf;

use axum::extract::{Extension, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::http::multiuser::RequestIdentity;
use crate::http::resource_guard;
use crate::integrations::mcp::chat_leases::{Refusal, START_TIMEOUT};
use crate::integrations::mcp::event_state::authorize_operator;
use crate::integrations::runtime::EngineStateExt;

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::InvalidDirectory => (
                StatusCode::BAD_REQUEST,
                "invalid_directory",
                "The working directory must be an existing absolute path",
            ),
            Self::TooManyServers => (
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_servers",
                "Too many MCP servers are lent already",
            ),
            Self::ChatNotFound => (
                StatusCode::NOT_FOUND,
                "chat_not_found",
                "This project has no such chat",
            ),
            Self::ChatUnavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "chat_unavailable",
                "The chat could not be checked",
            ),
            Self::RequestIdReused => (
                StatusCode::CONFLICT,
                "request_id_reused",
                "The request id belongs to another request",
            ),
            Self::Unknown => (
                StatusCode::NOT_FOUND,
                "lease_unknown",
                "There is no such lease",
            ),
            Self::Revoked => (StatusCode::GONE, "lease_revoked", "The lease has ended"),
            Self::ShuttingDown => (
                StatusCode::SERVICE_UNAVAILABLE,
                "shutting_down",
                "Refact is shutting down",
            ),
        };
        reply(status, json!({"code": code, "message": message}))
    }
}

fn reply(status: StatusCode, body: impl serde::Serialize) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(body),
    )
        .into_response()
}

/// Says where the body is wrong, not what it contains.
fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|error| {
        reply(
            StatusCode::BAD_REQUEST,
            json!({
                "code": "invalid_request",
                "message": format!(
                    "The request is not valid at line {} column {}",
                    error.line(),
                    error.column()
                ),
            }),
        )
    })
}

/// Operators may use every chat, so it only has to belong to this project.
async fn chat_exists(
    app: AppState,
    identity: Option<RequestIdentity>,
    chat_id: String,
) -> Result<(), Refusal> {
    let roots = match identity.and_then(|identity| identity.root) {
        Some(root) => vec![root],
        None => crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await,
    };
    for root in roots {
        match resource_guard::project_chat(&app, &root, &chat_id).await {
            Ok(_) => return Ok(()),
            Err(StatusCode::FORBIDDEN) => {}
            Err(_) => return Err(Refusal::ChatUnavailable),
        }
    }
    Err(Refusal::ChatNotFound)
}

pub(crate) async fn handle_v1_chat_mcp_lease_create(
    State(app): State<AppState>,
    identity: Option<Extension<RequestIdentity>>,
    Path(chat_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ScratchError> {
    authorize_operator(&app, &headers)?;
    let request = match parse(&body) {
        Ok(request) => request,
        Err(response) => return Ok(response),
    };
    let exists = chat_exists(
        app.clone(),
        identity.map(|Extension(identity)| identity),
        chat_id.clone(),
    );
    let lent = app
        .gcx
        .chat_leases()
        .lend(
            &chat_id,
            Sha256::digest(&body).into(),
            request,
            START_TIMEOUT,
            app.gcx.shutdown.clone(),
            exists,
        )
        .await;
    Ok(match lent {
        Ok(grant) => reply(StatusCode::CREATED, grant),
        Err(refusal) => refusal.into_response(),
    })
}

#[derive(Deserialize)]
struct Holder {
    token: String,
    /// Only for a renewal.
    skill_roots: Option<Vec<PathBuf>>,
}

pub(crate) async fn handle_v1_chat_mcp_lease_renew(
    State(app): State<AppState>,
    Path((chat_id, lease_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ScratchError> {
    authorize_operator(&app, &headers)?;
    let holder: Holder = match parse(&body) {
        Ok(holder) => holder,
        Err(response) => return Ok(response),
    };
    let renewed =
        app.gcx
            .chat_leases()
            .renew(&chat_id, &lease_id, &holder.token, holder.skill_roots);
    Ok(match renewed {
        Ok(expires_in_ms) => reply(StatusCode::OK, json!({"expires_in_ms": expires_in_ms})),
        Err(refusal) => refusal.into_response(),
    })
}

pub(crate) async fn handle_v1_chat_mcp_lease_release(
    State(app): State<AppState>,
    Path((chat_id, lease_id)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ScratchError> {
    authorize_operator(&app, &headers)?;
    let holder: Holder = match parse(&body) {
        Ok(holder) => holder,
        Err(response) => return Ok(response),
    };
    let released = app
        .gcx
        .chat_leases()
        .release(&chat_id, &lease_id, &holder.token)
        .await;
    Ok(match released {
        Ok(clean) => reply(
            StatusCode::OK,
            json!({"revoked": true, "cleanup": if clean { "complete" } else { "pending" }}),
        ),
        Err(refusal) => refusal.into_response(),
    })
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    struct Project {
        app: AppState,
        router: axum::Router,
        root: PathBuf,
        dir: tempfile::TempDir,
    }

    impl Project {
        async fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dunce::canonicalize(dir.path()).unwrap().join("project");
            std::fs::create_dir_all(root.join(".git")).unwrap();
            let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
                dir.path().join("cache"),
                dir.path().join("config"),
            )
            .await;
            std::sync::Arc::get_mut(&mut gcx)
                .unwrap()
                .cmdline
                .daemon_auth_token = Some("operator".into());
            *gcx.documents_state.workspace_folders.lock().unwrap() = vec![root.clone()];
            let app = AppState::from_gcx(gcx).await;
            let router =
                crate::http::routers::v1::make_v1_router(app.clone()).with_state(app.clone());
            Self {
                app,
                router,
                root,
                dir,
            }
        }

        async fn send(&self, method: &str, path: &str, token: &str, body: &str) -> (u16, Value) {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(body.to_owned()))
                .unwrap();
            let response = self.router.clone().oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let body = hyper::body::to_bytes(response.into_body()).await.unwrap();
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        async fn post(&self, path: &str, body: Value) -> (u16, Value) {
            self.send("POST", path, "operator", &body.to_string()).await
        }

        fn save_chat(&self, id: &str) {
            let dir = self.root.join(".refact/trajectories");
            std::fs::create_dir_all(&dir).unwrap();
            let chat = json!({
                "id": id, "title": id, "model": "test", "mode": "agent", "messages": [],
                "created_at": "2025-01-01T00:00:00Z", "updated_at": "2025-01-01T00:00:00Z",
            });
            std::fs::write(dir.join(format!("{id}.json")), chat.to_string()).unwrap();
        }

        async fn open_new_chat(&self, id: &str) {
            let mut session = crate::chat::types::ChatSession::new(id.into());
            session.work_project_root = Some(self.root.clone());
            let session = std::sync::Arc::new(tokio::sync::Mutex::new(session));
            let sessions = &self.app.chat.sessions;
            sessions.write().await.insert(id.into(), session);
        }

        fn lease(&self, request_id: &str) -> Value {
            json!({
                "request_id": request_id, "client": "Fixture", "ttl_ms": 45000,
                "cwd": self.dir.path(),
                "servers": [{"type": "stdio", "name": "idea", "command": "canary-command"}],
            })
        }
    }

    #[tokio::test]
    async fn a_lease_is_created_renewed_and_released_over_http() {
        let project = Project::new().await;
        project.open_new_chat("chat").await;
        let path = "/chats/chat/mcp-leases";
        let (status, grant) = project.post(path, project.lease("r1")).await;
        assert_eq!(status, 201, "{grant}");
        assert_eq!(grant["expires_in_ms"], 45000);
        assert_eq!(
            grant["servers"],
            json!([{
                "name": "idea", "status": "failed", "code": "invalid",
                "message": "The command must be an absolute path",
            }])
        );
        let (status, again) = project.post(path, project.lease("r1")).await;
        assert_eq!((status, &again["token"]), (201, &grant["token"]));
        let mut other = project.lease("r1");
        other["ttl_ms"] = json!(1);
        let (status, reply) = project.post(path, other).await;
        assert_eq!((status, &reply["code"]), (409, &json!("request_id_reused")));

        let lease = format!("{path}/{}", grant["lease_id"].as_str().unwrap());
        let holder = json!({"token": grant["token"]});
        let renew = |body: Value| {
            let path = format!("{lease}/renew");
            let project = &project;
            async move { project.post(&path, body).await }
        };
        assert_eq!(
            renew(holder.clone()).await,
            (200, json!({"expires_in_ms": 45000}))
        );
        let (status, reply) = renew(json!({"token": "wrong"})).await;
        assert_eq!((status, &reply["code"]), (404, &json!("lease_unknown")));
        assert_eq!(
            project
                .post(&format!("{lease}/release"), holder.clone())
                .await,
            (200, json!({"revoked": true, "cleanup": "complete"}))
        );
        let (status, reply) = renew(holder).await;
        assert_eq!((status, &reply["code"]), (410, &json!("lease_revoked")));
    }

    #[tokio::test]
    async fn only_an_operator_lends_and_only_to_a_chat_of_the_project() {
        let project = Project::new().await;
        project.save_chat("chat");
        for path in ["", "/x/renew", "/x/release"] {
            let path = format!("/chats/chat/mcp-leases{path}");
            let (status, _) = project.send("POST", &path, "wrong", "{}").await;
            assert_eq!(status, 403, "{path}");
        }
        let (status, reply) = project
            .post("/chats/elsewhere/mcp-leases", project.lease("r1"))
            .await;
        assert_eq!((status, &reply["code"]), (404, &json!("chat_not_found")));

        let (status, reply) = project
            .send(
                "POST",
                "/chats/chat/mcp-leases",
                "operator",
                r#"{"request_id": "r2", "ttl_ms": "canary"}"#,
            )
            .await;
        assert_eq!((status, &reply["code"]), (400, &json!("invalid_request")));
        assert!(!reply.to_string().contains("canary"), "{reply}");
    }

    #[tokio::test]
    async fn deleting_the_chat_ends_its_leases() {
        let project = Project::new().await;
        project.save_chat("saved");
        project.open_new_chat("unused").await;
        for (chat, query) in [("saved", ""), ("unused", "?mode=keep_work&if_empty=true")] {
            let path = format!("/chats/{chat}/mcp-leases");
            let (status, grant) = project.post(&path, project.lease("r1")).await;
            assert_eq!(status, 201, "{chat}: {grant}");
            let deletion = format!("/trajectories/{chat}{query}");
            let (status, reply) = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                project.send("DELETE", &deletion, "operator", ""),
            )
            .await
            .expect("the deletion ends");
            assert!((200..300).contains(&status), "{chat}: {status} {reply}");
            let renewed = project.app.gcx.chat_leases().renew(
                chat,
                grant["lease_id"].as_str().unwrap(),
                grant["token"].as_str().unwrap(),
                None,
            );
            assert_eq!(renewed, Err(Refusal::Revoked), "{chat}");
            let (status, _) = project.post(&path, project.lease("r2")).await;
            assert_eq!(status, 404, "{chat}");
        }
    }
}
