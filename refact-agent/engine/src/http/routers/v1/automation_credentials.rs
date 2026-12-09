//! Operator-only private credential enrollment. This module never grants source execution.
//! Register on the existing host router, never on a model/proxy tool surface.
use std::path::PathBuf;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    app_state::AppState,
    scheduler::credentials::{AutomationCredentialStore, CredentialIdentity},
};

type Request = hyper::Request<hyper::Body>;
type Error = (StatusCode, Json<Value>);
const BODY_LIMIT: usize = 32 * 1024;
fn error(status: StatusCode, message: &'static str) -> Error {
    (status, Json(json!({"error":message})))
}
fn authorize(app: &AppState, headers: &HeaderMap) -> Result<(), Error> {
    crate::daemon_auth::authorize(app, headers)
        .map_err(|_| error(StatusCode::UNAUTHORIZED, "host authorization required"))
}

/// Do not silently use a process-global active project in a multi-root worker.
async fn project(app: &AppState) -> Result<PathBuf, Error> {
    let roots = crate::files_correction::get_unscoped_project_dirs(app.gcx.clone()).await;
    if roots.len() != 1 {
        return Err(error(
            StatusCode::CONFLICT,
            "credential enrollment requires exactly one operator project",
        ));
    }
    std::fs::canonicalize(&roots[0]).map_err(|_| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "operator project unavailable",
        )
    })
}
fn store_error(message: String) -> Error {
    // Never return parser/debug errors or credential values to clients/logs.
    if message == "credential revision conflict" {
        error(
            StatusCode::CONFLICT,
            "credential revision conflict; refresh metadata",
        )
    } else {
        error(StatusCode::BAD_REQUEST, "credential operation refused; check identity, revision, value limits, and private storage")
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(metadata))
        .route("/create", post(create))
        .route("/rotate", post(rotate))
        .route("/remove", post(remove))
}

pub async fn metadata(
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, Error> {
    authorize(&app, &headers)?;
    let root = project(&app).await?;
    if !cfg!(unix) {
        return Ok(Json(
            json!({"supported":false,"project_root":root,"credentials":[],"reason":"Private credential enrollment is unsupported on this platform"}),
        ));
    }
    let store = AutomationCredentialStore::open(&root, None).map_err(store_error)?;
    let credentials = store.list_metadata().map_err(store_error)?;
    Ok(Json(
        json!({"supported":true,"project_root":root,"credentials":credentials}),
    ))
}

// Deliberately no Debug, Serialize, flatten, approval flag, or generic export port.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    project_root: PathBuf,
    identity: CredentialIdentity,
    secret: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rotate {
    project_root: PathBuf,
    id: String,
    expected_secret_revision: String,
    secret: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    project_root: PathBuf,
    id: String,
    expected_secret_revision: String,
}
async fn body<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Error> {
    if request
        .headers()
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        != Some("application/json")
    {
        return Err(error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "application/json required",
        ));
    }
    use hyper::body::HttpBody;
    let mut body = request.into_body();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|_| error(StatusCode::BAD_REQUEST, "invalid credential body"))?;
        if bytes.len().saturating_add(chunk.len()) > BODY_LIMIT {
            return Err(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "credential request exceeds limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid credential request"))
}
fn scoped_store(root: &PathBuf, expected: &PathBuf) -> Result<AutomationCredentialStore, Error> {
    if root != expected {
        return Err(error(
            StatusCode::CONFLICT,
            "operator project changed; refresh metadata",
        ));
    }
    if !cfg!(unix) {
        return Err(error(
            StatusCode::NOT_IMPLEMENTED,
            "private credential enrollment unsupported on this platform",
        ));
    }
    AutomationCredentialStore::open(root, None).map_err(store_error)
}
pub async fn create(State(app): State<AppState>, request: Request) -> Result<Json<Value>, Error> {
    authorize(&app, request.headers())?;
    let root = project(&app).await?;
    let request: Create = body(request).await?;
    let store = scoped_store(&root, &request.project_root)?;
    let metadata = store
        .set(request.identity, request.secret, None)
        .map_err(store_error)?;
    Ok(Json(
        json!({"metadata":metadata,"source_authorization":"not_granted"}),
    ))
}
pub async fn rotate(State(app): State<AppState>, request: Request) -> Result<Json<Value>, Error> {
    authorize(&app, request.headers())?;
    let root = project(&app).await?;
    let request: Rotate = body(request).await?;
    let store = scoped_store(&root, &request.project_root)?;
    let metadata = store
        .rotate(
            &request.id,
            &request.expected_secret_revision,
            request.secret,
        )
        .map_err(store_error)?;
    Ok(Json(
        json!({"metadata":metadata,"source_authorization":"unchanged"}),
    ))
}
pub async fn remove(State(app): State<AppState>, request: Request) -> Result<Json<Value>, Error> {
    authorize(&app, request.headers())?;
    let root = project(&app).await?;
    let request: Remove = body(request).await?;
    let store = scoped_store(&root, &request.project_root)?;
    store
        .remove(&request.id, &request.expected_secret_revision)
        .map_err(store_error)?;
    Ok(Json(json!({"removed":true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn bounded_parser_redacts_raw_errors_and_rejects_approval_flags() {
        let request = hyper::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from("fixture-secret-invalid-json"))
            .unwrap();
        let err = body::<Create>(request).await.err().unwrap();
        assert!(!err.1 .0.to_string().contains("fixture-secret"));
        let request = hyper::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from("x".repeat(BODY_LIMIT + 1)))
            .unwrap();
        assert_eq!(
            body::<Create>(request).await.err().unwrap().0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert!(serde_json::from_value::<Remove>(
            json!({"project_root":"/tmp","id":"x","expected_secret_revision":"r","approved":true})
        )
        .is_err());
    }
}
