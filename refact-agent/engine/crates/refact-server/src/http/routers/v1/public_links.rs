use axum::extract::{
    rejection::{JsonRejection, PathRejection},
    Path, RawQuery, State,
};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get};
use axum::{Extension, Json, Router};
use refact_lsp::event_bus_core::public_links::{self, Target};
use refact_lsp::http::multiuser::RequestIdentity;
use serde_json::json;
use uuid::Uuid;

use crate::app_state::AppState;

#[cfg(test)]
mod tests;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/shares", get(list).post(issue))
        .route("/shares/:id", delete(revoke))
        .route("/shared/:code", get(view))
        .route_layer(map_response(private))
}

async fn private(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'; sandbox"),
    );
    response
}

async fn issue(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    request: Result<Json<Target>, JsonRejection>,
) -> Result<Response, StatusCode> {
    let Json(target) = request.map_err(|_| StatusCode::BAD_REQUEST)?;
    let link = public_links::issue(&app, &identity, target).await?;
    Ok((StatusCode::CREATED, Json(link)).into_response())
}

async fn list(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
) -> Result<Response, StatusCode> {
    let links = public_links::list(&app, &identity).await?;
    Ok(Json(json!({"links": links})).into_response())
}

async fn revoke(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    id: Result<Path<Uuid>, PathRejection>,
) -> Result<StatusCode, StatusCode> {
    let Path(id) = id.map_err(|_| StatusCode::NOT_FOUND)?;
    public_links::revoke(&app, &identity, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn view(
    State(app): State<AppState>,
    Extension(identity): Extension<RequestIdentity>,
    RawQuery(query): RawQuery,
    code: Result<Path<String>, PathRejection>,
) -> Result<Response, StatusCode> {
    if query.is_some() {
        return Err(StatusCode::NOT_FOUND);
    }
    let Path(code) = code.map_err(|_| StatusCode::NOT_FOUND)?;
    let view = public_links::view(&app, &identity, code).await?;
    Ok(Json(view).into_response())
}
