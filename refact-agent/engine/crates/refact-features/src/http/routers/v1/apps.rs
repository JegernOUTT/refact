use axum::{
    extract::{State, Path, Query},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use crate::{
    app_state::AppState,
    apps::{self, Caller, Command},
};
type Error = (StatusCode, Json<Value>);
fn error(message: String) -> Error {
    (
        if message.contains("conflict") {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        },
        Json(json!({"error":message})),
    )
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentQuery {
    chat_id: Option<String>,
    binding_id: Option<uuid::Uuid>,
    revision: Option<String>,
}
pub async fn document(
    State(app): State<AppState>,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<DocumentQuery>,
) -> Result<Json<Value>, Error> {
    Ok(Json(
        apps::document_at_revision(
            &app,
            id,
            query.chat_id,
            query.binding_id,
            query.revision.as_deref(),
        )
        .await
        .map_err(error)?,
    ))
}
pub async fn commands(
    State(app): State<AppState>,
    Query(query): Query<DocumentQuery>,
    Json(command): Json<Command>,
) -> Result<Json<Value>, Error> {
    Ok(Json(
        apps::execute(
            &app,
            query
                .chat_id
                .map(|chat_id| Caller::HostChat {
                    chat_id,
                })
                .unwrap_or(Caller::Host),
            command,
        )
        .await
        .map_err(error)?,
    ))
}
