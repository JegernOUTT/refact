use axum::{
    extract::{State, Path, Query},
    http::{HeaderMap, StatusCode},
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
fn authorize(headers: &HeaderMap) -> Result<(), Error> {
    if !super::work::protected_origin_allowed(headers) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error":"untrusted app host origin"})),
        ));
    }
    Ok(())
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
    headers: HeaderMap,
    Query(query): Query<DocumentQuery>,
) -> Result<Json<Value>, Error> {
    authorize(&headers)?;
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
    headers: HeaderMap,
    Query(query): Query<DocumentQuery>,
    Json(command): Json<Command>,
) -> Result<Json<Value>, Error> {
    authorize(&headers)?;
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
#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;
    #[test]
    fn opaque_origin_denied_even_with_valid_bearer() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(header::ORIGIN, "null".parse().unwrap());
        assert_eq!(authorize(&headers).unwrap_err().0, StatusCode::FORBIDDEN);
        headers.remove(header::ORIGIN);
        assert!(authorize(&headers).is_ok());
    }
}
