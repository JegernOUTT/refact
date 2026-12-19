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
    if message == apps::VIEW_DENIED {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":message,"code":"denied"})),
        );
    }
    (
        if message.contains("conflict") {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_REQUEST
        },
        Json(json!({"error":message})),
    )
}
#[cfg(test)]
#[test]
fn app_view_authority_is_distinct_from_conflicts_and_invalid_parameters() {
    let (status, Json(body)) = error(apps::VIEW_DENIED.into());
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "denied");
    assert_eq!(
        error("dataset revision conflict".into()).0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        error("invalid resource query: limit".into()).0,
        StatusCode::BAD_REQUEST
    );
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishedQuery {
    revision: String,
}

pub async fn published(
    axum::Extension(identity): axum::Extension<refact_lsp::http::multiuser::RequestIdentity>,
    Path(id): Path<uuid::Uuid>,
    Query(query): Query<PublishedQuery>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let root = identity.root.as_deref().ok_or(StatusCode::FORBIDDEN)?;
    let store = refact_apps_core::AppStore::open(root)
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let html = apps::published_ui(&store, id, &query.revision)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(json!({"app_id": id, "revision": query.revision, "html": html})),
    ))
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
