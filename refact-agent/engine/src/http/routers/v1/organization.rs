use std::net::SocketAddr;
use axum::{
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use crate::{
    app_state::AppState,
    coordination::scope,
    organization::{service, types::*},
};

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self.code {
            "invalid_argument" => StatusCode::BAD_REQUEST,
            "conflict" => StatusCode::CONFLICT,
            "scope_denied" => StatusCode::FORBIDDEN,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(self)).into_response()
    }
}
async fn caller(
    app: &AppState,
    headers: &HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Result<scope::WorkCaller, Response> {
    super::work::authorize(app, headers, peer.map(|p| p.0)).map_err(IntoResponse::into_response)?;
    scope::operator_caller(app)
        .await
        .map_err(IntoResponse::into_response)
}
pub async fn apply(
    State(app): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(request): Json<ApplyRequest>,
) -> Result<Json<ApplyResponse>, Response> {
    let caller = caller(&app, &headers, peer).await?;
    service::apply(&app, &caller, request)
        .await
        .map(Json)
        .map_err(IntoResponse::into_response)
}
