use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, Response, StatusCode};
use axum::Json;
use hyper::Body;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::custom_error::ScratchError;
use crate::integrations::mcp::event_state::authorize_operator;
use crate::integrations::mcp::mcp_interactions::{
    mcp_interaction_detail, respond_mcp_interaction, MCPInteractionResponse,
};

fn json_response(
    status: StatusCode,
    body: &impl serde::Serialize,
) -> Result<Response<Body>, ScratchError> {
    let json = serde_json::to_string(body).map_err(|e| {
        ScratchError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("JSON: {}", e))
    })?;
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(json))
        .map_err(|e| {
            ScratchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Response build failed: {}", e),
            )
        })
}

#[derive(Deserialize)]
pub struct McpInteractionDetailRequest {
    id: String,
}

pub async fn handle_v1_mcp_interaction_detail(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(req): Json<McpInteractionDetailRequest>,
) -> Result<Response<Body>, ScratchError> {
    authorize_operator(&app, &headers, peer.map(|peer| peer.0))?;
    let interaction = mcp_interaction_detail(&app.gcx, &req.id).ok_or_else(|| {
        ScratchError::new(StatusCode::NOT_FOUND, "No pending MCP interaction".into())
    })?;
    json_response(StatusCode::OK, &interaction)
}

#[derive(Deserialize)]
pub struct McpInteractionRespondRequest {
    pub id: String,
    pub action: String,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
}

pub async fn handle_v1_mcp_interactions_respond(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    body_bytes: hyper::body::Bytes,
) -> Result<Response<Body>, ScratchError> {
    authorize_operator(&app, &headers, peer.map(|peer| peer.0))?;
    let req: McpInteractionRespondRequest = serde_json::from_slice(&body_bytes).map_err(|e| {
        ScratchError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON: {}", e),
        )
    })?;
    if !matches!(req.action.as_str(), "accept" | "decline" | "cancel") {
        return Err(ScratchError::new(
            StatusCode::BAD_REQUEST,
            "action must be one of: accept, decline, cancel".to_string(),
        ));
    }
    respond_mcp_interaction(
        &app.gcx,
        &req.id,
        MCPInteractionResponse {
            action: req.action,
            content: req.content,
        },
    )
    .await
    .map_err(|e| {
        let status = if e.contains("no longer awaited") {
            StatusCode::GONE
        } else {
            StatusCode::NOT_FOUND
        };
        ScratchError::new(status, e)
    })?;
    json_response(StatusCode::OK, &serde_json::json!({"success": true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use axum::Router;
    use serde_json::json;
    use tower::ServiceExt;

    use crate::global_context::GlobalContext;
    use crate::integrations::mcp::mcp_interactions::{create_mcp_interaction, MCPInteractionKind};

    async fn router(token: &str) -> (Router, std::sync::Arc<GlobalContext>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut gcx = crate::global_context::tests::make_test_gcx_with_dirs(
            dir.path().join("cache"),
            dir.path().join("config"),
        )
        .await;
        std::sync::Arc::get_mut(&mut gcx)
            .unwrap()
            .cmdline
            .daemon_auth_token = Some(token.into());
        let app = AppState::from_gcx(gcx.clone()).await;
        (
            crate::http::routers::v1::make_v1_router(app.clone()).with_state(app),
            gcx,
            dir,
        )
    }

    #[tokio::test]
    async fn retired_mcp_state_routes_are_not_found() {
        let (router, _, _dir) = router("authorized").await;
        for path in ["/mcp-server-info", "/mcp/oauth/status", "/mcp/interactions"] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::AUTHORIZATION, "Bearer authorized")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn interaction_detail_and_respond_require_project_operator_authority() {
        let (owner, gcx, _dir) = router("owner").await;
        let (foreign, _, _other_dir) = router("foreign").await;
        crate::integrations::mcp::event_state::admit_test_mcp_paths(
            &gcx,
            &["/example/mcp_http_test.yaml"],
        );
        let (id, _receiver) = create_mcp_interaction(
            &gcx,
            "/example/mcp_http_test.yaml",
            MCPInteractionKind::SamplingApproval {
                message_count: 1,
                max_tokens: 3,
                preview: "private".into(),
            },
        )
        .await
        .unwrap();
        for path in ["/mcp/interactions/detail", "/mcp/interactions/respond"] {
            let request = |token: &str, observation| {
                let mut builder = Request::builder()
                    .method("POST")
                    .uri(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"));
                if observation {
                    builder = builder.header("x-refact-observation", "1");
                }
                builder
                    .body(Body::from(
                        json!({"id": id, "action": "accept"}).to_string(),
                    ))
                    .unwrap()
            };
            assert_eq!(
                owner
                    .clone()
                    .oneshot(request("wrong", false))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                owner
                    .clone()
                    .oneshot(request("owner", true))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                foreign
                    .clone()
                    .oneshot(request("foreign", false))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
            let response = owner
                .clone()
                .oneshot(request("owner", false))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            if path.ends_with("detail") {
                assert_eq!(
                    response.headers()[header::CACHE_CONTROL],
                    "private, no-store"
                );
                let payload: serde_json::Value = serde_json::from_slice(
                    &hyper::body::to_bytes(response.into_body()).await.unwrap(),
                )
                .unwrap();
                assert_eq!(payload["preview"], "private");
            }
        }
        assert!(mcp_interaction_detail(&gcx, &id).is_none());
    }
}
