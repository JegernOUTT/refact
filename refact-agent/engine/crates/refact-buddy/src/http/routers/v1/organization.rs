use axum::{
    extract::State,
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
async fn caller(app: &AppState, headers: &HeaderMap) -> Result<scope::WorkCaller, Response> {
    crate::daemon_auth::authorize(app, headers).map_err(IntoResponse::into_response)?;
    scope::operator_caller(app)
        .await
        .map_err(IntoResponse::into_response)
}
pub async fn apply(
    State(app): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ApplyRequest>,
) -> Result<Json<ApplyResponse>, Response> {
    let caller = caller(&app, &headers).await?;
    service::apply(&app, &caller, request)
        .await
        .map(Json)
        .map_err(IntoResponse::into_response)
}
