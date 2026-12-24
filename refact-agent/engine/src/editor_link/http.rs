use std::convert::Infallible;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use hyper::body::Bytes;
use refact_runtime_api::caller::{AccountRole, Caller};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{too_large, LinkError, LinkRequest, OpenError, MAX_TEXT_BYTES};
use crate::app_state::AppState;
use crate::chat::trajectories::validate_trajectory_id;
use crate::custom_error::ScratchError;
use crate::host::auth_tokens::token_matches;
use crate::http::multiuser::RequestIdentity;
use crate::http::resource_guard;

/// A text of `MAX_TEXT_BYTES` in JSON. The daemon's proxy accepts no more either.
const MAX_ANSWER_BYTES: usize = 15 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 500;
const HEARTBEAT: Duration = Duration::from_secs(15);

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/chats/:chat_id/editor-link/subscribe", post(subscribe))
        .route(
            "/chats/:chat_id/editor-link/:link_id/answer",
            post(answer).layer(DefaultBodyLimit::max(MAX_ANSWER_BYTES)),
        )
}

fn refusal(status: StatusCode, code: &str, detail: &str) -> Response {
    (status, Json(json!({"code": code, "detail": detail}))).into_response()
}

pub(crate) async fn subscribe(
    State(app): State<AppState>,
    Path(chat_id): Path<String>,
    Extension(identity): Extension<RequestIdentity>,
    Json(request): Json<LinkRequest>,
) -> Result<Response, ScratchError> {
    validate_trajectory_id(&chat_id)?;
    let mut stream = match app.gcx.editor_links.open(&chat_id, request) {
        Ok(stream) => stream,
        Err(OpenError::Exists) => {
            return Ok(refusal(
                StatusCode::CONFLICT,
                "editor_link_exists",
                "another editor serves this chat",
            ))
        }
        Err(OpenError::InvalidRoots(detail)) => {
            return Ok(refusal(StatusCode::BAD_REQUEST, "invalid_roots", &detail))
        }
    };
    let events = async_stream::stream! {
        yield event(&stream.ready());
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        loop {
            let frame = tokio::select! {
                frame = stream.next() => match frame {
                    Some(frame) => Some(frame),
                    None => break,
                },
                _ = heartbeat.tick() => None,
                _ = app.gcx.shutdown.cancelled() => break,
            };
            // Asked before the frame counts as sent: a file must not go to somebody whose access
            // to the chat has been withdrawn.
            if !may_use_chat(&app, &identity, &chat_id).await {
                break;
            }
            match frame {
                Some(frame) => if let Some(sent) = stream.send(frame) {
                    yield event(&sent);
                },
                None => yield Ok(Bytes::from_static(b": hb\n\n")),
            }
        }
    };
    let headers = [
        (header::CONTENT_TYPE, "text/event-stream"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    Ok((headers, axum::body::boxed(Body::wrap_stream(events))).into_response())
}

fn event(json: &str) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {json}\n\n")))
}

async fn may_use_chat(app: &AppState, identity: &RequestIdentity, chat_id: &str) -> bool {
    if !identity.revalidate().await {
        return false;
    }
    let caller = &identity.caller;
    if !matches!(caller, Caller::Account(account) if account.role == AccountRole::User) {
        return true;
    }
    let Some(root) = identity.root.as_deref() else {
        return false;
    };
    let Ok(chat) = resource_guard::project_chat(app, root, chat_id).await else {
        return false;
    };
    resource_guard::readers(&chat, root, std::slice::from_ref(caller))
        .await
        .is_ok_and(|allowed| allowed == [true])
}

#[derive(Deserialize)]
struct Answer {
    token: String,
    generation: Uuid,
    id: String,
    ok: Option<AnswerOk>,
    error: Option<AnswerError>,
}

#[derive(Deserialize)]
struct AnswerOk {
    text: Option<String>,
}

#[derive(Deserialize)]
struct AnswerError {
    code: i64,
    #[serde(default)]
    message: String,
    /// The client lost its editor after it passed the request on.
    #[serde(default)]
    no_answer: bool,
}

async fn answer(
    State(app): State<AppState>,
    Path((chat_id, link_id)): Path<(String, String)>,
    Json(answer): Json<Answer>,
) -> Response {
    let gone = || {
        refusal(
            StatusCode::GONE,
            "not_waiting",
            "the engine no longer waits for this answer",
        )
    };
    let links = &app.gcx.editor_links;
    let Some(link) = links
        .addressed(&chat_id, &link_id)
        .filter(|link| link.generation == answer.generation)
    else {
        return gone();
    };
    if !token_matches(&answer.token, &link.token) {
        return refusal(
            StatusCode::FORBIDDEN,
            "invalid_token",
            "invalid link credential",
        );
    }
    let mut is_too_large = false;
    let result = match (answer.ok, answer.error) {
        (Some(ok), None) => {
            is_too_large = ok
                .text
                .as_ref()
                .is_some_and(|text| text.len() > MAX_TEXT_BYTES);
            if is_too_large {
                Err(LinkError::Refused {
                    code: 0,
                    message: too_large(),
                })
            } else {
                Ok(ok.text)
            }
        }
        (None, Some(error)) => {
            let message = error.message.chars().take(MAX_ERROR_CHARS).collect();
            Err(if error.no_answer {
                LinkError::Unknown(message)
            } else {
                LinkError::Refused {
                    code: error.code,
                    message,
                }
            })
        }
        _ => {
            return refusal(
                StatusCode::BAD_REQUEST,
                "invalid_answer",
                "an answer has either `ok` or `error`",
            )
        }
    };
    if !link.answer(&answer.id, result) {
        return gone();
    }
    if is_too_large {
        return refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            "text_too_large",
            "the text exceeds the size limit",
        );
    }
    Json(json!({})).into_response()
}
